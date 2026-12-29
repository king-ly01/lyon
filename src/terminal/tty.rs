use super::*;

// An aborting panic skips Drop. Snapshot the tty before raw mode, rather than
// taking stdout's or crossterm's locks from inside the panic hook.
#[cfg(all(unix, any(panic = "abort", test)))]
mod abort_restore {
    use super::*;
    use rustix::termios::{OptionalActions, tcgetattr, tcsetattr, ttyname};
    use std::os::unix::{ffi::OsStrExt, fs::OpenOptionsExt};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    type Hook = Box<dyn Fn(&std::panic::PanicHookInfo<'_>) + Send + Sync>;

    pub(super) struct Guard {
        previous: Option<Arc<Hook>>,
        active: Arc<AtomicBool>,
    }

    impl Guard {
        pub(super) fn install(mode: Mode, color: bool) -> io::Result<Self> {
            let original = tcgetattr(io::stdin())?;
            // Independent nonblocking descriptor: even a stopped/full terminal
            // must not keep the panic hook from restoring termios and aborting.
            let output = ttyname(io::stdout(), Vec::new()).ok().and_then(|path| {
                std::fs::OpenOptions::new()
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
                    .open(std::ffi::OsStr::from_bytes(path.as_bytes()))
                    .ok()
            });
            let active = Arc::new(AtomicBool::new(true));
            let armed = active.clone();
            let previous = Arc::new(std::panic::take_hook());
            let next = previous.clone();
            std::panic::set_hook(Box::new(move |info| {
                if armed.load(Ordering::Acquire) {
                    let _ = tcsetattr(io::stdin(), OptionalActions::Now, &original);
                    if let Some(mut out) = output.as_ref() {
                        let _ = out.write_all(b"\x1b[?2004l");
                        if color {
                            let _ = out.write_all(b"\x1b[0m\x1b[r\x1b[?1006l\x1b[?1015l\x1b[?1003l\x1b[?1002l\x1b[?1000l\x1b[?25h");
                            if mode == Mode::Alternate {
                                let _ = out.write_all(b"\x1b[?1049l");
                            }
                        }
                    }
                }
                next(info);
            }));
            Ok(Self {
                previous: Some(previous),
                active,
            })
        }

        pub(super) fn arm(&self, active: bool) {
            self.active.store(active, Ordering::Release);
        }

        /// A guard that owns no hook and is never armed: for tests that build a `Terminal`
        /// without a tty, where the real one has nothing to restore.
        #[cfg(test)]
        pub(super) fn disarmed() -> Self {
            Self { previous: None, active: Arc::new(AtomicBool::new(false)) }
        }
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            self.arm(false);
            if !std::thread::panicking() {
                drop(std::panic::take_hook());
                if let Some(previous) = self.previous.take().and_then(Arc::into_inner) {
                    std::panic::set_hook(previous);
                }
            }
        }
    }
}

pub(super) struct Terminal {
    #[cfg(all(unix, any(panic = "abort", test)))]
    abort_restore: abort_restore::Guard,
    pub(super) mode: Mode,
    pub(super) color: bool,
    pub(super) paste_wanted: bool,
    /// Whether raw escape sequences may be written at all (see `vt_sequences`).
    pub(super) vt: bool,
    pub(super) paste_active: std::cell::Cell<bool>,
}

// Only the thread which owns the screen can safely give it back to the shell.
#[cfg(unix)]
pub(super) struct JobControl {
    hangup: tokio::signal::unix::Signal,
    stop: tokio::signal::unix::Signal,
}

#[cfg(unix)]
impl JobControl {
    pub(super) fn new(runtime: &tokio::runtime::Handle) -> io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        let _enter = runtime.enter();
        Ok(Self {
            hangup: signal(SignalKind::hangup())?,
            stop: signal(SignalKind::from_raw(libc::SIGTSTP))?,
        })
    }

    pub(super) fn tick(&mut self, terminal: &Terminal, out: &mut Screen<impl Write>, state: &mut State) -> io::Result<()> {
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        if self.hangup.poll_recv(&mut cx).is_ready() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "terminal disconnected"));
        }
        if self.stop.poll_recv(&mut cx).is_ready() {
            terminal.suspend(out, state, || {
                // SIGTSTP is already handled. Only stop this process, after tty restoration.
                if unsafe { libc::raise(libc::SIGSTOP) } != 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(()) // SIGCONT resumes here; suspend() re-enters raw mode and repaints.
            })?;
        }
        Ok(())
    }
}

pub(super) fn is_unsupported_terminal_op(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::Unsupported
        || err.to_string().to_ascii_lowercase().contains("unsupported")
}

pub(super) fn try_enable_bracketed_paste(out: &mut impl Write) -> io::Result<bool> {
    match execute!(out, EnableBracketedPaste) {
        Ok(()) => Ok(true),
        Err(err) if is_unsupported_terminal_op(&err) => Ok(false),
        Err(err) => Err(err),
    }
}

pub(super) fn pinned_dock_enabled() -> bool {
    std::env::var("LYON_PINNED_DOCK")
        .map(|v| {
            let v = v.trim().to_ascii_lowercase();
            !matches!(v.as_str(), "0" | "false" | "off" | "no")
        })
        .unwrap_or(true)
}

fn clear_for_child(out: &mut Screen<impl Write>, mode: Mode, color: bool) -> io::Result<()> {
    if !color {
        return Ok(());
    }
    match mode {
        Mode::Alternate => write!(out.writer, "\x1b[r")?,
        Mode::Inline => {
            if out.pinned_dock {
                // DECSTBM reset homes the cursor, so restore the transcript's saved
                // position before clearing the dock below it.
                write!(out.writer, "\x1b[r")?;
                queue!(out.writer, cursor::RestorePosition)?;
            }
            if out.column != 0 {
                // A transcript line still in progress stays; the child starts below it.
                write!(out.writer, "\r\n")?;
            }
            queue!(
                out.writer,
                cursor::MoveToColumn(0),
                Clear(ClearType::FromCursorDown)
            )?;
        }
    }
    Ok(())
}

thread_local! {
    // Default to the mid-line safe path until the screen records a save position.
    static SAVED_CURSOR_MIDLINE: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

pub(super) fn note_saved_cursor_midline(midline: bool) {
    SAVED_CURSOR_MIDLINE.with(|cell| cell.set(midline));
}

fn saved_cursor_midline() -> bool {
    SAVED_CURSOR_MIDLINE.with(std::cell::Cell::get)
}

fn reset_terminal_on_exit(
    out: &mut impl Write,
    mode: Mode,
    color: bool,
    pinned_dock: bool,
    midline: bool,
) -> io::Result<()> {
    if !color {
        return Ok(());
    }
    match mode {
        Mode::Alternate => write!(out, "\x1b[0m\x1b[r")?,
        Mode::Inline if pinned_dock => {
            // DECSTBM reset homes the cursor. DECRC restores the saved cursor's
            // attributes too, so reset SGR after restoring it. If the transcript
            // stopped mid-line it may sit on the occupied rightmost cell with a
            // pending wrap, so start clearing on the following row; a line-start
            // save (such as `/exit` on a tiny pinned screen) clears from the saved
            // row so dock residue that overlapped the cursor is erased too.
            write!(out, "\x1b[r")?;
            queue!(out, cursor::RestorePosition)?;
            write!(out, "\x1b[0m")?;
            if midline {
                write!(out, "\r\n")?;
            }
            queue!(out, Clear(ClearType::FromCursorDown))?;
        }
        Mode::Inline => write!(out, "\x1b[0m")?,
    }
    Ok(())
}

/// Whether the console parses ANSI escape sequences itself. A raw sequence written outside a
/// crossterm command needs this (crossterm's own commands fall back to the Win32 console API
/// without it, consulting the same `supports_ansi`); a legacy console (`cmd` or Windows
/// PowerShell 5.1 without VT processing) would print one as text.
#[cfg(not(windows))]
pub(super) fn vt_sequences() -> bool {
    true
}

#[cfg(windows)]
pub(super) fn vt_sequences() -> bool {
    crossterm::ansi_support::supports_ansi()
}

/// What `enter` keeps of the caller's wishes on a console without VT processing: no color
/// (every color frame is raw escape sequences) and the setup that color would have written.
/// Bracketed paste stays wanted: crossterm reports it unsupported there and it is left off.
fn plan(color: bool, live: bool, vt: bool) -> (bool, bool) {
    (color && vt, (color && vt) || live)
}

/// `setup` on a given writer. The raw sequences (`?7h`, the scroll-region reservation)
/// are written only where the console parses escape sequences: `enter` turns color off
/// on a console without VT processing, and this keeps the promise even for a caller that
/// asked for color anyway. crossterm's commands are written either way; they fall back to
/// the console API themselves.
fn write_setup(
    out: &mut impl Write,
    mode: Mode,
    color: bool,
    paste_wanted: bool,
    vt: bool,
    paste_active: &std::cell::Cell<bool>,
) -> io::Result<()> {
    if !color {
        if paste_wanted {
            paste_active.set(try_enable_bracketed_paste(out)?);
        }
        return Ok(());
    }
    if mode == Mode::Alternate {
        execute!(out, EnterAlternateScreen, Clear(ClearType::All), cursor::MoveTo(0, 0), cursor::Hide)?;
        paste_active.set(try_enable_bracketed_paste(out)?);
        if vt {
            write!(out, "\x1b[?7h")?;
            reserve_prompt(out)?;
        }
        execute!(out, cursor::SavePosition)?;
    } else if pinned_dock_enabled() {
        // Primary-screen DECSTBM bottom-pinned dock: keeps native scrollback
        // (top margin = 1 pushes scrolled lines into terminal scrollback)
        // while locking the input/status/task dock strictly to the bottom rows.
        execute!(out, Clear(ClearType::All), cursor::MoveTo(0, 0), cursor::Hide)?;
        paste_active.set(try_enable_bracketed_paste(out)?);
        if vt {
            reserve_prompt(out)?;
        }
        execute!(out, cursor::SavePosition)?;
    } else {
        execute!(out, cursor::Hide)?;
        paste_active.set(try_enable_bracketed_paste(out)?);
    }
    Ok(())
}

impl Terminal {
    pub(super) fn enter(mode: Mode, color: bool, live: bool) -> io::Result<Self> {
        let vt = vt_sequences();
        let (color, paste_wanted) = plan(color, live, vt);
        #[cfg(all(unix, any(panic = "abort", test)))]
        let abort_restore = abort_restore::Guard::install(mode, color)?;
        terminal::enable_raw_mode()?;
        let guard = Self {
            #[cfg(all(unix, any(panic = "abort", test)))]
            abort_restore,
            mode,
            color,
            paste_wanted,
            vt,
            paste_active: std::cell::Cell::new(false),
        };
        guard.setup()?;
        Ok(guard)
    }

    pub(super) fn enable_paste(&self) -> io::Result<()> {
        if !self.paste_active.get() {
            let mut stdout = io::stdout();
            if try_enable_bracketed_paste(&mut stdout)? {
                self.paste_active.set(true);
            }
        }
        Ok(())
    }

    /// The sequences that put the terminal in Lyon's hands: `enter` and the return
    /// from `suspend` both go through here.
    pub(super) fn setup(&self) -> io::Result<()> {
        let mut out = io::stdout();
        self.setup_into(&mut out)
    }

    /// `setup` on a given writer. The raw sequences (`?7h`, the scroll-region reservation)
    /// are written only where the console parses escape sequences: `enter` turns color off
    /// on a console without VT processing, and this keeps the promise even for a caller that
    /// asked for color anyway. crossterm's commands are written either way; they fall back to
    /// the console API themselves.
    fn setup_into(&self, out: &mut impl Write) -> io::Result<()> {
        write_setup(out, self.mode, self.color, self.paste_wanted, self.vt, &self.paste_active)
    }

    /// Hands the terminal to a child for `run`: the prompt row is cleared and the
    /// terminal released the way `Drop` releases it, `run` gets the foreground, and on
    /// the way back the terminal is set up again as `enter` did and the transcript
    /// repainted. The child's own error wins over one that happens on the way back.
    pub(super) fn suspend<T>(
        &self,
        out: &mut Screen<impl Write>,
        state: &mut State,
        run: impl FnOnce() -> io::Result<T>,
    ) -> io::Result<T> {
        suspend_with(&mut StdSuspendHost { terminal: self }, out, state, run)
    }
}

/// External effects of `Terminal::suspend`, separated so tests can observe the
/// production release/restore order with an injected, platform-independent host.
trait SuspendHost {
    fn mode(&self) -> Mode;
    fn color(&self) -> bool;
    fn take_paste(&self) -> bool;
    fn disable_paste(&mut self);
    fn clear_for_child<W: Write>(&mut self, out: &mut Screen<W>) -> io::Result<()>;
    fn disable_mouse_capture(&mut self) -> io::Result<()>;
    fn show_cursor(&mut self) -> io::Result<()>;
    fn leave_alternate_screen(&mut self) -> io::Result<()>;
    fn disable_raw_mode(&mut self) -> io::Result<()>;
    fn arm_abort(&mut self, armed: bool);
    fn write_newline(&mut self) -> io::Result<()>;
    fn enable_raw_mode(&mut self) -> io::Result<()>;
    fn setup(&mut self) -> io::Result<()>;
    fn resume_mouse_capture(&self, scrollable: bool) -> bool;
    fn enable_mouse_capture(&mut self) -> io::Result<()>;
    fn repaint<W: Write>(&mut self, out: &mut Screen<W>, state: &mut State) -> io::Result<()>;
}

struct StdSuspendHost<'a> {
    terminal: &'a Terminal,
}

impl SuspendHost for StdSuspendHost<'_> {
    fn mode(&self) -> Mode { self.terminal.mode }
    fn color(&self) -> bool { self.terminal.color }
    fn take_paste(&self) -> bool { self.terminal.paste_active.replace(false) }
    fn disable_paste(&mut self) { let _ = execute!(io::stdout(), DisableBracketedPaste); }
    fn clear_for_child<W: Write>(&mut self, out: &mut Screen<W>) -> io::Result<()> {
        clear_for_child(out, self.terminal.mode, self.terminal.color)
    }
    fn disable_mouse_capture(&mut self) -> io::Result<()> {
        disable_mouse_capture(&mut io::stdout())
    }
    fn show_cursor(&mut self) -> io::Result<()> { execute!(io::stdout(), cursor::Show) }
    fn leave_alternate_screen(&mut self) -> io::Result<()> {
        execute!(io::stdout(), LeaveAlternateScreen)
    }
    fn disable_raw_mode(&mut self) -> io::Result<()> { terminal::disable_raw_mode() }
    fn arm_abort(&mut self, armed: bool) {
        #[cfg(all(unix, any(panic = "abort", test)))]
        self.terminal.abort_restore.arm(armed);
        #[cfg(not(all(unix, any(panic = "abort", test))))]
        let _ = armed;
    }
    fn write_newline(&mut self) -> io::Result<()> { write!(io::stdout(), "\r\n") }
    fn enable_raw_mode(&mut self) -> io::Result<()> { terminal::enable_raw_mode() }
    fn setup(&mut self) -> io::Result<()> { self.terminal.setup() }
    fn resume_mouse_capture(&self, scrollable: bool) -> bool { resume_mouse_capture(scrollable) }
    fn enable_mouse_capture(&mut self) -> io::Result<()> {
        enable_mouse_capture(&mut io::stdout())
    }
    fn repaint<W: Write>(&mut self, out: &mut Screen<W>, state: &mut State) -> io::Result<()> {
        repaint(out, state)
    }
}

/// Hands the terminal to a child for `run`: the prompt row is cleared and the
/// terminal released the way `Drop` releases it, `run` gets the foreground, and on
/// the way back the terminal is set up again as `enter` did and the transcript
/// repainted. The child's own error wins over one that happens on the way back.
fn suspend_with<T>(
    host: &mut impl SuspendHost,
    out: &mut Screen<impl Write>,
    state: &mut State,
    run: impl FnOnce() -> io::Result<T>,
) -> io::Result<T> {
    // Leaving a scroll view: the child prints below the transcript's end.
    state.scroll = None;
    out.held = false;
    out.restore()?;
    host.clear_for_child(out)?;
    out.flush()?;
    let color = host.color();
    if color {
        if host.take_paste() {
            host.disable_paste();
        }
        host.disable_mouse_capture()?;
        host.show_cursor()?;
        if host.mode() == Mode::Alternate {
            host.leave_alternate_screen()?;
        }
    } else if host.take_paste() {
        host.disable_paste();
    }
    host.disable_raw_mode()?;
    host.arm_abort(false);
    let result = run();
    // Inline and plain modes keep the transcript on the same screen as the child:
    // whatever line the child left, the next line starts fresh.
    if !color || host.mode() == Mode::Inline {
        host.write_newline()?;
    }
    let back = (|| -> io::Result<()> {
        host.arm_abort(true);
        host.enable_raw_mode()?;
        host.setup()?;
        if host.resume_mouse_capture(state.scrollable) {
            host.enable_mouse_capture()?;
        }
        if color {
            host.repaint(out, state)?;
        }
        Ok(())
    })();
    match (result, back) {
        (Err(error), _) | (Ok(_), Err(error)) => Err(error),
        (Ok(value), Ok(())) => Ok(value),
    }
}

fn resume_mouse_capture(scrollable: bool) -> bool {
    resume_mouse_capture_for(scrollable, alt_mouse_enabled())
}

pub(super) fn resume_mouse_capture_for(scrollable: bool, alt_enabled: bool) -> bool {
    scrollable && alt_enabled
}

#[cfg(test)]
#[test]
fn terminal_recovery_mouse_policy() {
    assert!(!resume_mouse_capture(false)); // Inline or plain mode.
    assert_eq!(resume_mouse_capture(true), alt_mouse_enabled());
    assert!(!resume_mouse_capture_for(false, true));
    assert!(resume_mouse_capture_for(true, true));
    assert!(!resume_mouse_capture_for(true, false));
    assert!(!resume_mouse_capture_for(false, false));
}

#[cfg(test)]
#[test]
fn clear_for_child_pinned_dock_keeps_transcript() {
    let mut out = Screen::new(Vec::new(), true);
    out.set_mode(Mode::Inline);
    out.pinned_dock = true;
    out.width = 80;
    out.rows = 24;
    transcript(&mut out, "kept transcript line").unwrap();
    out.writer.clear();
    out.restore().unwrap();
    clear_for_child(&mut out, Mode::Inline, true).unwrap();
    let frame = String::from_utf8(out.writer.clone()).unwrap();
    let reset = frame.find("\x1b[r").expect("resets scroll margins");
    let clear = frame[reset..].find("\x1b[J").map(|i| reset + i).expect("clears the dock");
    let between = &frame[reset + "\x1b[r".len()..clear];
    assert!(
        between.starts_with("\x1b8"),
        "resetting DECSTBM homes the cursor; restore the transcript position before clearing: {frame:?}"
    );
    assert!(!frame.contains("\x1b[2J"), "must not clear the whole screen: {frame:?}");

    // A transcript line still in progress stays above the child's first row.
    out.writer.clear();
    out.append("partial line").unwrap();
    out.save().unwrap();
    out.writer.clear();
    out.restore().unwrap();
    clear_for_child(&mut out, Mode::Inline, true).unwrap();
    let frame = String::from_utf8(out.writer).unwrap();
    let reset = frame.find("\x1b[r").expect("resets scroll margins");
    let clear = frame[reset..].find("\x1b[J").map(|i| reset + i).expect("clears the dock");
    let between = &frame[reset + "\x1b[r".len()..clear];
    assert!(between.starts_with("\x1b8\r\n"), "restores the line end before starting a new row: {frame:?}");

    // Alternate mode still resets its margins, and plain mode emits no control output.
    let mut alternate = Screen::new(Vec::new(), true);
    alternate.set_mode(Mode::Alternate);
    clear_for_child(&mut alternate, Mode::Alternate, true).unwrap();
    assert_eq!(alternate.writer, b"\x1b[r");
    let mut plain = Screen::new(Vec::new(), false);
    clear_for_child(&mut plain, Mode::Inline, false).unwrap();
    assert!(plain.writer.is_empty());
}

#[cfg(test)]
#[test]
fn terminal_drop_resets_style_and_clears_pinned_dock_without_scrollback_loss() {
    let mut pinned = Vec::new();
    reset_terminal_on_exit(&mut pinned, Mode::Inline, true, true, true).unwrap();
    let frame = String::from_utf8(pinned).unwrap();
    let reset = frame.find("\x1b[r").expect("resets scroll margins");
    let restore = frame[reset..]
        .find("\x1b8")
        .map(|i| reset + i)
        .expect("restores the saved transcript cursor");
    let sgr = frame[restore..]
        .find("\x1b[0m")
        .map(|i| restore + i)
        .expect("resets SGR after DECRC restored the saved attributes");
    let clear = frame[sgr..]
        .find("\x1b[J")
        .map(|i| sgr + i)
        .expect("clears the pinned dock");
    let between = &frame[sgr + "\x1b[0m".len()..clear];
    assert!(
        between.starts_with("\r\n"),
        "mid-line clear starts on the row below the transcript: {frame:?}"
    );
    assert!(
        !frame.contains("\x1b[2J"),
        "must preserve transcript and scrollback: {frame:?}"
    );
    assert!(
        !frame.contains("\x1b[3J"),
        "must not purge scrollback: {frame:?}"
    );

    // A save at line start clears from the saved row, so dock residue that
    // overlapped the cursor (tiny terminal after `/exit`) is erased too.
    let mut at_line_start = Vec::new();
    reset_terminal_on_exit(&mut at_line_start, Mode::Inline, true, true, false).unwrap();
    assert_eq!(at_line_start, b"\x1b[r\x1b8\x1b[0m\x1b[J");

    let mut inline = Vec::new();
    reset_terminal_on_exit(&mut inline, Mode::Inline, true, false, false).unwrap();
    assert_eq!(inline, b"\x1b[0m");

    let mut alternate = Vec::new();
    reset_terminal_on_exit(&mut alternate, Mode::Alternate, true, false, false).unwrap();
    assert_eq!(alternate, b"\x1b[0m\x1b[r");

    let mut plain = Vec::new();
    reset_terminal_on_exit(&mut plain, Mode::Inline, false, true, true).unwrap();
    reset_terminal_on_exit(&mut plain, Mode::Alternate, false, true, true).unwrap();
    assert!(
        plain.is_empty(),
        "plain mode emits no control output: {:?}",
        String::from_utf8_lossy(&plain)
    );
}

#[cfg(all(test, unix))]
const TTY148_DROP_ROWS: usize = 12;
#[cfg(all(test, unix))]
const TTY148_DROP_COLS: usize = 20;
#[cfg(all(test, unix))]
const TTY148_BEGIN: &[u8] = b"\x1b]9;TTY148-BEGIN\x07";
#[cfg(all(test, unix))]
const TTY148_READY: &[u8] = b"\x1b]9;TTY148-READY\x07";
#[cfg(all(test, unix))]
const TTY148_END: &[u8] = b"\x1b]9;TTY148-END\x07";
#[cfg(all(test, unix))]
static TTY148_TERM: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(all(test, unix))]
extern "C" fn tty148_on_term(_: libc::c_int) {
    TTY148_TERM.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// Minimal VT model for the pinned-inline return path: DECSTBM margins,
/// pending wrap, SGR, DECSC/DECRC with attributes, and scrollback-preserving
/// line feeds/erases.
#[cfg(all(test, unix))]
struct Tty148Model {
    cells: Vec<Vec<char>>,
    row: usize,
    col: usize,
    wrap_pending: bool,
    style: String,
    saved: Option<(usize, usize, String)>,
    scroll_top: usize,
    scroll_bottom: usize,
    scrollback: Vec<String>,
    purged_scrollback: bool,
    cols: usize,
    ambiguous_wide: bool,
}

#[cfg(all(test, unix))]
impl Tty148Model {
    fn new(rows: usize, cols: usize) -> Self {
        Self {
            cells: vec![vec![' '; cols]; rows],
            row: 0,
            col: 0,
            wrap_pending: false,
            style: String::new(),
            saved: None,
            scroll_top: 0,
            scroll_bottom: rows - 1,
            scrollback: Vec::new(),
            purged_scrollback: false,
            cols,
            ambiguous_wide: false,
        }
    }

    fn row_text(&self, row: usize) -> String {
        self.cells[row].iter().collect()
    }

    fn linefeed(&mut self) {
        if self.row == self.scroll_bottom {
            let top = self.scroll_top;
            let bottom = self.scroll_bottom;
            if top == 0 {
                self.scrollback.push(self.row_text(top));
            }
            for row in top..bottom {
                self.cells[row] = self.cells[row + 1].clone();
            }
            self.cells[bottom] = vec![' '; self.cols];
        } else if self.row + 1 < self.cells.len() {
            self.row += 1;
        }
    }

    fn put_char(&mut self, ch: char) {
        let width = if self.ambiguous_wide && ch == '·' {
            2
        } else {
            unicode_width::UnicodeWidthChar::width(ch).unwrap_or(1).max(1)
        };
        if self.wrap_pending || self.col + width > self.cols {
            self.wrap_pending = false;
            self.col = 0;
            self.linefeed();
        }
        let cell_col = if width > 1 {
            (self.col + width - 1).min(self.cols - 1)
        } else {
            self.col
        };
        self.cells[self.row][cell_col] = ch;
        if self.col + width >= self.cols {
            self.col = self.cols - 1;
            self.wrap_pending = true;
        } else {
            self.col += width;
        }
    }

    fn put(&mut self, ch: char) {
        self.put_char(ch);
    }

    fn erase_line(&mut self, mode: &str) {
        match mode {
            "1" => self.cells[self.row][..=self.col].fill(' '),
            "2" => self.cells[self.row].fill(' '),
            _ => self.cells[self.row][self.col..].fill(' '),
        }
        self.wrap_pending = false;
    }

    fn sgr(&mut self, params: &str) {
        if params.is_empty()
            || params
                .split(';')
                .all(|part| part.is_empty() || part == "0")
        {
            self.style.clear();
        } else if let Some(rest) = params.strip_prefix("0;") {
            self.style = rest.to_owned();
        } else {
            self.style = params.to_owned();
        }
    }

    fn csi(&mut self, params: &str, final_byte: char) {
        if params.starts_with('?') {
            return;
        }
        match final_byte {
            'm' => self.sgr(params),
            'r' => {
                let mut parts = params.split(';');
                let top = parts
                    .next()
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(1)
                    .clamp(1, self.cells.len());
                let bottom = parts
                    .next()
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(self.cells.len())
                    .clamp(top, self.cells.len());
                self.scroll_top = top - 1;
                self.scroll_bottom = bottom - 1;
                self.row = 0;
                self.col = 0;
                self.wrap_pending = false;
            }
            'H' | 'f' => {
                let mut parts = params.split(';');
                let row = parts
                    .next()
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(1)
                    .clamp(1, self.cells.len());
                let col = parts
                    .next()
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(1)
                    .clamp(1, self.cols);
                self.row = row - 1;
                self.col = col - 1;
                self.wrap_pending = false;
            }
            'K' => self.erase_line(params),
            'G' => {
                let col = params
                    .split(';')
                    .next()
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(1)
                    .clamp(1, self.cols);
                self.col = col - 1;
                self.wrap_pending = false;
            }
            'A' => {
                let n = params.parse::<usize>().unwrap_or(1).max(1);
                self.row = self.row.saturating_sub(n);
                self.wrap_pending = false;
            }
            'B' => {
                let n = params.parse::<usize>().unwrap_or(1).max(1);
                self.row = (self.row + n).min(self.cells.len() - 1);
                self.wrap_pending = false;
            }
            'C' => {
                let n = params.parse::<usize>().unwrap_or(1).max(1);
                self.col = (self.col + n).min(self.cols - 1);
                self.wrap_pending = false;
            }
            'D' => {
                let n = params.parse::<usize>().unwrap_or(1).max(1);
                self.col = self.col.saturating_sub(n);
                self.wrap_pending = false;
            }
            'E' => {
                let n = params.parse::<usize>().unwrap_or(1).max(1);
                self.row = (self.row + n).min(self.cells.len() - 1);
                self.col = 0;
                self.wrap_pending = false;
            }
            'd' => {
                let row = params
                    .split(';')
                    .next()
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(1)
                    .clamp(1, self.cells.len());
                self.row = row - 1;
                self.wrap_pending = false;
            }
            'J' => match params {
                "3" => {
                    self.purged_scrollback = true;
                    for row in &mut self.cells {
                        row.fill(' ');
                    }
                    self.wrap_pending = false;
                }
                "2" => {
                    for row in &mut self.cells {
                        row.fill(' ');
                    }
                    self.wrap_pending = false;
                }
                _ => {
                    self.cells[self.row][self.col..].fill(' ');
                    for row in self.row + 1..self.cells.len() {
                        self.cells[row].fill(' ');
                    }
                    self.wrap_pending = false;
                }
            },
            _ => {}
        }
    }

    fn feed(&mut self, bytes: &[u8]) {
        let mut i = 0;
        while i < bytes.len() {
            match bytes[i] {
                0x1b => {
                    if bytes.get(i + 1) == Some(&b'[') {
                        let start = i + 2;
                        let mut end = start;
                        while end < bytes.len() && !(0x40..=0x7e).contains(&bytes[end]) {
                            end += 1;
                        }
                        if end < bytes.len() {
                            let params = std::str::from_utf8(&bytes[start..end]).unwrap_or("");
                            self.csi(params, bytes[end] as char);
                            i = end + 1;
                        } else {
                            break;
                        }
                    } else if bytes.get(i + 1) == Some(&b'7') {
                        self.saved = Some((self.row, self.col, self.style.clone()));
                        i += 2;
                    } else if bytes.get(i + 1) == Some(&b'8') {
                        if let Some((row, col, style)) = self.saved.clone() {
                            self.row = row.min(self.cells.len() - 1);
                            self.col = col.min(self.cols - 1);
                            self.style = style;
                            self.wrap_pending = false;
                        }
                        i += 2;
                    } else if bytes.get(i + 1) == Some(&b']') {
                        i += 2;
                        while i < bytes.len() && bytes[i] != 0x07 {
                            i += 1;
                        }
                        i += 1;
                    } else {
                        i += 2;
                    }
                }
                b'\r' => {
                    self.col = 0;
                    self.wrap_pending = false;
                    i += 1;
                }
                b'\n' => {
                    self.linefeed();
                    i += 1;
                }
                0x20..=0x7e => {
                    self.put(bytes[i] as char);
                    i += 1;
                }
                0x80..=0xff => {
                    let rest = &bytes[i..];
                    let len = match rest[0] {
                        0xf0..=0xf7 => 4,
                        0xe0..=0xef => 3,
                        0xc0..=0xdf => 2,
                        _ => 1,
                    };
                    if let Ok(text) = std::str::from_utf8(&rest[..len.min(rest.len())])
                        && let Some(ch) = text.chars().next()
                    {
                        if unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0) > 0 {
                            self.put_char(ch);
                        }
                    }
                    i += len;
                }
                _ => i += 1,
            }
        }
    }
}

#[cfg(all(test, unix))]
fn tty148_find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[cfg(all(test, unix))]
#[test]
fn fs_p2_g1_c06_pinned_inline_drop_preserves_last_cell_and_sgr_on_pty() {
    if std::env::var_os("LYON_TEST_PINNED_DROP_CHILD").is_some() {
        unsafe {
            libc::signal(libc::SIGTERM, tty148_on_term as *const () as usize);
        }
        let mut stdout = io::stdout();
        stdout.write_all(TTY148_BEGIN).unwrap();
        stdout.flush().unwrap();
        let terminal = Terminal::enter(Mode::Inline, true, false).unwrap();
        {
            let mut out = io::stdout();
            let line = "T".repeat(TTY148_DROP_COLS);
            // Mid-stream: SGR is active and the stream filled the rightmost
            // cell, leaving a pending wrap when DECSC saves the cursor.
            write!(out, "\x1b[31m{line}\x1b7").unwrap();
            // Dock rows are painted with default SGR.
            let dock_row = TTY148_DROP_ROWS - 3 + 1;
            write!(out, "\x1b[0m\x1b[{dock_row};1HDOCK").unwrap();
            out.write_all(TTY148_READY).unwrap();
            out.flush().unwrap();
        }
        while !TTY148_TERM.load(std::sync::atomic::Ordering::SeqCst) {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        note_saved_cursor_midline(true);
        drop(terminal);
        stdout.write_all(TTY148_END).unwrap();
        stdout.flush().unwrap();
        return;
    }

    let raw_path = std::env::temp_dir().join(format!(
        "lyon-tty148-{}-{}.raw",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let script = r##"
import fcntl, os, pty, resource, select, signal, struct, subprocess, sys, tempfile, termios, time
exe, test, rows, cols, raw_path = sys.argv[1:6]
rows, cols = int(rows), int(cols)
def child_setup():
    os.setsid()
    fcntl.ioctl(0, termios.TIOCSCTTY, 0)
    resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
with tempfile.TemporaryDirectory() as home:
    master, slave = pty.openpty()
    before = termios.tcgetattr(slave)
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', rows, cols, 0, 0))
    env = dict(HOME=home, PATH='/usr/bin:/bin', TERM='xterm-256color',
               LYON_RUST_NO_UPDATE_CHECK='1', LYON_PINNED_DOCK='1',
               LYON_TEST_PINNED_DROP_CHILD='1')
    p = subprocess.Popen([os.path.abspath(exe), '--exact', test, '--nocapture'],
                         stdin=slave, stdout=slave, stderr=slave, env=env, cwd=home,
                         preexec_fn=child_setup)
    out = bytearray()
    sent = False
    deadline = time.monotonic() + 15
    while True:
        if select.select([master], [], [], 0.05)[0]:
            try:
                chunk = os.read(master, 65536)
            except OSError:
                chunk = b''
            if chunk:
                out.extend(chunk)
                if not sent and b'TTY148-READY' in out:
                    p.send_signal(signal.SIGTERM)
                    sent = True
            elif p.poll() is not None:
                break
            else:
                time.sleep(0.01)
        if p.poll() is not None:
            while select.select([master], [], [], 0)[0]:
                try:
                    chunk = os.read(master, 65536)
                except OSError:
                    break
                if not chunk:
                    break
                out.extend(chunk)
            break
        if time.monotonic() > deadline:
            p.kill(); p.wait()
            raise SystemExit('pty timeout: %r' % bytes(out))
    if not sent:
        p.kill(); p.wait()
        raise SystemExit('ready marker missing: %r' % bytes(out))
    rc = p.wait(timeout=5)
    if rc != 0:
        raise SystemExit('child exited %r: %r' % (rc, bytes(out)))
    if before != termios.tcgetattr(slave):
        raise SystemExit('termios not restored')
    os.close(master); os.close(slave)
    with open(raw_path, 'wb') as handle:
        handle.write(out)
"##;
    let output = std::process::Command::new("python3")
        .arg("-c")
        .arg(script)
        .arg(std::env::current_exe().unwrap())
        .arg("terminal::tty::fs_p2_g1_c06_pinned_inline_drop_preserves_last_cell_and_sgr_on_pty")
        .arg(TTY148_DROP_ROWS.to_string())
        .arg(TTY148_DROP_COLS.to_string())
        .arg(&raw_path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "pty helper failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let raw = std::fs::read(&raw_path).unwrap();
    let _ = std::fs::remove_file(&raw_path);
    let begin = tty148_find(&raw, TTY148_BEGIN).expect("begin marker");
    let end = tty148_find(&raw[begin..], TTY148_END)
        .map(|offset| begin + offset)
        .expect("end marker");
    let mut model = Tty148Model::new(TTY148_DROP_ROWS, TTY148_DROP_COLS);
    model.feed(&raw[begin + TTY148_BEGIN.len()..end]);
    let transcript = model.row_text(0);
    assert_eq!(
        transcript,
        "T".repeat(TTY148_DROP_COLS),
        "Drop must keep the occupied rightmost transcript cell: {transcript:?}"
    );
    assert_eq!(
        model.style, "",
        "SGR must be reset after DECRC restores the saved style"
    );
    let dock_row = TTY148_DROP_ROWS - 3;
    assert!(
        model.row_text(dock_row).trim().is_empty(),
        "Drop must clear the pinned dock: {:?}",
        model.row_text(dock_row)
    );
    assert!(
        !model.purged_scrollback,
        "Drop must not purge native scrollback"
    );
}

#[cfg(all(test, unix))]
const TTY167_BEGIN: &[u8] = b"\x1b]9;TTY167-BEGIN\x07";
#[cfg(all(test, unix))]
const TTY167_END: &[u8] = b"\x1b]9;TTY167-END\x07";

#[cfg(all(test, unix))]
#[test]
fn fs_p2_g1_c06_tiny_pinned_exit_pty_clears_stale_prompt() {
    if std::env::var_os("LYON_TEST_TINY_EXIT_CHILD").is_some() {
        let mut stdout = io::stdout();
        stdout.write_all(TTY167_BEGIN).unwrap();
        stdout.flush().unwrap();
        let result = crate::terminal::preview(Mode::Inline, None, true);
        stdout.write_all(TTY167_END).unwrap();
        stdout.flush().unwrap();
        result.unwrap();
        return;
    }
    let raw_path = std::env::temp_dir().join(format!(
        "lyon-tty167-{}-{}.raw",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let script = r##"
import fcntl, os, pty, resource, select, signal, struct, subprocess, sys, tempfile, termios, time
exe, test, raw_path = sys.argv[1:4]
rows, cols = 4, 20
def child_setup():
    os.setsid()
    fcntl.ioctl(0, termios.TIOCSCTTY, 0)
    resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
with tempfile.TemporaryDirectory() as home:
    master, slave = pty.openpty()
    before = termios.tcgetattr(slave)
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', rows, cols, 0, 0))
    env = dict(HOME=home, PATH='/usr/bin:/bin', TERM='xterm-256color', LANG='C.UTF-8',
               LYON_RUST_NO_UPDATE_CHECK='1', LYON_NO_TELEMETRY='1',
               LYON_PINNED_DOCK='1', LYON_TEST_TINY_EXIT_CHILD='1')
    p = subprocess.Popen([os.path.abspath(exe), '--exact', test, '--nocapture'],
                         stdin=slave, stdout=slave, stderr=slave, env=env, cwd=home,
                         preexec_fn=child_setup)
    out = bytearray()
    sent = False
    deadline = time.monotonic() + 15
    while True:
        if select.select([master], [], [], 0.05)[0]:
            try:
                chunk = os.read(master, 65536)
            except OSError:
                chunk = b''
            if chunk:
                out.extend(chunk)
                if not sent and b'\xe2\x80\xba ' in out:
                    os.write(master, b'/exit\r')
                    sent = True
            elif p.poll() is not None:
                break
            else:
                time.sleep(0.01)
        if p.poll() is not None:
            while select.select([master], [], [], 0)[0]:
                try:
                    chunk = os.read(master, 65536)
                except OSError:
                    break
                if not chunk:
                    break
                out.extend(chunk)
            break
        if time.monotonic() > deadline:
            p.kill(); p.wait()
            raise SystemExit('pty timeout: %r' % bytes(out))
    rc = p.wait(timeout=5)
    if not sent:
        raise SystemExit('prompt not seen: rc=%r %r' % (rc, bytes(out)))
    if rc != 0:
        raise SystemExit('child exited %r: %r' % (rc, bytes(out)))
    if before != termios.tcgetattr(slave):
        raise SystemExit('termios not restored')
    os.close(master); os.close(slave)
    with open(raw_path, 'wb') as handle:
        handle.write(out)
"##;
    let output = std::process::Command::new("python3")
        .arg("-c")
        .arg(script)
        .arg(std::env::current_exe().unwrap())
        .arg("terminal::tty::fs_p2_g1_c06_tiny_pinned_exit_pty_clears_stale_prompt")
        .arg(&raw_path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "pty helper failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let raw = std::fs::read(&raw_path).unwrap();
    let _ = std::fs::remove_file(&raw_path);
    let begin = tty148_find(&raw, TTY167_BEGIN).expect("begin marker");
    let end = tty148_find(&raw[begin..], TTY167_END)
        .map(|offset| begin + offset)
        .expect("end marker");
    let mut model = Tty148Model::new(4, 20);
    model.feed(&raw[begin + TTY167_BEGIN.len()..end]);
    let rows: Vec<String> = (0..4).map(|row| model.row_text(row)).collect();
    assert_eq!(rows[0].trim_end(), "LYON", "banner kept: {rows:?}");
    let compact: String = rows.concat().chars().filter(|c| !c.is_whitespace()).collect();
    assert!(
        compact.contains("已退出。"),
        "exit notice kept: {rows:?}"
    );
    let notice = rows
        .iter()
        .find(|row| row.contains('退'))
        .expect("exit notice row");
    assert!(
        !notice.contains('─'),
        "divider suffix remains on the exit notice row: {rows:?}"
    );
    assert!(
        notice.trim_end().ends_with('。'),
        "exit notice row must end at its text: {rows:?}"
    );
    assert!(
        !compact.contains("/exit"),
        "stale /exit prompt residue remains after normal exit: {rows:?}"
    );
    assert!(
        rows[2].trim().is_empty() && rows[3].trim().is_empty(),
        "pinned dock rows cleared after normal exit: {rows:?}"
    );
    assert_eq!(model.style, "", "SGR reset after normal exit");
    assert!(!model.purged_scrollback, "scrollback preserved");
}

#[cfg(all(test, unix))]
#[test]
fn fs_p2_g1_c06_ambig_wide_exit_11x4_pty_keeps_final_punctuation() {
    if std::env::var_os("LYON_TEST_TINY_EXIT_CHILD").is_some() {
        let mut stdout = io::stdout();
        stdout.write_all(TTY167_BEGIN).unwrap();
        stdout.flush().unwrap();
        let result = crate::terminal::preview(Mode::Inline, None, true);
        stdout.write_all(TTY167_END).unwrap();
        stdout.flush().unwrap();
        result.unwrap();
        return;
    }
    let raw_path = std::env::temp_dir().join(format!(
        "lyon-tty167-wide-{}-{}.raw",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let script = r##"
import fcntl, os, pty, resource, select, struct, subprocess, sys, tempfile, termios, time
exe, test, raw_path = sys.argv[1:4]
rows, cols = 4, 11
def child_setup():
    os.setsid()
    fcntl.ioctl(0, termios.TIOCSCTTY, 0)
    resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
with tempfile.TemporaryDirectory() as home:
    master, slave = pty.openpty()
    before = termios.tcgetattr(slave)
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', rows, cols, 0, 0))
    env = dict(HOME=home, PATH='/usr/bin:/bin', TERM='xterm-256color', LANG='C.UTF-8',
               LYON_RUST_NO_UPDATE_CHECK='1', LYON_NO_TELEMETRY='1',
               LYON_PINNED_DOCK='1', LYON_TEST_TINY_EXIT_CHILD='1')
    p = subprocess.Popen([os.path.abspath(exe), '--exact', test, '--nocapture'],
                         stdin=slave, stdout=slave, stderr=slave, env=env, cwd=home,
                         preexec_fn=child_setup)
    out = bytearray()
    sent = False
    deadline = time.monotonic() + 15
    while True:
        if select.select([master], [], [], 0.05)[0]:
            try:
                chunk = os.read(master, 65536)
            except OSError:
                chunk = b''
            if chunk:
                out.extend(chunk)
                if not sent and b'\xe2\x80\xba ' in out:
                    os.write(master, b'/exit\r')
                    sent = True
            elif p.poll() is not None:
                break
            else:
                time.sleep(0.01)
        if p.poll() is not None:
            while select.select([master], [], [], 0)[0]:
                try:
                    chunk = os.read(master, 65536)
                except OSError:
                    break
                if not chunk:
                    break
                out.extend(chunk)
            break
        if time.monotonic() > deadline:
            p.kill(); p.wait()
            raise SystemExit('pty timeout: %r' % bytes(out))
    rc = p.wait(timeout=5)
    if not sent:
        raise SystemExit('prompt not seen: rc=%r %r' % (rc, bytes(out)))
    if rc != 0:
        raise SystemExit('child exited %r: %r' % (rc, bytes(out)))
    if before != termios.tcgetattr(slave):
        raise SystemExit('termios not restored')
    os.close(master); os.close(slave)
    with open(raw_path, 'wb') as handle:
        handle.write(out)
"##;
    let output = std::process::Command::new("python3")
        .arg("-c")
        .arg(script)
        .arg(std::env::current_exe().unwrap())
        .arg("terminal::tty::fs_p2_g1_c06_ambig_wide_exit_11x4_pty_keeps_final_punctuation")
        .arg(&raw_path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "pty helper failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let raw = std::fs::read(&raw_path).unwrap();
    let _ = std::fs::remove_file(&raw_path);
    let begin = tty148_find(&raw, TTY167_BEGIN).expect("begin marker");
    let end = tty148_find(&raw[begin..], TTY167_END)
        .map(|offset| begin + offset)
        .expect("end marker");
    let mut model = Tty148Model::new(4, 11);
    model.ambiguous_wide = true;
    model.feed(&raw[begin + TTY167_BEGIN.len()..end]);
    let rows: Vec<String> = (0..4).map(|row| model.row_text(row)).collect();
    assert_eq!(rows[0].trim_end(), "LYON", "banner kept: {rows:?}");
    let notice = rows
        .iter()
        .find(|row| row.contains('退'))
        .expect("exit notice row");
    assert!(
        notice.trim_end().ends_with('。'),
        "final punctuation lost on the exact-fit 11-column notice row: {rows:?}"
    );
    assert!(
        !notice.contains('─'),
        "divider suffix remains on the exit notice row: {rows:?}"
    );
    let compact: String = rows.concat().chars().filter(|c| !c.is_whitespace()).collect();
    assert!(
        compact.contains("已退出。"),
        "exit notice kept: {rows:?}"
    );
    assert!(
        !compact.contains("/exit"),
        "stale /exit prompt residue remains after normal exit: {rows:?}"
    );
    assert!(
        rows[2].trim().is_empty() && rows[3].trim().is_empty(),
        "pinned dock rows cleared after normal exit: {rows:?}"
    );
    assert_eq!(model.style, "", "SGR reset after normal exit");
    assert!(!model.purged_scrollback, "scrollback preserved");
}


#[cfg(all(test, unix))]
const TTY212_LIVE_BEGIN: &[u8] = b"\x1b]9;TTY212-LIVE-BEGIN\x07";
#[cfg(all(test, unix))]
const TTY212_LIVE_READY: &[u8] = b"\x1b]9;TTY212-LIVE-READY\x07";
#[cfg(all(test, unix))]
const TTY212_LIVE_END: &[u8] = b"\x1b]9;TTY212-LIVE-END\x07";
#[cfg(all(test, unix))]
static TTY212_LIVE_TERM: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(all(test, unix))]
extern "C" fn tty212_live_on_term(_: libc::c_int) {
    TTY212_LIVE_TERM.store(true, std::sync::atomic::Ordering::SeqCst);
}

#[cfg(all(test, unix))]
#[test]
fn fs_p2_g1_c06_ambig_wide_exit_10x4_pty_clears_wrapped_prompt_residue() {
    if std::env::var_os("LYON_TEST_TINY_EXIT_CHILD").is_some() {
        let mut stdout = io::stdout();
        stdout.write_all(TTY167_BEGIN).unwrap();
        stdout.flush().unwrap();
        let result = crate::terminal::preview(Mode::Inline, None, true);
        stdout.write_all(TTY167_END).unwrap();
        stdout.flush().unwrap();
        result.unwrap();
        return;
    }
    let raw_path = std::env::temp_dir().join(format!(
        "lyon-tty212-wide10-{}-{}.raw",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let script = r##"
import fcntl, os, pty, resource, select, struct, subprocess, sys, tempfile, termios, time
exe, test, raw_path = sys.argv[1:4]
rows, cols = 4, 10
def child_setup():
    os.setsid()
    fcntl.ioctl(0, termios.TIOCSCTTY, 0)
    resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
with tempfile.TemporaryDirectory() as home:
    master, slave = pty.openpty()
    before = termios.tcgetattr(slave)
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', rows, cols, 0, 0))
    env = dict(HOME=home, PATH='/usr/bin:/bin', TERM='xterm-256color', LANG='C.UTF-8',
               LYON_RUST_NO_UPDATE_CHECK='1', LYON_NO_TELEMETRY='1',
               LYON_PINNED_DOCK='1', LYON_TEST_TINY_EXIT_CHILD='1')
    p = subprocess.Popen([os.path.abspath(exe), '--exact', test, '--nocapture'],
                         stdin=slave, stdout=slave, stderr=slave, env=env, cwd=home,
                         preexec_fn=child_setup)
    out = bytearray()
    sent = False
    deadline = time.monotonic() + 15
    while True:
        if select.select([master], [], [], 0.05)[0]:
            try:
                chunk = os.read(master, 65536)
            except OSError:
                chunk = b''
            if chunk:
                out.extend(chunk)
                if not sent and b'\xe2\x80\xba ' in out:
                    os.write(master, b'/exit\r')
                    sent = True
            elif p.poll() is not None:
                break
            else:
                time.sleep(0.01)
        if p.poll() is not None:
            while select.select([master], [], [], 0)[0]:
                try:
                    chunk = os.read(master, 65536)
                except OSError:
                    break
                if not chunk:
                    break
                out.extend(chunk)
            break
        if time.monotonic() > deadline:
            p.kill(); p.wait()
            raise SystemExit('pty timeout: %r' % bytes(out))
    rc = p.wait(timeout=5)
    if not sent:
        raise SystemExit('prompt not seen: rc=%r %r' % (rc, bytes(out)))
    if rc != 0:
        raise SystemExit('child exited %r: %r' % (rc, bytes(out)))
    if before != termios.tcgetattr(slave):
        raise SystemExit('termios not restored')
    os.close(master); os.close(slave)
    with open(raw_path, 'wb') as handle:
        handle.write(out)
"##;
    let output = std::process::Command::new("python3")
        .arg("-c")
        .arg(script)
        .arg(std::env::current_exe().unwrap())
        .arg("terminal::tty::fs_p2_g1_c06_ambig_wide_exit_10x4_pty_clears_wrapped_prompt_residue")
        .arg(&raw_path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "pty helper failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let raw = std::fs::read(&raw_path).unwrap();
    let _ = std::fs::remove_file(&raw_path);
    let begin = tty148_find(&raw, TTY167_BEGIN).expect("begin marker");
    let end = tty148_find(&raw[begin..], TTY167_END)
        .map(|offset| begin + offset)
        .expect("end marker");
    let mut model = Tty148Model::new(4, 10);
    model.ambiguous_wide = true;
    model.feed(&raw[begin + TTY167_BEGIN.len()..end]);
    let rows: Vec<String> = (0..4).map(|row| model.row_text(row)).collect();
    assert_eq!(rows[0].trim_end(), "LYON", "banner kept: {rows:?}");
    let compact: String = rows.concat().chars().filter(|c| !c.is_whitespace()).collect();
    assert!(
        !compact.contains('─'),
        "divider residue remains after wrapped exit: {rows:?}"
    );
    assert!(
        !compact.contains("/exit"),
        "stale /exit prompt residue remains after wrapped exit: {rows:?}"
    );
    assert_eq!(
        rows[2].trim(),
        "。",
        "wrapped punctuation row must not keep prompt residue: {rows:?}"
    );
    assert!(
        compact.contains("已退出。"),
        "wrapped exit notice lost its final punctuation: {rows:?}"
    );
    assert!(
        compact.ends_with('。'),
        "final punctuation must remain the last notice glyph after wrap: {rows:?}"
    );
    assert!(
        rows[3].trim().is_empty(),
        "pinned dock status row cleared after normal exit: {rows:?}"
    );
    assert_eq!(model.style, "", "SGR reset after normal exit");
    assert!(!model.purged_scrollback, "scrollback preserved");
}

#[cfg(all(test, unix))]
#[test]
fn fs_p2_g1_c06_live_stream_production_save_pty_preserves_cursor() {
    if std::env::var_os("LYON_TEST_LIVE_SAVE_CHILD").is_some() {
        unsafe {
            libc::signal(libc::SIGTERM, tty212_live_on_term as *const () as usize);
        }
        let mut stdout = io::stdout();
        stdout.write_all(TTY212_LIVE_BEGIN).unwrap();
        stdout.flush().unwrap();
        let terminal = Terminal::enter(Mode::Inline, true, false).unwrap();
        {
            let mut out = Screen::new(io::stdout(), true);
            out.expanded = false;
            out.set_mode(Mode::Inline);
            out.pinned_dock = true;
            out.width = TTY148_DROP_COLS;
            out.rows = TTY148_DROP_ROWS as u16;
            let line = "T".repeat(TTY148_DROP_COLS);
            // An active-SGR live stream fills the rightmost cell, then uses the
            // production save path while leaving a pending wrap.
            write!(out.writer, "\x1b[31m").unwrap();
            out.append(&line).unwrap();
            out.save().unwrap();
            out.flush().unwrap();
            // Dock rows are painted with default SGR.
            let dock_row = TTY148_DROP_ROWS - 3 + 1;
            write!(out.writer, "\x1b[0m\x1b[{dock_row};1HDOCK").unwrap();
            out.flush().unwrap();
        }
        stdout.write_all(TTY212_LIVE_READY).unwrap();
        stdout.flush().unwrap();
        while !TTY212_LIVE_TERM.load(std::sync::atomic::Ordering::SeqCst) {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        drop(terminal);
        stdout.write_all(TTY212_LIVE_END).unwrap();
        stdout.flush().unwrap();
        return;
    }
    let raw_path = std::env::temp_dir().join(format!(
        "lyon-tty212-live-{}-{}.raw",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let script = r##"
import fcntl, os, pty, resource, select, signal, struct, subprocess, sys, tempfile, termios, time
exe, test, rows, cols, raw_path = sys.argv[1:6]
rows, cols = int(rows), int(cols)
def child_setup():
    os.setsid()
    fcntl.ioctl(0, termios.TIOCSCTTY, 0)
    resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
with tempfile.TemporaryDirectory() as home:
    master, slave = pty.openpty()
    before = termios.tcgetattr(slave)
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', rows, cols, 0, 0))
    env = dict(HOME=home, PATH='/usr/bin:/bin', TERM='xterm-256color',
               LYON_RUST_NO_UPDATE_CHECK='1', LYON_PINNED_DOCK='1',
               LYON_TEST_LIVE_SAVE_CHILD='1')
    p = subprocess.Popen([os.path.abspath(exe), '--exact', test, '--nocapture'],
                         stdin=slave, stdout=slave, stderr=slave, env=env, cwd=home,
                         preexec_fn=child_setup)
    out = bytearray()
    sent = False
    deadline = time.monotonic() + 15
    while True:
        if select.select([master], [], [], 0.05)[0]:
            try:
                chunk = os.read(master, 65536)
            except OSError:
                chunk = b''
            if chunk:
                out.extend(chunk)
                if not sent and b'TTY212-LIVE-READY' in out:
                    p.send_signal(signal.SIGTERM)
                    sent = True
            elif p.poll() is not None:
                break
            else:
                time.sleep(0.01)
        if p.poll() is not None:
            while select.select([master], [], [], 0)[0]:
                try:
                    chunk = os.read(master, 65536)
                except OSError:
                    break
                if not chunk:
                    break
                out.extend(chunk)
            break
        if time.monotonic() > deadline:
            p.kill(); p.wait()
            raise SystemExit('pty timeout: %r' % bytes(out))
    if not sent:
        p.kill(); p.wait()
        raise SystemExit('ready marker missing: %r' % bytes(out))
    rc = p.wait(timeout=5)
    if rc != 0:
        raise SystemExit('child exited %r: %r' % (rc, bytes(out)))
    if before != termios.tcgetattr(slave):
        raise SystemExit('termios not restored')
    os.close(master); os.close(slave)
    with open(raw_path, 'wb') as handle:
        handle.write(out)
"##;
    let output = std::process::Command::new("python3")
        .arg("-c")
        .arg(script)
        .arg(std::env::current_exe().unwrap())
        .arg("terminal::tty::fs_p2_g1_c06_live_stream_production_save_pty_preserves_cursor")
        .arg(TTY148_DROP_ROWS.to_string())
        .arg(TTY148_DROP_COLS.to_string())
        .arg(&raw_path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "pty helper failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let raw = std::fs::read(&raw_path).unwrap();
    let _ = std::fs::remove_file(&raw_path);
    let begin = tty148_find(&raw, TTY212_LIVE_BEGIN).expect("begin marker");
    let end = tty148_find(&raw[begin..], TTY212_LIVE_END)
        .map(|offset| begin + offset)
        .expect("end marker");
    let mut model = Tty148Model::new(TTY148_DROP_ROWS, TTY148_DROP_COLS);
    model.feed(&raw[begin + TTY212_LIVE_BEGIN.len()..end]);
    let transcript = model.row_text(0);
    assert_eq!(
        transcript,
        "T".repeat(TTY148_DROP_COLS),
        "Production save + interruption must keep the occupied rightmost transcript cell: {transcript:?}"
    );
    assert_eq!(
        model.style, "",
        "SGR must be reset after DECRC restores the saved style"
    );
    let dock_row = TTY148_DROP_ROWS - 3;
    assert!(
        model.row_text(dock_row).trim().is_empty(),
        "Interruption must clear the pinned dock: {:?}",
        model.row_text(dock_row)
    );
    assert!(
        !model.purged_scrollback,
        "Interruption must not purge native scrollback"
    );
}

#[cfg(all(test, unix))]
#[test]
fn abort_restores_pty() {
    if std::env::var_os("LYON_TEST_ABORT_RESTORE_CHILD").is_some() {
        // Abort from the chained hook: just like release, no destructor can help.
        std::panic::set_hook(Box::new(|_| std::process::abort()));
        let _terminal = Terminal::enter(Mode::Alternate, true, false).unwrap();
        let _locked = io::stdout().lock();
        let _ = std::thread::spawn(|| panic!("isolated abort probe")).join();
        unreachable!();
    }
    let status = std::process::Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/tty_recovery.py"
        ))
        .arg("panic")
        .arg(std::env::current_exe().unwrap())
        .status()
        .unwrap();
    assert!(status.success());
}

impl Drop for Terminal {
    fn drop(&mut self) {
        crate::voice_daemon::stop_speaking();
        crate::voice_daemon::stop_daemon();
        if !self.color {
            if self.paste_active.replace(false) {
                let _ = execute!(io::stdout(), DisableBracketedPaste);
            }
            let _ = terminal::disable_raw_mode();
            return;
        }
        let mut out = io::stdout();
        let _ = reset_terminal_on_exit(
            &mut out,
            self.mode,
            self.color,
            pinned_dock_enabled(),
            saved_cursor_midline(),
        );
        if self.paste_active.replace(false) {
            let _ = execute!(out, DisableBracketedPaste);
        }
        let _ = disable_mouse_capture(&mut out);
        let _ = execute!(out, cursor::Show);
        if self.mode == Mode::Alternate {
            let _ = execute!(out, LeaveAlternateScreen);
        }
        let _ = terminal::disable_raw_mode();
    }
}

// Runs on every platform, Windows included: the decision and the bytes are the same
// code paths there (`vt_sequences` is `supports_ansi()` on Windows, which is what a
// legacy `cmd` or Windows PowerShell 5.1 console answers).
#[cfg(test)]
mod vt_fallback_tests {
    use super::*;

    // [WIN-P0-1] A console without VT processing (`cmd`, Windows PowerShell 5.1 on a legacy
    // host) prints a raw escape sequence as text. The setup must then write none of Lyon's
    // own: color is dropped on entry, and even a caller that keeps it gets only crossterm's
    // commands (which fall back to the console API there), never `?7h` nor a scroll region.
    #[test]
    fn win_p0_1_setup_without_vt_writes_no_raw_escape_sequences() {
        assert_eq!(plan(true, false, false), (false, false));
        assert_eq!(plan(true, true, false), (false, true));
        assert_eq!(plan(true, false, true), (true, true));
        for (mode, color) in [(Mode::Alternate, false), (Mode::Alternate, true), (Mode::Inline, true)] {
            let mut out: Vec<u8> = Vec::new();
            let paste_active = std::cell::Cell::new(false);
            write_setup(&mut out, mode, color, color, false, &paste_active).unwrap();
            let text = String::from_utf8_lossy(&out);
            let inline = matches!(mode, Mode::Inline);
            assert!(!text.contains("\x1b[?7h"), "inline={inline} color={color}: {text:?}");
            let decstbm = regex::Regex::new(r"\x1b\[(?:1;\d+)?r").unwrap();
            assert!(!decstbm.is_match(&text), "scroll region: {text:?}");
            if !color {
                assert!(out.is_empty(), "inline={inline}: {text:?}");
            } else {
                assert!(text.contains("\x1b[?1049h") || text.contains("\x1b[2J") || text.contains("\x1b[?25l"), "{text:?}");
            }
        }
        // With VT the same setup writes them: `reserve_prompt` reads the real terminal size,
        // so that half is exercised through `Terminal::enter` by the tty tests above.
    }

    // [WIN-P0-1] The same promise through the real `Terminal` path `enter` and `suspend`
    // use (`setup_into`), not only through `write_setup` directly: a guard built the way
    // `enter` builds one on a console without VT processing writes no raw sequence, in
    // every mode, however the caller set color. On Windows this is exactly the guard
    // `enter` builds when `supports_ansi()` is false.
    #[test]
    fn win_p0_1_terminal_setup_without_vt_writes_no_raw_escape_sequences() {
        for mode in [Mode::Alternate, Mode::Inline] {
            for caller_color in [false, true] {
                let (color, paste_wanted) = plan(caller_color, false, false);
                assert!(!color, "color is dropped on entry without VT");
                let guard = Terminal {
                    #[cfg(all(unix, any(panic = "abort", test)))]
                    abort_restore: abort_restore::Guard::disarmed(),
                    mode,
                    color,
                    paste_wanted,
                    vt: false,
                    paste_active: std::cell::Cell::new(false),
                };
                let mut out: Vec<u8> = Vec::new();
                guard.setup_into(&mut out).unwrap();
                assert!(out.is_empty(), "mode {} caller_color {caller_color}: {:?}", if matches!(mode, Mode::Alternate) { "alternate" } else { "inline" }, String::from_utf8_lossy(&out));
            }
        }
        // A guard that kept color on a console without VT (the way `suspend` rebuilds one
        // from `self.color`) still writes none of the sequences that console would print as
        // text; what it does write is crossterm's, which the console API carries there.
        let guard = Terminal {
            #[cfg(all(unix, any(panic = "abort", test)))]
            abort_restore: abort_restore::Guard::disarmed(),
            mode: Mode::Alternate,
            color: true,
            paste_wanted: true,
            vt: false,
            paste_active: std::cell::Cell::new(false),
        };
        let mut out: Vec<u8> = Vec::new();
        guard.setup_into(&mut out).unwrap();
        let text = String::from_utf8_lossy(&out);
        assert!(!text.contains("\x1b[?7h"), "autowrap is Lyon's own and VT-only: {text:?}");
        assert!(!regex::Regex::new(r"\x1b\[(?:1;\d+)?r").unwrap().is_match(&text), "scroll region: {text:?}");
    }

    // [WIN-P0-1] The decision table itself, platform-independent, so the Windows branch of
    // `vt_sequences` (`supports_ansi`) is the only thing left to the host and the fallback
    // it selects is pinned here: without VT, color is always dropped; `live` still asks for
    // bracketed paste, which crossterm then refuses through the console API on a legacy
    // host (see `win_p0_1_terminal_setup_without_vt_writes_no_raw_escape_sequences`).
    #[test]
    fn win_p0_1_plan_drops_color_and_live_setup_without_vt() {
        assert_eq!(plan(true, true, false), (false, true));
        assert_eq!(plan(false, true, false), (false, true));
        assert_eq!(plan(false, false, false), (false, false));
        assert_eq!(plan(true, false, false), (false, false));
        assert_eq!(plan(true, false, true), (true, true));
        assert_eq!(plan(true, true, true), (true, true));
        assert_eq!(plan(false, true, true), (false, true));
        assert_eq!(plan(false, false, true), (false, false));
    }

    // [WIN-P0-1] On Windows the decision is the host's answer, and a legacy `cmd` or
    // Windows PowerShell 5.1 console answers false. `vt_sequences` must agree with
    // `supports_ansi` exactly, so the fallback above is the one that console gets.
    #[cfg(windows)]
    #[test]
    fn win_p0_1_windows_vt_sequences_follows_ansi_support() {
        assert_eq!(vt_sequences(), crossterm::ansi_support::supports_ansi());
        let (color, _) = plan(true, false, vt_sequences());
        assert_eq!(color, crossterm::ansi_support::supports_ansi());
    }
}

#[cfg(test)]
mod suspend_capture_tests {
    use super::*;
    use std::{
        cell::{Cell, RefCell},
        io::{self, Write},
        rc::Rc,
        sync::atomic::{AtomicBool, Ordering},
    };

    struct RecordingHost {
        mode: Mode,
        color: bool,
        alt_enabled: bool,
        paste: Cell<bool>,
        active: AtomicBool,
        trace: Rc<RefCell<Vec<&'static str>>>,
        bytes: Vec<u8>,
        fail_disable: Option<io::ErrorKind>,
        fail_enable: Option<io::ErrorKind>,
    }

    impl RecordingHost {
        fn new(mode: Mode, alt_enabled: bool) -> Self {
            Self {
                mode,
                color: true,
                alt_enabled,
                paste: Cell::new(false),
                active: AtomicBool::new(false),
                trace: Rc::new(RefCell::new(Vec::new())),
                bytes: Vec::new(),
                fail_disable: None,
                fail_enable: None,
            }
        }

        fn note(&self, event: &'static str) {
            self.trace.borrow_mut().push(event);
        }

        fn capture(&mut self, enable: bool) -> io::Result<()> {
            self.note(if enable { "enable-capture" } else { "disable-capture" });
            let Self { active, bytes, fail_enable, fail_disable, .. } = self;
            let fail = if enable { fail_enable.take() } else { fail_disable.take() };
            mouse_capture_transition(active, enable, || {
                if let Some(kind) = fail {
                    return Err(io::Error::new(kind, "injected capture failure"));
                }
                bytes.write_all(if enable { b"<enable>" } else { b"<disable>" })
            })
        }
    }

    impl SuspendHost for RecordingHost {
        fn mode(&self) -> Mode { self.mode }
        fn color(&self) -> bool { self.color }
        fn take_paste(&self) -> bool { self.paste.replace(false) }
        fn disable_paste(&mut self) { self.note("disable-paste"); }
        fn clear_for_child<W: Write>(&mut self, _out: &mut Screen<W>) -> io::Result<()> {
            self.note("clear-for-child");
            Ok(())
        }
        fn disable_mouse_capture(&mut self) -> io::Result<()> { self.capture(false) }
        fn show_cursor(&mut self) -> io::Result<()> {
            self.note("show-cursor");
            Ok(())
        }
        fn leave_alternate_screen(&mut self) -> io::Result<()> {
            self.note("leave-alternate");
            Ok(())
        }
        fn disable_raw_mode(&mut self) -> io::Result<()> {
            self.note("disable-raw");
            Ok(())
        }
        fn arm_abort(&mut self, armed: bool) {
            self.note(if armed { "arm-abort" } else { "disarm-abort" });
        }
        fn write_newline(&mut self) -> io::Result<()> {
            self.note("newline");
            Ok(())
        }
        fn enable_raw_mode(&mut self) -> io::Result<()> {
            self.note("enable-raw");
            Ok(())
        }
        fn setup(&mut self) -> io::Result<()> {
            self.note("setup");
            Ok(())
        }
        fn resume_mouse_capture(&self, scrollable: bool) -> bool {
            resume_mouse_capture_for(scrollable, self.alt_enabled)
        }
        fn enable_mouse_capture(&mut self) -> io::Result<()> { self.capture(true) }
        fn repaint<W: Write>(&mut self, _out: &mut Screen<W>, _state: &mut State) -> io::Result<()> {
            self.note("repaint");
            Ok(())
        }
    }

    fn run_suspend(host: &mut RecordingHost, scrollable: bool) -> io::Result<()> {
        let mut out = Screen::new(Vec::new(), host.color);
        let mut state = State { scrollable, ..State::default() };
        let trace = host.trace.clone();
        suspend_with(host, &mut out, &mut state, || {
            trace.borrow_mut().push("run");
            Ok(())
        })
    }

    #[test]
    fn suspend_capture_release_and_restore_follow_production_order() {
        let mut host = RecordingHost::new(Mode::Alternate, true);
        host.active.store(true, Ordering::Relaxed);
        run_suspend(&mut host, true).unwrap();
        assert_eq!(
            *host.trace.borrow(),
            [
                "clear-for-child",
                "disable-capture",
                "show-cursor",
                "leave-alternate",
                "disable-raw",
                "disarm-abort",
                "run",
                "arm-abort",
                "enable-raw",
                "setup",
                "enable-capture",
                "repaint",
            ],
            "capture must be released before the child and restored after setup"
        );
        assert_eq!(host.bytes, b"<disable><enable>".to_vec());
        assert!(host.active.load(Ordering::Relaxed));
    }

    #[test]
    fn suspend_inline_releases_active_capture_and_does_not_restore_it() {
        let mut host = RecordingHost::new(Mode::Inline, true);
        host.active.store(true, Ordering::Relaxed);
        run_suspend(&mut host, false).unwrap();
        assert_eq!(
            *host.trace.borrow(),
            [
                "clear-for-child",
                "disable-capture",
                "show-cursor",
                "disable-raw",
                "disarm-abort",
                "run",
                "newline",
                "arm-abort",
                "enable-raw",
                "setup",
                "repaint",
            ]
        );
        assert_eq!(host.bytes, b"<disable>".to_vec());
        assert!(!host.active.load(Ordering::Relaxed));
    }

    #[test]
    fn suspend_scrollable_resume_obeys_mouse_policy_and_color_gate() {
        // Opted out of alternate mouse capture: release is a guarded no-op and
        // resume must not re-enable capture.
        let mut host = RecordingHost::new(Mode::Alternate, false);
        run_suspend(&mut host, true).unwrap();
        let trace = host.trace.borrow();
        assert!(trace.contains(&"disable-capture"), "release is still attempted: {:?}", *trace);
        assert!(!trace.contains(&"enable-capture"), "resume must follow policy: {:?}", *trace);
        assert!(host.bytes.is_empty(), "inactive release emits nothing");
        assert!(!host.active.load(Ordering::Relaxed));

        // Without color (and the non-scrollable state that implies) neither
        // release nor resume touches capture.
        drop(trace);
        let mut host = RecordingHost::new(Mode::Alternate, true);
        host.color = false;
        host.active.store(true, Ordering::Relaxed);
        run_suspend(&mut host, false).unwrap();
        let trace = host.trace.borrow();
        assert!(!trace.contains(&"disable-capture"));
        assert!(!trace.contains(&"enable-capture"));
        assert!(host.active.load(Ordering::Relaxed), "colorless suspend leaves capture untouched");
        assert!(host.bytes.is_empty());
    }

    #[test]
    fn suspend_disable_failure_stops_before_child_and_retains_capture() {
        let mut host = RecordingHost::new(Mode::Alternate, true);
        host.active.store(true, Ordering::Relaxed);
        host.fail_disable = Some(io::ErrorKind::PermissionDenied);
        let error = run_suspend(&mut host, true).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(
            *host.trace.borrow(),
            ["clear-for-child", "disable-capture"],
            "child must not run after a failed release"
        );
        assert!(host.active.load(Ordering::Relaxed), "failed release retains ownership");
        assert!(host.bytes.is_empty());

        host.trace.borrow_mut().clear();
        run_suspend(&mut host, true).unwrap();
        assert!(host.trace.borrow().contains(&"run"));
        assert!(host.trace.borrow().contains(&"enable-capture"));
        assert!(host.active.load(Ordering::Relaxed));
        assert_eq!(host.bytes, b"<disable><enable>".to_vec());
    }

    #[test]
    fn suspend_enable_failure_surfaces_from_resume_without_ownership() {
        let mut host = RecordingHost::new(Mode::Alternate, true);
        host.active.store(true, Ordering::Relaxed);
        host.fail_enable = Some(io::ErrorKind::BrokenPipe);
        let error = run_suspend(&mut host, true).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
        assert!(host.trace.borrow().contains(&"run"), "child still runs before restore");
        assert_eq!(host.trace.borrow().last(), Some(&"enable-capture"));
        assert!(!host.active.load(Ordering::Relaxed), "failed restore must not claim ownership");
        assert_eq!(host.bytes, b"<disable>".to_vec());
    }
}
