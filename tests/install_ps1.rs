//! Regression checks for `install.ps1`: PowerShell parses the whole script before
//! executing any of it, so invalid syntax or a PATH guard that rejects ordinary
//! Windows paths disables installation for every Windows user. Real PowerShell 5.1
//! execution requires Windows; on Linux the source is checked statically and, when
//! `pwsh` is installed, the PowerShell parser also has to accept the file.
fn script() -> &'static str {
    include_str!("../install.ps1")
}

#[test]
fn ps51_parser_rejects_no_dynamic_env_syntax() {
    let text = script();
    // `$env:$off` is invalid PowerShell syntax; the beacon opt-in must use the API.
    assert!(
        !text.contains("$env:$"),
        "`$env:$name` is a PowerShell parse error and disables the whole installer"
    );
    assert!(
        text.contains("[Environment]::GetEnvironmentVariable($off)"),
        "the LYON_INSTALL_SOURCE opt-in must read the variable through GetEnvironmentVariable"
    );
    let parse_cmd = "$t=$null;$e=$null;[void][System.Management.Automation.Language.Parser]::ParseFile((Resolve-Path 'install.ps1'),[ref]$t,[ref]$e); if($e.Count){$e|ForEach-Object{$_.Message}; exit 1}";
    for shell in ["powershell.exe", "pwsh"] {
        let available = std::process::Command::new(shell)
            .args(["-NoProfile", "-Command", "[Console]::Out.Write($PSVersionTable.PSVersion.Major)"])
            .output()
            .ok()
            .filter(|output| output.status.success());
        if available.is_none() {
            continue;
        }
        let parse = std::process::Command::new(shell)
            .args(["-NoProfile", "-Command", parse_cmd])
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .output()
            .unwrap_or_else(|err| panic!("run {shell} parser: {err}"));
        assert!(
            parse.status.success(),
            "{shell} parser rejected install.ps1: {}{}",
            String::from_utf8_lossy(&parse.stdout),
            String::from_utf8_lossy(&parse.stderr)
        );
    }
}

#[test]
fn path_guard_regex_matches_real_cr_lf_and_ordinary_windows_paths() {
    let text = script();
    let pattern = r#"'[;"\r\n]'"#;
    let guard = format!("-match {pattern}");
    assert_eq!(
        text.matches(&guard).count(),
        2,
        "both PATH guards in consolidated Set-LyonPathScopes must use the single-quoted regex {pattern}"
    );
    assert!(
        !text.contains("`r`n]"),
        "single-quoted regex is passed verbatim to .NET; backtick escapes match literal letters r/n"
    );
    // The PowerShell literal `'[;"\r\n]'` reaches .NET Regex unchanged.
    let re = regex::Regex::new(r#"[;"\r\n]"#).unwrap();
    for path in [
        r"C:\Program Files\Lyon\bin",
        r"C:\Users\runneradmin\AppData\Local\Lyon\bin",
        r"C:\Program Files\nodejs\bin",
        r"C:\Users\renee\AppData\Local\Lyon\bin",
        r"C:\lyon\bin",
    ] {
        assert!(!re.is_match(path), "ordinary Windows path wrongly rejected: {path}");
    }
    for bad in [
        "C:\\bad;path",
        "C:\\bad\"path",
        "C:\\bad\rpath",
        "C:\\bad\npath",
        "C:\\bad\r\npath",
    ] {
        assert!(re.is_match(bad), "unsafe PATH entry accepted: {bad:?}");
    }
    // Both install branches (local ZIP and remote) delegate to Install-LyonStagedExe -> Set-LyonPathScopes.
    assert_eq!(
        text.matches("Install-LyonStagedExe $stage $exe $installDir $newVer").count(),
        2,
        "both install branches must delegate through Install-LyonStagedExe"
    );
    assert_eq!(
        text.matches("if ($env:LYON_NO_PATH_MODIFY -eq '1')").count(),
        1,
        "consolidated Set-LyonPathScopes must honour LYON_NO_PATH_MODIFY"
    );
    let chunk = text.split("if ($env:LYON_NO_PATH_MODIFY -eq '1')").nth(1).unwrap();
    let branch = chunk.split("return").next().unwrap();
    assert!(branch.contains("Write-Host \"Add $installDir to your PATH to run lyon.\""));
    assert!(!branch.contains("SetEnvironmentVariable"), "PATH must stay untouched: {branch}");
    assert!(!branch.contains("-match"), "no PATH validation when skipped: {branch}");
}
