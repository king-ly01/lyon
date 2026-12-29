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
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

pub(crate) const DESKTOP_CANCELLED: &str = "desktop action cancelled";

/// Cancellation state shared between an async tool call and its blocking job.
///
/// Dropping the call future flips this atomic flag without waiting for a blocking job.
/// Pending jobs check the flag before doing anything; running commands are killed as soon
/// as cancellation is observed. A spawn or file write already in the kernel cannot be
/// unwound, so the flag is checked again immediately after it returns.
#[derive(Clone, Default)]
pub(crate) struct DesktopCancel {
    cancelled: Arc<AtomicBool>,
}

impl DesktopCancel {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub(crate) fn check(&self) -> Result<()> {
        if self.is_cancelled() {
            Err(DESKTOP_CANCELLED.into())
        } else {
            Ok(())
        }
    }

    /// Starts `command` in a process group of its own, so a cancel or a timeout takes
    /// down the whole tree (a shell and what it spawned), never only the direct child.
    /// The group is created by the parent before `exec`, through the standard library,
    /// so a failure is reported by `spawn` instead of being ignored and leaving the
    /// helper inside Lyon's own group.
    fn spawn_guarded(&self, command: &mut Command) -> Result<Option<std::process::Child>> {
        if self.is_cancelled() {
            return Ok(None);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let child = command.spawn()?;
        Ok(Some(child))
    }

    /// Ends the whole tree `child` leads, then reaps the child. The child must not
    /// have been reaped yet: a zombie keeps its id reserved, so the group signalled
    /// here is exactly the one `spawn_guarded` created and never a recycled id.
    fn kill_child(child: &mut std::process::Child) {
        #[cfg(unix)]
        {
            // Negative pid signals the process group created in `spawn_guarded`.
            // SAFETY: plain signal(2) on the group we own; the child has not been
            // reaped yet, so the pid is still ours.
            unsafe {
                let _ = libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL);
            }
        }
        #[cfg(not(unix))]
        {
            let _ = child.kill();
        }
        let _ = child.wait();
    }

    /// Whether `child` has exited, without reaping it: on Unix `waitid(WNOWAIT |
    /// WNOHANG)` is used so the child stays a zombie and its id — the name of its
    /// process group — cannot be reused while the pipes are still being drained.
    fn exited(child: &mut std::process::Child) -> std::io::Result<bool> {
        #[cfg(unix)]
        {
            // SAFETY: waitid only writes into `info`; WNOWAIT leaves the child unreaped
            // and WNOHANG makes the question non-blocking.
            unsafe {
                let mut info: libc::siginfo_t = std::mem::zeroed();
                let rc = libc::waitid(
                    libc::P_PID,
                    child.id() as libc::id_t,
                    &mut info,
                    libc::WEXITED | libc::WNOWAIT | libc::WNOHANG,
                );
                if rc == 0 {
                    #[cfg(target_os = "linux")]
                    let pid = info.si_pid();
                    #[cfg(not(target_os = "linux"))]
                    let pid = info.si_pid;
                    return Ok(pid != 0);
                }
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::Interrupted {
                    return Ok(false);
                }
                Err(error)
            }
        }
        #[cfg(not(unix))]
        {
            Ok(child.try_wait()?.is_some())
        }
    }

    fn wait_child(
        &self,
        mut child: std::process::Child,
    ) -> Result<Option<std::process::ExitStatus>> {
        let deadline = Instant::now() + subprocess_timeout();
        loop {
            if self.is_cancelled() {
                Self::kill_child(&mut child);
                return Ok(None);
            }
            match Self::exited(&mut child) {
                Ok(true) => return child.wait().map(Some).map_err(Into::into),
                Ok(false) => {}
                Err(err) => {
                    Self::kill_child(&mut child);
                    return Err(err.into());
                }
            }
            if Instant::now() >= deadline {
                Self::kill_child(&mut child);
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "desktop helper timed out",
                )
                .into());
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    fn run_status(&self, command: &mut Command) -> Result<Option<std::process::ExitStatus>> {
        let Some(child) = self.spawn_guarded(command)? else {
            return Ok(None);
        };
        self.wait_child(child)
    }
}

fn command_output_guarded(
    command: &mut Command,
    cancel: &DesktopCancel,
) -> Result<Option<std::process::Output>> {
    use std::io::Read;
    use std::process::Stdio;
    use std::sync::mpsc;
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let Some(mut child) = cancel.spawn_guarded(command)? else {
        return Ok(None);
    };
    let started = Instant::now();
    let pipes: Vec<Box<dyn Read + Send>> = vec![
        Box::new(child.stdout.take().unwrap()),
        Box::new(child.stderr.take().unwrap()),
    ];
    let (tx, rx) = mpsc::channel();
    let readers: Vec<std::thread::JoinHandle<()>> = pipes
        .into_iter()
        .enumerate()
        .map(|(index, mut pipe)| {
            let tx = tx.clone();
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = pipe.read_to_end(&mut buf);
                let _ = tx.send((index, buf));
            })
        })
        .collect();
    drop(tx);
    // The child is reaped only after its pipes are in, so the group it leads keeps its
    // name for a timeout that arrives while a descendant still holds the pipes.
    loop {
        if cancel.is_cancelled() {
            DesktopCancel::kill_child(&mut child);
            return Ok(None);
        }
        match DesktopCancel::exited(&mut child) {
            // Stay an unreaped zombie until the pipes are in: the leader's id still
            // reserves the process-group id a timeout must signal.
            Ok(true) => break,
            Ok(false) => {}
            Err(err) => {
                DesktopCancel::kill_child(&mut child);
                return Err(err.into());
            }
        }
        if started.elapsed() >= subprocess_timeout() {
            DesktopCancel::kill_child(&mut child);
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "desktop helper timed out",
            )
            .into());
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    // The same deadline stays active until both pipes close: a descendant that
    // inherited them cannot hold the caller after the helper itself exited.
    let mut output = [Vec::new(), Vec::new()];
    let mut pending = readers.len();
    while pending > 0 {
        let remaining = subprocess_timeout().saturating_sub(started.elapsed());
        let (index, buf) = match rx.recv_timeout(remaining) {
            Ok(received) => received,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                DesktopCancel::kill_child(&mut child);
                // With the whole group gone the pipes close at once; a process that
                // left the group (a new session) and kept them would be the only way
                // this second wait runs out, and then the readers are left behind
                // rather than the caller.
                let mut left = pending;
                while left > 0 {
                    match rx.recv_timeout(std::time::Duration::from_secs(2)) {
                        Ok((index, buf)) => {
                            output[index] = buf;
                            left -= 1;
                        }
                        Err(_) => break,
                    }
                }
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "desktop helper pipes did not close",
                )
                .into());
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        output[index] = buf;
        pending -= 1;
    }
    for reader in readers {
        let _ = reader.join();
    }
    let status = child.wait()?;
    let [stdout, stderr] = output;
    Ok(Some(std::process::Output {
        status,
        stdout,
        stderr,
    }))
}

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
            | "health"
            | "snapshot"
            | "delta"
            | "uia_status"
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
            | "stop"
    ) {
        return RiskLevel::Safe;
    }

    if act == "open_app" {
        return match benign_app(target_or_text) {
            Some(_) => RiskLevel::Safe,
            // Any other application, a URL or a path needs a confirmation; the opener
            // refuses it regardless.
            None => RiskLevel::Confirm,
        };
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

    // Fail closed: an action this classifier does not recognize is not assumed benign,
    // it waits for the host approval gate like any other sensitive operation.
    RiskLevel::Confirm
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screenshot_error: Option<String>,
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
    save_local_note_cancellable(content, &DesktopCancel::new())
}

fn save_local_note_cancellable(content: &str, cancel: &DesktopCancel) -> Result<PathBuf> {
    let path = notes_file_path();
    cancel.check()?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    cancel.check()?;
    let ts = chrono_like_timestamp();
    let entry = format!("- [{ts}] {}\n", content.trim());
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    cancel.check()?;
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

/// Production builds route desktop perception & actuation strictly through `lyon-desktopd` local
/// UDS / Windows Named Pipe IPC (zero OS subprocess spawns). Legacy helper fallback is retained
/// strictly under `#[cfg(test)]` for backwards-compatibility unit fixtures.
#[inline]
fn allow_legacy_subprocess_fallback() -> bool {
    cfg!(test)
}

fn desktopd_ipc_config() -> Option<lyon_desktop_client::DesktopClientConfig> {
    if let Ok(sock) = std::env::var("LYON_DESKTOPD_SOCKET") {
        let trimmed = sock.trim();
        if !trimmed.is_empty() {
            let mut cfg = lyon_desktop_client::DesktopClientConfig::connect_only(trimmed);
            if let Ok(bin) = std::env::var("LYON_DESKTOPD_BIN")
                && !bin.trim().is_empty() {
                    cfg.binary_path = Some(PathBuf::from(bin.trim()));
                    cfg.auto_spawn = true;
                }
            return Some(cfg);
        }
    }
    if let Ok(bin) = std::env::var("LYON_DESKTOPD_BIN")
        && !bin.trim().is_empty() {
            return Some(lyon_desktop_client::DesktopClientConfig {
                binary_path: Some(PathBuf::from(bin.trim())),
                ..Default::default()
            });
        }
    // Never auto-attach unit tests to an ambient developer lyon-desktopd daemon or ~/.local/bin binary.
    #[cfg(not(test))]
    {
        let default_sock = lyon_desktop_client::default_ipc_path();
        if default_sock.exists() {
            return Some(lyon_desktop_client::DesktopClientConfig::connect_only(default_sock));
        }
        if lyon_desktop_client::resolve_desktopd_binary(None).is_ok() {
            return Some(lyon_desktop_client::DesktopClientConfig::default());
        }
    }
    None
}

struct CachedDesktopdClient {
    socket_path: PathBuf,
    client: std::sync::Arc<lyon_desktop_client::ManagedDesktopClient>,
}

fn desktopd_client_slot() -> &'static Mutex<Option<CachedDesktopdClient>> {
    static SLOT: OnceLock<Mutex<Option<CachedDesktopdClient>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

fn desktopd_runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("lyon-desktopd-ipc")
            .enable_all()
            .build()
            .expect("init lazy lyon-desktopd ipc runtime")
    })
}

/// Lazily acquires or reuses the persistent `ManagedDesktopClient` for `cfg.socket_path`
/// (zero startup cost until the first desktop tool invocation; keeps UDS warm at <0.1ms RTT).
fn get_or_init_desktopd_client(
    cfg: lyon_desktop_client::DesktopClientConfig,
) -> std::sync::Arc<lyon_desktop_client::ManagedDesktopClient> {
    let mut guard = desktopd_client_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(cached) = guard.as_ref()
        && cached.socket_path == cfg.socket_path {
            return std::sync::Arc::clone(&cached.client);
        }
    let socket_path = cfg.socket_path.clone();
    let client = std::sync::Arc::new(lyon_desktop_client::ManagedDesktopClient::new(cfg));
    *guard = Some(CachedDesktopdClient {
        socket_path,
        client: std::sync::Arc::clone(&client),
    });
    client
}

/// Returns the shared lazy `ManagedDesktopClient` if `lyon-desktopd` is available/configured
/// (zero startup cost if neither desktop tools nor M6 duplex are used).
pub(crate) fn shared_desktopd_client(
) -> Option<std::sync::Arc<lyon_desktop_client::ManagedDesktopClient>> {
    let cfg = desktopd_ipc_config()?;
    Some(get_or_init_desktopd_client(cfg))
}

/// Cleanly shuts down any cached lazy `lyon-desktopd` client & managed daemon (zero leftover process).
/// Keeps the cached client in place if shutdown fails so a subsequent call can retry cleanup.
pub fn shutdown_desktopd_client() -> Result<()> {
    let candidate = {
        let guard = desktopd_client_slot()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard
            .as_ref()
            .map(|c| (c.socket_path.clone(), std::sync::Arc::clone(&c.client)))
    };
    let Some((sock_path, client)) = candidate else {
        return Ok(());
    };
    let client_run = std::sync::Arc::clone(&client);
    run_desktopd_sync(async move {
        client_run
            .shutdown()
            .await
            .map_err(lyon_desktop_client::ClientError::Io)
    })
    .map_err(Into::<Box<dyn std::error::Error + Send + Sync>>::into)?;
    let mut guard = desktopd_client_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if guard
        .as_ref()
        .is_some_and(|c| c.socket_path == sock_path && std::sync::Arc::ptr_eq(&c.client, &client))
    {
        *guard = None;
    }
    Ok(())
}

fn run_desktopd_sync<T, F>(fut: F) -> std::result::Result<T, String>
where
    T: Send + 'static,
    F: std::future::Future<Output = std::result::Result<T, lyon_desktop_client::ClientError>> + Send + 'static,
{
    let handle = desktopd_runtime().handle().clone();
    // Run on our dedicated single-worker lazy IPC runtime; spawning a join on a background task
    // avoids panicking if called from inside another Tokio runtime.
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    handle.spawn(async move {
        let res = fut.await.map_err(|e| e.to_string());
        let _ = tx.send(res);
    });
    rx.recv()
        .map_err(|_| "desktopd ipc worker channel closed".to_owned())?
}

fn try_desktopd_snapshot(surface: &str, cancel: &DesktopCancel) -> Option<lyon_contracts::desktop::UiSnapshot> {
    if cancel.is_cancelled() {
        return None;
    }
    let cfg = desktopd_ipc_config()?;
    let client = get_or_init_desktopd_client(cfg);
    let surface_owned = surface.to_owned();
    run_desktopd_sync(async move { client.snapshot(&surface_owned, "skeleton", None).await }).ok()
}

fn try_desktopd_windows(cancel: &DesktopCancel) -> Option<Vec<WindowInfo>> {
    let snap = try_desktopd_snapshot("main", cancel)?;
    let mut wins = Vec::new();
    let title = if snap.root.name.trim().is_empty() {
        snap.surface_id.clone()
    } else {
        snap.root.name.clone()
    };
    wins.push(WindowInfo {
        index: 1,
        process: "lyon-desktopd".into(),
        title,
        active: true,
    });
    if let Some(children) = snap.root.children {
        for (i, child) in children.into_iter().take(24).enumerate() {
            if child.role == "window" {
                let cname = if child.name.trim().is_empty() {
                    child.ref_id
                } else {
                    child.name
                };
                wins.push(WindowInfo {
                    index: i + 2,
                    process: "lyon-desktopd".into(),
                    title: cname,
                    active: false,
                });
            }
        }
    }
    Some(wins)
}

fn map_shortcut_to_hotkey(name: &str) -> Option<&'static str> {
    match name {
        "page_down" => Some("Page_Down"),
        "page_up" => Some("Page_Up"),
        "zoom_in" => Some("ctrl+plus"),
        "zoom_out" => Some("ctrl+minus"),
        "reload" => Some("ctrl+r"),
        "next_tab" => Some("ctrl+Tab"),
        "prev_tab" => Some("ctrl+shift+Tab"),
        "back" => Some("alt+Left"),
        "find" => Some("ctrl+f"),
        _ => None,
    }
}

fn try_desktopd_hotkey(
    name: &str,
    ctx: &lyon_desktop_client::SafetyContext,
    cancel: &DesktopCancel,
) -> Option<Result<String>> {
    if cancel.is_cancelled() {
        return Some(Err(DESKTOP_CANCELLED.into()));
    }
    let cfg = desktopd_ipc_config()?;
    let Some(hk) = map_shortcut_to_hotkey(name) else {
        return Some(Err(format!("不支持的快捷键：{name}").into()));
    };
    let mut spec = lyon_contracts::desktop::ActionSpec::empty();
    spec.primitive = "hotkey".into();
    spec.hotkey = Some(hk.to_owned());
    spec.surface_id = Some("main".into());
    spec.stealth_tier = Some(lyon_contracts::desktop::StealthTier::S1Semantic);
    let ctx_owned = ctx.clone();
    let name_owned = name.to_owned();
    let client = get_or_init_desktopd_client(cfg);
    Some(
        run_desktopd_sync(async move {
            let receipt = client.act(&spec, &ctx_owned).await?;
            Ok(format!(
                "已通过 lyon-desktopd 执行快捷键：{name_owned} (tier={:?}, {:.2}ms)",
                receipt.stealth_tier, receipt.latency_ms
            ))
        })
        .map_err(Into::into),
    )
}

/// Strictly selects a unique `window`-role node matching `query` (case-insensitive substring).
/// Rejects non-window nodes, misses, and ambiguous multi-window matches — NEVER falls back to root.
fn find_unique_window_ref(
    root: &lyon_contracts::desktop::UiNode,
    query: &str,
) -> std::result::Result<String, String> {
    fn collect_matching_windows(
        node: &lyon_contracts::desktop::UiNode,
        q_lower: &str,
        out: &mut Vec<(String, String)>,
    ) {
        if node.role == "window" && node.name.to_ascii_lowercase().contains(q_lower) {
            out.push((node.ref_id.clone(), node.name.clone()));
        }
        if let Some(children) = &node.children {
            for child in children {
                collect_matching_windows(child, q_lower, out);
            }
        }
    }
    let q_lower = query.trim().to_ascii_lowercase();
    if q_lower.is_empty() {
        return Err("窗口名称不能为空".into());
    }
    let mut matches = Vec::new();
    collect_matching_windows(root, &q_lower, &mut matches);
    match matches.len() {
        0 => Err(format!(
            "未找到匹配的 window 角色窗口「{query}」（拒绝点击根节点或非窗口控件）"
        )),
        1 => Ok(matches.remove(0).0),
        n => Err(format!(
            "窗口「{query}」匹配不唯一（共 {n} 个 window 候选），拒绝盲目激活"
        )),
    }
}

fn try_desktopd_focus(
    query: &str,
    ctx: &lyon_desktop_client::SafetyContext,
    cancel: &DesktopCancel,
) -> Option<Result<String>> {
    if cancel.is_cancelled() {
        return Some(Err(DESKTOP_CANCELLED.into()));
    }
    let cfg = desktopd_ipc_config()?;
    let q = query.trim().to_owned();
    let ctx_owned = ctx.clone();
    let client = get_or_init_desktopd_client(cfg);
    Some(
        run_desktopd_sync(async move {
            let snap = client.snapshot("main", "skeleton", None).await?;
            let target_ref = find_unique_window_ref(&snap.root, &q)
                .map_err(lyon_desktop_client::ClientError::SafetyBlocked)?;
            let mut spec = lyon_contracts::desktop::ActionSpec::empty();
            spec.primitive = "invoke".into();
            spec.ref_id = Some(target_ref);
            spec.snapshot_id = Some(snap.snapshot_id);
            spec.surface_id = Some("main".into());
            spec.stealth_tier = Some(lyon_contracts::desktop::StealthTier::S1Semantic);
            let _ = client.act(&spec, &ctx_owned).await?;
            Ok(format!("已通过 lyon-desktopd 语义激活窗口：{q}"))
        })
        .map_err(Into::into),
    )
}

fn try_desktopd_structured_tool(action: &str, target: &str, cancel: &DesktopCancel) -> Option<Result<Value>> {
    let act = action.trim().to_ascii_lowercase();
    if !matches!(act.as_str(), "health" | "snapshot" | "delta" | "uia_status") {
        return None;
    }
    if cancel.is_cancelled() {
        return Some(Err(DESKTOP_CANCELLED.into()));
    }
    let Some(cfg) = desktopd_ipc_config() else {
        return Some(Err("lyon-desktopd 未运行且未安装（请启动 lyon-desktopd 或设置 LYON_DESKTOPD_SOCKET/LYON_DESKTOPD_BIN）".into()));
    };
    let surface = if target.trim().is_empty() { "main".to_owned() } else { target.trim().to_owned() };
    let started = Instant::now();
    let client = get_or_init_desktopd_client(cfg);
    Some(
        run_desktopd_sync(async move {
            let payload = match act.as_str() {
                "health" => client.health().await?,
                "snapshot" => {
                    let snap = client.snapshot(&surface, "skeleton", None).await?;
                    serde_json::to_value(snap).map_err(|e| lyon_desktop_client::ClientError::Decode(e.to_string()))?
                }
                "delta" => {
                    let d = client.delta(&surface).await?;
                    serde_json::to_value(d).map_err(|e| lyon_desktop_client::ClientError::Decode(e.to_string()))?
                }
                "uia_status" => client.uia_status().await?,
                _ => Value::Null,
            };
            Ok(json!({
                "executed": true,
                "transport": "lyon-desktopd-ipc",
                "elapsed_ms": started.elapsed().as_millis() as u32,
                "result": payload,
            }))
        })
        .map_err(Into::into),
    )
}

/// Lists visible desktop windows across Windows, macOS, and Linux (best-effort, never panics).
pub fn list_windows() -> Vec<WindowInfo> {
    list_windows_cancellable(&DesktopCancel::new())
}

pub(crate) fn list_windows_cancellable(cancel: &DesktopCancel) -> Vec<WindowInfo> {
    if cancel.is_cancelled() {
        return Vec::new();
    }
    if let Some(wins) = try_desktopd_windows(cancel) {
        return wins;
    }
    if !allow_legacy_subprocess_fallback() {
        return Vec::new();
    }
    #[cfg(windows)]
    {
        let windows = win_list::list_windows(25);
        if cancel.is_cancelled() { Vec::new() } else { windows }
    }

    #[cfg(target_os = "macos")]
    {
        let script = r#"tell application "System Events" to get {name, title of front window} of (every process whose visible is true and (count of windows) > 0)"#;
        let mut command = Command::new("osascript");
        command.args(["-e", script]);
        if let Ok(Some(out)) = command_output_guarded(&mut command, cancel)
            && out.status.success()
        {
            let s = String::from_utf8_lossy(&out.stdout);
            return parse_macos_windows(&s);
        }
        Vec::new()
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if std::env::var_os("DISPLAY").is_none() && std::env::var_os("WAYLAND_DISPLAY").is_none() {
            return Vec::new();
        }
        let mut command = Command::new("wmctrl");
        command.arg("-lp");
        if let Ok(Some(out)) = command_output_guarded(&mut command, cancel)
            && out.status.success()
        {
            let text = String::from_utf8_lossy(&out.stdout);
            return parse_wmctrl_lp(&text);
        }
        Vec::new()
    }
}

/// One top-level window as enumerated before the display limit and before any
/// foreground decision. `handle` is the OS window identity: matching it (never
/// the process name or the ordinal) is what marks the active window, so two
/// windows of the same process cannot be confused and the active window is
/// found even when it is not the first one.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))]
struct RawWindow {
    handle: usize,
    process: String,
    title: String,
}

/// Builds the bounded window list from every eligible window, marking only the
/// window whose handle is `foreground` active. The foreground window is
/// identified before the limit is applied: when it sits past the first `limit`
/// windows it takes the last slot instead of disappearing from the list. With
/// no matching foreground handle every entry stays inactive so callers fall
/// back to a neutral active-window label rather than guessing.
#[cfg_attr(not(test), allow(dead_code))]
fn assemble_windows(raw: &[RawWindow], foreground: usize, limit: usize) -> Vec<WindowInfo> {
    if limit == 0 {
        return Vec::new();
    }
    let mut selected: Vec<(usize, &RawWindow)> = raw
        .iter()
        .enumerate()
        .filter(|(_, window)| !window.title.trim().is_empty())
        .take(limit)
        .collect();
    let active = raw
        .iter()
        .enumerate()
        .find(|(_, window)| foreground != 0 && window.handle == foreground && !window.title.trim().is_empty())
        .map(|(index, _)| index);
    if let Some(index) = active
        && !selected.iter().any(|(selected_index, _)| *selected_index == index)
    {
        selected.pop();
        selected.push((index, &raw[index]));
    }
    selected
        .into_iter()
        .enumerate()
        .map(|(i, (raw_index, window))| WindowInfo {
            index: i + 1,
            process: window.process.clone(),
            title: window.title.clone(),
            active: Some(raw_index) == active,
        })
        .collect()
}

/// Bounded collection policy shared by the Windows callback and tests: the
/// regular enumeration cap stops collecting after 512 eligible windows, but
/// the foreground window is always admitted so it can still be marked active
/// even when it appears past that cap.
#[cfg_attr(not(test), allow(dead_code))]
const WINDOW_ENUM_LIMIT: usize = 512;

#[cfg_attr(not(test), allow(dead_code))]
struct WindowCollector {
    raw: Vec<RawWindow>,
    foreground: usize,
}

impl WindowCollector {
    #[cfg_attr(not(test), allow(dead_code))]
    fn new(foreground: usize) -> Self {
        Self { raw: Vec::new(), foreground }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn is_foreground(&self, handle: usize) -> bool {
        self.foreground != 0 && handle == self.foreground
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn accepts(&self, handle: usize) -> bool {
        self.raw.len() < WINDOW_ENUM_LIMIT || self.is_foreground(handle)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn push(&mut self, window: RawWindow) {
        self.raw.push(window);
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn finish(self, limit: usize) -> Vec<WindowInfo> {
        assemble_windows(&self.raw, self.foreground, limit)
    }
}

#[cfg(windows)]
mod win_list {
    use super::{RawWindow, WindowCollector, WindowInfo};

    #[link(name = "user32")]
    unsafe extern "system" {
        fn EnumWindows(
            callback: unsafe extern "system" fn(isize, isize) -> i32,
            data: isize,
        ) -> i32;
        fn IsWindowVisible(window: isize) -> i32;
        fn GetWindowTextW(window: isize, text: *mut u16, count: i32) -> i32;
        fn GetWindowThreadProcessId(window: isize, pid: *mut u32) -> u32;
        fn GetForegroundWindow() -> isize;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> isize;
        fn CloseHandle(handle: isize) -> i32;
        fn QueryFullProcessImageNameW(handle: isize, flags: u32, name: *mut u16, size: *mut u32) -> i32;
    }

    fn process_name(pid: u32) -> String {
        const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
        if pid == 0 {
            return String::new();
        }
        // SAFETY: the process handle is checked non-null, the UTF-16 buffer is
        // valid for the stated capacity, and the handle is closed once.
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle == 0 {
                return String::new();
            }
            let mut buffer = [0u16; 1024];
            let mut size = buffer.len() as u32;
            let ok = QueryFullProcessImageNameW(handle, 0, buffer.as_mut_ptr(), &mut size);
            CloseHandle(handle);
            if ok == 0 || size == 0 {
                return String::new();
            }
            let full = String::from_utf16_lossy(&buffer[..size as usize]);
            let base = full.rsplit(['\\', '/']).next().unwrap_or("");
            let stem = if base.len() > 4
                && base.get(base.len() - 4..).is_some_and(|suffix| suffix.eq_ignore_ascii_case(".exe"))
            {
                base.get(..base.len() - 4).unwrap_or(base)
            } else {
                base
            };
            stem.to_owned()
        }
    }

    unsafe extern "system" fn visit(window: isize, data: isize) -> i32 {
        // SAFETY: EnumWindows invokes this synchronously with the live Collect
        // pointer and a window handle valid for the duration of the callback.
        unsafe {
            if IsWindowVisible(window) == 0 {
                return 1;
            }
            let collect = &mut *(data as *mut WindowCollector);
            if !collect.accepts(window as usize) {
                return 1;
            }
            let mut buffer = [0u16; 512];
            let len = GetWindowTextW(window, buffer.as_mut_ptr(), buffer.len() as i32);
            if len <= 0 || len as usize >= buffer.len() {
                return 1;
            }
            let title = String::from_utf16_lossy(&buffer[..len as usize]).trim().to_owned();
            if title.is_empty() {
                return 1;
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(window, &mut pid);
            collect.push(RawWindow {
                handle: window as usize,
                process: process_name(pid),
                title,
            });
            1
        }
    }

    pub(super) fn list_windows(limit: usize) -> Vec<WindowInfo> {
        // The foreground handle is read before EnumWindows and the whole set is
        // collected before the limit is applied, so a foreground window past
        // the initial 25 is still identified and kept.
        let foreground = unsafe { GetForegroundWindow() as usize };
        let mut collect = WindowCollector::new(foreground);
        // SAFETY: visit only runs synchronously inside EnumWindows and receives
        // a pointer to the live Collect value.
        unsafe { EnumWindows(visit, &mut collect as *mut WindowCollector as isize) };
        collect.finish(limit)
    }
}

/// The windows `wmctrl -lp` printed: `window-id desktop pid hostname title...`. The
/// first four fields are separated by any run of spaces; the title is the rest of the
/// line after the hostname, spaces inside included. A line without a title, or whose
/// pid column is empty (a window of a client that reports none), names no window.
#[cfg_attr(not(all(unix, not(target_os = "macos"))), allow(dead_code))]
pub(crate) fn parse_wmctrl_lp(text: &str) -> Vec<WindowInfo> {
    text.lines()
        .take(25)
        .filter_map(|line| {
            let line = line.trim_end();
            let (pid, title) = wmctrl_fields(line)?;
            (!title.is_empty()).then(|| WindowInfo {
                index: 0,
                process: pid.to_owned(),
                title: title.to_owned(),
                active: false,
            })
        })
        .enumerate()
        .map(|(i, mut window)| {
            window.index = i + 1;
            window.active = i == 0;
            window
        })
        .collect()
}

/// `(pid, title)` of one `wmctrl -lp` line: the third whitespace-separated field and
/// the text after the fourth, whatever the spacing between them.
fn wmctrl_fields(line: &str) -> Option<(&str, &str)> {
    let mut rest = line.trim_start();
    for _ in 0..2 {
        rest = rest.split_once(char::is_whitespace)?.1.trim_start();
    }
    let (pid, after) = rest.split_once(char::is_whitespace)?;
    let after = after.trim_start();
    let (_host, title) = after.split_once(char::is_whitespace)?;
    Some((pid, title.trim()))
}

/// The windows `osascript` printed for `{name, title of front window} of every process`:
/// the names of all the visible processes, then the title of each one's front window,
/// two lists joined into one line with `", "`. Pair the two halves by position; an
/// odd count means a title carried the separator, and the line is kept as one window.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn parse_macos_windows(text: &str) -> Vec<WindowInfo> {
    let line = text.trim();
    if line.is_empty() {
        return Vec::new();
    }
    let items: Vec<&str> = line.split(", ").map(str::trim).collect();
    let whole = [line];
       let (names, titles): (&[&str], &[&str]) = match items.len() % 2 == 0 && items.len() >= 2 {
        true => items.split_at(items.len() / 2),
        false => (&whole[..], &whole[..]),
    };
    names
        .iter()
        .zip(titles)
        .take(20)
        .enumerate()
        .map(|(i, (name, title))| WindowInfo {
            index: i + 1,
            process: (*name).to_owned(),
            title: (*title).to_owned(),
            active: i == 0,
        })
        .collect()
}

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
        let source = include_str!("desktop.rs");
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
}
