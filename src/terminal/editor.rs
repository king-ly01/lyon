use super::*;

/// How a child run through `foreground` ended.
#[derive(Debug, PartialEq)]
pub(super) enum Exited {
    /// The exit code: the child's own, or 128 plus the number of the signal that
    /// killed it, as a shell reports.
    Code(i32),
    /// The child stopped itself; it was killed instead of being left in the background.
    #[cfg(unix)]
    Stopped,
}

/// SIGTTOU and SIGTTIN ignored for as long as this lives: the foreground moves to the
/// child's group and back while this process is in the background, and a background
/// process asking for the terminal is stopped unless both are ignored.
#[cfg(unix)]
pub(super) struct Ignored {
    pub(super) ttou: libc::sighandler_t,
    pub(super) ttin: libc::sighandler_t,
}

#[cfg(unix)]
impl Ignored {
    pub(super) fn new() -> Self {
        // SAFETY: `signal` changes one disposition and returns the previous one; both
        // calls are plain syscalls.
        unsafe {
            Self {
                ttou: libc::signal(libc::SIGTTOU, libc::SIG_IGN),
                ttin: libc::signal(libc::SIGTTIN, libc::SIG_IGN),
            }
        }
    }
}

#[cfg(unix)]
impl Drop for Ignored {
    fn drop(&mut self) {
        // SAFETY: the previous dispositions go back; `SIG_ERR` marks one that could not
        // be changed in the first place and is left alone.
        unsafe {
            if self.ttou != libc::SIG_ERR {
                libc::signal(libc::SIGTTOU, self.ttou);
            }
            if self.ttin != libc::SIG_ERR {
                libc::signal(libc::SIGTTIN, self.ttin);
            }
        }
    }
}

/// Hands the foreground of the terminal back to `pgrp` when dropped, if this process
/// group held it before the child took it.
#[cfg(unix)]
pub(super) struct Foreground {
    pub(super) restore: bool,
    pub(super) pgrp: rustix::process::Pid,
}

#[cfg(unix)]
impl Drop for Foreground {
    fn drop(&mut self) {
        if self.restore {
            // SAFETY: `tcsetpgrp` moves the foreground between groups of one session
            // and, with SIGTTOU ignored meanwhile, cannot stop this process.
            unsafe {
                libc::tcsetpgrp(libc::STDIN_FILENO, self.pgrp.as_raw_pid());
            }
        }
    }
}

/// Runs `command` the way a shell runs a foreground job: in a process group of its own,
/// holding the terminal while it runs, and waited for with job control. A child that
/// stops is killed and reaped, so nothing of it is left behind; the terminal's
/// foreground is back with this process group on every path. The child takes the
/// foreground between fork and exec, before a missing program can fail the exec, so
/// the guard that returns the foreground is made before the spawn: made after it, a
/// failed exec would leave this process in the background with SIGTTOU no longer
/// ignored, and the first `tcsetattr` on the way back would stop it.
#[cfg(unix)]
pub(super) fn foreground(command: &mut std::process::Command) -> io::Result<Exited> {
    use rustix::process::{Pid, Signal, WaitOptions, kill_process_group, setpgid, waitpid};
    use std::os::unix::process::CommandExt;

    // Created first, so it is dropped last: the foreground goes back while the
    // dispositions are still ignored.
    let _ignored = Ignored::new();
    let parent = rustix::process::getpgrp();
    // SAFETY: `tcgetpgrp` only reads the terminal's foreground group; a failure means
    // there is no terminal to hand over.
    let had_foreground = unsafe { libc::tcgetpgrp(libc::STDIN_FILENO) } == parent.as_raw_pid();
    // Declared after `_ignored`, so it is dropped first, and before the spawn, so it
    // is there when the exec fails: the child has taken the foreground by then. Handing
    // the foreground to this process's own group is lawful whether or not the child ran.
    let _foreground = Foreground {
        restore: had_foreground,
        pgrp: parent,
    };
    // SAFETY: between fork and exec the closure makes plain syscalls and builds an
    // `io::Error` from a raw errno, which allocates nothing.
    unsafe {
        command.pre_exec(move || {
            setpgid(None, None)?;
            libc::signal(libc::SIGTTOU, libc::SIG_IGN);
            if had_foreground {
                // A terminal that cannot be handed over leaves the child in the
                // background, where its first read stops it and the parent reaps it.
                let _ = libc::tcsetpgrp(libc::STDIN_FILENO, libc::getpgrp());
            }
            // Both back to the shell's defaults, not this process's ignored ones: a
            // background child is stopped by its first read rather than getting EIO,
            // and the user's program starts with the standard dispositions.
            libc::signal(libc::SIGTTOU, libc::SIG_DFL);
            libc::signal(libc::SIGTTIN, libc::SIG_DFL);
            Ok(())
        });
    }
    let child = command.spawn()?;
    let pid = Pid::from_child(&child);
    loop {
        let (_, status) = match waitpid(Some(pid), WaitOptions::UNTRACED) {
            Ok(Some(found)) => found,
            Ok(None) => continue,
            Err(rustix::io::Errno::INTR) => continue,
            Err(error) => return Err(error.into()),
        };
        if status.exited() {
            return Ok(Exited::Code(status.exit_status().unwrap_or_default()));
        }
        if status.signaled() {
            return Ok(Exited::Code(
                128 + status.terminating_signal().unwrap_or_default(),
            ));
        }
        if !status.stopped() {
            continue;
        }
        let _ = kill_process_group(pid, Signal::KILL);
        // Interrupted by a signal: asked again. Anything else means it is gone.
        while let Err(rustix::io::Errno::INTR) = waitpid(Some(pid), WaitOptions::empty()) {}
        return Ok(Exited::Stopped);
    }
}

/// Windows has no process groups and no foreground to hand over: the child shares the
/// console, which `suspend` already gave back, and is simply waited for.
#[cfg(windows)]
pub(super) fn foreground(command: &mut std::process::Command) -> io::Result<Exited> {
    let status = command.spawn()?.wait()?;
    Ok(Exited::Code(status.code().unwrap_or(1)))
}

/// The draft's file while `/editor` runs: created private with the draft in it and removed
/// when dropped, whatever the editor did. It is reached through the temp directory's
/// handle, never through a link, and read again by name once the editor has returned:
/// an editor may replace the file instead of rewriting it.
pub(super) struct EditorFile {
    pub(super) dir: crate::platform::Dir,
    /// The temp directory as an absolute path. The editor runs from the project, so a
    /// relative `TMPDIR` would name a directory there, not the one `dir` is a handle of.
    pub(super) dir_path: std::path::PathBuf,
    pub(super) name: std::ffi::OsString,
}

/// What the editor left under the name.
#[derive(Debug, PartialEq)]
pub(super) enum Left {
    /// No file, or anything but a regular file: the editor left nothing to load.
    Nothing,
    /// The file's text, and whether more than the limit was cut off. An empty file is
    /// a file: the user emptied it.
    Text(String, bool),
}

impl EditorFile {
    /// The most of the editor's file that reaches the draft.
    const LIMIT: usize = 65536;

    /// The path handed to the editor: absolute, wherever the editor is run from.
    pub(super) fn path(&self) -> std::path::PathBuf {
        self.dir_path.join(&self.name)
    }

    pub(super) fn create(draft: &str) -> io::Result<Self> {
        use std::io::Write;
        let dir_path = std::path::absolute(std::env::temp_dir())?;
        let dir = crate::platform::Dir::open_absolute(&dir_path).map_err(io::Error::other)?;
        let name = format!(
            "lyon-editor-{}-{}.md",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(io::Error::other)?
                .as_nanos()
        )
        .into();
        // Opened before the guard exists: a failed `openat` leaves nothing to remove, and
        // a name that exists already is never taken for ours and unlinked.
        let mut file = dir.create_exclusive(&name)?;
        // Complete before the write can fail, so the file is removed on the way out.
        let this = Self {
            dir,
            dir_path,
            name,
        };
        file.write_all(draft.as_bytes())?;
        Ok(this)
    }

    /// What the editor left: at most `LIMIT` bytes, cut at a character boundary, and
    /// whether that cut anything; one trailing newline is dropped. No file, or anything
    /// but a regular file under the name, is `Nothing`; an empty file is text.
    pub(super) fn read(&self) -> io::Result<Left> {
        use std::io::Read;
        let file = match self.dir.open_file(&self.name) {
            Ok(Some((file, _))) => file,
            Ok(None) => return Ok(Left::Nothing),
            Err(error) if crate::platform::refusal(error.as_ref()).is_some() => {
                return Ok(Left::Nothing);
            }
            Err(error) => return Err(io::Error::other(error)),
        };
        let mut bytes = Vec::new();
        file.take(Self::LIMIT as u64 + 1).read_to_end(&mut bytes)?;
        let truncated = bytes.len() > Self::LIMIT;
        if truncated {
            // Cut at a character boundary: the longest valid prefix of the first
            // `LIMIT` bytes.
            let valid = match std::str::from_utf8(&bytes[..Self::LIMIT]) {
                Ok(_) => Self::LIMIT,
                Err(error) => error.valid_up_to(),
            };
            bytes.truncate(valid);
        }
        let mut text = String::from_utf8_lossy(&bytes).into_owned();
        if text.ends_with("\r\n") {
            text.truncate(text.len() - 2);
        } else if text.ends_with('\n') {
            text.truncate(text.len() - 1);
        }
        Ok(Left::Text(text, truncated))
    }
}

impl Drop for EditorFile {
    fn drop(&mut self) {
        let _ = self.dir.remove(&self.name);
    }
}

/// `text` with every line break a bare `\n`: `\r\n` and a lone `\r` become `\n`, and no
/// other character changes; a text without `\r` is the text itself. An editor that
/// writes `\r\n` would otherwise leave a draft the prompt cannot wrap: `\r\n` is one
/// grapheme cluster, which the prompt's line breaking takes for a character of the row,
/// and that row goes out with a raw `\r\n` in it. The line breaks are the input's, as
/// `sanitize_paste` has them.
fn lf_only(text: String) -> String {
    if !text.contains('\r') {
        return text;
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push('\n');
        } else {
            out.push(ch);
        }
    }
    out
}

/// `/editor` after the editor returned: `result` is how it ended. A clean exit makes
/// the file the draft, minus one trailing newline and with every line break a `\n`, and
/// an emptied file an empty draft; a file that is gone leaves the draft as it was,
/// since nothing was edited, as does anything but a clean exit, which says why.
pub(super) fn edited(
    out: &mut Screen<impl Write>,
    state: &mut State,
    file: EditorFile,
    result: io::Result<Exited>,
) -> io::Result<()> {
    match result {
        Ok(Exited::Code(0)) => match file.read()? {
            // Exited well and left nothing: the draft is not taken for emptied on
            // purpose.
            Left::Nothing => line(out, crate::t!("编辑器没有留下文件；草稿未改动。")),
            Left::Text(text, truncated) => {
                state.fill_draft(lf_only(text));
                if truncated {
                    line(out, crate::t!("编辑内容超过 64 KiB，已截断。"))?;
                }
                line(out, crate::t!("已载入编辑内容，按 Enter 发送。"))
            }
        },
        Ok(Exited::Code(code)) => failure(
            out,
            &crate::t!("编辑器以 {code} 退出；草稿未改动。", code = code),
        ),
        #[cfg(unix)]
        Ok(Exited::Stopped) => line(out, crate::t!("编辑器被挂起，已结束；草稿保持不变。")),
        Err(error) => failure(out, &crate::t!("无法启动编辑器：{error}", error = error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The state after the editor exited cleanly over a file holding `written`.
    fn accepted(written: &str) -> io::Result<State> {
        let mut state = State::default();
        state.insert("旧草稿");
        let mut out = Screen::new(Vec::new(), false);
        let file = EditorFile::create("x")?;
        std::fs::write(file.path(), written)?;
        edited(&mut out, &mut state, file, Ok(Exited::Code(0)))?;
        Ok(state)
    }

    #[test]
    fn edited_draft_has_lf_line_breaks_and_keeps_its_last_line() -> io::Result<()> {
        // What the editor wrote, and the draft: one trailing newline is dropped, whether
        // written `\n` or `\r\n`, and only one, so the last line stays and so does an
        // empty line left under it; every other line break is a `\n`.
        for (written, draft) in [
            ("第一行\n第二行\n", "第一行\n第二行"),
            ("第一行\n第二行\n\n", "第一行\n第二行\n"),
            ("第一行\r\n第二行\r\n", "第一行\n第二行"),
            ("第一行\r\n第二行\r\n\r\n", "第一行\n第二行\n"),
            ("第一行\r\n\r\n第二行\r\n", "第一行\n\n第二行"),
        ] {
            let state = accepted(written)?;
            assert_eq!(state.draft, draft, "{written:?}");
            assert_eq!(state.cursor, draft.len(), "{written:?}");
        }
        // A lone `\r` is a line break too, as it is to the input.
        assert_eq!(accepted("一\r二\r\n")?.draft, "一\n二");
        // Nothing else changes: a tab, wide characters and an emoji are the editor's.
        assert_eq!(accepted("\t中文🙂\r\n")?.draft, "\t中文🙂");
        // So the prompt wraps a line to a row.
        let state = accepted("第一行\r\n第二行\r\n")?;
        let wrapped = wrap_prompt_lines(&state.draft, state.cursor, 40, 6, None, false);
        assert_eq!(wrapped.lines.len(), 2, "one row a line");
        Ok(())
    }

    #[test]
    fn a_failed_editor_leaves_the_draft_as_it_was() -> io::Result<()> {
        let mut state = State::default();
        state.insert("旧草稿");
        let mut out = Screen::new(Vec::new(), false);
        let file = EditorFile::create("x")?;
        std::fs::write(file.path(), "第一行\r\n第二行\r\n")?;
        edited(&mut out, &mut state, file, Ok(Exited::Code(1)))?;
        assert_eq!(state.draft, "旧草稿", "nothing of a failed run reaches the draft");
        assert_eq!(state.cursor, "旧草稿".len());
        Ok(())
    }
}
