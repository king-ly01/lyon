// Part reflex of `desktop.rs`, textually included via `include!` so every item keeps its
// module, paths and visibility. Edit here; do not declare this file as a module.

/// Captures change-gated desktop state (window list, foreground title, optional screenshot + OCR).
pub fn observe_screen(include_image: bool) -> ScreenObservation {
    observe_screen_inner(include_image, &DesktopCancel::new(), true)
}

/// The neutral active-window label used when no foreground window is known.
fn neutral_active_window() -> String {
    if cfg!(all(unix, not(target_os = "macos")))
        && std::env::var_os("DISPLAY").is_none()
        && std::env::var_os("WAYLAND_DISPLAY").is_none()
    {
        "headless-ssh (无图形桌面 DISPLAY)".into()
    } else {
        "active-desktop".into()
    }
}

fn cancelled_observation(platform: String, started: Instant) -> ScreenObservation {
    ScreenObservation {
        platform,
        frame_seq: 0,
        frame_changed: false,
        frame_hash: String::new(),
        active_window: "cancelled".into(),
        visible_windows: Vec::new(),
        ui_summary: DESKTOP_CANCELLED.into(),
        screenshot_path: None,
        screenshot_error: Some(DESKTOP_CANCELLED.into()),
        elapsed_ms: started.elapsed().as_millis() as u32,
    }
}

pub(crate) fn observe_screen_cancellable(
    include_image: bool,
    cancel: &DesktopCancel,
) -> ScreenObservation {
    // lyonfall-go's lyonfall-x11 bridge always captures at desktop.go:178, even when
    // image=false, and cannot honor cancellation. Every cancellable observation therefore
    // stays local; the synchronous path keeps the bridge.
    observe_screen_inner(include_image, cancel, false)
}

fn observe_screen_inner(
    include_image: bool,
    cancel: &DesktopCancel,
    allow_bridge: bool,
) -> ScreenObservation {
    let started = Instant::now();
    let platform = std::env::consts::OS.to_owned();
    if cancel.is_cancelled() {
        return cancelled_observation(platform, started);
    }

    // Primary Phase 2 path: zero-subprocess local IPC to native `lyon-desktopd` (<0.5ms RTT).
    if let Some(snap) = try_desktopd_snapshot("main", cancel) {
        if cancel.is_cancelled() {
            return cancelled_observation(platform, started);
        }
        let summary = serde_json::to_string(&snap).unwrap_or_default();
        let (seq, changed, hash) = check_frame_change(summary.as_bytes());
        let active_window = if snap.root.name.trim().is_empty() {
            snap.surface_id.clone()
        } else {
            snap.root.name.clone()
        };
        let visible_windows = vec![WindowInfo {
            index: 1,
            process: "lyon-desktopd".into(),
            title: active_window.clone(),
            active: true,
        }];
        return ScreenObservation {
            platform: format!("{platform} (lyon-desktopd-ipc)"),
            frame_seq: seq,
            frame_changed: changed,
            frame_hash: hash,
            active_window,
            visible_windows,
            ui_summary: summary.chars().take(1200).collect(),
            screenshot_path: None,
            screenshot_error: None,
            elapsed_ms: started.elapsed().as_millis() as u32,
        };
    }

    // Bridge to running lyonfall desktop daemon if configured
    if allow_bridge
        && !cancel.is_cancelled()
        && let Some(res) =
            try_lyonfall_socket("desktop_observe", &json!({"image": include_image}))
    {
        if cancel.is_cancelled() {
            return cancelled_observation(platform, started);
        }
        let summary = res.to_string();
        let windows = list_windows_cancellable(cancel);
        if cancel.is_cancelled() {
            return cancelled_observation(platform, started);
        }
        let (seq, changed, hash) = check_frame_change(summary.as_bytes());
        return ScreenObservation {
            platform: format!("{platform} (lyonfall-bridge)"),
            frame_seq: seq,
            frame_changed: changed,
            frame_hash: hash,
            active_window: res["title"].as_str().unwrap_or("lyonfall-desktop").to_owned(),
            visible_windows: windows,
            ui_summary: summary.chars().take(1200).collect(),
            screenshot_path: None,
            screenshot_error: None,
            elapsed_ms: started.elapsed().as_millis() as u32,
        };
    }

    if cancel.is_cancelled() {
        return cancelled_observation(platform, started);
    }
    let windows = list_windows_cancellable(cancel);
    if cancel.is_cancelled() {
        return cancelled_observation(platform, started);
    }
    let active_window = windows
        .iter()
        .find(|w| w.active)
        .map(|w| format!("{} · {}", w.process, w.title))
        .unwrap_or_else(neutral_active_window);

    let mut screenshot_path: Option<String> = None;
    let mut screenshot_error: Option<String> = None;
    let mut hash_input = format!(
        "{active_window}|{}",
        windows
            .iter()
            .map(|w| format!("{}:{}", w.process, w.title))
            .collect::<Vec<_>>()
            .join(";")
    )
    .into_bytes();

    if include_image && cancel.is_cancelled() {
        screenshot_error = Some(DESKTOP_CANCELLED.into());
    } else if include_image && !allow_legacy_subprocess_fallback() {
        screenshot_error = Some("lyon-desktopd 未运行，拒绝退回 OS 子进程截图（请启动 lyon-desktopd）".into());
    } else if include_image {
        match create_private_screenshot_dir() {
            Some(dir) => {
                let shot = dir.join("screenshot.png");
                let mut captured = false;
                match capture_screenshot(&shot, cancel) {
                    Ok(()) if cancel.is_cancelled() => {
                        screenshot_error = Some(DESKTOP_CANCELLED.into());
                    }
                    Ok(()) if screenshot_is_private_file(&shot) => match std::fs::read(&shot) {
                        Ok(bytes) if !bytes.is_empty() => {
                            hash_input = bytes;
                            screenshot_path = Some(shot.display().to_string());
                            captured = true;
                        }
                        Ok(_) => screenshot_error = Some("截图文件为空".into()),
                        Err(err) => screenshot_error = Some(format!("读取截图失败：{err}")),
                    },
                    Ok(()) => screenshot_error = Some("截图临时文件不安全".into()),
                    Err(reason) => screenshot_error = Some(reason),
                }
                if captured {
                    let old = last_screenshot_dir_slot().lock().unwrap().replace(dir);
                    if let Some(old) = old {
                        cleanup_screenshot_dir(&old);
                    }
                } else {
                    cleanup_screenshot_dir(&dir);
                }
            }
            None => screenshot_error = Some("无法创建私有截图临时目录".into()),
        }
    }

    if cancel.is_cancelled() {
        if let Some(parent) = screenshot_path
            .as_deref()
            .and_then(|path| std::path::Path::new(path).parent())
        {
            cleanup_screenshot_dir(parent);
        }
        return cancelled_observation(platform, started);
    }
    let (frame_seq, frame_changed, frame_hash) = check_frame_change(&hash_input);
    let ui_summary = if windows.is_empty() {
        format!("当前环境：{active_window}（未检测到可见桌面窗口）")
    } else {
        let list = windows
            .iter()
            .take(8)
            .map(|w| format!("{}. [{}] {}", w.index, w.process, w.title))
            .collect::<Vec<_>>()
            .join("\n");
        format!("可见窗口（共 {} 个）：\n{list}", windows.len())
    };

    ScreenObservation {
        platform,
        frame_seq,
        frame_changed,
        frame_hash,
        active_window,
        visible_windows: windows,
        ui_summary,
        screenshot_path,
        screenshot_error,
        elapsed_ms: started.elapsed().as_millis() as u32,
    }
}

fn last_screenshot_dir_slot() -> &'static Mutex<Option<PathBuf>> {
    static SLOT: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

fn cleanup_screenshot_dir(dir: &std::path::Path) {
    let _ = std::fs::remove_dir_all(dir);
}

fn screenshot_nonce() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let mut hasher = Sha256::new();
    hasher.update(std::process::id().to_le_bytes());
    hasher.update(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
            .to_le_bytes(),
    );
    hasher.update(SEQ.fetch_add(1, Ordering::Relaxed).to_le_bytes());
    let mut os_bytes = [0u8; 32];
    if fill_os_random(&mut os_bytes) {
        hasher.update(os_bytes);
    }
    format!("{:x}", hasher.finalize()).chars().take(32).collect()
}

#[cfg(unix)]
fn fill_os_random(buf: &mut [u8]) -> bool {
    use std::io::Read;
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(buf))
        .is_ok()
}

#[cfg(windows)]
fn fill_os_random(buf: &mut [u8]) -> bool {
    #[link(name = "bcrypt")]
    unsafe extern "system" {
        fn BCryptGenRandom(alg: *mut std::ffi::c_void, buf: *mut u8, len: u32, flags: u32) -> i32;
    }
    const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x0000_0002;
    let status = unsafe {
        BCryptGenRandom(
            std::ptr::null_mut(),
            buf.as_mut_ptr(),
            buf.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    status == 0
}

#[cfg(not(any(unix, windows)))]
fn fill_os_random(_buf: &mut [u8]) -> bool {
    false
}

/// Upper bound for any single desktop helper; a hung screenshot or AppleScript
/// call is killed (whole process group) instead of pinning the tool forever. The
/// same bound covers the pipes the helper's descendants may still hold open.
const SUBPROCESS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
#[cfg(test)]
thread_local! {
    static TIMEOUT_OVERRIDE: std::cell::Cell<std::time::Duration> = const { std::cell::Cell::new(SUBPROCESS_TIMEOUT) };
}

fn subprocess_timeout() -> std::time::Duration {
    #[cfg(test)]
    {
        TIMEOUT_OVERRIDE.with(|override_| override_.get())
    }
    #[cfg(not(test))]
    {
        SUBPROCESS_TIMEOUT
    }
}

fn create_private_screenshot_dir() -> Option<PathBuf> {
    for _ in 0..16 {
        let dir = std::env::temp_dir().join(format!("lyon-screen-{}", screenshot_nonce()));
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(&dir) {
            Ok(()) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if std::fs::set_permissions(
                        &dir,
                        std::fs::Permissions::from_mode(0o700),
                    )
                    .is_err()
                    {
                        cleanup_screenshot_dir(&dir);
                        return None;
                    }
                }
                return Some(dir);
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return None,
        }
    }
    None
}

fn screenshot_is_private_file(path: &std::path::Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.file_type().is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).is_err() {
            return false;
        }
    }
    true
}

#[cfg(all(unix, not(target_os = "macos")))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GraphicalSession {
    Wayland,
    X11,
    Headless,
}

#[cfg(all(unix, not(target_os = "macos")))]
fn graphical_session() -> GraphicalSession {
    fn nonempty(name: &str) -> bool {
        std::env::var_os(name).is_some_and(|value| !value.is_empty())
    }
    if nonempty("WAYLAND_DISPLAY") {
        GraphicalSession::Wayland
    } else if nonempty("DISPLAY") {
        GraphicalSession::X11
    } else {
        GraphicalSession::Headless
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
const WAYLAND_SCREENSHOT_TOOLS: &[(&str, &[&str])] = &[
    ("grim", &[]),
    ("gnome-screenshot", &["-f"]),
    ("spectacle", &["-b", "-n", "-o"]),
];

#[cfg(all(unix, not(target_os = "macos")))]
const X11_SCREENSHOT_TOOLS: &[(&str, &[&str])] =
    &[("scrot", &["-o"]), ("import", &["-window", "root"])];

#[cfg(all(unix, not(target_os = "macos")))]
fn program_available(program: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|dir| {
        let candidate = dir.join(program);
        std::fs::metadata(&candidate).is_ok_and(|meta| {
            meta.is_file() && meta.permissions().mode() & 0o111 != 0
        })
    })
}

#[cfg(all(unix, not(target_os = "macos")))]
fn capture_screenshot_with_tools(
    dest: &Path,
    session: &str,
    tools: &[(&str, &[&str])],
    cancel: &DesktopCancel,
) -> std::result::Result<(), String> {
    if cancel.is_cancelled() {
        return Err(DESKTOP_CANCELLED.into());
    }
    let mut available = Vec::new();
    let mut failures = Vec::new();
    for &(program, prefix) in tools {
        if !program_available(program) {
            continue;
        }
        available.push(program);
        let mut command = Command::new(program);
        command.args(prefix).arg(dest);
        match cancel.run_status(&mut command) {
            Ok(Some(status)) if status.success() => {
                if cancel.is_cancelled() {
                    return Err(DESKTOP_CANCELLED.into());
                }
                return Ok(());
            }
            Ok(Some(status)) => failures.push(format!("{program} 退出状态 {status}")),
            Ok(None) => return Err(DESKTOP_CANCELLED.into()),
            Err(err) => failures.push(format!("{program}: {err}")),
        }
    }
    if available.is_empty() {
        let names = tools
            .iter()
            .map(|(program, _)| *program)
            .collect::<Vec<_>>()
            .join("、");
        Err(format!(
            "当前 {session} 会话缺少受支持的截图工具（{names} 均不可用）"
        ))
    } else {
        Err(format!("{session} 截图失败：{}", failures.join("; ")))
    }
}

/// The Windows screenshot script. The destination never appears in the text: it
/// travels in `LYON_SCREENSHOT_DEST` so a path with a quote or `$` cannot alter the
/// PowerShell statement.
#[cfg(any(windows, test))]
fn windows_screenshot_script() -> &'static str {
    r#"$ErrorActionPreference = 'Stop'; Add-Type -TypeDefinition 'using System; using System.Runtime.InteropServices; public static class LyonDpi { [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(IntPtr value); [DllImport("shcore.dll")] public static extern int SetProcessDpiAwareness(int value); [DllImport("user32.dll")] public static extern bool SetProcessDPIAware(); [DllImport("user32.dll")] public static extern IntPtr GetThreadDpiAwarenessContext(); [DllImport("user32.dll")] public static extern int GetAwarenessFromDpiAwarenessContext(IntPtr value); public static int Awareness() { return GetAwarenessFromDpiAwarenessContext(GetThreadDpiAwarenessContext()); } public static void Init() { try { SetProcessDpiAwarenessContext(new IntPtr(-4)); } catch {} if (Awareness() != 2) { try { SetProcessDpiAwareness(2); } catch {} } if (Awareness() != 2) { try { SetProcessDPIAware(); } catch {} } if (Awareness() != 2) throw new InvalidOperationException("Physical-pixel per-monitor DPI awareness was not established"); } }'; [LyonDpi]::Init(); Add-Type -AssemblyName System.Windows.Forms,System.Drawing; $b=$null; $g=$null; $bmp=$null; $dest=$env:LYON_SCREENSHOT_DEST; try { $b=[System.Windows.Forms.Screen]::PrimaryScreen.Bounds; if ($b.Width -le 0 -or $b.Height -le 0) { throw 'No primary screen bounds' }; $bmp=New-Object System.Drawing.Bitmap($b.Width,$b.Height); $g=[System.Drawing.Graphics]::FromImage($bmp); $g.CopyFromScreen($b.Location,[System.Drawing.Point]::Empty,$b.Size); $bmp.Save($dest); if (-not (Test-Path -LiteralPath $dest -PathType Leaf)) { throw 'Screenshot output was not created' } } finally { if ($g) { $g.Dispose() }; if ($bmp) { $bmp.Dispose() } }; [Console]::Out.WriteLine('LYON_SCREENSHOT_OK')"#
}

fn capture_screenshot(
    dest: &Path,
    cancel: &DesktopCancel,
) -> std::result::Result<(), String> {
    if cancel.is_cancelled() {
        return Err(DESKTOP_CANCELLED.into());
    }
    #[cfg(target_os = "macos")]
    {
        let mut command = Command::new("screencapture");
        command.args(["-x", "-t", "png"]).arg(dest);
        let status = match cancel.run_status(&mut command) {
            Ok(Some(status)) => status,
            Ok(None) => return Err(DESKTOP_CANCELLED.into()),
            Err(err) => return Err(format!("无法启动 screencapture：{err}")),
        };
        if status.success() {
            Ok(())
        } else {
            Err(format!("macOS 截图失败（退出状态 {status}）"))
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut command = Command::new("powershell");
        command
            .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &windows_screenshot_script()])
            .env("LYON_SCREENSHOT_DEST", dest)
            .creation_flags(CREATE_NO_WINDOW);
        let status = match cancel.run_status(&mut command) {
            Ok(Some(status)) => status,
            Ok(None) => return Err(DESKTOP_CANCELLED.into()),
            Err(err) => return Err(format!("无法启动 powershell：{err}")),
        };
        if status.success()
            && std::fs::metadata(dest)
                .map(|meta| meta.is_file() && meta.len() > 0)
                .unwrap_or(false)
        {
            Ok(())
        } else {
            Err(format!("Windows 截图失败（退出状态 {status} 或未生成截图文件）"))
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        match graphical_session() {
            GraphicalSession::Wayland => capture_screenshot_with_tools(
                dest,
                "Wayland",
                WAYLAND_SCREENSHOT_TOOLS,
                cancel,
            ),
            GraphicalSession::X11 => {
                capture_screenshot_with_tools(dest, "X11", X11_SCREENSHOT_TOOLS, cancel)
            }
            GraphicalSession::Headless => Err(
                "当前为无图形界面会话（未设置 DISPLAY 或 WAYLAND_DISPLAY），不支持截图".into(),
            ),
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (dest, cancel);
        Err("当前平台不支持截图".into())
    }
}

fn send_key_shortcut(
    name: &str,
    ctx: &lyon_desktop_client::SafetyContext,
    cancel: &DesktopCancel,
) -> Result<String> {
    cancel.check()?;
    if let Some(res) = try_desktopd_hotkey(name, ctx, cancel) {
        return res;
    }
    if !allow_legacy_subprocess_fallback() {
        return Err("lyon-desktopd 未运行，拒绝退回 OS 子进程快捷键调用（请启动 lyon-desktopd）".into());
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let keys = match name {
            "page_down" => "{PGDN}",
            "page_up" => "{PGUP}",
            "zoom_in" => "^{+}",
            "zoom_out" => "^-",
            "reload" => "^r",
            "next_tab" => "^{TAB}",
            "prev_tab" => "^+{TAB}",
            "back" => "%{LEFT}",
            "find" => "^f",
            other => return Err(format!("不支持的快捷键：{other}").into()),
        };
        let ps = format!(
            "$ws = New-Object -ComObject WScript.Shell; $ws.SendKeys('{keys}')"
        );
        let mut command = Command::new("powershell");
        command
            .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &ps])
            .creation_flags(CREATE_NO_WINDOW);
        let st = match cancel.run_status(&mut command)? {
            Some(status) => status,
            None => return Err(DESKTOP_CANCELLED.into()),
        };
        if !st.success() {
            return Err("Windows 快捷键发送失败".into());
        }
        Ok(format!("已发送快捷键：{name}"))
    }

    #[cfg(target_os = "macos")]
    {
        let script = match name {
            "page_down" => r#"tell application "System Events" to key code 121"#,
            "page_up" => r#"tell application "System Events" to key code 116"#,
            "zoom_in" => r#"tell application "System Events" to keystroke "+" using command down"#,
            "zoom_out" => r#"tell application "System Events" to keystroke "-" using command down"#,
            "reload" => r#"tell application "System Events" to keystroke "r" using command down"#,
            "next_tab" => r#"tell application "System Events" to keystroke tab using control down"#,
            "prev_tab" => r#"tell application "System Events" to keystroke tab using {control down, shift down}"#,
            "back" => r#"tell application "System Events" to keystroke "[" using command down"#,
            "find" => r#"tell application "System Events" to keystroke "f" using command down"#,
            other => return Err(format!("不支持的快捷键：{other}").into()),
        };
        let mut command = Command::new("osascript");
        command.args(["-e", script]);
        let st = match cancel.run_status(&mut command)? {
            Some(status) => status,
            None => return Err(DESKTOP_CANCELLED.into()),
        };
        if !st.success() {
            return Err("macOS 快捷键发送失败（请确认终端拥有辅助功能权限）".into());
        }
        Ok(format!("已发送快捷键：{name}"))
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if std::env::var_os("DISPLAY").is_none() {
            return Err("当前为无图形界面 SSH 会话（无 DISPLAY），无法向桌面窗口发送快捷键".into());
        }
        let xkey = match name {
            "page_down" => "Page_Down",
            "page_up" => "Page_Up",
            "zoom_in" => "ctrl+plus",
            "zoom_out" => "ctrl+minus",
            "reload" => "ctrl+r",
            "next_tab" => "ctrl+Tab",
            "prev_tab" => "ctrl+Shift+Tab",
            "back" => "Alt+Left",
            "find" => "ctrl+f",
            other => return Err(format!("不支持的快捷键：{other}").into()),
        };
        let mut command = Command::new("xdotool");
        command.args(["key", xkey]);
        let st = match cancel.run_status(&mut command)? {
            Some(status) => status,
            None => return Err(DESKTOP_CANCELLED.into()),
        };
        if !st.success() {
            return Err("Linux xdotool 发送快捷键失败（请确认已安装 xdotool）".into());
        }
        Ok(format!("已发送快捷键：{name}"))
    }
}

/// The applications `open_app` may start without confirmation, by the exact word the
/// caller writes; anything else, a URL or a path included, is not one of them. The one
/// list feeds both the risk classifier and the opener so they cannot disagree.
const BENIGN_APPS: [&str; 3] = ["notepad", "calculator", "browser"];

/// The page `open_app("browser")` shows: a fixed blank page, never an address taken
/// from the request.
const BLANK_PAGE: &str = "about:blank";

fn benign_app(target: &str) -> Option<&'static str> {
    let wanted = target.trim().to_ascii_lowercase();
    BENIGN_APPS.iter().copied().find(|app| *app == wanted)
}

fn open_benign_app(app: &str, cancel: &DesktopCancel) -> Result<String> {
    cancel.check()?;
    let Some(app) = benign_app(app) else {
        return Err(format!("不支持自动打开的应用：{app}").into());
    };
    if !allow_legacy_subprocess_fallback() {
        return Err(format!(
            "lyon-desktopd 协议未授权本地 OS 子进程启动应用 `{app}`，生产模式已 fail-closed 拦截"
        )
        .into());
    }
    #[cfg(windows)]
    let mut command = match app {
        "notepad" => Command::new("notepad.exe"),
        "calculator" => Command::new("calc.exe"),
        _ => {
            let mut command = Command::new("rundll32");
            command.args(["url.dll,FileProtocolHandler", BLANK_PAGE]);
            command
        }
    };
    #[cfg(target_os = "macos")]
    let mut command = match app {
        "notepad" => {
            let mut command = Command::new("open");
            command.args(["-a", "TextEdit"]);
            command
        }
        "calculator" => {
            let mut command = Command::new("open");
            command.args(["-a", "Calculator"]);
            command
        }
        _ => {
            let mut command = Command::new("open");
            command.arg(BLANK_PAGE);
            command
        }
    };
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut command = {
        if std::env::var_os("DISPLAY").is_none() && std::env::var_os("WAYLAND_DISPLAY").is_none() {
            return Err("当前为无图形界面 SSH 会话，无法启动桌面应用".into());
        }
        match app {
            "notepad" => Command::new("gedit"),
            "calculator" => Command::new("gnome-calculator"),
            _ => {
                let mut command = Command::new("xdg-open");
                command.arg(BLANK_PAGE);
                command
            }
        }
    };
    if cancel.spawn_guarded(&mut command)?.is_none() {
        return Err(DESKTOP_CANCELLED.into());
    }
    Ok(format!("已打开 {app}"))
}

/// The Windows focus script. The window query never appears in the text: it
/// travels in `LYON_FOCUS_QUERY`, which keeps PowerShell 5.1 (a non-UTF-8 console)
/// from mangling curly quotes and other non-ASCII characters in the title.
#[cfg(any(windows, test))]
fn windows_focus_script() -> &'static str {
    "$ws = New-Object -ComObject WScript.Shell; if ($ws.AppActivate($env:LYON_FOCUS_QUERY)) { 'OK' } else { exit 1 }"
}

/// The `osascript` arguments that activate the application named `query`. The name
/// is passed after `--` as `run` argv, so a quote or backslash in it is never parsed
/// as AppleScript source.
#[cfg(any(target_os = "macos", test))]
fn macos_focus_args(query: &str) -> Vec<std::ffi::OsString> {
    [
        "-e",
        "on run argv",
        "-e",
        "tell application (item 1 of argv) to activate",
        "-e",
        "end run",
        "--",
        query,
    ]
    .into_iter()
    .map(std::ffi::OsString::from)
    .collect()
}

fn focus_window_by_query(
    query: &str,
    ctx: &lyon_desktop_client::SafetyContext,
    cancel: &DesktopCancel,
) -> Result<String> {
    cancel.check()?;
    let q = query.trim();
    if q.is_empty() {
        return Err("窗口名称不能为空".into());
    }
    if let Some(res) = try_desktopd_focus(q, ctx, cancel) {
        return res;
    }
    if !allow_legacy_subprocess_fallback() {
        return Err("lyon-desktopd 未运行，拒绝退回 OS 子进程窗口切换（请启动 lyon-desktopd）".into());
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut command = Command::new("powershell");
        command
            .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &windows_focus_script()])
            .env("LYON_FOCUS_QUERY", q)
            .creation_flags(CREATE_NO_WINDOW);
        let st = match cancel.run_status(&mut command)? {
            Some(status) => status,
            None => return Err(DESKTOP_CANCELLED.into()),
        };
        if st.success() {
            return Ok(format!("已切换到窗口：{q}"));
        }
        Err(format!("未找到匹配「{q}」的可见窗口").into())
    }
    #[cfg(target_os = "macos")]
    {
        let mut command = Command::new("osascript");
        command.args(macos_focus_args(q));
        let st = match cancel.run_status(&mut command)? {
            Some(status) => status,
            None => return Err(DESKTOP_CANCELLED.into()),
        };
        if st.success() {
            return Ok(format!("已切换到应用：{q}"));
        }
        Err(format!("未能切换到应用「{q}」").into())
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if std::env::var_os("DISPLAY").is_none() {
            return Err("当前无图形桌面 DISPLAY，无法切换窗口".into());
        }
        let mut command = Command::new("wmctrl");
        command.args(["-a", q]);
        let st = match cancel.run_status(&mut command)? {
            Some(status) => status,
            None => return Err(DESKTOP_CANCELLED.into()),
        };
        if st.success() {
            return Ok(format!("已切换到窗口：{q}"));
        }
        Err(format!("未找到匹配「{q}」的窗口（需要 wmctrl）").into())
    }
}

/// Executes a matched safe reflex intent triggered DIRECTLY by the local human operator
/// (keyboard `/desktop` slash command or live voice reflex), carrying genuine `UserDirect` provenance.
pub fn execute_reflex(intent: &ReflexIntent) -> Result<ReflexOutcome> {
    let ctx = lyon_desktop_client::SafetyContext::user_direct(
        lyon_contracts::desktop::RiskLevel::ReversibleUi,
    );
    execute_reflex_inner(intent, &ctx, &DesktopCancel::new(), true)
}

fn execute_reflex_inner(
    intent: &ReflexIntent,
    ctx: &lyon_desktop_client::SafetyContext,
    cancel: &DesktopCancel,
    allow_bridge: bool,
) -> Result<ReflexOutcome> {
    cancel.check()?;
    let started = Instant::now();
    let effective = match intent {
        ReflexIntent::RepeatLast => {
            let last = state_slot().lock().unwrap().last_safe_reflex.clone();
            match last {
                Some(prev) => prev,
                None => return Err("暂无可重复的最近安全操作（例如翻页/缩放）。".into()),
            }
        }
        other => other.clone(),
    };

    let summary = match &effective {
        ReflexIntent::PageDown => {
            cancel.check()?;
            state_slot().lock().unwrap().last_safe_reflex = Some(ReflexIntent::PageDown);
            send_key_shortcut("page_down", ctx, cancel)?
        }
        ReflexIntent::PageUp => {
            cancel.check()?;
            state_slot().lock().unwrap().last_safe_reflex = Some(ReflexIntent::PageUp);
            send_key_shortcut("page_up", ctx, cancel)?
        }
        ReflexIntent::ZoomIn => {
            cancel.check()?;
            state_slot().lock().unwrap().last_safe_reflex = Some(ReflexIntent::ZoomIn);
            send_key_shortcut("zoom_in", ctx, cancel)?
        }
        ReflexIntent::ZoomOut => {
            cancel.check()?;
            state_slot().lock().unwrap().last_safe_reflex = Some(ReflexIntent::ZoomOut);
            send_key_shortcut("zoom_out", ctx, cancel)?
        }
        ReflexIntent::Shortcut(name) => {
            cancel.check()?;
            state_slot().lock().unwrap().last_safe_reflex = Some(ReflexIntent::Shortcut(name));
            send_key_shortcut(name, ctx, cancel)?
        }
        ReflexIntent::OpenApp(app) => open_benign_app(app, cancel)?,
        ReflexIntent::FocusWindow(q) => focus_window_by_query(q, ctx, cancel)?,
        ReflexIntent::ListWindows => {
            cancel.check()?;
            let wins = list_windows_cancellable(cancel);
            cancel.check()?;
            if wins.is_empty() {
                "未检测到可见图形桌面窗口（若在无头 SSH 中可忽略）。".into()
            } else {
                wins.iter()
                    .take(12)
                    .map(|w| format!("{}. [{}] {}", w.index, w.process, w.title))
                    .collect::<Vec<_>>()
                    .join("\n")
            }
        }
        ReflexIntent::InspectScreen => {
            cancel.check()?;
            let obs = observe_screen_inner(false, cancel, allow_bridge);
            cancel.check()?;
            format!(
                "屏幕状态 [frame #{} · {} · {}ms]\n{}",
                obs.frame_seq,
                if obs.frame_changed { "画面已更新" } else { "画面无变化" },
                obs.elapsed_ms,
                obs.ui_summary
            )
        }
        ReflexIntent::SaveNote(note) => {
            cancel.check()?;
            let path = save_local_note_cancellable(note, cancel)?;
            format!("已保存本地笔记到 {}：{}", path.display(), note)
        }
        ReflexIntent::BargeInStop | ReflexIntent::ExitLiveMode | ReflexIntent::RepeatLast => {
            "控制指令已处理".into()
        }
    };

    Ok(ReflexOutcome {
        summary,
        elapsed_ms: started.elapsed().as_millis() as u32,
        executed: true,
    })
}

/// Unified entry point for the native `desktop_act` LLM tool with strict AutoSafe enforcement.
#[allow(dead_code)]
pub fn run_tool_action(action: &str, target: &str, confirmed: bool) -> Result<Value> {
    run_tool_action_cancellable(action, target, confirmed, &DesktopCancel::new())
}

/// LLM-invoked `desktop_act` tool entrypoint: carries untrusted (`ScreenUntrusted`) provenance
/// by default and NEVER forges `UserDirect`, so untrusted mutating actions fail closed at the firewall.
pub(crate) fn run_tool_action_cancellable(
    action: &str,
    target: &str,
    confirmed: bool,
    cancel: &DesktopCancel,
) -> Result<Value> {
    let ctx = lyon_desktop_client::SafetyContext::screen_untrusted(
        format!("tool:{action}:{target}"),
        lyon_contracts::desktop::RiskLevel::ReversibleUi,
    );
    run_action_with_provenance(action, target, confirmed, &ctx, cancel)
}

/// Direct local human-operator desktop action entrypoint (trusted UI/slash/voice caller only).
#[allow(dead_code)]
pub(crate) fn run_operator_action(
    action: &str,
    target: &str,
    confirmed: bool,
    grant_id: Option<&str>,
    cancel: &DesktopCancel,
) -> Result<Value> {
    let risk = match classify_action_risk(action, target) {
        RiskLevel::Safe => lyon_contracts::desktop::RiskLevel::ReversibleUi,
        RiskLevel::Confirm | RiskLevel::Blocked => {
            lyon_contracts::desktop::RiskLevel::IrreversibleCommit
        }
    };
    let mut ctx = lyon_desktop_client::SafetyContext::user_direct(risk);
    if let Some(g) = grant_id {
        ctx = ctx.with_grant(g);
    }
    run_action_with_provenance(action, target, confirmed, &ctx, cancel)
}

fn run_action_with_provenance(
    action: &str,
    target: &str,
    confirmed: bool,
    ctx: &lyon_desktop_client::SafetyContext,
    cancel: &DesktopCancel,
) -> Result<Value> {
    cancel.check()?;
    let risk = classify_action_risk(action, target);
    match risk {
        RiskLevel::Blocked => {
            return Err(format!("安全门已拦截高危桌面操作：{action} ({target})").into());
        }
        RiskLevel::Confirm if !confirmed => {
            return Ok(json!({
                "executed": false,
                "risk": "confirm_required",
                "message": format!("操作 `{action}` (`{target}`) 涉及敏感/不可逆修改，需要宿主审批后才会执行。")
            }));
        }
        _ => {}
    }

    if let Some(res) = try_desktopd_structured_tool(action, target, cancel) {
        return res;
    }
    let started = Instant::now();
    let result_text = match action.trim().to_ascii_lowercase().as_str() {
        "page_down" | "scroll_down" => send_key_shortcut("page_down", ctx, cancel)?,
        "page_up" | "scroll_up" => send_key_shortcut("page_up", ctx, cancel)?,
        "zoom_in" => send_key_shortcut("zoom_in", ctx, cancel)?,
        "zoom_out" => send_key_shortcut("zoom_out", ctx, cancel)?,
        "reload" | "next_tab" | "prev_tab" | "back" | "find" => {
            send_key_shortcut(&action.trim().to_ascii_lowercase(), ctx, cancel)?
        }
        "open_app" => open_benign_app(target, cancel)?,
        "focus" => focus_window_by_query(target, ctx, cancel)?,
        "save_note" => {
            let p = save_local_note_cancellable(target, cancel)?;
            format!("已保存笔记到 {}", p.display())
        }
        other => return Err(format!("不支持的桌面动作：{other}").into()),
    };

    Ok(json!({
        "executed": true,
        "risk": format!("{risk:?}").to_ascii_lowercase(),
        "elapsed_ms": started.elapsed().as_millis() as u32,
        "result": result_text
    }))
}

#[allow(dead_code)]
pub fn run_reflex_command(command: &str, confirmed: bool) -> Result<Value> {
    run_reflex_command_inner(command, confirmed, &DesktopCancel::new(), true)
}

pub(crate) fn run_reflex_command_cancellable(
    command: &str,
    confirmed: bool,
    cancel: &DesktopCancel,
) -> Result<Value> {
    run_reflex_command_inner(command, confirmed, cancel, false)
}

/// The classifier's action name for a matched reflex intent. Every variant the
/// matcher can produce maps to an action the classifier knows; an unmatched intent
/// would be classified as an unknown action and so wait for approval.
fn reflex_action_name(intent: &ReflexIntent) -> &'static str {
    match intent {
        ReflexIntent::PageDown => "page_down",
        ReflexIntent::PageUp => "page_up",
        ReflexIntent::ZoomIn => "zoom_in",
        ReflexIntent::ZoomOut => "zoom_out",
        ReflexIntent::Shortcut(name) => name,
        ReflexIntent::OpenApp(_) => "open_app",
        ReflexIntent::ListWindows => "list_windows",
        ReflexIntent::FocusWindow(_) => "focus",
        ReflexIntent::InspectScreen => "inspect",
        ReflexIntent::SaveNote(_) => "save_note",
        ReflexIntent::BargeInStop | ReflexIntent::ExitLiveMode | ReflexIntent::RepeatLast => "stop",
    }
}

fn run_reflex_command_inner(
    command: &str,
    confirmed: bool,
    cancel: &DesktopCancel,
    allow_bridge: bool,
) -> Result<Value> {
    cancel.check()?;
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return Ok(json!({"executed": false, "summary": "empty reflex command"}));
    }
    let Some(intent) = match_reflex(trimmed) else {
        return Ok(json!({
            "executed": false,
            "matched": false,
            "summary": format!("no built-in reflex matched: {trimmed}")
        }));
    };
    let action_name = reflex_action_name(&intent);
    let risk = classify_action_risk(action_name, trimmed);
    if risk == RiskLevel::Blocked {
        return Ok(json!({
            "executed": false,
            "risk": "blocked",
            "summary": "AutoSafe blocked dangerous desktop reflex command"
        }));
    }
    if risk == RiskLevel::Confirm && !confirmed {
        return Ok(json!({
            "executed": false,
            "risk": "confirm",
            "needs_confirmation": true,
            "summary": "Sensitive desktop reflex requires host approval"
        }));
    }
    let tool_ctx = lyon_desktop_client::SafetyContext::screen_untrusted(
        format!("desktop_reflex:{trimmed}"),
        lyon_contracts::desktop::RiskLevel::ReversibleUi,
    );
    let outcome = execute_reflex_inner(&intent, &tool_ctx, cancel, allow_bridge)?;
    Ok(json!({
        "executed": outcome.executed,
        "matched": true,
        "action": action_name,
        "summary": outcome.summary,
        "elapsed_ms": outcome.elapsed_ms,
        "risk": format!("{risk:?}").to_ascii_lowercase()
    }))
}

/// The `(action, target)` pair the gate must put before the host, or `None` when
/// the call is `Safe` (or already `Blocked`, which never reaches a reviewer).
pub(crate) fn sensitive_desktop_action<'a>(tool: &str, action: &'a str, target: &'a str) -> Option<(&'a str, &'a str)> {
    match tool {
        "desktop_act" | "desktop_action" => {
            match classify_action_risk(action, target) {
                RiskLevel::Confirm => Some((action, target)),
                _ => None,
            }
        }
        "desktop_reflex" => {
            let t = target.trim();
            if t.is_empty() {
                return None;
            }
            match match_reflex(t) {
                Some(intent) => {
                    let action = reflex_action_name(&intent);
                    match classify_action_risk(action, t) {
                        RiskLevel::Confirm => Some((action, t)),
                        _ => None,
                    }
                }
                None => Some(("unmatched_reflex", t)),
            }
        }
        _ => None,
    }
}
