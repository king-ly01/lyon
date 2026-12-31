/// The `shell_type` a shell call may request. `Auto` picks the platform shell; on Unix
/// every variant runs through the one POSIX shell the host was built for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShellType {
    Auto,
    Cmd,
    Pwsh,
    PowerShell,
    GitBash,
}

/// The `shell_type` values the shell tool's schema advertises, in schema order.
pub const SHELL_TYPES: [&str; 5] = ["auto", "cmd", "pwsh", "powershell", "git_bash"];

impl ShellType {
    /// An absent or blank value is `auto`, so older callers keep their behaviour.
    pub fn parse(text: &str) -> crate::Result<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Ok(Self::Auto),
            "cmd" => Ok(Self::Cmd),
            "pwsh" => Ok(Self::Pwsh),
            "powershell" => Ok(Self::PowerShell),
            "git_bash" => Ok(Self::GitBash),
            other => Err(format!(
                "shell_type must be one of {} (got {other})",
                SHELL_TYPES.join(", ")
            )
            .into()),
        }
    }
}
