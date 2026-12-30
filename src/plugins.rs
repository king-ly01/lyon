//! Trusted plugin lifecycle manager with SHA-256 lockfile (`plugins.lock.json`),
//! Git commit pinning, pre-load integrity enforcement, and safe uninstall.
use crate::Result;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginLockEntry {
    pub name: String,
    pub version: String,
    pub source: String,
    pub commit: String,
    pub sha256: String,
    pub installed_ms: u64,
    pub enabled: bool,
    pub skills: usize,
    pub mcp: bool,
    pub hooks: bool,
    pub agents: usize,
}

#[derive(Clone, Debug, Default)]
pub struct PluginLockfile {
    pub schema_version: u32,
    pub plugins: BTreeMap<String, PluginLockEntry>,
}

pub fn plugins_root() -> Result<PathBuf> {
    Ok(crate::platform::config_root()?.join("plugins"))
}

/// Discovery may be skipped without a user profile. Mutations must propagate
/// plugins_root errors instead of falling back to the current workspace.
pub fn discover<T: Default>(load: impl FnOnce(&Path) -> T) -> T {
    plugins_root().map(|root| load(&root)).unwrap_or_default()
}

/// Strictly loads `plugins.lock.json`, returning an error if the file exists but is corrupt.
pub fn load_lockfile_strict(root: &Path) -> Result<PluginLockfile> {
    let path = root.join("plugins.lock.json");
    if !path.try_exists()? && fs::symlink_metadata(&path).is_err() {
        return Ok(PluginLockfile {
            schema_version: 1,
            plugins: BTreeMap::new(),
        });
    }
    let raw = read_plugin_text(&path)?;
    let val: Value = serde_json::from_str(&raw)
        .map_err(|e| format!("corrupt plugins.lock.json (refusing to overwrite): {e}"))?;
    let schema_version = val
        .get("schema_version")
        .and_then(Value::as_u64)
        .unwrap_or(1) as u32;
    let mut plugins = BTreeMap::new();
    if let Some(obj) = val.get("plugins").and_then(Value::as_object) {
        for (k, v) in obj {
            let entry = PluginLockEntry {
                name: v
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or(k)
                    .to_string(),
                version: v
                    .get("version")
                    .and_then(Value::as_str)
                    .unwrap_or("0.1.0")
                    .to_string(),
                source: v
                    .get("source")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                commit: v
                    .get("commit")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                sha256: v
                    .get("sha256")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                installed_ms: v
                    .get("installed_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                enabled: v.get("enabled").and_then(Value::as_bool).unwrap_or(true),
                skills: v.get("skills").and_then(Value::as_u64).unwrap_or(0) as usize,
                mcp: v.get("mcp").and_then(Value::as_bool).unwrap_or(false),
                hooks: v.get("hooks").and_then(Value::as_bool).unwrap_or(false),
                agents: v.get("agents").and_then(Value::as_u64).unwrap_or(0) as usize,
            };
            plugins.insert(k.clone(), entry);
        }
    }
    Ok(PluginLockfile {
        schema_version,
        plugins,
    })
}

pub fn load_lockfile(root: &Path) -> PluginLockfile {
    load_lockfile_strict(root).unwrap_or_else(|_| PluginLockfile {
        schema_version: 1,
        plugins: BTreeMap::new(),
    })
}

pub fn save_lockfile(root: &Path, lf: &PluginLockfile) -> Result<()> {
    fs::create_dir_all(root)?;
    let mut map = Map::new();
    for (k, e) in &lf.plugins {
        map.insert(
            k.clone(),
            json!({
                "name": e.name,
                "version": e.version,
                "source": e.source,
                "commit": e.commit,
                "sha256": e.sha256,
                "installed_ms": e.installed_ms,
                "enabled": e.enabled,
                "skills": e.skills,
                "mcp": e.mcp,
                "hooks": e.hooks,
                "agents": e.agents,
            }),
        );
    }
    let payload = json!({
        "schema_version": if lf.schema_version == 0 { 1 } else { lf.schema_version },
        "plugins": map,
    });
    let path = root.join("plugins.lock.json");
    crate::platform::atomic_config(&std::path::absolute(path)?, &serde_json::to_vec_pretty(&payload)?)
}

fn is_git_source(source: &str) -> bool {
    source.starts_with("https://")
        || source.starts_with("http://")
        || source.starts_with("git@")
        || source.starts_with("ssh://")
        || source.ends_with(".git")
}

fn validate_plugin_name(raw: &str) -> Result<String> {
    let name = raw.trim();
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains("..")
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
    {
        return Err(format!("invalid plugin name: {raw}").into());
    }
    Ok(name.to_string())
}

fn derive_plugin_name(raw: &str) -> Result<String> {
    let seg = raw
        .trim()
        .trim_end_matches(".git")
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .trim();
    validate_plugin_name(seg)
}

fn read_plugin_text(path: &Path) -> Result<String> {
    let mut data = String::new();
    crate::platform::open_absolute(&std::path::absolute(path)?)?.take(2_097_153).read_to_string(&mut data)?;
    if data.len() > 2_097_152 { return Err("plugin metadata too large".into()); }
    Ok(data)
}

fn read_manifest(dir: &Path) -> (Option<String>, Option<String>) {
    let Ok(raw) = read_plugin_text(&dir.join("plugin.json")) else {
        return (None, None);
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return (None, None);
    };
    let name = val
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let version = val
        .get("version")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    (name, version)
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {

    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        if entry.file_type()?.is_symlink() { return Err("plugin contains a symbolic link".into()); }
        if name == ".git" {
            continue;
        }
        let from = entry.path();
        let to = dst.join(&name);
        let ft = entry.file_type()?;
        if ft.is_dir() {
            fs::create_dir(&to)?;
            copy_dir_recursive(&from, &to)?;
        } else if ft.is_file() {
            fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

fn collect_files(root: &Path, cur: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    let mut entries: Vec<_> = fs::read_dir(cur)?.collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        if entry.file_type()?.is_symlink() { return Err("plugin contains a symbolic link".into()); }
        if entry.file_name() == ".git" {
            continue;
        }
        let path = entry.path();
        let ft = entry.file_type()?;
        if ft.is_dir() {
            collect_files(root, &path, out)?;
        } else if ft.is_file()
            && let Ok(rel) = path.strip_prefix(root) {
                out.push(rel.to_path_buf());
            }
    }
    Ok(())
}

pub fn hash_dir(dir: &Path) -> Result<String> {
    crate::platform::open_absolute_dir(&std::path::absolute(dir)?)?;
    let mut files = Vec::new();
    collect_files(dir, dir, &mut files)?;
    files.sort();
    let mut hasher = Sha256::new();
    for rel in files {
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        hasher.update(rel_str.as_bytes());
        hasher.update([0u8]);
        let mut file = crate::platform::open_absolute(&std::path::absolute(dir.join(&rel))?)?;
        std::io::copy(&mut file, &mut hasher)?;
        hasher.update([0xffu8]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Ok(hex)
}

fn count_components(dir: &Path) -> (usize, bool, bool, usize) {
    let skills = fs::read_dir(dir.join("skills"))
        .ok()
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter(|e| e.path().join("SKILL.md").is_file())
                .count()
        })
        .unwrap_or(0);
    let mcp = dir.join("mcp.json").is_file();
    let hooks = dir.join("hooks.json").is_file();
    let agents = fs::read_dir(dir.join("agents"))
        .ok()
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter(|e| {
                    e.path()
                        .extension()
                        .and_then(|s| s.to_str())
                        .is_some_and(|ext| ext == "md" || ext == "toml")
                })
                .count()
        })
        .unwrap_or(0);
    (skills, mcp, hooks, agents)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn git_command(program: &str) -> Command {
    let mut cmd = Command::new(program);
    cmd.env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        cmd.env("PATH", path);
    }
    if let Ok(home) = crate::platform::config_root() {
        cmd.env("HOME", home);
    }
    cmd.env("GIT_CONFIG_NOSYSTEM", "1");
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    cmd.env("GIT_ASKPASS", "");
    cmd.env("SSH_ASKPASS", "");
    cmd.env("GIT_SSH_COMMAND", "false");
    cmd
}

/// Explicit network-policy gate for remote Git sources. Read-only workspace or
/// `LYON_SHELL_NETWORK=deny` refuses plugin clones/updates; invalid settings fail closed.
pub fn check_plugin_network_policy(policy: &str) -> Result<()> {
    match policy {
        "allow" | "default" => Ok(()),
        "deny" => Err("插件远程 Git 操作已被网络策略拒绝（LYON_SHELL_NETWORK=deny）".into()),
        _ => Err("插件远程 Git 操作被拒绝：LYON_SHELL_NETWORK 配置无效".into()),
    }
}

fn sanitize_git_failure(source: &str, status: Option<i32>) -> String {
    let _ = source;
    format!("git clone failed (exit {}); source/credentials omitted", status.unwrap_or(-1))
}

fn git_head_commit(dir: &Path) -> String {
    git_command("git")
        .args(["-C"])
        .arg(dir)
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

pub fn install_from_source(root: &Path, source: &str) -> Result<PluginLockEntry> {
    let source = source.trim();
    if source.is_empty() {
        return Err("plugin source cannot be empty".into());
    }
    fs::create_dir_all(root)?;
    let _lock = crate::platform::open_absolute_dir(&std::path::absolute(root)?)?.lock()?;
    let mut lf = load_lockfile_strict(root)?;
    let staging = root.join(format!(".staging-{}", now_ms()));
    let (src_dir, cleanup_staging, commit) = if is_git_source(source) {
        check_plugin_network_policy(crate::sandbox::SandboxPolicy::network_policy())?;
        fs::create_dir(&staging)?;
        let out = git_command("git")
            .args(["clone", "--depth", "1", "--", source])
            .arg(&staging)
            .output()?;
        if !out.status.success() {
            let _ = fs::remove_dir_all(&staging);
            return Err(sanitize_git_failure(source, out.status.code()).into());
        }
        let commit = git_head_commit(&staging);
        (staging.clone(), true, commit)
    } else {
        let path = PathBuf::from(source);
        if !path.is_dir() {
            return Err(format!("plugin source directory not found: {source}").into());
        }
        let commit = git_head_commit(&path);
        (path, false, commit)
    };

    crate::platform::open_absolute_dir(&std::path::absolute(&src_dir)?)?;
    if std::path::absolute(root)?.canonicalize()?.starts_with(src_dir.canonicalize()?) {
        return Err("plugin source contains installation root".into());
    }
    let (manifest_name, manifest_version) = read_manifest(&src_dir);
    let name = match manifest_name.as_deref() { Some(n) => validate_plugin_name(n)?, None => derive_plugin_name(source)? };
    let version = manifest_version.unwrap_or_else(|| "0.1.0".to_string());

    // Atomic stage-and-swap so failed updates never corrupt the existing installation.
    let next_dir = root.join(format!(".next-{name}-{}", now_ms()));
    fs::create_dir(&next_dir)?;
    let copy_res = copy_dir_recursive(&src_dir, &next_dir);
    if cleanup_staging {
        let _ = fs::remove_dir_all(&staging);
    }
    if let Err(e) = copy_res {
        let _ = fs::remove_dir_all(&next_dir);
        return Err(e);
    }

    let sha256 = hash_dir(&next_dir)?;
    let (skills, mcp, hooks, agents) = count_components(&next_dir);
    let dest = root.join(&name);
    let backup = root.join(format!(".backup-{name}-{}", now_ms()));
    let had_dest = dest.exists();
    if had_dest {
        fs::rename(&dest, &backup)?;
    }
    if let Err(e) = fs::rename(&next_dir, &dest) {
        if had_dest {
            let _ = fs::rename(&backup, &dest);
        }
        let _ = fs::remove_dir_all(&next_dir);
        return Err(e.into());
    }

    let entry = PluginLockEntry {
        name: name.clone(),
        version,
        source: source.to_string(),
        commit,
        sha256,
        installed_ms: now_ms(),
        enabled: true,
        skills,
        mcp,
        hooks,
        agents,
    };
    lf.plugins.insert(name, entry.clone());
    if let Err(e) = save_lockfile(root, &lf) {
        let _ = fs::remove_dir_all(&dest);
        if had_dest {
            let _ = fs::rename(&backup, &dest);
        }
        return Err(e);
    }
    if had_dest {
        let _ = fs::remove_dir_all(&backup);
    }
    Ok(entry)
}

pub fn update_plugin(root: &Path, name: &str) -> Result<PluginLockEntry> {
    let safe = validate_plugin_name(name)?;
    let lf = load_lockfile_strict(root)?;
    let Some(existing) = lf.plugins.get(&safe) else {
        return Err(format!("plugin not installed: {name}").into());
    };
    let source = existing.source.clone();
    install_from_source(root, &source)
}

/// Strictly validates `name` and lockfile membership BEFORE removing any directory.
pub fn remove_plugin(root: &Path, name: &str) -> Result<bool> {
    let safe = validate_plugin_name(name)?;
    if !root.try_exists()? { return Ok(false); }
    let _lock = crate::platform::open_absolute_dir(&std::path::absolute(root)?)?.lock()?;
    let mut lf = load_lockfile_strict(root)?;
    if !lf.plugins.contains_key(&safe) {
        return Ok(false);
    }
    lf.plugins.remove(&safe);
    let dest = root.join(&safe);
    let backup = root.join(format!(".removing-{safe}-{}", now_ms()));
    let moved = dest.exists();
    if moved {
        fs::rename(&dest, &backup)?;
    }
    if let Err(e) = save_lockfile(root, &lf) {
        if moved {
            let _ = fs::rename(&backup, &dest);
        }
        return Err(e);
    }
    if moved {
        fs::remove_dir_all(&backup)?;
    }
    Ok(true)
}

pub fn verify_lockfile(root: &Path) -> Result<Vec<(String, bool, String)>> {
    let lf = load_lockfile_strict(root)?;
    let mut results = Vec::new();
    for (name, entry) in &lf.plugins {
        let dir = root.join(name);
        if !dir.is_dir() {
            results.push((name.clone(), false, "directory missing".to_string()));
            continue;
        }
        let actual = hash_dir(&dir)?;
        if actual == entry.sha256 {
            results.push((
                name.clone(),
                true,
                format!("ok ({})", &actual[..12.min(actual.len())]),
            ));
        } else {
            results.push((
                name.clone(),
                false,
                format!(
                    "sha256 mismatch (expected {}, got {})",
                    &entry.sha256[..12.min(entry.sha256.len())],
                    &actual[..12.min(actual.len())]
                ),
            ));
        }
    }
    Ok(results)
}

/// Returns only enabled plugin directories whose on-disk SHA-256 matches `plugins.lock.json`.
/// Tampered or missing plugins are refused at load time.
pub fn verified_plugin_dirs(root: &Path) -> Vec<PathBuf> {
    let Ok(lf) = load_lockfile_strict(root) else {
        return Vec::new();
    };
    let mut dirs = Vec::new();
    for (name, entry) in lf.plugins {
        if !entry.enabled || entry.sha256.is_empty() {
            continue;
        }
        if validate_plugin_name(&name).is_err() {
            continue;
        }
        let dir = root.join(&name);
        if !dir.is_dir() {
            continue;
        }
        if let Ok(actual) = hash_dir(&dir)
            && actual == entry.sha256 {
                dirs.push(dir);
            }
    }
    dirs
}

pub fn installed_skill_dirs(root: &Path) -> Vec<PathBuf> {
    verified_plugin_dirs(root)
        .into_iter()
        .map(|d| d.join("skills"))
        .filter(|d| crate::platform::open_absolute_dir(d).is_ok())
        .collect()
}

pub fn installed_agent_dirs(root: &Path) -> Vec<PathBuf> {
    verified_plugin_dirs(root)
        .into_iter()
        .map(|d| d.join("agents"))
        .filter(|d| crate::platform::open_absolute_dir(d).is_ok())
        .collect()
}

pub fn installed_hook_files(root: &Path) -> Vec<PathBuf> {
    verified_plugin_dirs(root)
        .into_iter()
        .map(|d| d.join("hooks.json"))
        .filter(|f| crate::platform::open_config(f).is_ok_and(|v| v.is_some()))
        .collect()
}

pub fn installed_mcp_files(root: &Path) -> Vec<PathBuf> {
    verified_plugin_dirs(root)
        .into_iter()
        .map(|d| d.join("mcp.json"))
        .filter(|f| crate::platform::open_config(f).is_ok_and(|v| v.is_some()))
        .collect()
}

pub fn format_list(root: &Path) -> String {
    let lf = load_lockfile(root);
    if lf.plugins.is_empty() {
        return String::new();
    }
    let mut out = format!("已安装插件（{} 个 · SHA-256 锁定）：\n", lf.plugins.len());
    for e in lf.plugins.values() {
        let short_hash = &e.sha256[..12.min(e.sha256.len())];
        let commit_part = if e.commit.is_empty() {
            String::new()
        } else {
            format!(" @{}", &e.commit[..8.min(e.commit.len())])
        };
        out.push_str(&format!(
            "- {} v{}{commit_part} [sha256:{}] · skills:{} mcp:{} hooks:{} agents:{}\n",
            e.name,
            e.version,
            short_hash,
            e.skills,
            if e.mcp { "yes" } else { "no" },
            if e.hooks { "yes" } else { "no" },
            e.agents
        ));
    }
    out.trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_verify_update_and_remove_plugin_with_lockfile() -> Result<()> {
        let base = std::env::temp_dir().join(format!("lyon-plugin-test-{}", now_ms()));
        let src = base.join("src-demo");
        let root = base.join("plugins");
        fs::create_dir_all(src.join("skills").join("hello"))?;
        fs::write(
            src.join("plugin.json"),
            r#"{"name":"demo-pack","version":"1.2.3"}"#,
        )?;
        fs::write(
            src.join("skills").join("hello").join("SKILL.md"),
            "# Hello Skill\n",
        )?;
        fs::write(src.join("mcp.json"), r#"{"servers":{}}"#)?;

        let entry = install_from_source(&root, &src.to_string_lossy())?;
        assert_eq!(entry.name, "demo-pack");
        assert_eq!(entry.version, "1.2.3");
        #[cfg(unix)]
        {
            let injected = root.join("demo-pack/hooks.json");
            std::os::unix::fs::symlink(src.join("mcp.json"), &injected)?;
            assert!(verified_plugin_dirs(&root).is_empty());
            assert!(installed_hook_files(&root).is_empty());
            assert!(verify_lockfile(&root).is_err());
            fs::remove_file(injected)?;
            let bad = src.join("link");
            std::os::unix::fs::symlink(src.join("mcp.json"), &bad)?;
            assert!(update_plugin(&root, "demo-pack").is_err());
            assert_eq!(load_lockfile_strict(&root)?.plugins["demo-pack"], entry);
            assert_eq!(installed_mcp_files(&root).len(), 1);
            fs::remove_file(bad)?;
        }
        assert_eq!(entry.skills, 1);
        assert!(entry.mcp);
        assert_eq!(installed_skill_dirs(&root).len(), 1);

        let checks = verify_lockfile(&root)?;
        assert_eq!(checks.len(), 1);
        assert!(checks[0].1);

        // Tamper detection AND pre-load refusal!
        fs::write(root.join("demo-pack").join("mcp.json"), r#"{"tampered":true}"#)?;
        let tampered = verify_lockfile(&root)?;
        assert!(!tampered[0].1);
        assert!(
            installed_skill_dirs(&root).is_empty(),
            "tampered plugin must be refused at load time"
        );

        // Reject unsafe uninstall names and non-locked directories
        assert!(remove_plugin(&root, "../escape").is_err());
        fs::create_dir_all(root.join("untracked"))?;
        assert!(!remove_plugin(&root, "untracked")?);
        assert!(root.join("untracked").is_dir());

        // Update restores clean hash and re-enables skill discovery
        let updated = update_plugin(&root, "demo-pack")?;
        assert_eq!(updated.sha256, entry.sha256);
        assert_eq!(installed_skill_dirs(&root).len(), 1);

        // Remove cleans directory and lockfile
        assert!(remove_plugin(&root, "demo-pack")?);
        assert!(load_lockfile(&root).plugins.is_empty());
        let _ = fs::remove_dir_all(&base);
        Ok(())
    }
}

#[cfg(test)]
#[test]
fn root_fails_closed_without_absolute_profile() {
    const KEY: &str = "LYON_TEST_ROOT_CASE";
    if let Ok(case) = std::env::var(KEY) {
        if case == "absolute" {
            assert_eq!(plugins_root().unwrap(), std::env::current_dir().unwrap().join("lyon-rust/plugins"));
        } else {
            assert!(plugins_root().is_err());
            assert!(!discover::<bool>(|_| panic!("must not discover plugins")));
            assert!(crate::mcp::read(Path::new(".lyon/plugins/mcp.json")).is_err());
            assert!(crate::telemetry::load_or_create_install_id(Path::new("relative")).is_none());
        }
        return;
    }
    for case in ["missing", "relative", "relative-home", "absolute"] {
        let mut child = Command::new(std::env::current_exe().unwrap());
        child.args(["--exact", "plugins::root_fails_closed_without_absolute_profile"])
            .env_remove("HOME").env_remove("XDG_CONFIG_HOME").env_remove("APPDATA").env(KEY, case);
        let key = if cfg!(windows) { "APPDATA" } else { "XDG_CONFIG_HOME" };
        match case {
            "absolute" => { child.env(key, std::env::current_dir().unwrap()); }
            "relative" => { child.env(key, "repo"); }
            "relative-home" => { child.env("HOME", "repo"); }
            _ => {}
        }
        let result = child.output().unwrap();
        assert!(result.status.success() && String::from_utf8_lossy(&result.stdout).contains("1 passed"), "{case}: {result:?}");
    }
}


/// Validates an out-of-proc JSON-RPC 2.0 plugin lockfile against `lyon-contracts`.
pub fn verify_rpc_lockfile(
    lockfile: &lyon_contracts::plugins::PluginLockfile,
) -> std::result::Result<(), lyon_core::plugin_runtime::PluginError> {
    lyon_core::plugin_runtime::verify_lockfile(lockfile)
}

/// Verifies SHA-256 lock integrity (TOCTOU-hardened) and spawns an out-of-proc JSON-RPC plugin.
pub async fn spawn_verified_rpc_plugin(
    entry: &lyon_contracts::plugins::PluginLockEntry,
    entrypoint: &Path,
    cmd_args: &[String],
    timeout_ms: u32,
) -> std::result::Result<lyon_core::plugin_runtime::OutOfProcPluginHost, lyon_core::plugin_runtime::PluginError> {
    lyon_core::plugin_runtime::OutOfProcPluginHost::spawn_verified(entry, entrypoint, cmd_args, timeout_ms).await
}

/// Looks up a verified out-of-proc RPC plugin entry by name inside a contract lockfile.
pub fn rpc_lock_entry<'a>(
    lockfile: &'a lyon_contracts::plugins::PluginLockfile,
    name: &str,
) -> Option<&'a lyon_contracts::plugins::PluginLockEntry> {
    lockfile.plugins.iter().find(|e| e.name == name)
}

/// Real verified RPC plugin invocation: lockfile validation -> SHA-256 lock verify + spawn ->
/// `tools/call` -> graceful shutdown. Every failure is fail-closed before/inside the child.
pub async fn invoke_verified_rpc_tool(
    lockfile: &lyon_contracts::plugins::PluginLockfile,
    plugin: &str,
    entrypoint: &Path,
    cmd_args: &[String],
    tool: &str,
    arguments: Value,
    timeout_ms: u32,
) -> std::result::Result<lyon_contracts::plugins::PluginToolInvoke, lyon_core::plugin_runtime::PluginError>
{
    verify_rpc_lockfile(lockfile)?;
    let entry = rpc_lock_entry(lockfile, plugin).ok_or_else(|| {
        lyon_core::plugin_runtime::PluginError::Lock(lyon_contracts::validate::Violation::new(
            "plugin_not_locked",
            format!("rpc plugin `{plugin}` is not present in the verified lockfile"),
        ))
    })?;
    let host = spawn_verified_rpc_plugin(entry, entrypoint, cmd_args, timeout_ms).await?;
    let request_id = format!("lyon-{}-{}", entry.name, now_ms());
    let invoked = host
        .invoke_tool(&request_id, tool, arguments, None, timeout_ms)
        .await;
    let closed = host.shutdown().await;
    let invoke = invoked?;
    closed?;
    Ok(invoke)
}

/// Synchronous plugin-execution surface: verifies the lockfile, invokes one tool inside a real
/// out-of-proc RPC plugin child process, and renders a compact result summary.
pub fn run_rpc_plugin_tool(
    lockfile_path: &Path,
    plugin: &str,
    entrypoint: &Path,
    tool: &str,
    arguments: Value,
    timeout_ms: u32,
) -> std::result::Result<String, String> {
    let raw = fs::read(lockfile_path)
        .map_err(|e| format!("cannot read rpc lockfile {}: {e}", lockfile_path.display()))?;
    let lockfile: lyon_contracts::plugins::PluginLockfile =
        serde_json::from_slice(&raw).map_err(|e| format!("invalid rpc lockfile: {e}"))?;
    verify_rpc_lockfile(&lockfile).map_err(|e| e.to_string())?;
    let cmd_args = vec![entrypoint.to_string_lossy().into_owned()];
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("runtime init failed: {e}"))?;
    let invoke = rt
        .block_on(invoke_verified_rpc_tool(
            &lockfile, plugin, entrypoint, &cmd_args, tool, arguments, timeout_ms,
        ))
        .map_err(|e| e.to_string())?;
    if invoke.ok == Some(false) {
        return Err(format!(
            "rpc plugin `{plugin}` tool `{tool}` failed: {}",
            invoke.error.clone().unwrap_or_else(|| "unknown error".into())
        ));
    }
    Ok(format!(
        "RPC 插件 `{plugin}` 工具 `{tool}` 执行完成 (request_id={}): {}",
        invoke.request_id,
        invoke
            .result
            .unwrap_or(Value::Null)
            .to_string()
            .chars()
            .take(400)
            .collect::<String>()
    ))
}

#[cfg(test)]
mod rpc_plugin_tests {
    use super::*;

    const ECHO_PLUGIN: &str = r#"#!/usr/bin/env python3
import json, sys
for line in sys.stdin:
    line = line.strip()
    if not line: continue
    m = json.loads(line)
    method, rid = m.get("method"), m.get("id")
    if method == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{
            "protocol_version":1,"plugin_pid":1,"host_pid":m["params"]["host_pid"],
            "manifest":{"name":"lyon-rpc-test","version":"1.0.0","runtime":"jsonrpc_stdio",
                "capabilities":[{"kind":"register_tool","tool_name":"echo_tool","tool_description":"echo"}]}
        }}), flush=True)
    elif method == "tools/call":
        p = m["params"]
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{
            "request_id":p["request_id"],"tool_name":p["tool_name"],"arguments":p["arguments"],
            "ok":True,"result":{"echo":p["arguments"]}
        }}), flush=True)
    elif method == "shutdown":
        break
"#;

    #[test]
    fn verified_rpc_plugin_invocation_is_real_and_fails_closed() {
        let dir = std::env::temp_dir().join(format!("lyon_rpc_plugin_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let script = dir.join("echo_plugin.py");
        fs::write(&script, ECHO_PLUGIN).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let entry = lyon_core::plugin_runtime::pin_entry(
            "lyon-rpc-test",
            "1.0.0",
            &"b".repeat(40),
            lyon_contracts::plugins::PluginRuntime::JsonrpcStdio,
            &[],
            &script,
        )
        .unwrap();
        let lock_path = dir.join("rpc_plugins.lock.json");
        let lock = lyon_contracts::plugins::PluginLockfile {
            lockfile_version: 1,
            plugins: vec![entry.clone()],
        };
        fs::write(&lock_path, serde_json::to_vec(&lock).unwrap()).unwrap();
        verify_rpc_lockfile(&lock).unwrap();

        // Real verified spawn + JSON-RPC tools/call round-trip.
        let out = run_rpc_plugin_tool(
            &lock_path,
            "lyon-rpc-test",
            &script,
            "echo_tool",
            json!({ "msg": "hello-rpc" }),
            5_000,
        )
        .unwrap();
        assert!(out.contains("执行完成") && out.contains("hello-rpc"), "{out}");

        // Tampered SHA-256 in the lockfile fails closed BEFORE any spawn.
        let mut tampered = lock.clone();
        tampered.plugins[0].sha256 = "0".repeat(64);
        let err = run_rpc_plugin_tool(
            &dir.join("tampered.lock.json"),
            "lyon-rpc-test",
            &script,
            "echo_tool",
            json!({}),
            5_000,
        )
        .unwrap_err();
        assert!(
            err.contains("cannot read rpc lockfile"),
            "expected missing-lockfile error, got {err}"
        );
        fs::write(dir.join("tampered.lock.json"), serde_json::to_vec(&tampered).unwrap()).unwrap();
        let err = run_rpc_plugin_tool(
            &dir.join("tampered.lock.json"),
            "lyon-rpc-test",
            &script,
            "echo_tool",
            json!({}),
            5_000,
        )
        .unwrap_err();
        assert!(err.to_lowercase().contains("sha256 mismatch"), "{err}");
        assert!(
            run_rpc_plugin_tool(
                &lock_path,
                "absent-plugin",
                &script,
                "echo_tool",
                json!({}),
                5_000
            )
            .unwrap_err()
            .contains("not present"),
            "unknown plugin name must fail closed"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod network_policy_tests {
    use super::*;

    #[test]
    fn remote_plugin_git_checks_network_policy_and_sanitizes_failure() {
        assert!(check_plugin_network_policy("deny").is_err());
        assert!(check_plugin_network_policy("invalid").is_err());
        assert!(check_plugin_network_policy("allow").is_ok());
        assert!(check_plugin_network_policy("default").is_ok());
        let err = sanitize_git_failure("https://user:canary-secret@example.test/repo.git", Some(128));
        assert!(err.contains("exit 128"));
        assert!(!err.contains("canary-secret"));
        assert!(!err.contains("example.test"));
    }
}
