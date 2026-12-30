/// One Windows shell call: the program, the raw argument line and, for a body that
/// cannot fit on one line, the script it runs from. Built without touching the disk so
/// the rules are unit-testable on every host; only [`win_command`] writes files.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct WinPlan {
    pub program: String,
    /// Handed over raw, so quotes inside reach the shell as written. `{script}` stands
    /// for the path [`win_command`] materializes.
    pub arg_line: String,
    pub script: Option<WinScript>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct WinScript {
    pub extension: &'static str,
    /// The command lines that survived filtering, one per line.
    pub body: String,
    /// The whole file: prologue, body and the tail that removes it.
    pub text: String,
}

/// Decide how `command` runs under `shell_type`, refusing a bare `bash` that would land
/// on `System32\bash.exe`.
pub(crate) fn win_plan(command: &str, shell_type: ShellType) -> crate::Result<WinPlan> {
    if shell_type == ShellType::GitBash {
        return git_bash_plan(command);
    }
    if let Some(bare) = bare_bash(command) {
        return Err(format!(
            "`{bare}` on Windows resolves through PATH to System32\\bash.exe, the WSL launcher: \
             it re-reads the command line as UTF-16LE, so a quoted `-c` body arrives garbled. \
             Pass shell_type=\"git_bash\" to use Git for Windows' bash, give the full path to \
             Git's bash.exe, or write the command in cmd.exe or PowerShell."
        )
        .into());
    }
    Ok(match shell_type {
        ShellType::Pwsh => powershell_plan("pwsh.exe", command),
        ShellType::PowerShell => powershell_plan("powershell.exe", command),
        ShellType::Auto | ShellType::Cmd | ShellType::GitBash => cmd_plan(&comspec(), command),
    })
}

fn comspec() -> String {
    std::env::var("COMSPEC")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "cmd.exe".to_owned())
}

/// The single-line form keeps the command on the raw argument line; a multiline one
/// becomes a `.cmd` script, because joining lines with `&` breaks quotes and control
/// flow and swallows every exit code but the last.
fn cmd_plan(program: &str, command: &str) -> WinPlan {
    let body = filtered_body(command);
    if !command.contains('\n') {
        return WinPlan {
            program: program.to_owned(),
            arg_line: single_line_cmd(&body),
            script: None,
        };
    }
    let text = format!(
        "@echo off\r\nchcp 65001 >nul 2>&1\r\n{body}\r\nset \"LYON_SHELL_RC=%ERRORLEVEL%\"\r\n\
         (goto) 2>nul & del /f /q \"%~f0\" >nul 2>&1 & exit /b %LYON_SHELL_RC%\r\n"
    );
    WinPlan {
        program: program.to_owned(),
        arg_line: "/D /S /C \"{script}\"".to_owned(),
        script: Some(WinScript { extension: "cmd", body, text }),
    }
}

fn single_line_cmd(body: &str) -> String {
    if body.trim().is_empty() {
        raw_cmd_line("chcp 65001 >nul 2>&1")
    } else {
        raw_cmd_line(&format!("chcp 65001 >nul 2>&1 & {body}"))
    }
}

/// The one-line form of a command, for callers that have no shell type to give.
#[cfg(any(windows, test))]
#[allow(dead_code)]
pub(crate) fn cmd_line(command: &str) -> String {
    single_line_cmd(&filtered_body(command))
}

/// PowerShell takes its script as base64 of UTF-16LE, which carries newlines, quotes and
/// non-ASCII text without a temporary file or any command-line quoting at all.
fn powershell_plan(program: &str, command: &str) -> WinPlan {
    let body: String = command
        .lines()
        .map(sanitize_line)
        .collect::<Vec<_>>()
        .join("\r\n");
    WinPlan {
        program: program.to_owned(),
        arg_line: format!("-NoProfile -NonInteractive -EncodedCommand {}", encode_command(&body)),
        script: None,
    }
}

fn git_bash_plan(command: &str) -> crate::Result<WinPlan> {
    let path = git_bash_path().ok_or(
        "shell_type=\"git_bash\" needs Git for Windows and no bash.exe was found under \
         %ProgramFiles%\\Git, %ProgramFiles%\\Programs\\Git or %LOCALAPPDATA%\\Programs\\Git; \
         install Git for Windows or pass shell_type=\"cmd\"",
    )?;
    Ok(WinPlan {
        program: path,
        arg_line: format!("-c {}", posix_quote(command)),
        script: None,
    })
}

/// Git's own bash, never the WSL launcher. Only the Windows environment variables are
/// consulted, so the lookup finds nothing on a host that has no Git for Windows.
fn git_bash_path() -> Option<String> {
    let mut candidates = Vec::new();
    for var in ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"] {
        let Some(root) = std::env::var_os(var).filter(|value| !value.is_empty()) else { continue };
        let root = std::path::PathBuf::from(root);
        for tail in ["Git/bin/bash.exe", "Git/usr/bin/bash.exe", "Programs/Git/bin/bash.exe", "Programs/Git/usr/bin/bash.exe"] {
            candidates.push(root.join(tail));
        }
    }
    candidates
        .into_iter()
        .find(|path| path.is_file())
        .map(|path| path.to_string_lossy().into_owned())
}

fn posix_quote(command: &str) -> String {
    format!("'{}'", command.replace('\'', r"'\''"))
}

/// A command line that invokes `bash` with no directory of its own: through PATH that is
/// `System32\bash.exe`, the WSL stub, whose UTF-16LE argument trap turns
/// `bash -c "echo hi"` into garbage. An explicit path to Git's bash is left alone.
fn bare_bash(command: &str) -> Option<String> {
    let words: Vec<String> = tokens(command);
    for (index, word) in words.iter().enumerate() {
        let lower = word.to_ascii_lowercase();
        let name = lower.rsplit(['/', '\\']).next().unwrap_or(&lower);
        if name != "bash" && name != "bash.exe" {
            continue;
        }
        let bare = !lower.contains(['/', '\\']) || lower.contains("\\system32\\");
        let runs_a_command = words
            .iter()
            .skip(index + 1)
            .find(|word| !word.starts_with('-'))
            .is_some();
        if bare && runs_a_command {
            return Some(word.clone());
        }
    }
    None
}

/// Whitespace-separated words with quotes removed, so `"bash" -c` is still seen as bash.
fn tokens(command: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote: Option<char> = None;
    for ch in command.chars() {
        match quote {
            Some(open) if ch == open => quote = None,
            Some(_) => word.push(ch),
            None if ch == '"' || ch == '\'' => quote = Some(ch),
            None if ch.is_whitespace() || matches!(ch, '&' | '|' | ';' | '(' | ')' | '<' | '>') => {
                if !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
            }
            None => word.push(ch),
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    words
}

/// The cmd.exe body: blank and comment lines dropped, since a `rem` or a `::` label
/// swallows every line joined onto it.
fn filtered_body(command: &str) -> String {
    command
        .lines()
        .filter(|line| !line.trim().is_empty() && !is_comment_line(line))
        .map(sanitize_line)
        .collect::<Vec<_>>()
        .join("\r\n")
}

/// Control characters would cut the line short; tabs are text.
fn sanitize_line(line: &str) -> String {
    line.chars().filter(|c| *c == '\t' || !c.is_control()).collect()
}

fn encode_command(command: &str) -> String {
    let mut bytes = Vec::with_capacity(command.len() * 2);
    for unit in command.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    base64(&bytes)
}

fn base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let triple = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let word = (u32::from(triple[0]) << 16) | (u32::from(triple[1]) << 8) | u32::from(triple[2]);
        for shift in [18, 12, 6, 0] {
            let sextet = (word >> shift) as usize & 63;
            out.push(match shift {
                12 if chunk.len() < 2 => '=',
                0 if chunk.len() < 3 => '=',
                _ => TABLE[sextet] as char,
            });
        }
    }
    out
}

/// The temporary file a multiline body runs from, below the per-user temp directory the
/// system names, with a name no other user can guess.
#[cfg(windows)]
fn script_path(plan: &WinPlan) -> std::path::PathBuf {
    let extension = plan.script.as_ref().map_or("cmd", |script| script.extension);
    let unique = format!(
        "lyon-shell-{}-{}.{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos()),
        extension
    );
    std::env::temp_dir().join(unique)
}

/// Turn a plan into a ready command, writing the script a multiline body needs. The
/// script removes itself in its last line, so a command that runs its body to the end
/// leaves nothing behind.
#[cfg(windows)]
pub(crate) fn win_command(plan: WinPlan) -> crate::Result<std::process::Command> {
    use std::os::windows::process::CommandExt;
    let path = match &plan.script {
        Some(_) => {
            let path = script_path(&plan);
            std::fs::write(&path, &plan.script.as_ref().unwrap().text)?;
            Some(path)
        }
        None => None,
    };
    let arg_line = match &path {
        Some(path) => plan.arg_line.replace("{script}", &path.to_string_lossy()),
        None => plan.arg_line.clone(),
    };
    let mut command = std::process::Command::new(&plan.program);
    command.raw_arg(arg_line);
    Ok(command)
}

#[cfg(test)]
mod win_shell_tests {
    use super::*;
    use crate::platform::{ShellType, is_comment_line, raw_cmd_line};

    fn script_body(command: &str) -> String {
        win_plan(command, ShellType::Cmd).unwrap().script.unwrap().body
    }

    #[test]
    fn win_multiline_and_bare_bash_guard() {
        // A single line stays on the raw argument line, UTF-8 code page first.
        let single = win_plan("echo hi", ShellType::Cmd).unwrap();
        assert_eq!(single.program, "cmd.exe");
        assert!(single.script.is_none());
        assert_eq!(single.arg_line, r#"/D /S /C "chcp 65001 >nul 2>&1 & echo hi""#);
        assert_eq!(
            win_plan("dir \u{4e2d}\u{6587}", ShellType::Auto).unwrap().arg_line,
            r#"/D /S /C "chcp 65001 >nul 2>&1 & dir 中文""#
        );
        assert_eq!(win_plan(" \n\t\n", ShellType::Cmd).unwrap().script.unwrap().body, "");

        // Multiline: never joined with `&`, every line kept, exit code captured.
        let multi = "if exist a.txt (\r\n  echo yes\r\n) else (\r\n  echo no\r\n)\r\nexit /b 3";
        let plan = win_plan(multi, ShellType::Cmd).unwrap();
        let script = plan.script.as_ref().unwrap();
        assert_eq!(script.extension, "cmd");
        assert_eq!(plan.arg_line, r#"/D /S /C "{script}""#);
        assert_eq!(
            script.body,
            "if exist a.txt (\r\n  echo yes\r\n) else (\r\n  echo no\r\n)\r\nexit /b 3"
        );
        assert!(!script.body.contains(" & "), "lines must not be joined with &");
        assert!(script.text.starts_with("@echo off\r\nchcp 65001 >nul 2>&1\r\n"));
        assert!(script.text.contains("exit /b %LYON_SHELL_RC%"), "exit code survives");
        assert!(script.text.contains(r#"del /f /q "%~f0""#), "script removes itself");

        // Comment lines and control characters are filtered; look-alikes stay.
        assert_eq!(script_body("rem check\n:: note\n@REM note\n:label\necho after\n"), "echo after");
        assert!(script_body("echo a\0b\x07\tc\x7f\necho z").contains("echo ab\tc"));
        assert!(script_body("remarkable\nremote.exe").contains("remarkable"));
        assert!(is_comment_line(":: note"));

        // PowerShell carries the script in base64 UTF-16LE, quotes and newlines intact.
        let ps = win_plan("echo 中文\r\nif ($true) { \"a\" }", ShellType::Pwsh).unwrap();
        assert_eq!(ps.program, "pwsh.exe");
        assert!(ps.script.is_none());
        assert_eq!(
            ps.arg_line,
            format!("-NoProfile -NonInteractive -EncodedCommand {}", encode_command("echo 中文\r\nif ($true) { \"a\" }"))
        );
        assert_eq!(win_plan("echo hi", ShellType::PowerShell).unwrap().program, "powershell.exe");
        assert_eq!(encode_command("echo hi"), "ZQBjAGgAbwAgAGgAaQA=");

        // A bare `bash` would reach System32\bash.exe: refuse it and name the way out.
        for command in ["bash -c \"echo hi\"", "echo a\nbash -lc 'ls'", "dir & \"bash.exe\" -c ls"] {
            let error = win_plan(command, ShellType::Auto).unwrap_err().to_string();
            assert!(error.contains("git_bash"), "{error}");
            assert!(error.contains("System32"), "{error}");
        }
        // An explicit path is a real Git Bash: left alone.
        assert!(win_plan(r"C:\Program Files\Git\bin\bash.exe -c 'echo hi'", ShellType::Auto).is_ok());
        assert!(win_plan("bash --version", ShellType::Cmd).is_ok(), "no `-c` body to mangle");

        // `git_bash` runs Git's bash when it is installed and explains itself when not.
        match win_plan("echo 'hi' there", ShellType::GitBash) {
            Ok(plan) => {
                assert!(plan.program.to_ascii_lowercase().ends_with("bash.exe"), "{}", plan.program);
                assert!(plan.arg_line.starts_with("-c '"), "{}", plan.arg_line);
            }
            Err(error) => assert!(error.to_string().contains("git_bash"), "{error}"),
        }
        // An unknown shell type is refused, and `auto` is spelled out in the schema.
        assert!(ShellType::parse("fish").is_err());
        assert_eq!(ShellType::parse(" Git_Bash ").unwrap(), ShellType::GitBash);
        assert_eq!(SHELL_TYPES, ["auto", "cmd", "pwsh", "powershell", "git_bash"]);
        assert_eq!(raw_cmd_line("echo a"), r#"/D /S /C "echo a""#);
    }
}
