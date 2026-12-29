//! `/live` — the fail-closed launcher for the `lyon-live-panel` sidecar (W1B-1b).
//!
//! Nothing is executed until every layer passes, in this order:
//!   1. owner UID + mode (`0700`/`0755`; `0777`/`0775`, symlinks and set-id bits are refused)
//!   2. Ed25519 detached signature over the exact manifest bytes (`<manifest>.sig`)
//!   3. SHA-256 (and size, when stated) of the binary bytes equals the signed manifest
//!   4. OS code-signing / trust hook (`LYON_LIVE_TRUST_HOOK`, else `codesign` on macOS)

use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use ring::signature::{ED25519, UnparsedPublicKey};
#[cfg(test)]
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde_json::Value;
use sha2::{Digest, Sha256};

pub(crate) const USAGE: &str = "用法：/live [--mode auto_act|copilot_guide] [--hide-mode auto|minimize|withdraw|none] \
[--sidecar 路径] [--manifest 路径] [--pubkey HEX] [-- 面板参数…]";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum LiveMode {
    #[default]
    AutoAct,
    CopilotGuide,
}

impl LiveMode {
    fn parse(text: &str) -> Result<Self, String> {
        match text {
            "auto_act" => Ok(Self::AutoAct),
            "copilot_guide" => Ok(Self::CopilotGuide),
            other => Err(format!("--mode {other:?} 未知（auto_act | copilot_guide）")),
        }
    }

    fn as_arg(self) -> &'static str {
        match self {
            Self::AutoAct => "auto_act",
            Self::CopilotGuide => "copilot_guide",
        }
    }
}

/// `--hide-mode`: the four canonical `lyon-live-panel` values; the three legacy aliases the
/// Go host still accepts (`hotkey`/`tray`/`never`) are canonicalised into these on parse.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum HideMode {
    Auto,
    Minimize,
    Withdraw,
    #[default]
    None,
}

impl HideMode {
    /// Seven accepted spellings, canonicalised exactly like the Go host (`hotkey` → `auto`,
    /// `tray` → `minimize`, `never` → `none`); anything else, including other casing, fails closed.
    fn parse(text: &str) -> Result<Self, String> {
        match text {
            "auto" | "hotkey" => Ok(Self::Auto),
            "minimize" | "tray" => Ok(Self::Minimize),
            "withdraw" => Ok(Self::Withdraw),
            "none" | "never" => Ok(Self::None),
            other => Err(format!("--hide-mode {other:?} 未知（auto | minimize | withdraw | none）")),
        }
    }

    /// Always the canonical spelling — a legacy alias never reaches `lyon-live-panel` verbatim.
    fn as_arg(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Minimize => "minimize",
            Self::Withdraw => "withdraw",
            Self::None => "none",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct LiveOptions {
    pub mode: LiveMode,
    pub hide: HideMode,
    pub sidecar: Option<PathBuf>,
    pub manifest: Option<PathBuf>,
    pub pubkey: Option<String>,
    pub trust_hook: Option<String>,
    pub args: Vec<String>,
}

pub(crate) fn parse_options(line: &str) -> Result<LiveOptions, String> {
    let mut opts = LiveOptions {
        trust_hook: std::env::var("LYON_LIVE_TRUST_HOOK").ok().filter(|h| !h.trim().is_empty()),
        ..Default::default()
    };
    let mut words = line.split_whitespace();
    while let Some(word) = words.next() {
        let (flag, inline) = word.split_once('=').map_or((word, None), |(f, v)| (f, Some(v)));
        let value = |words: &mut std::str::SplitWhitespace<'_>| -> Result<String, String> {
            match inline {
                Some(v) => Ok(v.to_owned()),
                None => words.next().map(str::to_owned).ok_or_else(|| format!("{USAGE}\n{flag} 需要一个值")),
            }
        };
        match flag {
            "--mode" => opts.mode = LiveMode::parse(&value(&mut words)?).map_err(|e| format!("{USAGE}\n{e}"))?,
            "--hide-mode" => opts.hide = HideMode::parse(&value(&mut words)?).map_err(|e| format!("{USAGE}\n{e}"))?,
            "--sidecar" => opts.sidecar = Some(PathBuf::from(value(&mut words)?)),
            "--manifest" => opts.manifest = Some(PathBuf::from(value(&mut words)?)),
            "--pubkey" => opts.pubkey = Some(value(&mut words)?),
            "--" => {
                opts.args.extend(words.map(str::to_owned));
                break;
            }
            other => return Err(format!("{USAGE}\n未知参数 {other:?}")),
        }
    }
    Ok(opts)
}

/// The sidecar after all four layers passed — the only value that may reach `exec()`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Verified {
    pub binary: PathBuf,
    pub version: String,
}

pub(crate) struct Manifest {
    binary: String,
    version: String,
    sha256: [u8; 32],
    size: u64,
}

pub(crate) fn sidecar_paths(opts: &LiveOptions) -> Result<(PathBuf, PathBuf), String> {
    let bin = opts
        .sidecar
        .clone()
        .or_else(|| std::env::var_os("LYON_LIVE_SIDECAR").map(PathBuf::from))
        .or_else(|| std::env::current_exe().ok().and_then(|exe| exe.parent().map(|d| d.join("lyon-live-panel"))))
        .ok_or("找不到 lyon-live-panel：请用 --sidecar 指定路径")?;
    let manifest = opts
        .manifest
        .clone()
        .or_else(|| std::env::var_os("LYON_LIVE_MANIFEST").map(PathBuf::from))
        .unwrap_or_else(|| manifest_default(&bin));
    Ok((bin, manifest))
}

fn manifest_default(bin: &Path) -> PathBuf {
    let name = bin.file_name().and_then(OsStr::to_str).unwrap_or("lyon-live-panel");
    bin.with_file_name(format!("{name}.manifest.json"))
}

fn signature_path(manifest: &Path) -> PathBuf {
    PathBuf::from(format!("{}.sig", manifest.display()))
}

fn effective_uid() -> u32 {
    #[cfg(unix)]
    {
        // SAFETY: `geteuid` has no preconditions.
        unsafe { libc::geteuid() }
    }
    #[cfg(not(unix))]
    {
        u32::MAX
    }
}

/// Layer 1 — a regular, non-symlink file owned by `euid`, without set-id/sticky bits, not
/// group- or world-writable (`0777`/`0775` are refused) and readable (and executable for the
/// binary). Unsupported platforms fail closed.
pub(crate) fn check_permissions(path: &Path, euid: u32, executable: bool) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let md = fs::symlink_metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let ft = md.file_type();
        if ft.is_symlink() {
            return Err(format!("{}: 拒绝符号链接", path.display()));
        }
        if !ft.is_file() {
            return Err(format!("{}: 不是普通文件", path.display()));
        }
        if md.uid() != euid {
            return Err(format!("{}: 属主 uid {} != {euid}", path.display(), md.uid()));
        }
        let mode = md.permissions().mode();
        if mode & 0o7000 != 0 {
            return Err(format!("{}: 拒绝 set-id/sticky 位（{:04o}）", path.display(), mode & 0o7777));
        }
        if mode & 0o022 != 0 {
            return Err(format!("{}: 拒绝组/他人可写权限 {:04o}", path.display(), mode & 0o777));
        }
        if mode & 0o400 == 0 || (executable && mode & 0o100 == 0) {
            return Err(format!("{}: 属主无法{}（{:04o}）", path.display(), if executable { "执行" } else { "读取" }, mode & 0o777));
        }
        Ok(())
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // Windows has no POSIX mode bits, so Layer 1 verifies kind, attributes and
        // readability: a reparse point (symlink/junction), a directory or a file the
        // panel could not be spawned from is refused exactly like its Unix counterpart.
        const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        const SPAWNABLE: [&str; 4] = ["exe", "com", "bat", "cmd"];
        let _ = euid;
        let md = fs::symlink_metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let attrs = md.file_attributes();
        if attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0 || md.file_type().is_symlink() {
            return Err(format!("{}: 拒绝符号链接/重解析点（reparse point）", path.display()));
        }
        if attrs & FILE_ATTRIBUTE_DIRECTORY != 0 || !md.is_file() {
            return Err(format!("{}: 不是普通文件", path.display()));
        }
        if executable
            && !path
                .extension()
                .and_then(OsStr::to_str)
                .is_some_and(|ext| SPAWNABLE.iter().any(|ok| ext.eq_ignore_ascii_case(ok)))
        {
            return Err(format!("{}: 不是可执行镜像（需 .exe/.com/.bat/.cmd）", path.display()));
        }
        let _ = fs::File::open(path).map_err(|e| format!("{}: 无法读取（{e}）", path.display()))?;
        Ok(())
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (path, euid, executable);
        Err("此平台不支持 sidecar 校验（fail-closed）".into())
    }
}

fn hex_decode(text: &str) -> Option<Vec<u8>> {
    let text = text.trim();
    if text.len() % 2 != 0 {
        return None;
    }
    (0..text.len() / 2).map(|i| u8::from_str_radix(&text[2 * i..2 * i + 2], 16).ok()).collect()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn decode_pubkey(text: &str) -> Result<[u8; 32], String> {
    hex_decode(text)
        .and_then(|key| key.try_into().ok())
        .ok_or_else(|| "公钥应为 64 位十六进制（Ed25519）".to_owned())
}

fn decode_signature(raw: &[u8]) -> Result<[u8; 64], String> {
    let bytes = match raw.len() {
        64 => raw.to_vec(),
        128 => String::from_utf8(raw.to_vec()).ok().and_then(|s| hex_decode(&s)).ok_or("签名应为 64 字节或 128 位十六进制")?,
        n => return Err(format!("签名应为 64 字节或 128 位十六进制，实际 {n} 字节")),
    };
    bytes.try_into().map_err(|_| "签名长度错误".to_owned())
}

fn parse_manifest(bytes: &[u8]) -> Result<Manifest, String> {
    let value: Value = serde_json::from_slice(bytes).map_err(|e| format!("manifest: {e}"))?;
    let obj = value.as_object().ok_or("manifest: 不是对象")?;
    if obj.get("schema").and_then(Value::as_u64) != Some(1) {
        return Err("manifest: schema 必须为 1".into());
    }
    let text = |key: &str| {
        obj.get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| format!("manifest: 缺少 {key}"))
    };
    let binary = text("binary")?;
    if binary.contains(['/', '\\']) || binary.starts_with('.') {
        return Err("manifest: binary 必须是纯文件名".into());
    }
    let sha256 = hex_decode(&text("sha256")?)
        .and_then(|d| <[u8; 32]>::try_from(d).ok())
        .ok_or("manifest: sha256 应为 64 位十六进制")?;
    Ok(Manifest { binary, version: text("version")?, sha256, size: obj.get("size").and_then(Value::as_u64).unwrap_or(0) })
}

/// Layer 2 — parse the manifest and verify the detached Ed25519 signature over its exact bytes.
pub(crate) fn verify_manifest(manifest: &Path, pubkey_hex: &str) -> Result<Manifest, String> {
    let bytes = fs::read(manifest).map_err(|e| format!("{}: {e}", manifest.display()))?;
    let sig_path = signature_path(manifest);
    let sig = decode_signature(&fs::read(&sig_path).map_err(|e| format!("{}: {e}", sig_path.display()))?)?;
    UnparsedPublicKey::new(&ED25519, decode_pubkey(pubkey_hex)?)
        .verify(&bytes, &sig)
        .map_err(|_| format!("{}: Ed25519 签名不匹配", sig_path.display()))?;
    parse_manifest(&bytes)
}

/// Layer 3 — SHA-256 (and size, when the manifest states one) of the on-disk binary.
pub(crate) fn check_digest(binary: &Path, manifest: &Manifest) -> Result<(), String> {
    let bytes = fs::read(binary).map_err(|e| format!("{}: {e}", binary.display()))?;
    if bytes.is_empty() {
        return Err(format!("{}: 拒绝空 sidecar", binary.display()));
    }
    let digest: [u8; 32] = Sha256::digest(&bytes).into();
    if digest != manifest.sha256 || (manifest.size != 0 && bytes.len() as u64 != manifest.size) {
        return Err(format!(
            "{}: sha256 mismatch（实际 {} · manifest {}）",
            binary.display(),
            hex(&digest),
            hex(&manifest.sha256)
        ));
    }
    Ok(())
}

/// Layer 4 — the OS trust anchor: a configured hook (exit 0 = trusted), else `codesign
/// --verify --strict` on macOS; anything else fails closed.
pub(crate) fn check_trust(binary: &Path, hook: Option<&str>) -> Result<(), String> {
    if let Some(hook) = hook.map(str::trim).filter(|h| !h.is_empty()) {
        let mut words = hook.split_whitespace();
        let program = words.next().ok_or("trust hook: 空命令")?;
        let out = Command::new(program)
            .args(words)
            .arg(binary)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("trust hook {program:?}: {e}"))?;
        return if out.status.success() {
            Ok(())
        } else {
            Err(format!("trust hook {program:?} 拒绝了 sidecar（{exit}）", exit = out.status))
        };
    }
    #[cfg(target_os = "macos")]
    {
        let out = Command::new("codesign")
            .args(["--verify", "--strict"])
            .arg(binary)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("codesign: {e}"))?;
        return if out.status.success() { Ok(()) } else { Err("codesign 拒绝了 sidecar".to_owned()) };
    }
    #[cfg(not(target_os = "macos"))]
    Err(format!("{}: 未配置信任锚——请设置 LYON_LIVE_TRUST_HOOK 校验命令（fail-closed）", binary.display()))
}

fn build_command(binary: &Path, opts: &LiveOptions) -> Command {
    let mut cmd = Command::new(binary);
    cmd.arg("--mode").arg(opts.mode.as_arg()).arg("--hide-mode").arg(opts.hide.as_arg()).args(&opts.args);
    cmd
}

/// Runs the four layers in order and builds the command. Any failure returns before anything
/// is spawned; `launch` is the only path that reaches `exec()`.
pub(crate) fn prepare(opts: &LiveOptions) -> Result<(Verified, Command), String> {
    let (binary, manifest) = sidecar_paths(opts)?;
    let euid = effective_uid();
    check_permissions(&binary, euid, true)?;
    check_permissions(&manifest, euid, false)?;
    let pubkey = opts
        .pubkey
        .clone()
        .or_else(|| std::env::var("LYON_LIVE_PUBKEY").ok())
        .filter(|key| !key.trim().is_empty())
        .ok_or("缺少签名公钥：请用 --pubkey 或设置 LYON_LIVE_PUBKEY（fail-closed）")?;
    let manifest = verify_manifest(&manifest, &pubkey)?;
    if binary.file_name().and_then(OsStr::to_str) != Some(manifest.binary.as_str()) {
        return Err(format!("{}: manifest 指向的 binary 是 {:?}", binary.display(), manifest.binary));
    }
    check_digest(&binary, &manifest)?;
    check_trust(&binary, opts.trust_hook.as_deref())?;
    let verified = Verified { binary: binary.clone(), version: manifest.version };
    Ok((verified, build_command(&binary, opts)))
}

/// Hands the verified command to `exec`; on any failed layer `exec` is never called.
pub(crate) fn launch(opts: &LiveOptions, exec: impl FnOnce(&mut Command) -> io::Result<u32>) -> Result<Verified, String> {
    let (verified, mut cmd) = prepare(opts)?;
    exec(&mut cmd).map_err(|e| format!("{}: {e}", verified.binary.display()))?;
    Ok(verified)
}

/// `/live` entry point: verifies, then starts the panel detached so the TUI keeps running.
pub(crate) fn run(arg: &str) -> Result<String, String> {
    let opts = parse_options(arg)?;
    let verified = launch(&opts, spawn_panel)?;
    Ok(format!(
        "lyon-live-panel {} 已启动（{} · mode={} · hide-mode={}）",
        verified.version,
        verified.binary.display(),
        opts.mode.as_arg(),
        opts.hide.as_arg()
    ))
}

/// How long the launcher watches a fresh panel for an immediate, silent death.
const STARTUP_PROBE: Duration = Duration::from_millis(150);

/// Spawns the verified panel detached with a piped `stderr`, reports a panel that dies
/// during the startup probe together with its diagnostics, and only then hands `stderr`
/// to a background drainer so the pipe never blocks the panel.
fn spawn_panel(cmd: &mut Command) -> io::Result<u32> {
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn()?;
    let pid = child.id();
    let mut waited = Duration::ZERO;
    let step = Duration::from_millis(15);
    let exited = loop {
        match child.try_wait()? {
            Some(status) => break Some(status),
            None if waited >= STARTUP_PROBE => break None,
            None => {
                std::thread::sleep(step);
                waited += step;
            }
        }
    };
    if let Some(status) = exited {
        let mut text = String::new();
        if let Some(mut stderr) = child.stderr.take() {
            let _ = stderr.read_to_string(&mut text);
        }
        let detail = match text.trim() {
            "" => "无 stderr 输出".to_owned(),
            trimmed => trimmed.to_owned(),
        };
        return Err(io::Error::other(format!("启动握手失败：lyon-live-panel 立即退出（{status}）：{detail}")));
    }
    if let Some(stderr) = child.stderr.take() {
        std::thread::spawn(move || drain_stderr(stderr, pid));
    }
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(pid)
}

/// Drains the panel's `stderr` into a capped log file so the pipe never fills and a
/// later failure still leaves diagnostics behind.
fn drain_stderr(mut stderr: std::process::ChildStderr, pid: u32) {
    use std::io::Write;
    const LOG_CAP: u64 = 256 * 1024;
    let path = std::env::temp_dir().join(format!("lyon-live-panel-{pid}.log"));
    let mut log = fs::File::create(&path).ok();
    let mut written = 0u64;
    let mut buf = [0u8; 4096];
    loop {
        let n = match stderr.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        if written + n as u64 > LOG_CAP {
            log = None;
            continue;
        }
        if let Some(file) = log.as_mut() {
            written += n as u64;
            let _ = file.write_all(&buf[..n]);
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use ring::rand::SystemRandom;
    use std::os::unix::fs::PermissionsExt;

    struct Fixture {
        dir: PathBuf,
        bin: PathBuf,
        manifest: PathBuf,
        pubkey: String,
    }

    impl Fixture {
        /// A correctly signed sidecar (`0755` binary, `0600` manifest + detached `.sig`).
        fn new(tag: &str) -> Self {
            Self::with_script(tag, "#!/bin/sh\necho live-panel\n")
        }

        fn with_script(tag: &str, script: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "lyon-live-{tag}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or_default()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            let bin = dir.join("lyon-live-panel");
            fs::write(&bin, script).unwrap();
            set_mode(&bin, 0o755);
            let rng = SystemRandom::new();
            let pair = Ed25519KeyPair::from_pkcs8(Ed25519KeyPair::generate_pkcs8(&rng).unwrap().as_ref()).unwrap();
            let pubkey = hex(pair.public_key().as_ref());
            let digest: [u8; 32] = Sha256::digest(fs::read(&bin).unwrap()).into();
            let manifest = manifest_default(&bin);
            fs::write(
                &manifest,
                format!(
                    "{{\"schema\":1,\"binary\":\"lyon-live-panel\",\"version\":\"0.1.0\",\"sha256\":\"{}\",\"size\":{}}}",
                    hex(&digest),
                    fs::metadata(&bin).unwrap().len()
                ),
            )
            .unwrap();
            set_mode(&manifest, 0o600);
            fs::write(signature_path(&manifest), pair.sign(&fs::read(&manifest).unwrap())).unwrap();
            Self { dir, bin, manifest, pubkey }
        }

        fn opts(&self) -> LiveOptions {
            LiveOptions {
                sidecar: Some(self.bin.clone()),
                manifest: Some(self.manifest.clone()),
                pubkey: Some(self.pubkey.clone()),
                trust_hook: Some("true".into()),
                ..Default::default()
            }
        }

        fn chmod(&self, mode: u32) {
            set_mode(&self.bin, mode);
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn set_mode(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    fn never_exec() -> impl FnOnce(&mut Command) -> io::Result<u32> {
        |_cmd: &mut Command| -> io::Result<u32> { panic!("exec() must never run for an untrusted sidecar") }
    }

    #[test]
    fn trusted_sidecar_passes_all_four_layers_before_launch() {
        let f = Fixture::new("ok");
        f.chmod(0o755);
        let mut execs = 0;
        let verified = launch(&f.opts(), |cmd| {
            execs += 1;
            let args: Vec<_> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
            assert_eq!(args, ["--mode", "auto_act", "--hide-mode", "none"]);
            Ok(7)
        })
        .unwrap();
        assert_eq!((execs, verified.version.as_str(), verified.binary.as_path()), (1, "0.1.0", f.bin.as_path()));
        // A legacy alias reaches the panel canonicalised (`hotkey` → `auto`), never verbatim.
        let opts = LiveOptions { hide: HideMode::parse("hotkey").unwrap(), ..f.opts() };
        launch(&opts, |cmd| {
            let args: Vec<_> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
            assert_eq!(args, ["--mode", "auto_act", "--hide-mode", "auto"]);
            Ok(0)
        })
        .unwrap();
        f.chmod(0o700);
        assert!(launch(&f.opts(), |_| Ok(0)).is_ok(), "0700 is allowed");
        // Environment overrides feed the same four layers.
        let mut opts = f.opts();
        opts.sidecar = None;
        opts.manifest = None;
        assert!(launch(&opts, |_| Ok(0)).is_err(), "no sidecar path -> fail closed");
    }

    #[test]
    fn tampered_sidecar_is_rejected_before_exec() {
        let f = Fixture::new("tamper");
        f.chmod(0o755);
        let mut bytes = fs::read(&f.bin).unwrap();
        bytes.extend_from_slice(b"# evil\n");
        fs::write(&f.bin, bytes).unwrap();
        set_mode(&f.bin, 0o755);
        let err = launch(&f.opts(), never_exec()).unwrap_err();
        assert!(err.contains("sha256 mismatch"), "{err}");
        // Re-signing the digest of a tampered manifest without the key fails at layer 2.
        fs::write(&f.manifest, fs::read_to_string(&f.manifest).unwrap().replace("0.1.0", "9.9.9")).unwrap();
        set_mode(&f.manifest, 0o600);
        let err = launch(&f.opts(), never_exec()).unwrap_err();
        assert!(err.contains("签名"), "{err}");
        // A manifest naming another binary, a wrong key and a missing key all fail closed.
        let err = launch(&LiveOptions { pubkey: Some("00".repeat(32)), ..f.opts() }, never_exec()).unwrap_err();
        assert!(err.contains("签名"), "{err}");
        let err = launch(&LiveOptions { pubkey: Some("zz".repeat(32)), ..f.opts() }, never_exec()).unwrap_err();
        assert!(err.contains("公钥"), "{err}");
        let err = launch(&LiveOptions { pubkey: Some(" ".into()), ..f.opts() }, never_exec()).unwrap_err();
        assert!(err.contains("LYON_LIVE_PUBKEY"), "{err}");
        let err = launch(&LiveOptions { manifest: Some(f.dir.join("missing.json")), ..f.opts() }, never_exec()).unwrap_err();
        assert!(err.contains("missing.json"), "{err}");
    }

    #[test]
    fn world_or_group_writable_sidecar_is_rejected_before_exec() {
        let f = Fixture::new("perm");
        for mode in [0o777u32, 0o775, 0o757, 0o727, 0o4755, 0o1777] {
            f.chmod(mode);
            let err = launch(&f.opts(), never_exec()).unwrap_err();
            assert!(err.contains("可写") || err.contains("set-id"), "mode {mode:o}: {err}");
        }
        // Not executable / not readable for the owner.
        for mode in [0o644u32, 0o044] {
            f.chmod(mode);
            assert!(launch(&f.opts(), never_exec()).unwrap_err().contains("属主"), "mode {mode:o}");
        }
        // A world-writable manifest is refused just like the binary.
        f.chmod(0o755);
        set_mode(&f.manifest, 0o666);
        assert!(launch(&f.opts(), never_exec()).unwrap_err().contains("可写"));
        set_mode(&f.manifest, 0o600);
        // A symlinked sidecar (a swap target) is refused even when the target is clean.
        std::os::unix::fs::symlink(&f.bin, f.dir.join("linked-panel")).unwrap();
        let err = launch(&LiveOptions { sidecar: Some(f.dir.join("linked-panel")), ..f.opts() }, never_exec()).unwrap_err();
        assert!(err.contains("符号链接"), "{err}");
        // Another owner is refused (root-owned file in a user process).
        if effective_uid() != 0 {
            let err = check_permissions(Path::new("/etc/passwd"), effective_uid() + 1, true).unwrap_err();
            assert!(err.contains("uid"), "{err}");
        }
    }

    #[test]
    fn trust_hook_is_mandatory_and_decides_layer_four() {
        let f = Fixture::new("hook");
        f.chmod(0o755);
        let err = launch(&LiveOptions { trust_hook: None, ..f.opts() }, never_exec()).unwrap_err();
        assert!(err.contains("LYON_LIVE_TRUST_HOOK"), "{err}");
        let err = launch(&LiveOptions { trust_hook: Some("false".into()), ..f.opts() }, never_exec()).unwrap_err();
        assert!(err.contains("拒绝"), "{err}");
        let err = launch(&LiveOptions { trust_hook: Some("lyon-no-such-trust-hook-xyz".into()), ..f.opts() }, never_exec()).unwrap_err();
        assert!(err.contains("trust hook"), "{err}");
        assert!(launch(&LiveOptions { trust_hook: Some("env true".into()), ..f.opts() }, |_| Ok(0)).is_ok());
    }

    #[test]
    fn options_parse_modes_flags_and_passthrough() {
        let opts = parse_options("--mode=copilot_guide --hide-mode withdraw --sidecar /x/panel --pubkey ab -- --token t").unwrap();
        assert_eq!(opts.mode, LiveMode::CopilotGuide);
        assert_eq!(opts.hide, HideMode::Withdraw);
        assert_eq!(opts.sidecar.as_deref(), Some(Path::new("/x/panel")));
        assert_eq!(opts.pubkey.as_deref(), Some("ab"));
        assert_eq!(opts.args, ["--token", "t"]);
        for bad in [
            "--mode",
            "--mode bogus",
            "--hide-mode",
            "--hide-mode hide",
            "--hide-mode always",
            "--hide-mode HOTKEY",
            "--hide-mode=",
            "--bogus",
            "--pubkey",
        ] {
            assert!(parse_options(bad).unwrap_err().contains(USAGE), "{bad}");
        }
        assert_eq!(parse_options("").unwrap(), LiveOptions { trust_hook: parse_options("").unwrap().trust_hook, ..Default::default() });
    }

    #[test]
    fn hide_mode_matches_go_host_seven_value_contract() {
        // The four canonical values plus the three legacy aliases, canonicalised like the Go host.
        let cases = [
            ("auto", HideMode::Auto, "auto"),
            ("minimize", HideMode::Minimize, "minimize"),
            ("withdraw", HideMode::Withdraw, "withdraw"),
            ("none", HideMode::None, "none"),
            ("hotkey", HideMode::Auto, "auto"),
            ("tray", HideMode::Minimize, "minimize"),
            ("never", HideMode::None, "none"),
        ];
        for (input, mode, arg) in cases {
            assert_eq!(HideMode::parse(input), Ok(mode), "{input}");
            assert_eq!(mode.as_arg(), arg, "{input}");
            for spelling in [format!("--hide-mode={input}"), format!("--hide-mode {input}")] {
                let opts = parse_options(&spelling).unwrap();
                assert_eq!((opts.hide, opts.hide.as_arg()), (mode, arg), "{spelling}");
            }
        }
        assert_eq!((HideMode::default(), parse_options("").unwrap().hide), (HideMode::None, HideMode::None));
        // Fail closed: unknown, empty and re-cased spellings (the Go host rejects `HOTKEY` too).
        for bad in ["", "always", "minimise", "HOTKEY", "Tray", "Auto", "NONE"] {
            let err = HideMode::parse(bad).unwrap_err();
            assert!(err.contains("--hide-mode") && err.contains("auto | minimize | withdraw | none"), "{bad:?}: {err}");
            assert!(parse_options(&format!("--hide-mode={bad}")).unwrap_err().contains(USAGE), "{bad:?}");
        }
    }

    #[test]
    fn panel_that_dies_on_startup_reports_its_stderr_instead_of_succeeding() {
        let f = Fixture::with_script("dies", "#!/bin/sh\necho 'panel: missing DISPLAY' >&2\nexit 3\n");
        f.chmod(0o755);
        let err = launch(&f.opts(), spawn_panel).unwrap_err();
        assert!(err.contains("missing DISPLAY"), "stderr must reach the caller: {err}");
        assert!(err.contains("立即退出"), "{err}");
        // A panel that stays alive passes the probe, reports success and is left draining.
        let alive = Fixture::with_script("alive", "#!/bin/sh\necho 'panel: warming up' >&2\nexec sleep 30\n");
        let (_verified, mut cmd) = prepare(&alive.opts()).unwrap();
        let pid = spawn_panel(&mut cmd).unwrap();
        // SAFETY: `pid` is our own child.
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    }

    #[test]
    fn spawn_probe_surfaces_stderr_and_does_not_block_on_a_chatty_panel() {
        let mut dead = Command::new("/bin/sh");
        dead.args(["-c", "echo 'boom: refused to bind' >&2; exit 7"]);
        let err = spawn_panel(&mut dead).unwrap_err().to_string();
        assert!(err.contains("boom: refused to bind") && err.contains("启动握手失败"), "{err}");
        // A panel that keeps writing to stderr must not be stalled by a full pipe.
        let mut chatty = Command::new("/bin/sh");
        chatty.args(["-c", "head -c 200000 /dev/zero | tr '\\0' 'x' >&2; sleep 4"]);
        let pid = spawn_panel(&mut chatty).unwrap();
        assert!(pid > 0);
        // SAFETY: `pid` is our own child.
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    }
}
