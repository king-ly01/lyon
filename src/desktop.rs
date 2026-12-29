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
include!("desktop/reflex.rs");

#[cfg(test)]
#[path = "desktop/tests/mod.rs"]
mod tests;
