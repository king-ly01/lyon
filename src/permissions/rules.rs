//! Exact, user-visible action targets. Never derive grants from a truncated tool title.
//! A `command_prefix(..)` rule extends exact rules by the words a shell command starts with.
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

/// The action of a rule covering every `shell` and `background_run` command that starts
/// with the same words.
const PREFIX: &str = "command_prefix(";
/// The most words a prefix rule names.
const WORDS: usize = 16;
/// What a plain word holds besides letters and digits: the punctuation of a program name,
/// an option or a path.
const PUNCTUATION: &[u8] = b"._+-,/:";

/// Resolve aliases too: an added directory can expose the global configuration directly.
pub(crate) fn protected(tools: &Tools, path: &str) -> bool {
    let fold = platform_fold();
    let Some(context) = PathContext::from_tools(tools, fold) else {
        return true;
    };
    let Ok(resolved) = context.resolve_target(path) else {
        return true;
    };
    let config = config_roots(cfg!(windows), fold, default_expand());
    protected_resolved(
        &resolved,
        &config,
        context.canonical_parent(&resolved).as_ref(),
    )
}

/// The global configuration directory as far as it can be trusted. A platform without one
/// has nothing to protect; one whose directory is established but cannot be normalized
/// protects every sensitive filename, since none can be shown to lie outside it.
enum ConfigRoot {
    Unavailable,
    Unresolvable,
    Keys(Vec<AbsKey>),
}

fn config_roots(windows: bool, fold: Fold, expand: PathExpander) -> ConfigRoot {
    let Ok(config) = platform::config_root() else {
        return ConfigRoot::Unavailable;
    };
    let mut candidates = vec![config.clone()];
    if let Ok(canonical) = config.canonicalize() {
        candidates.push(canonical);
    }
    let mut keys: Vec<AbsKey> = Vec::new();
    for candidate in candidates {
        #[cfg(windows)]
        let text = if windows {
            crate::sandbox::normalize_permission_root(&candidate)
                .ok()
                .map(|path| path.to_string_lossy().into_owned())
        } else {
            candidate.to_str().map(str::to_owned)
        };
        #[cfg(not(windows))]
        let text = candidate.to_str().map(str::to_owned);
        if let Some(key) = text
            .as_deref()
            .and_then(|text| path_key(text, windows, fold, expand))
            && !keys.contains(&key)
        {
            keys.push(key);
        }
    }
    if keys.is_empty() {
        ConfigRoot::Unresolvable
    } else {
        ConfigRoot::Keys(keys)
    }
}

/// The key of a trusted absolute path, in either its plain or verbatim drive spelling.
fn path_key(text: &str, windows: bool, fold: Fold, expand: PathExpander) -> Option<AbsKey> {
    let text = trusted_text(text, windows)?;
    normalize_absolute_text(&text, windows, fold, expand)
        .ok()
        .map(|resolved| resolved.key)
}

fn protected_resolved(
    resolved: &ResolvedPath,
    config: &ConfigRoot,
    canonical_parent: Option<&AbsKey>,
) -> bool {
    let Some(raw_name) = resolved.parts.last() else {
        return false;
    };
    let name = raw_name
        .split(':')
        .next()
        .unwrap_or("")
        .trim_end_matches([' ', '.']);
    // Project MCP discovery also reads this file directly at a workspace root.
    if name.eq_ignore_ascii_case(".mcp.json") { return true; }
    if ![FILE, super::FILE, "trusted.json", "auto-approve", "mcp.json", "hooks.json"]
        .iter()
        .any(|file| name.eq_ignore_ascii_case(file))
    {
        return false;
    }
    if resolved.parts.len() >= 2 {
        let parent = resolved.parts[resolved.parts.len() - 2]
            .split(':')
            .next()
            .unwrap_or("")
            .trim_end_matches([' ', '.']);
        if parent.eq_ignore_ascii_case(".lyon") {
            return true;
        }
    }
    let Some(parent) = resolved.key.parent() else {
        return false;
    };
    match config {
        ConfigRoot::Unavailable => false,
        ConfigRoot::Unresolvable => true,
        ConfigRoot::Keys(keys) => {
            keys.contains(&parent) || canonical_parent.is_some_and(|alias| keys.contains(alias))
        }
    }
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
        "command" | "background_run" | "command_prefix" => {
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
            if action != "command_prefix" {
                value.to_owned()
            } else {
                // A prefix is plain words only: nothing a shell could read as a pipe, a
                // list, a substitution, a redirect, a glob, an assignment or a quote.
                let words: Vec<&str> = value.split_whitespace().collect();
                if words.len() > WORDS || !words.iter().all(|word| plain_word(word)) {
                    return None;
                }
                words.join(" ")
            }
        }
        "read_file" | "office_create" | "write_file" | "edit_file" | "view_image" | "list_dir" => {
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

/// Whether `word` is a plain word: ASCII letters and digits plus [`PUNCTUATION`]. Quotes,
/// escapes, `$`, backticks, `|&;<>`, globs, braces, `=`, `~`, `#`, `%`, `!`, `^` and `@`,
/// tabs, newlines and every non-ASCII character lie outside it.
fn plain_word(word: &str) -> bool {
    !word.is_empty()
        && word
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || PUNCTUATION.contains(&b))
}

/// Whether `command` is nothing but plain words separated by spaces. No shell reads any
/// part of it, so the words after a prefix are arguments of the program the prefix names
/// and no other command runs.
fn plain(command: &str) -> bool {
    !command.trim_matches(' ').is_empty()
        && command
            .bytes()
            .all(|b| b == b' ' || b.is_ascii_alphanumeric() || PUNCTUATION.contains(&b))
}

/// Normalize literal quoting for restrictive rules only. Allows require the original plain text.
/// Case semantics for restrictive path comparisons. Allow rules never use folding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fold {
    Sensitive,
    Insensitive,
}

fn platform_fold() -> Fold {
    if cfg!(any(windows, target_os = "macos")) {
        Fold::Insensitive
    } else {
        Fold::Sensitive
    }
}

fn prefixes(command: &str) -> Vec<String> {
    let mut keys = Vec::new();
    let mut words = String::new();
    for part in command.split([';', '|', '&', '<', '>', '\n', '\r', '(', ')', '`']) {
        words.clear();
        for token in part.split_whitespace().skip_while(|s| s.contains('=')).take(WORDS) {
            let word = token.replace(['\'', '"', '\\', '^'], "");
            if !plain_word(&word) || words.len() + word.len() > 4096 { break; }
            if !words.is_empty() { words.push(' '); }
            words.push_str(&word);
            keys.push(format!("{PREFIX}{words})"));
        }
    }
    keys
}

fn is_assignment(token: &str) -> bool {
    token
        .split_once('=')
        .is_some_and(|(name, _)| {
            !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
        && !token.starts_with('-')
}

fn basename(token: &str) -> &str {
    token.rsplit('/').next().unwrap_or(token)
}

fn push_prefix(words: &[String], keys: &mut Vec<String>) {
    let mut line = String::new();
    for word in words.iter().take(WORDS) {
        if !plain_word(word) || line.len() + word.len() > 4096 {
            break;
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
        keys.push(format!("{PREFIX}{line})"));
    }
}

/// Splits one shell segment into literal tokens. Expansions, globs, escapes ending in
/// nothing and unbalanced quotes mark the segment ambiguous.
fn lex_segment(part: &str) -> (Vec<String>, bool) {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut started = false;
    let mut quote: Option<char> = None;
    let mut ambiguous = false;
    let mut chars = part.chars();
    while let Some(c) = chars.next() {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                } else if c == '\\' && q == '"' {
                    if let Some(next) = chars.next() {
                        current.push(next);
                    } else {
                        ambiguous = true;
                    }
                } else {
                    if matches!(c, '$' | '`') {
                        ambiguous = true;
                    }
                    current.push(c);
                }
            }
            None => match c {
                '\'' | '"' => {
                    quote = Some(c);
                    started = true;
                }
                '\\' | '^' => {
                    if let Some(next) = chars.next() {
                        current.push(next);
                    } else {
                        ambiguous = true;
                    }
                    started = true;
                }
                '$' | '`' | '~' | '*' | '?' | '[' | ']' | '{' | '}' => {
                    ambiguous = true;
                    current.push(c);
                    started = true;
                }
                c if c.is_whitespace() => {
                    if started {
                        tokens.push(std::mem::take(&mut current));
                        started = false;
                    }
                }
                _ => {
                    current.push(c);
                    started = true;
                }
            },
        }
    }
    if quote.is_some() {
        ambiguous = true;
    }
    if started {
        tokens.push(current);
    }
    (tokens, ambiguous)
}

fn restricted_prefixes(command: &str) -> (Vec<String>, bool) {
    let mut keys = Vec::new();
    let mut review = false;
    restricted_segments(command, 0, &mut keys, &mut review);
    keys.sort();
    keys.dedup();
    if keys.len() > 512 {
        keys.truncate(512);
        review = true;
    }
    (keys, review)
}

fn restricted_segments(command: &str, depth: usize, keys: &mut Vec<String>, review: &mut bool) {
    for part in command.split([';', '|', '&', '<', '>', '\n', '\r', '(', ')', '`']) {
        let (tokens, ambiguous) = lex_segment(part);
        *review |= ambiguous;
        restricted_segment(&tokens, depth, keys, review);
    }
}

fn restricted_segment(tokens: &[String], depth: usize, keys: &mut Vec<String>, review: &mut bool) {
    let Some(start) = tokens.iter().position(|token| !is_assignment(token)) else {
        return;
    };
    let mut words = tokens[start..].to_vec();
    let mut depth = depth;
    loop {
        if words.is_empty() {
            return;
        }
        push_prefix(&words, keys);
        let base = basename(&words[0]).to_owned();
        if base != words[0] {
            let mut rewritten = words.clone();
            rewritten[0] = base.clone();
            push_prefix(&rewritten, keys);
        }
        if depth >= 3 {
            if matches!(
                base.as_str(),
                "env" | "command" | "exec" | "sudo" | "sh" | "bash" | "zsh" | "dash" | "ksh" | "ash"
            ) {
                *review = true;
            }
            return;
        }
        let args = &words[1..];
        let inner = match base.as_str() {
            "env" => env_inner(args, review),
            "command" => command_inner(args, review),
            "exec" => exec_inner(args, review),
            "sudo" => sudo_inner(args, review),
            "sh" | "bash" | "zsh" | "dash" | "ksh" | "ash" => {
                if let Some(script) = shell_script(args, review) {
                    restricted_segments(&script, depth + 1, keys, review);
                }
                return;
            }
            _ => return,
        };
        match inner {
            Some(next) if !next.is_empty() => {
                words = next;
                depth += 1;
            }
            _ => return,
        }
    }
}

fn env_inner(args: &[String], review: &mut bool) -> Option<Vec<String>> {
    let mut i = 0;
    while i < args.len() {
        let opt = &args[i];
        if opt == "--" {
            i += 1;
            break;
        }
        if opt == "-u" || opt == "--unset" || opt == "-C" || opt == "--chdir" {
            i += 2;
            continue;
        }
        if opt == "-S"
            || opt == "--split-string"
            || opt.starts_with("--split-string=")
            || (opt.starts_with("-S") && opt.len() > 2)
        {
            *review = true;
            return None;
        }
        if opt.starts_with('-') && opt.len() > 1 {
            if opt.starts_with("--") {
                if opt.contains('=') {
                    i += 1;
                    continue;
                }
                *review = true;
                return None;
            }
            if opt.bytes().skip(1).all(|b| b.is_ascii_alphabetic()) {
                i += 1;
                continue;
            }
            *review = true;
            return None;
        }
        break;
    }
    while i < args.len() && is_assignment(&args[i]) {
        i += 1;
    }
    (i < args.len()).then(|| args[i..].to_vec())
}

fn command_inner(args: &[String], review: &mut bool) -> Option<Vec<String>> {
    let mut i = 0;
    while i < args.len() {
        let opt = &args[i];
        if opt == "--" {
            i += 1;
            break;
        }
        if opt.starts_with('-') && opt.len() > 1 {
            if opt == "-v" || opt == "-V" {
                return None;
            }
            if opt == "-p" {
                i += 1;
                continue;
            }
            *review = true;
            return None;
        }
        break;
    }
    (i < args.len()).then(|| args[i..].to_vec())
}

fn exec_inner(args: &[String], review: &mut bool) -> Option<Vec<String>> {
    let mut i = 0;
    while i < args.len() {
        let opt = &args[i];
        if opt == "--" {
            i += 1;
            break;
        }
        if opt.starts_with('-') && opt.len() > 1 {
            if opt == "-a" {
                i += 2;
            } else if opt == "-c" || opt == "-l" {
                i += 1;
            } else {
                *review = true;
                return None;
            }
            continue;
        }
        break;
    }
    (i < args.len()).then(|| args[i..].to_vec())
}

fn sudo_inner(args: &[String], review: &mut bool) -> Option<Vec<String>> {
    const WITH_ARG: &[&str] = &["-u", "-g", "-C", "-h", "-p", "-r", "-t", "-T", "-U", "-D", "-R"];
    let mut i = 0;
    while i < args.len() {
        let opt = &args[i];
        if opt == "--" {
            i += 1;
            break;
        }
        if !opt.starts_with('-') || opt.len() == 1 {
            break;
        }
        if WITH_ARG.contains(&opt.as_str()) {
            i += 2;
            continue;
        }
        if opt.starts_with("--") {
            if opt == "--preserve-env"
                || opt == "--set-home"
                || opt == "--non-interactive"
                || opt == "--background"
                || opt == "--stdin"
                || opt == "--askpass"
                || opt == "--login"
                || opt == "--shell"
                || opt == "--reset-timestamp"
                || opt == "--validate"
                || opt == "--version"
                || opt == "--list"
                || opt == "--edit"
                || opt.contains('=')
            {
                i += 1;
                continue;
            }
            *review = true;
            return None;
        }
        if opt.bytes().skip(1).all(|b| b"nEHkKSPbAiBlvVse".contains(&b)) {
            i += 1;
            continue;
        }
        *review = true;
        return None;
    }
    while i < args.len() && is_assignment(&args[i]) {
        i += 1;
    }
    (i < args.len()).then(|| args[i..].to_vec())
}

fn shell_script(args: &[String], review: &mut bool) -> Option<String> {
    let mut i = 0;
    while i < args.len() {
        let opt = &args[i];
        if opt == "--" {
            break;
        }
        if !opt.starts_with('-') || opt == "-" {
            break;
        }
        if opt.starts_with("--") {
            if opt == "--command" || opt.starts_with("--command=") {
                if let Some(script) = opt.strip_prefix("--command=") {
                    return Some(script.to_owned());
                }
                let Some(script) = args.get(i + 1) else {
                    *review = true;
                    return None;
                };
                return Some(script.clone());
            }
            i += 1;
            continue;
        }
        if opt[1..].contains('c') {
            let Some(script) = args.get(i + 1) else {
                *review = true;
                return None;
            };
            return Some(script.clone());
        }
        if opt == "-o" || opt == "+o" {
            i += 2;
        } else {
            i += 1;
        }
    }
    None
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
        "read_file" | "office_create" | "write_file" | "edit_file" | "view_image" | "list_dir" => {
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
            "Invalid or sensitive permission rule; expected action(target) or command_prefix(words)"
                .into()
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
        crate::platform::config_json(&bytes).ok_or_else(|| invalid(path, "Invalid rules JSON"))?;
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
    let windows_command = cfg!(windows) && (rule.starts_with(PREFIX) || rule.starts_with("command(") || rule.starts_with("background_run("));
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
                    .any(|s| s == rule || (*level != Level::Allow && (Some(s) == by_name.as_ref()
                        || (windows_command && s.eq_ignore_ascii_case(rule)))))
            })
        })
}

/// The level of one stored rule across both files: the stricter one, except that an
/// untrusted project never allows. A prefix rule reports its deny and ask here; whether it
/// allows depends on the whole command, so only [`Call::resolve`] answers that.
pub(crate) fn resolve(root: Option<&Path>, rule: &str) -> Result<Option<Level>> {
    Ok(Files::read(root)?.level(rule, false))
}

/// What one tool call matches, to decide its level.
///
/// `exact` is the rule an Always approval would store, a bound MCP identity or [`target`],
/// or `None` when the call has none. `prefixes` are the ephemeral keys stored rules may
/// match, one per leading word of a `shell` or `background_run` command ([`prefixes`]);
/// they are never written anywhere. `plain` says the whole command is bare words
/// ([`plain`]); only then may an allow prefix cover it.
///
/// One resolved path against a specific authorized root (0 = workspace, attachments
/// follow in order), so an empty key names that root instead of every root.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PathKey {
    root: usize,
    rel: String,
}
include!("rules/paths.rs");

#[cfg(test)]
#[path = "rules/tests/mod.rs"]
mod tests;
