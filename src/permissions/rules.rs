//! Exact, user-visible action targets. Never derive grants from a truncated tool title.
use super::{LIMIT, Level, Result, invalid, platform};
use crate::{progress, tools::Tools};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    io::Read,
    path::{Path, PathBuf},
};

const FILE: &str = "permission-rules.json";
type Rules = BTreeMap<String, Vec<String>>;

/// Resolve aliases too: an added directory can expose the global configuration directly.
pub(crate) fn protected(tools: &Tools, path: &str) -> bool {
    let Some(name) = Path::new(path).file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    let name = name
        .split(':')
        .next()
        .unwrap_or("")
        .trim_end_matches([' ', '.']);
    if ![FILE, super::FILE, "trusted.json", "auto-approve"]
        .iter()
        .any(|file| name.eq_ignore_ascii_case(file))
    {
        return false;
    }
    let mut full = tools.root_path().join(path);
    if let Some((alias, rest)) = path.strip_prefix('@').and_then(|s| s.split_once('/'))
        && let Some((_, root)) = tools.extra_dirs().into_iter().find(|(a, _)| a == alias)
    {
        full = root.join(rest);
    }
    let Some(dir) = full.parent() else {
        return false;
    };
    dir.file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|s| s.trim_end_matches([' ', '.']).eq_ignore_ascii_case(".lyon"))
        || platform::config_root().is_ok_and(|config| {
            dir == config
                || config
                    .canonicalize()
                    .is_ok_and(|c| dir == c || dir.canonicalize().is_ok_and(|d| d == c))
        })
}

pub(crate) fn path(root: Option<&Path>) -> Result<PathBuf> {
    Ok(match root {
        Some(root) => root.join(".lyon"),
        None => platform::config_root()?,
    }
    .join(FILE))
}

fn exact(action: &str, value: &str) -> Option<String> {
    if value.is_empty()
        || value.len() > 4096
        || value.contains('*')
        || progress::safe_text(value, None) != value
        || progress::safe_line(value, None).is_empty()
    {
        return None;
    }
    let value = match action {
        "command" | "background_run" => {
            // Shell arguments can carry inline credentials even without a recognizable key shape.
            if value.trim().is_empty()
                || value.replace("%T@", "").contains(['@', '?', '='])
                || value.split_whitespace().any(|s| {
                    let s = s.trim_matches(['\'', '"', ';', ')']);
                    matches!(s, "--user" | "--header" | "--auth")
                        || s.starts_with("-u")
                        || s.starts_with("-H")
                        || (s.starts_with("-p")
                            && !matches!(s, "-print" | "-printf" | "-print0" | "-path" | "-prune"))
                })
            {
                return None;
            }
            value.to_owned()
        }
        "read_file" | "write_file" | "edit_file" | "view_image" | "list_dir" => {
            let normalized = Tools::parts(value).ok()?.join("/");
            if normalized.starts_with('@') || normalized.contains('?') {
                return None;
            }
            if normalized.is_empty() {
                if action != "list_dir" {
                    return None;
                }
                ".".to_owned()
            } else {
                normalized
            }
        }
        "web_fetch" => {
            let url = crate::tools::web_url(value).ok()?;
            if url.query().is_some() || url.fragment().is_some() {
                return None;
            }
            let normalized = url.to_string();
            if normalized.len() > 4096 || progress::safe_line(&normalized, None).is_empty() {
                return None;
            }
            normalized
        }
        "mcp" => {
            let (server, tool) = value.strip_prefix("mcp__")?.split_once("__")?;
            if server.is_empty()
                || tool.is_empty()
                || !value
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
            {
                return None;
            }
            value.to_owned()
        }
        _ => return None,
    };
    Some(format!("{action}({value})"))
}

pub fn target(name: &str, args: &str) -> Option<String> {
    let data: Value = serde_json::from_str(args).ok()?;
    let data = data.as_object()?;
    match name {
        "shell" => exact("command", data.get("command")?.as_str()?),
        "background_run" => exact(name, data.get("command")?.as_str()?),
        "web_fetch" => exact(name, data.get("url")?.as_str()?),
        _ if name.starts_with("mcp__") => exact("mcp", name),
        "list_dir" if !data.contains_key("path") => exact(name, "."),
        "read_file" | "write_file" | "edit_file" | "view_image" | "list_dir" => {
            exact(name, data.get("path")?.as_str()?)
        }
        _ => None,
    }
}

pub(crate) fn parse(rule: &str) -> Result<String> {
    // Validate the digest separately: it intentionally resembles an opaque credential.
    if let Some(value) = rule.strip_prefix("mcp(").and_then(|s| s.strip_suffix(')'))
        && let Some((name, digest)) = value.split_once('@')
    {
        return bound_mcp(name, digest).ok_or_else(|| "Invalid MCP tool identity".into());
    }
    rule.strip_suffix(')')
        .and_then(|s| s.split_once('('))
        .and_then(|(action, value)| exact(action, value))
        .ok_or_else(|| {
            "Invalid or sensitive permission rule; expected an exact action(target)".into()
        })
}

pub(crate) fn bound_mcp(name: &str, digest: &str) -> Option<String> {
    exact("mcp", name)?;
    (digest.len() == 64
        && digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
    .then(|| format!("mcp({name}@{digest})"))
}

fn read(path: &Path) -> Result<Rules> {
    let Some(file) = platform::open_config(path)? else {
        return Ok(Rules::new());
    };
    let mut bytes = Vec::new();
    file.take(LIMIT as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > LIMIT {
        return Err(invalid(path, "Exceeded 64 KiB"));
    }
    let mut rules: Rules =
        serde_json::from_slice(&bytes).map_err(|_| invalid(path, "Invalid rules JSON"))?;
    for (level, entries) in &mut rules {
        Level::parse(level).ok_or_else(|| invalid(path, "Unknown rule level"))?;
        for entry in entries.iter_mut() {
            *entry =
                parse(entry).map_err(|_| invalid(path, "Invalid or sensitive permission rule"))?;
        }
        entries.sort();
        entries.dedup();
    }
    Ok(rules)
}

pub fn list(root: Option<&Path>, level: Level) -> Result<Vec<String>> {
    Ok(read(&path(root)?)?
        .remove(level.label())
        .unwrap_or_default())
}

pub fn change(
    root: Option<&Path>,
    level: Level,
    old: Option<&str>,
    new: Option<&str>,
) -> Result<()> {
    update(&path(root)?, level, old, new, false)
}

fn update(
    path: &Path,
    level: Level,
    old: Option<&str>,
    new: Option<&str>,
    always: bool,
) -> Result<()> {
    let old = old.map(parse).transpose()?;
    let new = new.map(parse).transpose()?;
    if level == Level::Allow
        && new
            .as_ref()
            .is_some_and(|s| s.starts_with("mcp(") && !s.contains('@'))
    {
        return Err("MCP allow requires a server identity; use Always at approval".into());
    }
    if old.is_none() && new.is_none() {
        return Err("Missing permission rule".into());
    }
    let _guard = platform::config_lock(path)?;
    let mut rules = read(path)?;
    if always && new.as_ref().and_then(|rule| lookup(&rules, rule)) > Some(Level::Allow) {
        return Err("A stricter global rule now applies".into());
    }
    let entries = rules.entry(level.label().to_owned()).or_default();
    if let Some(old) = old {
        let index = entries
            .iter()
            .position(|s| s == &old)
            .ok_or("Rule changed; refresh and retry")?;
        entries.remove(index);
    }
    if let Some(new) = new {
        if entries.contains(&new) {
            return if always {
                Ok(())
            } else {
                Err("Rule already exists".into())
            };
        }
        entries.push(new);
    }
    let mut bytes = serde_json::to_vec_pretty(&rules)?;
    bytes.push(b'\n');
    if bytes.len() > LIMIT {
        return Err(invalid(path, "Exceeded 64 KiB"));
    }
    platform::atomic_config(path, &bytes)
}

fn lookup(rules: &Rules, rule: &str) -> Option<Level> {
    let mcp = rule.starts_with("mcp(");
    let by_name = rule
        .strip_prefix("mcp(")
        .and_then(|s| s.split_once('@'))
        .map(|(name, _)| format!("mcp({name})"));
    [Level::Deny, Level::Ask, Level::Allow]
        .into_iter()
        .find(|level| {
            // Legacy unbound grants remain removable but never authorize a server.
            if mcp && *level == Level::Allow && by_name.is_none() {
                return false;
            }
            rules.get(level.label()).is_some_and(|entries| {
                entries
                    .iter()
                    .any(|s| s == rule || (*level != Level::Allow && Some(s) == by_name.as_ref()))
            })
        })
}

pub(crate) fn resolve(root: Option<&Path>, rule: &str) -> Result<Option<Level>> {
    let global = match path(None) {
        Ok(path) => lookup(&read(&path)?, rule),
        Err(_) => None,
    };
    let Some(root) = root else { return Ok(global) };
    let project = lookup(&read(&path(Some(root))?)?, rule);
    if project == Some(Level::Allow) && !super::trusted(root)? {
        return Ok(global);
    }
    Ok(global.max(project))
}

pub(crate) fn remember(root: Option<&Path>, rule: &str) -> Result<()> {
    if resolve(root, rule)? > Some(Level::Allow) {
        return Err("A stricter rule now applies".into());
    }
    update(&path(None)?, Level::Allow, None, Some(rule), true)
}
