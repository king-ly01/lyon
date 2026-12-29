//! Host window restore: asks the platform's own window manager to bring the live panel
//! back on screen. Tests inject a [`HostWindowRestorer`] closure; the default is
//! [`restore_host_window`], and the returned [`WindowRestoreOutcome`] always describes
//! what really happened instead of assuming success.

use lyon_contracts::live_session::WindowRestoreRequest;

/// What one restore attempt actually did, reported back by `POST /v1/window/restore`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WindowRestoreOutcome {
    pub restored: bool,
    pub backend: &'static str,
    pub detail: String,
}

impl WindowRestoreOutcome {
    pub(crate) fn new(restored: bool, backend: &'static str, detail: impl Into<String>) -> Self {
        Self { restored, backend, detail: detail.into() }
    }
}

/// Injectable restore callback stored on the broker state.
pub(crate) type HostWindowRestorer = dyn Fn(&WindowRestoreRequest) -> WindowRestoreOutcome + Send + Sync;

/// Titles the live panel window can carry, matched case-insensitively.
#[cfg(any(target_os = "linux", windows))]
const TITLE_HINTS: [&str; 2] = ["lyon-live-panel", "lyon live"];

/// Default host restore: Linux X11 `XMapRaised`, Win32 `ShowWindow(SW_RESTORE)` +
/// `SetForegroundWindow`, macOS AppKit/System Events un-miniaturize + activation.
#[cfg(target_os = "linux")]
pub(crate) fn restore_host_window(_request: &WindowRestoreRequest) -> WindowRestoreOutcome {
    x11::restore()
}

#[cfg(target_os = "linux")]
mod x11 {
    //! Xlib is loaded with `dlopen` so the host binary keeps working on Wayland-only
    //! boxes without linking libX11 at build time.
    use super::{TITLE_HINTS, WindowRestoreOutcome};
    use std::ffi::{CStr, c_char, c_int, c_uint, c_ulong, c_void};

    type Display = c_void;
    type XWindow = c_ulong;
    type OpenDisplay = extern "C" fn(*const c_char) -> *mut Display;
    type CloseDisplay = extern "C" fn(*mut Display) -> c_int;
    type DefaultRootWindow = extern "C" fn(*mut Display) -> XWindow;
    type QueryTree = extern "C" fn(*mut Display, XWindow, *mut XWindow, *mut XWindow, *mut *mut XWindow, *mut c_uint) -> c_int;
    type FetchName = extern "C" fn(*mut Display, XWindow, *mut *mut c_char) -> c_int;
    type MapRaised = extern "C" fn(*mut Display, XWindow) -> c_int;
    type Flush = extern "C" fn(*mut Display) -> c_int;
    type Free = extern "C" fn(*mut c_void) -> c_int;

    const MAX_WINDOWS: usize = 512;
    const MAX_DEPTH: usize = 4;

    unsafe extern "C" {
        fn dlopen(filename: *const c_char, flag: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    }

    pub(super) fn restore() -> WindowRestoreOutcome {
        match map_panel_window() {
            Ok(detail) => WindowRestoreOutcome::new(true, "x11", detail),
            Err(detail) => WindowRestoreOutcome::new(false, "x11", detail),
        }
    }

    fn map_panel_window() -> Result<String, String> {
        unsafe {
            let lib = dlopen(c"libX11.so.6".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
            if lib.is_null() {
                return Err("libX11.so.6 不可用：无法调用 X11 map_window".into());
            }
            let open_display: OpenDisplay = symbol(lib, c"XOpenDisplay")?;
            let close_display: CloseDisplay = symbol(lib, c"XCloseDisplay")?;
            let default_root: DefaultRootWindow = symbol(lib, c"XDefaultRootWindow")?;
            let query_tree: QueryTree = symbol(lib, c"XQueryTree")?;
            let fetch_name: FetchName = symbol(lib, c"XFetchName")?;
            let map_raised: MapRaised = symbol(lib, c"XMapRaised")?;
            let flush: Flush = symbol(lib, c"XFlush")?;
            let xfree: Free = symbol(lib, c"XFree")?;
            let display = open_display(std::ptr::null());
            if display.is_null() {
                return Err("无法连接 X11 显示（DISPLAY 未设置或不可用）".into());
            }
            let title_of = |win: XWindow| -> Option<String> {
                let mut raw: *mut c_char = std::ptr::null_mut();
                if fetch_name(display, win, &mut raw) == 0 || raw.is_null() {
                    return None;
                }
                let title = CStr::from_ptr(raw).to_string_lossy().into_owned();
                xfree(raw.cast());
                Some(title)
            };
            let outcome = (|| -> Result<String, String> {
                let mut stack = vec![(default_root(display), 0usize)];
                let mut visited = 0usize;
                while let Some((win, depth)) = stack.pop() {
                    visited += 1;
                    if visited > MAX_WINDOWS {
                        break;
                    }
                    if let Some(title) = title_of(win) {
                        let lower = title.to_ascii_lowercase();
                        if TITLE_HINTS.iter().any(|hint| lower.contains(hint)) {
                            map_raised(display, win);
                            flush(display);
                            return Ok(format!("X11 XMapRaised: {title}"));
                        }
                    }
                    if depth >= MAX_DEPTH {
                        continue;
                    }
                    let (mut root, mut parent) = (0, 0);
                    let mut children: *mut XWindow = std::ptr::null_mut();
                    let mut count: c_uint = 0;
                    if query_tree(display, win, &mut root, &mut parent, &mut children, &mut count) != 0
                        && !children.is_null()
                    {
                        for index in 0..count as usize {
                            stack.push((*children.add(index), depth + 1));
                        }
                    }
                    if !children.is_null() {
                        xfree(children.cast());
                    }
                }
                Err("未找到 lyon-live-panel 窗口（面板可能未运行或已隐藏）".into())
            })();
            close_display(display);
            outcome
        }
    }

    unsafe fn symbol<T>(lib: *mut c_void, name: &CStr) -> Result<T, String> {
        let raw = unsafe { dlsym(lib, name.as_ptr()) };
        if raw.is_null() {
            return Err(format!("libX11 缺少符号 {}", name.to_string_lossy()));
        }
        Ok(unsafe { std::mem::transmute_copy::<*mut c_void, T>(&raw) })
    }
}

#[cfg(windows)]
pub(crate) fn restore_host_window(_request: &WindowRestoreRequest) -> WindowRestoreOutcome {
    use super::TITLE_HINTS;
    use std::ffi::c_void;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn EnumWindows(callback: unsafe extern "system" fn(*mut c_void, isize) -> i32, lparam: isize) -> i32;
        fn GetWindowTextW(hwnd: *mut c_void, text: *mut u16, max: i32) -> i32;
        fn IsIconic(hwnd: *mut c_void) -> i32;
        fn ShowWindow(hwnd: *mut c_void, command: i32) -> i32;
        fn SetForegroundWindow(hwnd: *mut c_void) -> i32;
    }
    const SW_RESTORE: i32 = 9;

    struct Candidate {
        hwnd: *mut c_void,
        title: String,
        minimized: bool,
    }

    unsafe extern "system" fn collect(hwnd: *mut c_void, lparam: isize) -> i32 {
        let found = unsafe { &mut *(lparam as *mut Vec<Candidate>) };
        let mut buf = [0u16; 256];
        let len = unsafe { GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
        if len <= 0 {
            return 1;
        }
        let title = String::from_utf16_lossy(&buf[..len as usize]);
        let lower = title.to_ascii_lowercase();
        let panel = TITLE_HINTS.iter().any(|hint| lower.contains(hint))
            || (lower.contains("lyon") && (lower.contains("live") || lower.contains("panel")));
        if panel {
            let minimized = unsafe { IsIconic(hwnd) } != 0;
            found.push(Candidate { hwnd, title, minimized });
        }
        1
    }

    let mut found: Vec<Candidate> = Vec::new();
    unsafe { EnumWindows(collect, std::ptr::addr_of_mut!(found) as isize) };
    let Some(target) = found.iter().find(|c| c.minimized).or_else(|| found.first()) else {
        return WindowRestoreOutcome::new(false, "win32", "未找到 lyon-live-panel 窗口");
    };
    let (shown, foreground) = unsafe {
        (
            ShowWindow(target.hwnd, SW_RESTORE),
            SetForegroundWindow(target.hwnd),
        )
    };
    WindowRestoreOutcome::new(
        shown != 0 || foreground != 0,
        "win32",
        format!(
            "ShowWindow(SW_RESTORE)={shown} SetForegroundWindow={foreground} on \"{}\"",
            target.title
        ),
    )
}

/// AppKit cannot un-miniaturize another process's window directly, so the panel is
/// restored through the Accessibility bridge System Events exposes to AppleScript.
#[cfg(target_os = "macos")]
pub(crate) fn restore_host_window(_request: &WindowRestoreRequest) -> WindowRestoreOutcome {
    const SCRIPT: &str = r#"
tell application "System Events"
  repeat with proc in (every application process whose name contains "lyon")
    try
      set frontmost of proc to true
      repeat with w in (every window of proc)
        set value of attribute "AXMinimized" of w to false
      end repeat
    end try
  end repeat
end tell
"#;
    match std::process::Command::new("/usr/bin/osascript").arg("-e").arg(SCRIPT).output() {
        Ok(out) if out.status.success() => {
            WindowRestoreOutcome::new(true, "appkit", "System Events 已取消最小化并前置面板窗口")
        }
        Ok(out) => WindowRestoreOutcome::new(
            false,
            "appkit",
            format!("osascript 失败: {}", String::from_utf8_lossy(&out.stderr).trim()),
        ),
        Err(err) => WindowRestoreOutcome::new(false, "appkit", format!("无法运行 osascript: {err}")),
    }
}

#[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
pub(crate) fn restore_host_window(_request: &WindowRestoreRequest) -> WindowRestoreOutcome {
    WindowRestoreOutcome::new(false, "unsupported", "此平台没有实现宿主窗口复原")
}
