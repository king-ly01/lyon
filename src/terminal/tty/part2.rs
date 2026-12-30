#[allow(unused_imports)]
use super::*;

#[cfg(all(test, unix))]
#[test]
pub(crate) fn fs_p2_g1_c06_ambig_wide_exit_11x4_pty_keeps_final_punctuation() {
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
    p = subprocess.Popen([os.path.abspath(exe), test, '--nocapture'],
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
        .arg("fs_p2_g1_c06_ambig_wide_exit_11x4_pty_keeps_final_punctuation")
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
pub(crate) const TTY212_LIVE_BEGIN: &[u8] = b"\x1b]9;TTY212-LIVE-BEGIN\x07";

#[cfg(all(test, unix))]
pub(crate) const TTY212_LIVE_READY: &[u8] = b"\x1b]9;TTY212-LIVE-READY\x07";

#[cfg(all(test, unix))]
pub(crate) const TTY212_LIVE_END: &[u8] = b"\x1b]9;TTY212-LIVE-END\x07";

#[cfg(all(test, unix))]
pub(crate) static TTY212_LIVE_TERM: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(all(test, unix))]
extern "C" fn tty212_live_on_term(_: libc::c_int) {
    TTY212_LIVE_TERM.store(true, std::sync::atomic::Ordering::SeqCst);
}

#[cfg(all(test, unix))]
#[test]
pub(crate) fn fs_p2_g1_c06_ambig_wide_exit_10x4_pty_clears_wrapped_prompt_residue() {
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
    p = subprocess.Popen([os.path.abspath(exe), test, '--nocapture'],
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
        .arg("fs_p2_g1_c06_ambig_wide_exit_10x4_pty_clears_wrapped_prompt_residue")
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
pub(crate) fn fs_p2_g1_c06_live_stream_production_save_pty_preserves_cursor() {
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
    p = subprocess.Popen([os.path.abspath(exe), test, '--nocapture'],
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
        .arg("fs_p2_g1_c06_live_stream_production_save_pty_preserves_cursor")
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
pub(crate) fn abort_restores_pty() {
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
            let mut out = io::stdout();
            self.keyboard.release(&mut out);
            if self.paste_active.replace(false) {
                let _ = execute!(out, DisableBracketedPaste);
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
        self.keyboard.release(&mut out);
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
        let decstbm = regex::Regex::new(r"\x1b\[(?:1;\d+)?r").unwrap();
        for (mode, color) in [(Mode::Alternate, false), (Mode::Alternate, true), (Mode::Inline, true)] {
            let mut out: Vec<u8> = Vec::new();
            let paste_active = std::cell::Cell::new(false);
            write_setup(&mut out, mode, color, color, false, &paste_active).unwrap();
            let text = String::from_utf8_lossy(&out);
            let inline = matches!(mode, Mode::Inline);
            assert!(!text.contains("\x1b[?7h"), "inline={inline} color={color}: {text:?}");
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
                    keyboard: KeyboardProtocol::new(false),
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
            keyboard: KeyboardProtocol::new(false),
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
        fn release_keyboard(&mut self) { self.note("release-keyboard"); }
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
                "release-keyboard",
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
                "release-keyboard",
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
