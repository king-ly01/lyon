use super::*;

pub(super) struct Terminal {
    pub(super) mode: Mode,
    pub(super) color: bool,
    pub(super) paste_wanted: bool,
    pub(super) paste_active: std::cell::Cell<bool>,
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

impl Terminal {
    pub(super) fn enter(mode: Mode, color: bool, live: bool) -> io::Result<Self> {
        terminal::enable_raw_mode()?;
        let guard = Self {
            mode,
            color,
            paste_wanted: color || live,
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
        if !self.color {
            if self.paste_wanted {
                let mut stdout = io::stdout();
                self.paste_active
                    .set(try_enable_bracketed_paste(&mut stdout)?);
            }
            return Ok(());
        }
        let mut out = io::stdout();
        if self.mode == Mode::Alternate {
            execute!(
                out,
                EnterAlternateScreen,
                Clear(ClearType::All),
                cursor::MoveTo(0, 0),
                cursor::Hide
            )?;
            self.paste_active.set(try_enable_bracketed_paste(&mut out)?);
            write!(out, "\x1b[?7h")?;
            reserve_prompt(&mut out)?;
            execute!(out, cursor::SavePosition)?;
        } else if pinned_dock_enabled() {
            // Primary-screen DECSTBM bottom-pinned dock: keeps native scrollback
            // (top margin = 1 pushes scrolled lines into terminal scrollback)
            // while locking the input/status/task dock strictly to the bottom rows.
            execute!(
                out,
                Clear(ClearType::All),
                cursor::MoveTo(0, 0),
                cursor::Hide
            )?;
            self.paste_active.set(try_enable_bracketed_paste(&mut out)?);
            write!(out, "\x1b[?7h")?;
            reserve_prompt(&mut out)?;
            execute!(out, cursor::SavePosition)?;
        } else {
            execute!(out, cursor::Hide)?;
            self.paste_active.set(try_enable_bracketed_paste(&mut out)?);
        }
        Ok(())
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
        // Leaving a scroll view: the child prints below the transcript's end.
        state.scroll = None;
        out.held = false;
        out.restore()?;
        if self.color && self.mode == Mode::Inline {
            if out.column != 0 {
                // A transcript line still in progress stays; the child starts below it.
                write!(out, "\r\n")?;
            }
            if out.pinned_dock {
                write!(out, "\x1b[r")?;
            }
            queue!(
                out.writer,
                cursor::MoveToColumn(0),
                Clear(ClearType::FromCursorDown)
            )?;
        }
        out.flush()?;
        if self.color {
            let mut stdout = io::stdout();
            if self.mode == Mode::Alternate || pinned_dock_enabled() {
                write!(stdout, "\x1b[r")?;
            }
            if self.paste_active.replace(false) {
                let _ = execute!(stdout, DisableBracketedPaste);
            }
            disable_mouse_capture(&mut stdout)?;
            execute!(stdout, cursor::Show)?;
            if self.mode == Mode::Alternate {
                execute!(stdout, LeaveAlternateScreen)?;
            }
        } else if self.paste_active.replace(false) {
            let _ = execute!(io::stdout(), DisableBracketedPaste);
        }
        terminal::disable_raw_mode()?;
        let result = run();
        // Inline and plain modes keep the transcript on the same screen as the child:
        // whatever line the child left, the next line starts fresh.
        if !self.color || self.mode == Mode::Inline {
            write!(io::stdout(), "\r\n")?;
        }
        let back = (|| -> io::Result<()> {
            terminal::enable_raw_mode()?;
            self.setup()?;
            if state.scrollable && mouse_enabled() {
                enable_mouse_capture(&mut io::stdout())?;
            }
            if self.color {
                repaint(out, state)?;
            }
            Ok(())
        })();
        match (result, back) {
            (Err(error), _) | (Ok(_), Err(error)) => Err(error),
            (Ok(value), Ok(())) => Ok(value),
        }
    }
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
        if self.mode == Mode::Alternate {
            let _ = write!(out, "\x1b[r");
        } else if pinned_dock_enabled() {
            let rows = terminal::size().map(|(_, r)| r).unwrap_or(24);
            let _ = write!(out, "\x1b[r");
            let _ = execute!(out, cursor::MoveTo(0, rows.saturating_sub(1)));
            let _ = write!(out, "\r\n");
        }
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
