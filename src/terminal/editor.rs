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
    /// whether that cut anything. The text is cleaned as a multiline paste is: `\r\n`
    /// and a lone `\r` end as `\n`, escapes and control characters are dropped, blanks
    /// and tabs stay; then one trailing newline is dropped, and only one. No file, or
    /// anything but a regular file under the name, is `Nothing`; an empty file is text.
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
            // Keep interior decoding errors for from_utf8_lossy, just as for a
            // shorter file. Only an incomplete sequence at the cut is removed.
            bytes.truncate(Self::LIMIT);
            let mut offset = 0;
            while let Err(error) = std::str::from_utf8(&bytes[offset..]) {
                offset += error.valid_up_to();
                if let Some(len) = error.error_len() {
                    offset += len;
                } else {
                    bytes.truncate(offset);
                    break;
                }
            }
        }
        // Cleaned before the newline goes, so a file an editor ended with `\r` or `\r\n`
        // loses that newline as one, not as a stray `\r`.
        let mut text = super::sanitize_paste(&String::from_utf8_lossy(&bytes), true);
        if text.ends_with('\n') {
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

/// `/editor` after the editor returned: `result` is how it ended. A clean exit makes
/// the file the draft, minus one trailing newline, and an emptied file an empty draft;
/// a file that is gone leaves the draft as it was, since nothing was edited, as does
/// anything but a clean exit, which says why.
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
                state.fill_draft(text);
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
mod editor235_qa {
    use super::*;

    fn load_via_editor(bytes: &[u8]) -> io::Result<(String, String)> {
        let mut state = State::default();
        state.insert("旧草稿");
        let mut out = Screen::new(Vec::new(), false);
        let file = EditorFile::create("旧草稿")?;
        let path = file.path();
        std::fs::write(&path, bytes)?;
        edited(&mut out, &mut state, file, Ok(Exited::Code(0)))?;
        assert!(!path.exists(), "EditorFile removes its temp file");
        assert_eq!(state.cursor, state.draft.len(), "cursor moves to draft end");
        Ok((
            state.draft,
            String::from_utf8(out.writer).expect("screen output is UTF-8"),
        ))
    }

    #[test]
    fn editor235_editorfile_read_sanitizes_and_loads_draft() -> io::Result<()> {
        let raw = concat!(
            "CRLF\r\n",
            "lone\rcr\n",
            "csi:\x1b[31mred\x1b[0m!\r\n",
            "osc-bel:\x1b]0;title\x07! osc-st:\x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\\r",
            "ctrl:\x01\x08\x0b\x0c\x7f done\n",
            "tab:\tkeep  \r\n",
            "unicode:中文🙂e\u{301}  \r\n",
            "\r\n",
        );
        let expected = concat!(
            "CRLF\n",
            "lone\n",
            "cr\n",
            "csi:red!\n",
            "osc-bel:! osc-st:link\n",
            "ctrl: done\n",
            "tab:\tkeep  \n",
            "unicode:中文🙂e\u{301}  \n",
        );
        let (draft, output) = load_via_editor(raw.as_bytes())?;
        assert_eq!(draft, expected);
        assert!(!draft.contains('\r'), "CRLF and lone CR become LF: {draft:?}");
        assert!(!draft.contains('\x1b'), "CSI/OSC escapes are stripped: {draft:?}");
        assert!(!draft.contains('\x07'), "OSC BEL is consumed: {draft:?}");
        assert!(!draft.contains('\x7f'), "DEL control is dropped: {draft:?}");
        assert!(!draft.contains("title"), "OSC payload is consumed: {draft:?}");
        assert!(!draft.contains("https://"), "OSC ST payload is consumed: {draft:?}");
        assert!(draft.contains("tab:\tkeep  \n"), "tab and trailing blanks stay: {draft:?}");
        assert!(draft.contains("unicode:中文🙂e\u{301}  \n"), "Unicode stays: {draft:?}");
        assert!(output.contains("已载入"), "draft load is announced: {output:?}");
        assert!(!output.contains("64 KiB"), "no truncation notice: {output:?}");
        Ok(())
    }

    #[test]
    fn editor235_editorfile_read_newline_variants() -> io::Result<()> {
        let cases: &[(&str, &[u8], &str)] = &[
            ("LF", b"lf1\nlf2\n", "lf1\nlf2"),
            ("CRLF", b"crlf1\r\ncrlf2\r\n", "crlf1\ncrlf2"),
            ("lone CR", b"cr1\rcr2\r", "cr1\ncr2"),
            ("mixed", b"a\r\nb\rc\nd\r", "a\nb\nc\nd"),
            ("only CRLF", b"\r\n", ""),
            ("only CR", b"\r", ""),
            ("two trailing LF", b"\n\n", "\n"),
            ("trailing blanks and CRLF", b"x  \r\n\r\n", "x  \n"),
        ];
        for &(label, bytes, expected) in cases {
            let (draft, output) = load_via_editor(bytes)?;
            assert_eq!(draft, expected, "{label}");
            assert!(!draft.contains('\r'), "{label}: no CR remains: {draft:?}");
            assert!(!output.contains("64 KiB"), "{label}: not truncated");
        }
        Ok(())
    }

    #[test]
    fn editor235_editorfile_read_empty_clears_draft() -> io::Result<()> {
        let (draft, output) = load_via_editor(b"")?;
        assert_eq!(draft, "");
        assert!(
            !output.contains("64 KiB"),
            "empty file is not truncated: {output:?}"
        );
        assert!(
            output.contains("已载入"),
            "empty file loads as an empty draft: {output:?}"
        );
        Ok(())
    }

    #[test]
    fn round40_invalid_byte_does_not_hide_later_text() -> io::Result<()> {
        let limit = EditorFile::LIMIT;
        for split in 0..=3 {
            let mut bytes = b"a\xffb".to_vec();
            bytes.resize(limit - split - 4, b'x');
            bytes.extend_from_slice("TAIL🦀".as_bytes());
            let (draft, warning) = load_via_editor(&bytes)?;
            assert!(draft.starts_with("a�b") && draft.ends_with("TAIL"));
            assert_eq!(draft.len(), limit - split + 2);
            assert!(warning.contains("64 KiB"));
        }
        assert_eq!(load_via_editor(b"a\xffb")?.0, "a�b");
        Ok(())
    }

    #[test]
    fn editor235_editorfile_read_truncation_limits() -> io::Result<()> {
        let limit = EditorFile::LIMIT;

        let exact = "a".repeat(limit);
        let (draft, output) = load_via_editor(exact.as_bytes())?;
        assert_eq!(draft.len(), limit, "exactly LIMIT bytes are kept whole");
        assert_eq!(draft, exact);
        assert!(
            !output.contains("64 KiB"),
            "exact limit is not truncated: {output:?}"
        );

        let over = "b".repeat(limit + 1);
        let (draft, output) = load_via_editor(over.as_bytes())?;
        assert_eq!(draft, "b".repeat(limit), "only the first LIMIT bytes reach the draft");
        assert!(
            output.contains("64 KiB"),
            "over-limit truncation is announced: {output:?}"
        );

        let unicode = "中".repeat(30_000);
        let (draft, output) = load_via_editor(unicode.as_bytes())?;
        assert_eq!(
            draft,
            "中".repeat(21_845),
            "cut on a character boundary below LIMIT"
        );
        assert_eq!(draft.len(), limit - 1);
        assert!(
            output.contains("64 KiB"),
            "Unicode truncation is announced: {output:?}"
        );

        let raw = format!("\x1b[31m{}\x1b[0m\r\n", "x".repeat(limit));
        let (draft, output) = load_via_editor(raw.as_bytes())?;
        assert_eq!(draft, "x".repeat(limit - 5), "cleanup happens after truncation");
        assert!(
            output.contains("64 KiB"),
            "cleaned truncation is announced: {output:?}"
        );

        let raw = format!("{}\x1b[31mzzz", "y".repeat(limit - 2));
        let (draft, output) = load_via_editor(raw.as_bytes())?;
        assert_eq!(
            draft,
            "y".repeat(limit - 2),
            "half a CSI cut by LIMIT is discarded"
        );
        assert!(
            output.contains("64 KiB"),
            "cut CSI truncation is announced: {output:?}"
        );
        Ok(())
    }
}

#[cfg(test)]
mod editor238_qa {
    use super::*;

    fn read_via_editorfile(bytes: &[u8]) -> io::Result<String> {
        let file = EditorFile::create("旧草稿")?;
        let path = file.path();
        std::fs::write(&path, bytes)?;
        let left = file.read()?;
        drop(file);
        assert!(!path.exists(), "EditorFile removes its temp file");
        match left {
            Left::Text(text, false) => Ok(text),
            other => panic!("expected untruncated text, got {other:?}"),
        }
    }

    #[test]
    fn editor238_editorfile_read_strips_esc_paren_b_designation() -> io::Result<()> {
        assert_eq!(
            read_via_editorfile(b"A\x1b(BZ")?,
            "AZ",
            "ESC ( B designates a character set and is dropped whole"
        );
        Ok(())
    }

    #[test]
    fn editor238_editorfile_read_strips_esc_paren_zero_designation() -> io::Result<()> {
        assert_eq!(
            read_via_editorfile(b"A\x1b)0Z")?,
            "AZ",
            "ESC ) 0 designates a character set and is dropped whole"
        );
        Ok(())
    }

    #[test]
    fn editor238_editorfile_read_incomplete_designation_keeps_utf8() -> io::Result<()> {
        assert_eq!(
            read_via_editorfile("A\x1b(中Z".as_bytes())?,
            "A中Z",
            "incomplete ESC ( must not consume the UTF-8 character after it"
        );
        assert_eq!(
            read_via_editorfile("A\x1b)🙂Z".as_bytes())?,
            "A🙂Z",
            "incomplete ESC ) must not consume the UTF-8 character after it"
        );
        Ok(())
    }

    #[test]
    fn editor238_editorfile_read_strips_csi_osc_controls_keeps_tab_newline() -> io::Result<()> {
        let raw = concat!(
            "A\x1b[31mred\x1b[0m B\x1b]0;title\x07 C\x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\\n",
            "\ttab\tkept  \n",
            "ctrl:\x01\x08\x0b\x0c\x7f done\n",
        );
        let expected = concat!(
            "Ared B Clink\n",
            "\ttab\tkept  \n",
            "ctrl: done",
        );
        assert_eq!(read_via_editorfile(raw.as_bytes())?, expected);
        Ok(())
    }
}
