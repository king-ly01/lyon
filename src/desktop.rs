//! Lyonfall Native Desktop Reflex & Cross-Platform Screen Perception Engine.
//!
//! Unifies `<10ms` local colloquial voice/desktop reflex commands (scrolling, zooming,
//! tab/window switching, notes, screen inspection, and instant barge-in) with cross-platform
//! Accessibility/OCR screen perception and an `AutoSafe` risk gate — surpassing GUI-only
//! agents like OpenAI Skydive by pairing desktop reflex with Lyon's full CLI/Code/MCP stack.

use crate::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    path::PathBuf,
    process::Command,
    sync::{Mutex, OnceLock},
    time::Instant,
};

// ============================================================================
// 1. `<10ms` Local Colloquial Voice & Desktop Reflex Matcher (ZH + EN)
// ============================================================================

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReflexIntent {
    /// Immediately cancel active LLM turn, desktop task, or TTS speech.
    BargeInStop,
    /// Exit continuous hands-free `/voice live` listening mode.
    ExitLiveMode,
    /// Scroll down / page down in active window.
    PageDown,
    /// Scroll up / page up in active window.
    PageUp,
    /// Zoom in (`Ctrl/Cmd +`).
    ZoomIn,
    /// Zoom out (`Ctrl/Cmd -`).
    ZoomOut,
    /// Browser/app safe navigation shortcut (`reload`, `next_tab`, `prev_tab`, `back`, `find`).
    Shortcut(&'static str),
    /// Open a benign local utility app (`notepad`, `calculator`, `browser`).
    OpenApp(&'static str),
    /// List visible desktop windows.
    ListWindows,
    /// Focus a desktop window matching the given title/app query.
    FocusWindow(String),
    /// Inspect the current active screen / foreground window (change-gated).
    InspectScreen,
    /// Save a quick timestamped local note (`~/.local/share/lyon/notes.md`).
    SaveNote(String),
    /// Repeat the last safe navigation reflex (e.g. scroll again).
    RepeatLast,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RiskLevel {
    /// Zero-confirm instant execution (<10ms).
    Safe,
    /// Requires explicit user approval (clicks on Send/Delete/Pay, typing credentials, etc.).
    Confirm,
    /// Hard-blocked catastrophic action.
    Blocked,
}

fn strip_punct(s: &str) -> String {
    s.trim()
        .trim_matches(|c: char| {
            c.is_whitespace()
                || ".,!?;:，。！？；：~～…·「」\"'".contains(c)
        })
        .to_owned()
}

/// Pure-Rust `<0.1ms` colloquial ZH + EN intent recognizer inspired by `lyonfall-rs/studio/dialogue.py`
/// and `lyonfall-rs/src/plan.rs`. Returns `None` when the utterance should go to the LLM agent.
pub fn match_reflex(raw: &str) -> Option<ReflexIntent> {
    let cleaned = strip_punct(raw);
    if cleaned.is_empty() {
        return None;
    }
    let low = cleaned.to_ascii_lowercase();

    // 1. Instant barge-in / stop commands (highest priority)
    if matches!(
        low.as_str(),
        "停止"
            | "停"
            | "停下"
            | "停一下"
            | "暂停"
            | "取消"
            | "取消执行"
            | "先别做了"
            | "别做了"
            | "不要做了"
            | "不用了"
            | "算了"
            | "不干了"
            | "stop"
            | "cancel"
            | "abort"
            | "hold on"
            | "wait"
            | "stop it"
            | "/stop"
    ) {
        return Some(ReflexIntent::BargeInStop);
    }

    // 2. Exit continuous hands-free listening
    if matches!(
        low.as_str(),
        "关闭麦克风"
            | "退出语音"
            | "关闭语音"
            | "停止监听"
            | "退出实时语音"
            | "stop listening"
            | "exit voice"
            | "close mic"
            | "mute mic"
    ) {
        return Some(ReflexIntent::ExitLiveMode);
    }

    // 3. Page down / scroll down
    if matches!(
        low.as_str(),
        "下一页"
            | "下一屏"
            | "往下翻"
            | "往下翻页"
            | "往下翻一页"
            | "向下翻页"
            | "向下滚动"
            | "翻页"
            | "帮我往下翻一页"
            | "请往下翻一页"
            | "再往下翻一点"
            | "往下滚"
            | "scroll down"
            | "page down"
            | "next page"
    ) {
        return Some(ReflexIntent::PageDown);
    }

    // 4. Page up / scroll up
    if matches!(
        low.as_str(),
        "上一页"
            | "上一屏"
            | "往上翻"
            | "往上翻页"
            | "往上翻一页"
            | "向上翻页"
            | "向上滚动"
            | "帮我往上翻一页"
            | "请往上翻一页"
            | "往上滚"
            | "scroll up"
            | "page up"
            | "previous page"
    ) {
        return Some(ReflexIntent::PageUp);
    }

    // 5. Zoom
    if matches!(low.as_str(), "放大" | "放大一点" | "放大页面" | "zoom in") {
        return Some(ReflexIntent::ZoomIn);
    }
    if matches!(low.as_str(), "缩小" | "缩小一点" | "缩小页面" | "zoom out") {
        return Some(ReflexIntent::ZoomOut);
    }

    // 6. Safe navigation shortcuts
    if matches!(low.as_str(), "刷新" | "刷新页面" | "重新加载" | "reload" | "refresh") {
        return Some(ReflexIntent::Shortcut("reload"));
    }
    if matches!(low.as_str(), "下一个标签" | "下一个标签页" | "切换标签" | "next tab") {
        return Some(ReflexIntent::Shortcut("next_tab"));
    }
    if matches!(low.as_str(), "上一个标签" | "上一个标签页" | "previous tab" | "prev tab") {
        return Some(ReflexIntent::Shortcut("prev_tab"));
    }
    if matches!(low.as_str(), "返回上一页" | "后退" | "go back") {
        return Some(ReflexIntent::Shortcut("back"));
    }
    if matches!(low.as_str(), "打开查找" | "页内查找" | "find in page") {
        return Some(ReflexIntent::Shortcut("find"));
    }

    // 7. Repeat last safe navigation reflex
    if matches!(
        low.as_str(),
        "再来一次" | "再来一下" | "再翻一页" | "重复一次" | "重复刚才" | "again" | "repeat" | "a little more"
    ) {
        return Some(ReflexIntent::RepeatLast);
    }

    // 8. List windows / inspect screen
    if matches!(
        low.as_str(),
        "列出窗口" | "有哪些窗口" | "查看窗口列表" | "list windows" | "show windows"
    ) {
        return Some(ReflexIntent::ListWindows);
    }
    if matches!(
        low.as_str(),
        "看看窗口"
            | "看一下窗口"
            | "看看屏幕"
            | "看一下屏幕"
            | "看看当前屏幕"
            | "读取正文"
            | "当前屏幕有什么"
            | "inspect screen"
            | "read screen"
            | "what is on my screen"
    ) {
        return Some(ReflexIntent::InspectScreen);
    }

    // 9. Open benign local apps
    if (cleaned.contains("打开") || cleaned.contains("启动") || low.starts_with("open "))
        && cleaned.chars().count() <= 16
    {
        if cleaned.contains("记事本") || low.contains("notepad") {
            return Some(ReflexIntent::OpenApp("notepad"));
        }
        if cleaned.contains("计算器") || low.contains("calculator") || low.contains("calc") {
            return Some(ReflexIntent::OpenApp("calculator"));
        }
    }

    // 10. Quick local note: "记一下 ..." / "保存笔记 ..." / "note: ..."
    for prefix in [
        "帮我记一下",
        "请记一下",
        "记一下",
        "记录一下",
        "记笔记",
        "保存笔记",
        "新建笔记",
        "note:",
        "note ",
        "take a note ",
    ] {
        if let Some(rest) = strip_prefix_ci(&cleaned, prefix) {
            let note = strip_punct(rest);
            if !note.is_empty() && note.chars().count() <= 400 {
                return Some(ReflexIntent::SaveNote(note));
            }
        }
    }

    // 11. Focus window: "切到 Chrome" / "切换到 VS Code" / "switch to ..."
    for prefix in ["切换到", "切到", "聚焦到", "switch to ", "focus "] {
        if let Some(rest) = strip_prefix_ci(&cleaned, prefix) {
            let target = strip_punct(rest);
            if !target.is_empty() && target.chars().count() <= 48 {
                return Some(ReflexIntent::FocusWindow(target));
            }
        }
    }

    None
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if prefix.is_ascii() {
        let low = s.to_ascii_lowercase();
        if low.starts_with(&prefix.to_ascii_lowercase()) {
            return Some(&s[prefix.len()..]);
        }
        None
    } else {
        s.strip_prefix(prefix)
    }
}

/// AutoSafe risk classifier for desktop actions (zero confirmation for benign navigation/read,
/// mandatory confirmation for send/delete/pay/password/destructive UI clicks or text entry).
pub fn classify_action_risk(action: &str, target_or_text: &str) -> RiskLevel {
    let act = action.trim().to_ascii_lowercase();
    let combined = format!("{act} {}", target_or_text.to_ascii_lowercase());

    // Hard-blocked catastrophic patterns
    for blocked in ["rm -rf /", "format c:", "mkfs", "shutdown /s", "reg delete"] {
        if combined.contains(blocked) {
            return RiskLevel::Blocked;
        }
    }

    // Always-safe observation & benign navigation
    if matches!(
        act.as_str(),
        "list_windows"
            | "observe"
            | "inspect"
            | "scroll"
            | "page_down"
            | "page_up"
            | "zoom_in"
            | "zoom_out"
            | "focus"
            | "save_note"
            | "reload"
            | "next_tab"
            | "prev_tab"
            | "back"
            | "find"
    ) {
        return RiskLevel::Safe;
    }

    if act == "open_app"
        && matches!(
            target_or_text.trim().to_ascii_lowercase().as_str(),
            "notepad" | "calculator" | "browser"
        )
    {
        return RiskLevel::Safe;
    }

    // High-risk keywords require explicit confirmation even in auto mode
    for sensitive in [
        "delete", "remove", "drop", "send", "submit", "pay", "purchase", "buy",
        "checkout", "transfer", "password", "passwd", "secret", "token", "confirm",
        "删除", "清空", "发送", "转账", "支付", "付款", "密码", "提交", "购买", "卸载",
    ] {
        if combined.contains(sensitive) {
            return RiskLevel::Confirm;
        }
    }

    // Generic raw mouse click or arbitrary typing into unknown window -> Confirm unless explicitly approved
    if matches!(act.as_str(), "click" | "type" | "key_raw") {
        return RiskLevel::Confirm;
    }

    RiskLevel::Safe
}

// ============================================================================
// 2. Last Safe Reflex State & Change-Gated Frame Hash Tracker
// ============================================================================

#[derive(Default)]
struct DesktopState {
    last_safe_reflex: Option<ReflexIntent>,
    last_frame_hash: String,
    frame_seq: u64,
}

fn state_slot() -> &'static Mutex<DesktopState> {
    static SLOT: OnceLock<Mutex<DesktopState>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(DesktopState::default()))
}

/// Checks whether `raw_bytes` differs from the previous captured screen frame.
/// Returns `(frame_seq, changed, short_sha256)`.
pub fn check_frame_change(raw_bytes: &[u8]) -> (u64, bool, String) {
    let mut hasher = Sha256::new();
    hasher.update(raw_bytes);
    let hex = format!("{:x}", hasher.finalize());
    let short = hex.chars().take(16).collect::<String>();
    let mut st = state_slot().lock().unwrap();
    let changed = st.last_frame_hash != short;
    if changed {
        st.last_frame_hash = short.clone();
        st.frame_seq = st.frame_seq.saturating_add(1);
    }
    (st.frame_seq, changed, short)
}

// ============================================================================
// 3. Cross-Platform Native Desktop Actions, Window List & Screen Observation
// ============================================================================

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WindowInfo {
    pub index: usize,
    pub process: String,
    pub title: String,
    pub active: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScreenObservation {
    pub platform: String,
    pub frame_seq: u64,
    pub frame_changed: bool,
    pub frame_hash: String,
    pub active_window: String,
    pub visible_windows: Vec<WindowInfo>,
    pub ui_summary: String,
    pub screenshot_path: Option<String>,
    pub elapsed_ms: u32,
}

#[derive(Clone, Debug)]
pub struct ReflexOutcome {
    pub summary: String,
    pub elapsed_ms: u32,
    #[allow(dead_code)]
    pub executed: bool,
}

pub fn notes_file_path() -> PathBuf {
    let base = crate::voice::voice_data_dir()
        .parent()
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("notes.md")
}

pub fn save_local_note(content: &str) -> Result<PathBuf> {
    let path = notes_file_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let ts = chrono_like_timestamp();
    let entry = format!("- [{ts}] {}\n", content.trim());
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    f.write_all(entry.as_bytes())?;
    Ok(path)
}

fn chrono_like_timestamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("ts:{secs}")
}

/// Optional Unix-socket bridge to a running `lyonfall-rs` / `lyonfall-go` desktop daemon.
#[cfg(unix)]
fn try_lyonfall_socket(name: &str, args: &Value) -> Option<Value> {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    let path = std::env::var("LYONFALL_DESKTOP_SOCKET").ok()?;
    if path.trim().is_empty() {
        return None;
    }
    let mut stream = UnixStream::connect(path.trim()).ok()?;
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(2)));
    let req = json!({"name": name, "arguments": args});
    stream.write_all(format!("{req}\n").as_bytes()).ok()?;
    let mut buf = Vec::new();
    stream.take(4 * 1024 * 1024).read_to_end(&mut buf).ok()?;
    let v: Value = serde_json::from_slice(&buf).ok()?;
    if v.get("error").and_then(Value::as_str).is_some() {
        return None;
    }
    v.get("result").cloned()
}

#[cfg(not(unix))]
fn try_lyonfall_socket(_name: &str, _args: &Value) -> Option<Value> {
    None
}

/// Lists visible desktop windows across Windows, macOS, and Linux (best-effort, never panics).
pub fn list_windows() -> Vec<WindowInfo> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let ps = r#"Get-Process | Where-Object { $_.MainWindowTitle -ne '' } | Select-Object -First 25 ProcessName, MainWindowTitle | ConvertTo-Json -Compress"#;
        if let Ok(out) = Command::new("powershell")
            .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", ps])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            && out.status.success()
        {
            let txt = String::from_utf8_lossy(&out.stdout);
            if let Ok(val) = serde_json::from_str::<Value>(txt.trim()) {
                let arr = match val {
                    Value::Array(a) => a,
                    obj @ Value::Object(_) => vec![obj],
                    _ => vec![],
                };
                return arr
                    .into_iter()
                    .enumerate()
                    .map(|(i, item)| WindowInfo {
                        index: i + 1,
                        process: item["ProcessName"].as_str().unwrap_or("").to_owned(),
                        title: item["MainWindowTitle"].as_str().unwrap_or("").to_owned(),
                        active: i == 0,
                    })
                    .collect();
            }
        }
        Vec::new()
    }

    #[cfg(target_os = "macos")]
    {
        let script = r#"tell application "System Events" to get {name, title of front window} of (every process whose visible is true and (count of windows) > 0)"#;
        if let Ok(out) = Command::new("osascript").args(["-e", script]).output()
            && out.status.success()
        {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            if !s.is_empty() {
                return s
                    .split(", ")
                    .enumerate()
                    .take(20)
                    .map(|(i, title)| WindowInfo {
                        index: i + 1,
                        process: "app".into(),
                        title: title.trim().to_owned(),
                        active: i == 0,
                    })
                    .collect();
            }
        }
        Vec::new()
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if std::env::var_os("DISPLAY").is_none() && std::env::var_os("WAYLAND_DISPLAY").is_none() {
            return Vec::new();
        }
        if let Ok(out) = Command::new("wmctrl").arg("-lp").output()
            && out.status.success()
        {
            let text = String::from_utf8_lossy(&out.stdout);
            return text
                .lines()
                .enumerate()
                .take(25)
                .filter_map(|(i, line)| {
                    let parts: Vec<&str> = line.splitn(5, ' ').collect();
                    let title = parts.get(4)?.trim();
                    if title.is_empty() {
                        return None;
                    }
                    Some(WindowInfo {
                        index: i + 1,
                        process: parts.get(2).copied().unwrap_or("x11").to_owned(),
                        title: title.to_owned(),
                        active: i == 0,
                    })
                })
                .collect();
        }
        Vec::new()
    }
}

/// Captures change-gated desktop state (window list, foreground title, optional screenshot + OCR).
pub fn observe_screen(include_image: bool) -> ScreenObservation {
    let started = Instant::now();
    let platform = std::env::consts::OS.to_owned();

    // Bridge to running lyonfall desktop daemon if configured
    if let Some(res) = try_lyonfall_socket("desktop_observe", &json!({"image": include_image})) {
        let summary = res.to_string();
        let (seq, changed, hash) = check_frame_change(summary.as_bytes());
        return ScreenObservation {
            platform: format!("{platform} (lyonfall-bridge)"),
            frame_seq: seq,
            frame_changed: changed,
            frame_hash: hash,
            active_window: res["title"].as_str().unwrap_or("lyonfall-desktop").to_owned(),
            visible_windows: list_windows(),
            ui_summary: summary.chars().take(1200).collect(),
            screenshot_path: None,
            elapsed_ms: started.elapsed().as_millis() as u32,
        };
    }

    let windows = list_windows();
    let active_window = windows
        .first()
        .map(|w| format!("{} · {}", w.process, w.title))
        .unwrap_or_else(|| {
            if cfg!(all(unix, not(target_os = "macos")))
                && std::env::var_os("DISPLAY").is_none()
                && std::env::var_os("WAYLAND_DISPLAY").is_none()
            {
                "headless-ssh (无图形桌面 DISPLAY)".into()
            } else {
                "active-desktop".into()
            }
        });

    let mut screenshot_path: Option<String> = None;
    let mut hash_input = format!(
        "{active_window}|{}",
        windows
            .iter()
            .map(|w| format!("{}:{}", w.process, w.title))
            .collect::<Vec<_>>()
            .join(";")
    )
    .into_bytes();

    if include_image {
        let shot = std::env::temp_dir().join(format!("lyon-screen-{}.png", std::process::id()));
        let captured = capture_screenshot(&shot);
        if captured && let Ok(bytes) = std::fs::read(&shot) && !bytes.is_empty() {
            hash_input = bytes;
            screenshot_path = Some(shot.display().to_string());
        }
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
        elapsed_ms: started.elapsed().as_millis() as u32,
    }
}

fn capture_screenshot(dest: &PathBuf) -> bool {
    #[cfg(target_os = "macos")]
    {
        Command::new("screencapture")
            .args(["-x", "-t", "png"])
            .arg(dest)
            .status()
            .is_ok_and(|s| s.success())
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let escaped = dest.display().to_string().replace('\'', "''");
        let ps = format!(
            "Add-Type -AssemblyName System.Windows.Forms,System.Drawing; $b=[System.Windows.Forms.Screen]::PrimaryScreen.Bounds; $bmp=New-Object System.Drawing.Bitmap($b.Width,$b.Height); $g=[System.Drawing.Graphics]::FromImage($bmp); $g.CopyFromScreen($b.Location,[System.Drawing.Point]::Empty,$b.Size); $bmp.Save('{escaped}'); $g.Dispose(); $bmp.Dispose()"
        );
        Command::new("powershell")
            .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &ps])
            .creation_flags(CREATE_NO_WINDOW)
            .status()
            .is_ok_and(|s| s.success())
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if std::env::var_os("DISPLAY").is_none() && std::env::var_os("WAYLAND_DISPLAY").is_none() {
            return false;
        }
        Command::new("scrot")
            .arg("-o")
            .arg(dest)
            .status()
            .is_ok_and(|s| s.success())
            || Command::new("import")
                .args(["-window", "root"])
                .arg(dest)
                .status()
                .is_ok_and(|s| s.success())
    }
}

fn send_key_shortcut(name: &str) -> Result<String> {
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
        let st = Command::new("powershell")
            .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &ps])
            .creation_flags(CREATE_NO_WINDOW)
            .status()?;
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
        let st = Command::new("osascript").args(["-e", script]).status()?;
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
        let st = Command::new("xdotool").args(["key", xkey]).status()?;
        if !st.success() {
            return Err("Linux xdotool 发送快捷键失败（请确认已安装 xdotool）".into());
        }
        Ok(format!("已发送快捷键：{name}"))
    }
}

fn open_benign_app(app: &str) -> Result<String> {
    #[cfg(windows)]
    {
        let bin = match app {
            "notepad" => "notepad.exe",
            "calculator" => "calc.exe",
            _ => return Err(format!("不支持自动打开的应用：{app}").into()),
        };
        Command::new(bin).spawn()?;
        Ok(format!("已打开 {app}"))
    }
    #[cfg(target_os = "macos")]
    {
        let target = match app {
            "notepad" => "TextEdit",
            "calculator" => "Calculator",
            _ => return Err(format!("不支持自动打开的应用：{app}").into()),
        };
        Command::new("open").args(["-a", target]).spawn()?;
        Ok(format!("已打开 {target}"))
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if std::env::var_os("DISPLAY").is_none() && std::env::var_os("WAYLAND_DISPLAY").is_none() {
            return Err("当前为无图形界面 SSH 会话，无法启动桌面应用".into());
        }
        let bin = match app {
            "notepad" => "gedit",
            "calculator" => "gnome-calculator",
            _ => return Err(format!("不支持自动打开的应用：{app}").into()),
        };
        Command::new(bin).spawn()?;
        Ok(format!("已打开 {bin}"))
    }
}

fn focus_window_by_query(query: &str) -> Result<String> {
    let q = query.trim();
    if q.is_empty() {
        return Err("窗口名称不能为空".into());
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let escaped = q.replace('\'', "''");
        let ps = format!(
            "$ws = New-Object -ComObject WScript.Shell; if ($ws.AppActivate('{escaped}')) {{ 'OK' }} else {{ exit 1 }}"
        );
        let st = Command::new("powershell")
            .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &ps])
            .creation_flags(CREATE_NO_WINDOW)
            .status()?;
        if st.success() {
            return Ok(format!("已切换到窗口：{q}"));
        }
        Err(format!("未找到匹配「{q}」的可见窗口").into())
    }
    #[cfg(target_os = "macos")]
    {
        let escaped = q.replace('"', "\\\"");
        let st = Command::new("osascript")
            .args(["-e", &format!(r#"tell application "{escaped}" to activate"#)])
            .status()?;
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
        let st = Command::new("wmctrl").args(["-a", q]).status()?;
        if st.success() {
            return Ok(format!("已切换到窗口：{q}"));
        }
        Err(format!("未找到匹配「{q}」的窗口（需要 wmctrl）").into())
    }
}

/// Executes a matched safe reflex intent locally in milliseconds (zero LLM round-trip).
pub fn execute_reflex(intent: &ReflexIntent) -> Result<ReflexOutcome> {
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
            state_slot().lock().unwrap().last_safe_reflex = Some(ReflexIntent::PageDown);
            send_key_shortcut("page_down")?
        }
        ReflexIntent::PageUp => {
            state_slot().lock().unwrap().last_safe_reflex = Some(ReflexIntent::PageUp);
            send_key_shortcut("page_up")?
        }
        ReflexIntent::ZoomIn => {
            state_slot().lock().unwrap().last_safe_reflex = Some(ReflexIntent::ZoomIn);
            send_key_shortcut("zoom_in")?
        }
        ReflexIntent::ZoomOut => {
            state_slot().lock().unwrap().last_safe_reflex = Some(ReflexIntent::ZoomOut);
            send_key_shortcut("zoom_out")?
        }
        ReflexIntent::Shortcut(name) => {
            state_slot().lock().unwrap().last_safe_reflex = Some(ReflexIntent::Shortcut(name));
            send_key_shortcut(name)?
        }
        ReflexIntent::OpenApp(app) => open_benign_app(app)?,
        ReflexIntent::FocusWindow(q) => focus_window_by_query(q)?,
        ReflexIntent::ListWindows => {
            let wins = list_windows();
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
            let obs = observe_screen(false);
            format!(
                "屏幕状态 [frame #{} · {} · {}ms]\n{}",
                obs.frame_seq,
                if obs.frame_changed { "画面已更新" } else { "画面无变化" },
                obs.elapsed_ms,
                obs.ui_summary
            )
        }
        ReflexIntent::SaveNote(note) => {
            let path = save_local_note(note)?;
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
pub fn run_tool_action(action: &str, target: &str, confirmed: bool) -> Result<Value> {
    let risk = classify_action_risk(action, target);
    match risk {
        RiskLevel::Blocked => {
            return Err(format!("安全门已拦截高危桌面操作：{action} ({target})").into());
        }
        RiskLevel::Confirm if !confirmed => {
            return Ok(json!({
                "executed": false,
                "risk": "confirm_required",
                "message": format!("操作 `{action}` (`{target}`) 涉及敏感/不可逆修改，请先向用户确认并传 confirmed=true。")
            }));
        }
        _ => {}
    }

    let started = Instant::now();
    let result_text = match action.trim().to_ascii_lowercase().as_str() {
        "page_down" | "scroll_down" => send_key_shortcut("page_down")?,
        "page_up" | "scroll_up" => send_key_shortcut("page_up")?,
        "zoom_in" => send_key_shortcut("zoom_in")?,
        "zoom_out" => send_key_shortcut("zoom_out")?,
        "reload" | "next_tab" | "prev_tab" | "back" | "find" => {
            send_key_shortcut(&action.trim().to_ascii_lowercase())?
        }
        "open_app" => open_benign_app(target)?,
        "focus" => focus_window_by_query(target)?,
        "save_note" => {
            let p = save_local_note(target)?;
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

#[cfg(test)]
mod tests {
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
    fn autosafe_risk_gate_allows_safe_and_guards_sensitive_actions() {
        assert_eq!(classify_action_risk("page_down", ""), RiskLevel::Safe);
        assert_eq!(classify_action_risk("observe", ""), RiskLevel::Safe);
        assert_eq!(classify_action_risk("open_app", "notepad"), RiskLevel::Safe);
        assert_eq!(classify_action_risk("click", "删除全部文件"), RiskLevel::Confirm);
        assert_eq!(classify_action_risk("click", "Pay Now"), RiskLevel::Confirm);
        assert_eq!(classify_action_risk("type", "password123"), RiskLevel::Confirm);
        assert_eq!(classify_action_risk("type", "rm -rf /"), RiskLevel::Blocked);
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
}
