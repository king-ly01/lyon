//! Plugin lifecycle manager with SHA-256 lockfile (`plugins.lock.json`) and component discovery.
use crate::Result;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginLockEntry {
    pub name: String,
    pub version: String,
    pub source: String,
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

pub fn plugins_root() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.trim().is_empty() {
            return PathBuf::from(xdg).join("lyon-rust").join("plugins");
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.trim().is_empty() {
            return PathBuf::from(home)
                .join(".config")
                .join("lyon-rust")
                .join("plugins");
        }
    }
    PathBuf::from(".lyon").join("plugins")
}

pub fn load_lockfile(root: &Path) -> PluginLockfile {
    let path = root.join("plugins.lock.json");
    let Ok(raw) = fs::read_to_string(&path) else {
        return PluginLockfile {
            schema_version: 1,
            plugins: BTreeMap::new(),
        };
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return PluginLockfile {
            schema_version: 1,
            plugins: BTreeMap::new(),
        };
    };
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
    PluginLockfile {
        schema_version,
        plugins,
    }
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
    let tmp = root.join("plugins.lock.json.tmp");
    fs::write(&tmp, serde_json::to_string_pretty(&payload)?)?;
    fs::rename(&tmp, &path)?;
    Ok(())
}

fn is_git_source(source: &str) -> bool {
    source.starts_with("https://")
        || source.starts_with("http://")
        || source.starts_with("git@")
        || source.starts_with("ssh://")
        || source.ends_with(".git")
}

fn sanitize_name(raw: &str) -> Result<String> {
    let name = raw
        .trim()
        .trim_end_matches(".git")
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .trim();
    if name.is_empty()
        || name == "."
        || name == ".."
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
    {
        return Err(format!("invalid plugin name: {raw}").into());
    }
    Ok(name.to_string())
}

fn read_manifest(dir: &Path) -> (Option<String>, Option<String>) {
    let Ok(raw) = fs::read_to_string(dir.join("plugin.json")) else {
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
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == ".git" {
            continue;
        }
        let from = entry.path();
        let to = dst.join(&name);
        let ft = entry.file_type()?;
        if ft.is_dir() {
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
        if entry.file_name() == ".git" {
            continue;
        }
        let path = entry.path();
        let ft = entry.file_type()?;
        if ft.is_dir() {
            collect_files(root, &path, out)?;
        } else if ft.is_file() {
            if let Ok(rel) = path.strip_prefix(root) {
                out.push(rel.to_path_buf());
            }
        }
    }
    Ok(())
}

pub fn hash_dir(dir: &Path) -> Result<String> {
    let mut files = Vec::new();
    collect_files(dir, dir, &mut files)?;
    files.sort();
    let mut hasher = Sha256::new();
    for rel in files {
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        hasher.update(rel_str.as_bytes());
        hasher.update([0u8]);
        let data = fs::read(dir.join(&rel))?;
        hasher.update(&data);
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

pub fn install_from_source(root: &Path, source: &str) -> Result<PluginLockEntry> {
    let source = source.trim();
    if source.is_empty() {
        return Err("plugin source cannot be empty".into());
    }
    fs::create_dir_all(root)?;
    let staging = root.join(format!(".staging-{}", now_ms()));
    let (src_dir, cleanup_staging) = if is_git_source(source) {
        let out = Command::new("git")
            .args(["clone", "--depth", "1", source])
            .arg(&staging)
            .output()?;
        if !out.status.success() {
            let _ = fs::remove_dir_all(&staging);
            return Err(format!(
                "git clone failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )
            .into());
        }
        (staging.clone(), true)
    } else {
        let path = PathBuf::from(source);
        if !path.is_dir() {
            return Err(format!("plugin source directory not found: {source}").into());
        }
        (path, false)
    };

    let (manifest_name, manifest_version) = read_manifest(&src_dir);
    let name = sanitize_name(manifest_name.as_deref().unwrap_or(source))?;
    let version = manifest_version.unwrap_or_else(|| "0.1.0".to_string());
    let dest = root.join(&name);
    if dest.exists() {
        fs::remove_dir_all(&dest)?;
    }
    let copy_res = copy_dir_recursive(&src_dir, &dest);
    if cleanup_staging {
        let _ = fs::remove_dir_all(&staging);
    }
    copy_res?;

    let sha256 = hash_dir(&dest)?;
    let (skills, mcp, hooks, agents) = count_components(&dest);
    let entry = PluginLockEntry {
        name: name.clone(),
        version,
        source: source.to_string(),
        sha256,
        installed_ms: now_ms(),
        enabled: true,
        skills,
        mcp,
        hooks,
        agents,
    };
    let mut lf = load_lockfile(root);
    lf.plugins.insert(name, entry.clone());
    save_lockfile(root, &lf)?;
    Ok(entry)
}

pub fn update_plugin(root: &Path, name: &str) -> Result<PluginLockEntry> {
    let lf = load_lockfile(root);
    let Some(existing) = lf.plugins.get(name.trim()) else {
        return Err(format!("plugin not installed: {name}").into());
    };
    let source = existing.source.clone();
    install_from_source(root, &source)
}

pub fn remove_plugin(root: &Path, name: &str) -> Result<bool> {
    let name = name.trim();
    let mut lf = load_lockfile(root);
    let existed = lf.plugins.remove(name).is_some();
    let dest = root.join(name);
    if dest.exists() {
        fs::remove_dir_all(&dest)?;
    }
    if existed {
        save_lockfile(root, &lf)?;
    }
    Ok(existed)
}

pub fn verify_lockfile(root: &Path) -> Result<Vec<(String, bool, String)>> {
    let lf = load_lockfile(root);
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

pub fn installed_skill_dirs(root: &Path) -> Vec<PathBuf> {
    let lf = load_lockfile(root);
    let mut dirs = Vec::new();
    for (name, entry) in lf.plugins {
        if !entry.enabled {
            continue;
        }
        let skills = root.join(&name).join("skills");
        if skills.is_dir() {
            dirs.push(skills);
        }
    }
    dirs
}

pub fn format_list(root: &Path) -> String {
    let lf = load_lockfile(root);
    if lf.plugins.is_empty() {
        return String::new();
    }
    let mut out = format!("已安装插件（{} 个 · SHA-256 锁定）：\n", lf.plugins.len());
    for e in lf.plugins.values() {
        let short_hash = &e.sha256[..12.min(e.sha256.len())];
        out.push_str(&format!(
            "- {} v{} [sha256:{}] · skills:{} mcp:{} hooks:{} agents:{}\n",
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
        assert_eq!(entry.skills, 1);
        assert!(entry.mcp);
        assert_eq!(installed_skill_dirs(&root).len(), 1);

        let checks = verify_lockfile(&root)?;
        assert_eq!(checks.len(), 1);
        assert!(checks[0].1);

        // Tamper detection
        fs::write(root.join("demo-pack").join("mcp.json"), r#"{"tampered":true}"#)?;
        let tampered = verify_lockfile(&root)?;
        assert!(!tampered[0].1);

        // Update restores clean hash
        let updated = update_plugin(&root, "demo-pack")?;
        assert_eq!(updated.sha256, entry.sha256);
        assert!(verify_lockfile(&root)?[0].1);

        // Remove cleans directory and lockfile
        assert!(remove_plugin(&root, "demo-pack")?);
        assert!(load_lockfile(&root).plugins.is_empty());
        let _ = fs::remove_dir_all(&base);
        Ok(())
    }
}
