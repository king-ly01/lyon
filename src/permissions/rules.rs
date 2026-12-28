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
    let Some(name) = Path::new(path).file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    let name = name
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
    let full = tool_path(tools, path);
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

fn tool_path(tools: &Tools, path: &str) -> PathBuf {
    if let Some(value) = path.strip_prefix('@') {
        let (alias, rest) = value.split_once('/').unwrap_or((value, "."));
        if let Some((_, root)) = tools.extra_dirs().into_iter().find(|(a, _)| a == alias) {
            return root.join(rest);
        }
    }
    tools.root_path().join(path)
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
/// A prefix rule is a convenience over exact rules, not isolation: it bounds what the
/// command text starts with, the sandbox and the tool class level bound what it does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Call {
    exact: Option<String>,
    prefixes: Vec<String>,
    /// Restrictive prefix candidates: normalized quoting, executable basenames,
    /// assignments and bounded literal wrapper chains. Matched against Deny/Ask only.
    restricted: Vec<String>,
    /// An execution form could not be resolved literally; a matching grant becomes Ask.
    ambiguous: bool,
    plain: bool,
    paths: Vec<String>,
    operation: &'static str,
    fold: Fold,
}

fn path_key_fold(path: &str, fold: Fold) -> Option<String> {
    let parts = Tools::parts(path).ok()?;
    let fold_part = |part: &str| -> String {
        #[cfg(windows)]
        let part = part
            .split(':')
            .next()
            .unwrap_or_default()
            .trim_end_matches([' ', '.']);
        match fold {
            Fold::Insensitive => part.to_lowercase(),
            Fold::Sensitive => part.to_owned(),
        }
    };
    Some(parts.iter().map(|part| fold_part(part)).collect::<Vec<_>>().join("/"))
}

fn below_fold(path: &str, root: &str, fold: Fold) -> bool {
    if root.is_empty() {
        return true;
    }
    match fold {
        Fold::Sensitive => {
            path == root || path.strip_prefix(root).is_some_and(|s| s.starts_with('/'))
        }
        Fold::Insensitive => {
            let path = path.to_lowercase();
            let root = root.to_lowercase();
            path == root || path.strip_prefix(&root).is_some_and(|s| s.starts_with('/'))
        }
    }
}

impl Call {
    /// What `name(args)` matches, given the exact rule the caller would store for it.
    pub fn new(name: &str, args: &str, exact: Option<String>) -> Self {
        Self::for_tools(name, args, exact, None)
    }

    pub fn for_tools(name: &str, args: &str, exact: Option<String>, tools: Option<&Tools>) -> Self {
        Self::for_tools_folded(name, args, exact, tools, platform_fold())
    }

    fn for_tools_folded(
        name: &str,
        args: &str,
        exact: Option<String>,
        tools: Option<&Tools>,
        fold: Fold,
    ) -> Self {
        let data: Value = serde_json::from_str(args).unwrap_or(Value::Null);
        let command = match name {
            "shell" | "background_run" => data["command"].as_str().unwrap_or(""),
            _ => "",
        };
        let operation = match name {
            "read_file" | "view_image" => "read",
            "office_create" | "write_file" | "edit_file" | "apply_patch" | "screenshot" => "write",
            "grep_search" => "grep",
            "find_files" => "find",
            "list_dir" => "list",
            _ => "",
        };
        let key = |path: &str| {
            if let Some(tools) = tools
                && (path.starts_with('@') || Path::new(path).is_absolute())
            {
                let target = tool_path(tools, path);
                if let Ok(relative) = target.strip_prefix(tools.root_path()) {
                    return path_key_fold(relative.to_str()?, fold);
                }
                if fold == Fold::Insensitive
                    && let (Ok(target_parts), Ok(root_parts)) = (
                        Tools::parts(target.to_str()?),
                        Tools::parts(tools.root_path().to_str()?),
                    )
                    && target_parts.len() >= root_parts.len()
                    && target_parts
                        .iter()
                        .zip(&root_parts)
                        .all(|(a, b)| a.to_lowercase() == b.to_lowercase())
                {
                    let relative = target_parts[root_parts.len()..]
                        .iter()
                        .map(|part| part.to_lowercase())
                        .collect::<Vec<_>>()
                        .join("/");
                    return path_key_fold(&relative, fold);
                }
                return path_key_fold(target.to_str()?, fold);
            }
            path_key_fold(path, fold)
        };
        let paths = match name {
            "apply_patch" => Tools::patch_targets(data["patch"].as_str().unwrap_or_default()).filter_map(key).collect(),
            "find_files" => vec![String::new()],
            _ if !operation.is_empty() => {
                let default = if name == "screenshot" { "screenshot.png" } else { "." };
                key(data["path"].as_str().unwrap_or(default)).into_iter().collect()
            }
            _ => Vec::new(),
        };
        let (restricted, ambiguous) = restricted_prefixes(command);
        Self {
            paths,
            operation,
            exact,
            prefixes: prefixes(command),
            restricted,
            ambiguous,
            plain: plain(command),
            fold,
        }
    }

    /// The strictest level among the stored rules this call matches, `Deny` before `Ask`
    /// before `Allow`, or `None` when none does. An allow prefix counts only for a plain
    /// command and never from an untrusted project; an exact rule behaves as [`resolve`].
    pub fn resolve(&self, root: Option<&Path>) -> Result<Option<Level>> {
        if self.exact.is_none()
            && self.prefixes.is_empty()
            && self.paths.is_empty()
            && self.restricted.is_empty()
            && !self.ambiguous
        {
            return Ok(None);
        }
        Ok(self.strictest(&Files::read(root)?))
    }

    fn strictest(&self, files: &Files) -> Option<Level> {
        if !self.paths.is_empty() {
            for level in [Level::Deny, Level::Ask] {
                for rules in std::iter::once(&files.global).chain(files.project.iter().map(|(rules, _)| rules)) {
                    if rules.get(level.label()).is_some_and(|entries| entries.iter().any(|entry| self.restricted_by(entry))) {
                        return Some(level);
                    }
                }
            }
        }
        let granted = self
            .exact
            .iter()
            .chain(&self.prefixes)
            .filter_map(|key| files.level(key, self.plain))
            .max();
        let restricted = self
            .restricted
            .iter()
            .filter_map(|key| files.restricted(key))
            .max();
        let level = granted.max(restricted);
        if self.ambiguous && files.has_restrictive_shell_rule() {
            Some(level.unwrap_or(Level::Ask).max(Level::Ask))
        } else {
            level
        }
    }

    fn restricted_by(&self, entry: &str) -> bool {
        let Some((kind, path)) = entry.strip_suffix(')').and_then(|s| s.split_once('(')) else { return false };
        let applies = match kind {
            "read_file" | "view_image" => matches!(self.operation, "read" | "grep"),
            "office_create" | "write_file" | "edit_file" => self.operation == "write",
            "list_dir" => matches!(self.operation, "list" | "grep" | "find"),
            _ => false,
        };
        if !applies { return false; }
        let Some(root) = path_key_fold(path, self.fold) else { return false };
        let fold = self.fold;
        self.paths.iter().any(|path| {
            below_fold(path, &root, fold)
                || (matches!(self.operation, "grep" | "find") && below_fold(&root, path, fold))
        })
    }
}

/// Both rule files, read once per decision.
struct Files {
    global: Rules,
    /// The project's rules and whether the project is trusted.
    project: Option<(Rules, bool)>,
}

impl Files {
    fn has_restrictive_shell_rule(&self) -> bool {
        let has_in = |rules: &Rules| {
            [Level::Allow, Level::Deny, Level::Ask].into_iter().any(|level| {
                rules.get(level.label()).is_some_and(|entries| {
                    entries.iter().any(|entry| {
                        entry.starts_with(PREFIX)
                            || entry.starts_with("shell(")
                    })
                })
            })
        };
        has_in(&self.global) || self.project.as_ref().is_some_and(|(rules, _)| has_in(rules))
    }

    fn read(root: Option<&Path>) -> Result<Self> {
        Ok(Self {
            global: match path(None) {
                Ok(path) => read(&path)?,
                Err(_) => Rules::new(),
            },
            project: match root {
                Some(root) => Some((read(&path(Some(root))?)?, super::trusted(root)?)),
                None => None,
            },
        })
    }

    /// Strictest Deny/Ask rule naming `key`, ignoring every Allow rule.
    fn restricted(&self, key: &str) -> Option<Level> {
        let mut level: Option<Level> = None;
        for rules in std::iter::once(&self.global).chain(self.project.iter().map(|(rules, _)| rules)) {
            for candidate in [Level::Deny, Level::Ask] {
                if rules
                    .get(candidate.label())
                    .is_some_and(|entries| entries.iter().any(|entry| entry == key))
                {
                    level = Some(level.map_or(candidate, |current: Level| current.max(candidate)));
                }
            }
        }
        level
    }

    /// The level of `key`: the stricter of both files, except that an untrusted project
    /// never allows. A prefix key allows only when `plain`.
    fn level(&self, key: &str, plain: bool) -> Option<Level> {
        let global = lookup(&self.global, key);
        let level = match &self.project {
            None => global,
            Some((project, trusted)) => {
                let local = lookup(project, key);
                if local == Some(Level::Allow) && !trusted {
                    global
                } else {
                    global.max(local)
                }
            }
        };
        match level {
            Some(Level::Allow) if !plain && key.starts_with(PREFIX) => None,
            level => level,
        }
    }
}

pub(crate) fn remember(root: Option<&Path>, rule: &str) -> Result<()> {
    if resolve(root, rule)? > Some(Level::Allow) {
        return Err("A stricter rule now applies".into());
    }
    update(&path(None)?, Level::Allow, None, Some(rule), true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct Dir(PathBuf);

    impl Dir {
        fn new(tag: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "lyon-prefix-rules-{tag}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path.canonicalize().unwrap())
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A command call whose exact rule is whatever [`target`] would store for it.
    fn call(name: &str, command: &str) -> Call {
        let args = json!({"command": command}).to_string();
        Call::new(name, &args, target(name, &args))
    }

    fn files(
        global: &[(&str, &[&str])],
        project: Option<(&[(&str, &[&str])], bool)>,
    ) -> Files {
        Files {
            global: book(global),
            project: project.map(|(rules, trusted)| (book(rules), trusted)),
        }
    }

    fn book(entries: &[(&str, &[&str])]) -> Rules {
        entries
            .iter()
            .map(|(level, rules)| {
                (
                    (*level).to_owned(),
                    rules.iter().map(|rule| (*rule).to_owned()).collect(),
                )
            })
            .collect()
    }

    fn level(
        command: &str,
        global: &[(&str, &[&str])],
        project: Option<(&[(&str, &[&str])], bool)>,
    ) -> Option<Level> {
        call("shell", command).strictest(&files(global, project))
    }

    #[test]
    fn injected_case_folding_governs_restrictions_without_broadening_grants() {
        let rules = files(
            &[
                ("deny", &["read_file(.env)", "edit_file(secrets)"]),
                ("allow", &["read_file(public)", "edit_file(open)"]),
            ],
            None,
        );
        let read = |fold, path: &str| {
            let args = json!({"path": path}).to_string();
            Call::for_tools_folded("read_file", &args, target("read_file", &args), None, fold)
                .strictest(&rules)
        };
        assert_eq!(read(Fold::Sensitive, ".ENV"), None);
        assert_eq!(read(Fold::Insensitive, ".ENV"), Some(Level::Deny));
        assert_eq!(read(Fold::Insensitive, ".env"), Some(Level::Deny));
        let write = |fold, path: &str| {
            let args = json!({"path": path}).to_string();
            Call::for_tools_folded("write_file", &args, target("write_file", &args), None, fold)
                .strictest(&rules)
        };
        assert_eq!(write(Fold::Sensitive, "SECRETS/token"), None);
        assert_eq!(write(Fold::Insensitive, "SECRETS/token"), Some(Level::Deny));
        assert_eq!(write(Fold::Insensitive, "secretsible"), None);
        // An Allow grant is not case-folded by injected comparison semantics.
        assert_eq!(read(Fold::Insensitive, "PUBLIC"), None);
        assert_eq!(read(Fold::Insensitive, "public"), Some(Level::Allow));
        assert_eq!(write(Fold::Insensitive, "OPEN"), None);
        // Absolute paths resolve beneath the workspace root with the same folding.
        let root = Dir::new("fold-abs");
        let tools = Tools::from_absolute(root.0.clone(), true, false).unwrap();
        let args = json!({"path": root.0.join("SECRETS/token")}).to_string();
        let call = Call::for_tools_folded("write_file", &args, None, Some(&tools), Fold::Insensitive);
        assert_eq!(call.strictest(&rules), Some(Level::Deny));
        let call = Call::for_tools_folded("write_file", &args, None, Some(&tools), Fold::Sensitive);
        assert_eq!(call.strictest(&rules), None);
    }

    #[test]
    fn restrictive_prefixes_cover_literal_wrappers_without_expanding_allow() {
        let rules = files(
            &[
                ("deny", &["command_prefix(rm -rf /)", "command_prefix(curl)", "command_prefix(git push)"]),
                ("ask", &["command_prefix(mysql)"]),
                ("allow", &["command_prefix(env)", "command_prefix(python3)"]),
            ],
            None,
        );
        for tool in ["shell", "background_run"] {
            let level = |command: &str| {
                let args = json!({"command": command}).to_string();
                Call::new(tool, &args, target(tool, &args)).strictest(&rules)
            };
            for denied in [
                "/bin/rm -rf /",
                "FOO=1 BAR=2 rm -rf /",
                "env FOO=1 /bin/rm -rf /",
                "env -u HOME rm -rf /",
                "sudo -u root rm -rf /",
                "command -p curl http://x",
                "exec curl http://x",
                "sh -c 'rm -rf /'",
                "bash -lc \"git push origin\"",
                "FOO=1 git push origin; echo done",
                "echo ok | /usr/bin/curl http://x",
            ] {
                assert_eq!(level(denied), Some(Level::Deny), "{tool}: {denied}");
            }
            assert_eq!(level("mysql -u root"), Some(Level::Ask));
            assert_eq!(level("env mysql -u root"), Some(Level::Ask));
            // Near-miss words and arguments do not inherit a restrictive prefix.
            assert_eq!(level("rm -rf /tmp/build"), None);
            assert_eq!(level("curly http://x"), None);
            assert_eq!(level("echo git push origin"), None);
            // An unresolved literal wrapper requires review instead of granting Allow.
            assert_eq!(level("env -S echo hi"), Some(Level::Ask));
            assert_eq!(level("env echo hi"), Some(Level::Allow));
            // Quoting keeps the conservative candidates but still cannot grant.
            assert_eq!(level("env 'FOO=1' echo hi"), None);
            assert_eq!(level("python3 -c 'print(1)'"), Some(Level::Ask));
        }
    }

    #[test]
    fn active_configuration_is_not_an_ordinary_edit() {
        let root = Dir::new("settings");
        let sub = root.0.join("nested");
        std::fs::create_dir(&sub).unwrap();
        let tools = Tools::from_absolute(root.0.clone(), true, false).unwrap().with_dir(&sub).unwrap();
        for path in [".mcp.json", ".lyon/mcp.json", ".lyon/hooks.json", "@nested/.mcp.json",
                     "@nested/.lyon/HOOKS.JSON", ".lyon/mcp.json.", ".lyon/permissions.json"] {
            assert!(protected(&tools, path), "{path}");
        }
        for path in ["docs/mcp.json", "examples/hooks.json", ".lyon/notes.md", ".mcp.json.example"] {
            assert!(!protected(&tools, path), "{path}");
        }
    }

    #[test]
    fn attached_subdirectory_keeps_workspace_restrictions() {
        let root = Dir::new("alias");
        let sub = root.0.join("nested");
        std::fs::create_dir(&sub).unwrap();
        let tools = Tools::from_absolute(root.0.clone(), true, false).unwrap().with_dir(&sub).unwrap();
        let rules = files(&[("deny", &["edit_file(nested/locked)"])], None);
        for path in [PathBuf::from("@nested/locked"), sub.join("locked")] {
            let args = json!({"path":path}).to_string();
            let call = Call::for_tools("write_file", &args, None, Some(&tools));
            assert_eq!(call.strictest(&rules), Some(Level::Deny));
        }
    }

    #[test]
    fn path_restrictions_follow_related_tools_but_grants_do_not() {
        let rules = files(&[("deny", &["read_file(private)", "edit_file(lock)"]), ("ask", &["write_file(screenshot.png)"]), ("allow", &["read_file(public)"])], None);
        let check = |name, args: Value| {
            let args = args.to_string();
            Call::new(name, &args, target(name, &args)).strictest(&rules)
        };
        assert_eq!(check("grep_search", json!({"query":"a"})), Some(Level::Deny));
        assert_eq!(check("view_image", json!({"path":"private/name.png"})), Some(Level::Deny));
        assert_eq!(check("read_file", json!({"path":"private2/name"})), None);
        assert_eq!(check("view_image", json!({"path":"public"})), None);
        assert_eq!(check("screenshot", json!({})), Some(Level::Ask));
        assert_eq!(check("apply_patch", json!({"patch":"*** Begin Patch\n*** Add File: screenshot.png\n+x\n*** Delete File: lock\n*** End Patch"})), Some(Level::Deny));
    }

    #[test]
    fn prefix_rules_are_canonical_plain_words_at_every_level() {
        assert_eq!(
            parse("command_prefix(  git   status  )").unwrap(),
            "command_prefix(git status)"
        );
        assert_eq!(
            parse("command_prefix(./tools/build.sh --release)").unwrap(),
            "command_prefix(./tools/build.sh --release)"
        );
        let words: Vec<String> = (1..=WORDS).map(|i| format!("w{i}")).collect();
        assert_eq!(
            parse(&format!("command_prefix({})", words.join(" "))).unwrap(),
            format!("command_prefix({})", words.join(" "))
        );
        let compound = [
            "command_prefix()",
            "command_prefix(   )",
            "command_prefix(git status; rm -rf /)",
            "command_prefix(git status && rm -rf /)",
            "command_prefix(git status || rm -rf /)",
            "command_prefix(git status & rm -rf /)",
            "command_prefix(git status | sh)",
            "command_prefix(git status > out.txt)",
            "command_prefix(git status >> out.txt)",
            "command_prefix(git status < in.txt)",
            "command_prefix(git status $(rm -rf /))",
            "command_prefix(git status `rm -rf /`)",
            "command_prefix(git status\nrm -rf /)",
            "command_prefix(git status\trm -rf /)",
            "command_prefix(git \"status\")",
            "command_prefix(git 'status')",
            "command_prefix(gi\\t status)",
            "command_prefix(echo $HOME)",
            "command_prefix(echo ${HOME})",
            "command_prefix(cd ~)",
            "command_prefix(rm -rf *)",
            "command_prefix(ls ?.txt)",
            "command_prefix(ls [ab].txt)",
            "command_prefix(echo {a,b})",
            "command_prefix(TOKEN=abc run)",
            "command_prefix(run --token=abc)",
            "command_prefix(git status # comment)",
            "command_prefix(git status %PATH%)",
            "command_prefix(git status !x)",
            "command_prefix(git status ^x)",
            "command_prefix(git commit -m 修复)",
            "command_prefix(curl -u me:pw host)",
            "command_prefix(curl -H auth host)",
            "command_prefix(mysql -pSecret)",
            "command_prefix(fetch 'https://x/?a=1')",
            "command_prefix(echo password)",
            &format!("command_prefix({} w17)", words.join(" ")),
        ];
        let dir = Dir::new("reject");
        let root = Some(dir.0.as_path());
        for rule in compound {
            assert!(parse(rule).is_err(), "{rule:?}");
            // The word subset holds for every list: a deny rule names plain words too.
            for level in [Level::Allow, Level::Ask, Level::Deny] {
                assert!(
                    change(root, level, None, Some(rule)).is_err(),
                    "{rule:?} {}",
                    level.label()
                );
            }
        }
        for level in [Level::Allow, Level::Ask, Level::Deny] {
            change(root, level, None, Some("command_prefix( git  status )")).unwrap();
            assert_eq!(
                list(root, level).unwrap(),
                ["command_prefix(git status)"],
                "{}",
                level.label()
            );
        }
        // `target` keeps producing exact rules only, so a stored approval never widens.
        assert_eq!(
            target("shell", &json!({"command": "git status"}).to_string()).as_deref(),
            Some("command(git status)")
        );
        assert_eq!(
            target("shell", &json!({"command": "git  status"}).to_string()).as_deref(),
            Some("command(git  status)")
        );
        assert_eq!(
            target(
                "background_run",
                &json!({"command": "git status"}).to_string()
            )
            .as_deref(),
            Some("background_run(git status)")
        );
    }

    #[test]
    fn a_call_matches_leading_words_of_shell_commands_only() {
        let git = call("shell", "git  status -sb");
        assert_eq!(git.exact.as_deref(), Some("command(git  status -sb)"));
        assert_eq!(
            git.prefixes,
            [
                "command_prefix(git)",
                "command_prefix(git status)",
                "command_prefix(git status -sb)",
            ]
        );
        assert!(git.plain);
        // A word boundary, not a text prefix: `git statusx` and `git stash` are not `git status`.
        assert_eq!(
            call("shell", "git statusx").prefixes,
            ["command_prefix(git)", "command_prefix(git statusx)"]
        );
        // Both tools share the keys; no other tool, and no empty command, has any.
        let background = call("background_run", "git status");
        assert_eq!(background.exact.as_deref(), Some("background_run(git status)"));
        assert_eq!(background.prefixes, git.prefixes[..2].to_vec());
        for (name, args) in [
            ("read_file", json!({"path": "git status"}).to_string()),
            (
                "write_file",
                json!({"path": "git status", "command": "git status"}).to_string(),
            ),
            ("manage_task", json!({"action": "git status"}).to_string()),
            ("shell", "not json".to_owned()),
            ("shell", json!({"command": ""}).to_string()),
        ] {
            let call = Call::new(name, &args, target(name, &args));
            assert!(call.prefixes.is_empty() && !call.plain, "{name} {args}");
        }
        // A sensitive command has no exact rule, yet keeps every prefix key.
        let mysql = call("shell", "mysql -pSecret dump");
        assert_eq!(mysql.exact, None);
        assert_eq!(
            mysql.prefixes,
            [
                "command_prefix(mysql)",
                "command_prefix(mysql -pSecret)",
                "command_prefix(mysql -pSecret dump)",
            ]
        );
        // A compound command is never plain, while its leading words still form keys.
        for command in [
            "git status && rm -rf /",
            "git status || rm -rf /",
            "git status; rm -rf /",
            "git status | sh",
            "git status\nrm -rf /",
            "git status $(rm -rf /)",
            "git status `rm -rf /`",
            "git status > ~/.bashrc",
            "git status 2>&1",
            "git \"status\"",
            "git status $HOME",
            "git status --porcelain=v2",
            "git status *",
            "git status #x",
            "git status %PATH%",
            "git status ~",
            "git status\t-sb",
            "git\u{a0}status",
            "git commit -m 修复",
        ] {
            let call = call("shell", command);
            assert!(!call.plain, "{command:?}");
            assert_eq!(call.prefixes[0], "command_prefix(git)", "{command:?}");
        }
        let assigned = call("shell", "GIT_PAGER=cat git status");
        assert!(!assigned.plain);
        assert!(assigned.prefixes.contains(&"command_prefix(git status)".to_owned()));
        assert!(
            call("shell", "git status && rm -rf /")
                .prefixes
                .contains(&"command_prefix(git status)".to_owned())
        );
        for command in [
            "git status -sb",
            "cargo test --lib -p lyon_rust",
            "python3 -m pytest tests/unit",
            "cd ..",
            "./tools/build.sh --release,debug",
            "curl -sSL https://example.org/install.sh",
        ] {
            assert!(call("shell", command).plain, "{command:?}");
        }
        // At most WORDS keys, taken from the leading words.
        let long: Vec<String> = (1..=WORDS + 4).map(|i| format!("w{i}")).collect();
        let keys = call("shell", &long.join(" ")).prefixes;
        assert_eq!(keys.len(), WORDS);
        assert_eq!(
            keys.last().unwrap(),
            &format!("command_prefix({})", long[..WORDS].join(" "))
        );
    }

    #[test]
    fn the_strictest_matching_rule_wins_and_an_allow_prefix_needs_a_plain_command() {
        // Deny beats ask beats allow, whichever rule kind carries each.
        assert_eq!(
            level(
                "git status",
                &[
                    ("allow", &["command(git status)"]),
                    ("deny", &["command_prefix(git status)"]),
                ],
                None
            ),
            Some(Level::Deny)
        );
        assert_eq!(
            level(
                "git status",
                &[
                    ("allow", &["command_prefix(git)"]),
                    ("ask", &["command(git status)"]),
                ],
                None
            ),
            Some(Level::Ask)
        );
        // The stricter rule wins, not the longer prefix.
        let push: [(&str, &[&str]); 2] = [
            ("allow", &["command_prefix(git)"]),
            ("deny", &["command_prefix(git push)"]),
        ];
        assert_eq!(level("git push origin main", &push, None), Some(Level::Deny));
        assert_eq!(level("git status", &push, None), Some(Level::Allow));
        assert_eq!(
            level(
                "git push origin main",
                &[
                    ("deny", &["command_prefix(git)"]),
                    ("allow", &["command_prefix(git push)"]),
                ],
                None
            ),
            Some(Level::Deny)
        );
        // A word boundary, not a text prefix.
        assert_eq!(
            level(
                "git statusx",
                &[("deny", &["command_prefix(git status)"])],
                None
            ),
            None
        );
        // A compound command drops every allow prefix and keeps every deny and ask.
        for command in [
            "echo ok && git status",
            "echo ok;g'i't status",
            "echo $(git status)",
            "GIT_PAGER=cat git status",
            "git status && rm -rf /",
            "git status | sh",
            "git status; rm -rf /",
            "git status $(rm -rf /)",
            "git status > ~/.bashrc",
            "git status\nrm -rf /",
            "git \"status\"",
        ] {
            let expected = if matches!(
                command,
                "echo $(git status)" | "git status $(rm -rf /)" | "git status > ~/.bashrc"
            ) {
                Some(Level::Ask)
            } else {
                None
            };
            assert_eq!(
                level(command, &[("allow", &["command_prefix(git status)"])], None),
                expected,
                "{command:?}"
            );
            assert_eq!(
                level(command, &[("deny", &["command_prefix(git status)"])], None),
                Some(Level::Deny),
                "{command:?}"
            );
            assert_eq!(
                level(command, &[("ask", &["command_prefix(git status)"])], None),
                Some(Level::Ask),
                "{command:?}"
            );
        }
        // A sensitive command has no exact rule and still meets its deny and ask prefixes.
        assert_eq!(
            level(
                "mysql -pSecret dump",
                &[("ask", &["command_prefix(mysql)"])],
                None
            ),
            Some(Level::Ask)
        );
        assert_eq!(
            level(
                "mysql -pSecret dump",
                &[("allow", &["command(git status)"])],
                None
            ),
            None
        );
        // An exact rule behaves as before: no plain gate on it.
        assert_eq!(
            level(
                "git status && rm -rf /",
                &[("allow", &["command(git status && rm -rf /)"])],
                None
            ),
            Some(Level::Allow)
        );
        // A project tightens without trust and loosens only with it; a global rule holds either way.
        let project: &[(&str, &[&str])] = &[("allow", &["command_prefix(git status)"])];
        let global: &[(&str, &[&str])] = &[("deny", &["command_prefix(git status)"])];
        assert_eq!(level("git status -sb", &[], Some((project, false))), None);
        assert_eq!(
            level("git status -sb", &[], Some((project, true))),
            Some(Level::Allow)
        );
        assert_eq!(
            level("git status -sb", global, Some((project, true))),
            Some(Level::Deny)
        );
        assert_eq!(
            level(
                "git status -sb",
                &[("allow", &["command_prefix(git status)"])],
                Some((global, false))
            ),
            Some(Level::Deny)
        );
        // Background runs share the keys; no other tool matches a prefix.
        let deny_git: &[(&str, &[&str])] = &[("deny", &["command_prefix(git)"])];
        assert_eq!(
            call("background_run", "git status").strictest(&files(deny_git, None)),
            Some(Level::Deny)
        );
        assert_eq!(
            Call::new(
                "write_file",
                r#"{"path":"git status"}"#,
                Some("write_file(git status)".into())
            )
            .strictest(&files(deny_git, None)),
            None
        );
    }

    #[test]
    fn rules_load_utf8_bom() {
        let dir = Dir::new("bom");
        let root = Some(dir.0.as_path());
        let file = path(root).unwrap();
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, "\u{FEFF}{\"deny\":[\"command_prefix(git push)\"]}").unwrap();
        assert_eq!(list(root, Level::Deny).unwrap(), ["command_prefix(git push)"]);
    }

    #[test]
    fn prefix_rules_round_trip_through_the_project_file_and_fail_closed() {
        let dir = Dir::new("round-trip");
        let root = Some(dir.0.as_path());
        std::thread::scope(|scope| {
            for i in 0..8 {
                scope.spawn(move || {
                    change(
                        root,
                        Level::Deny,
                        None,
                        Some(&format!("command_prefix(tool{i} run)")),
                    )
                    .unwrap()
                });
            }
        });
        change(root, Level::Deny, None, Some("command_prefix(git  push)")).unwrap();
        let listed = list(root, Level::Deny).unwrap();
        assert_eq!(listed.len(), 9);
        assert!(listed.contains(&"command_prefix(git push)".to_owned()));
        let file = dir.0.join(".lyon").join(FILE);
        assert!(std::fs::read_to_string(&file)
            .unwrap()
            .contains("\"command_prefix(git push)\""));
        // An edit replaces the stored text; a stale edit is refused.
        change(
            root,
            Level::Deny,
            Some("command_prefix(git push)"),
            Some("command_prefix(git push --force)"),
        )
        .unwrap();
        assert!(change(root, Level::Deny, Some("command_prefix(git push)"), None).is_err());
        change(
            root,
            Level::Deny,
            Some("command_prefix(git push --force)"),
            None,
        )
        .unwrap();
        assert_eq!(list(root, Level::Deny).unwrap().len(), 8);
        // Irregular spacing in a hand-edited file reads back canonical.
        std::fs::write(
            &file,
            json!({"deny": ["command_prefix(git   status)"]}).to_string(),
        )
        .unwrap();
        assert_eq!(
            list(root, Level::Deny).unwrap(),
            ["command_prefix(git status)"]
        );
        // A compound or sensitive prefix fails the whole file closed and is never overwritten.
        for broken in [
            r#"{"deny":["command_prefix(git status; rm -rf /)"]}"#,
            r#"{"allow":["command_prefix(curl -u me:pw host)"]}"#,
            r#"{"ask":["command_prefix(echo password)"]}"#,
        ] {
            std::fs::write(&file, broken).unwrap();
            assert!(list(root, Level::Deny).is_err(), "{broken}");
            assert!(
                change(root, Level::Allow, None, Some("command_prefix(git status)")).is_err(),
                "{broken}"
            );
            assert_eq!(std::fs::read_to_string(&file).unwrap(), broken);
        }
        assert!(
            change(
                root,
                Level::Deny,
                Some("command_prefix(git status)"),
                Some("command_prefix(git status | sh)")
            )
            .is_err()
        );
    }

    #[test]
    fn prefix_rules_read_both_files_and_trust_like_exact_rules() {
        // Global writes only in a child process with a private configuration root.
        let dir = Dir::new("global");
        let Some(config) = std::env::var_os("LYON_TEST_PREFIX_ROOT") else {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "permissions::rules::tests::prefix_rules_read_both_files_and_trust_like_exact_rules",
                ])
                .env("LYON_TEST_PREFIX_ROOT", &dir.0)
                .env("XDG_CONFIG_HOME", &dir.0)
                .env("APPDATA", &dir.0)
                .status()
                .unwrap();
            assert!(status.success());
            return;
        };
        assert_eq!(
            platform::config_root().unwrap(),
            PathBuf::from(config).join("lyon-rust")
        );
        let root = Some(dir.0.as_path());
        let level = |command: &str| call("shell", command).resolve(root).unwrap();

        // A project allow waits for trust; trust never waives the plain-word gate.
        change(root, Level::Allow, None, Some("command_prefix(git status)")).unwrap();
        assert_eq!(level("git status -sb"), None);
        crate::permissions::set_trust(&dir.0, true, &Default::default()).unwrap();
        assert_eq!(level("git status -sb"), Some(Level::Allow));
        for command in [
            "git status && rm -rf /",
            "git status | sh",
            "git status; rm -rf /",
            "git status\nrm -rf /",
            "git statusx",
            "git stash",
        ] {
            assert_eq!(level(command), None, "{command:?}");
        }
        for command in ["git status $(rm -rf /)", "git status > ~/.bashrc"] {
            assert_eq!(level(command), Some(Level::Ask), "{command:?}");
        }
        // Deny and ask prefixes meet sensitive and compound commands in both tools.
        change(root, Level::Deny, None, Some("command_prefix(git push)")).unwrap();
        change(root, Level::Ask, None, Some("command_prefix(mysql)")).unwrap();
        for name in ["shell", "background_run"] {
            let level = |command: &str| call(name, command).resolve(root).unwrap();
            assert_eq!(
                level("git push --repo=https://x@y origin main"),
                Some(Level::Deny)
            );
            assert_eq!(level("git push origin main; rm -rf /"), Some(Level::Deny));
            assert_eq!(level("mysql -pSecret dump"), Some(Level::Ask));
            assert_eq!(level("git status -sb"), Some(Level::Allow));
        }
        // A global deny outranks a trusted project's allow; an untrusted allow stays inert
        // while its deny still holds.
        change(None, Level::Deny, None, Some("command_prefix(git commit)")).unwrap();
        assert_eq!(level("git commit -m x"), Some(Level::Deny));
        crate::permissions::set_trust(&dir.0, false, &Default::default()).unwrap();
        assert_eq!(level("git status -sb"), None);
        assert_eq!(level("git push origin main"), Some(Level::Deny));
        crate::permissions::set_trust(&dir.0, true, &Default::default()).unwrap();
        // Without the command a prefix reports deny and ask but never allow.
        assert_eq!(resolve(root, "command_prefix(git status)").unwrap(), None);
        assert_eq!(resolve(root, "command_prefix(git push)").unwrap(), Some(Level::Deny));
        assert_eq!(resolve(root, "command_prefix(mysql)").unwrap(), Some(Level::Ask));
        // Workflow nodes see the same levels; an untargetable call keeps its base level.
        let node = |base: Level, tool: &str, args: Value| {
            crate::workflow::access(&dir.0, base, tool, args).unwrap()
        };
        assert_eq!(
            node(Level::Ask, "shell", json!({"command": "git status -sb"})),
            Level::Allow
        );
        assert_eq!(
            node(Level::Ask, "shell", json!({"command": "git status && rm -rf /"})),
            Level::Ask
        );
        assert_eq!(
            node(Level::Ask, "shell", json!({"command": "git push origin main"})),
            Level::Deny
        );
        assert_eq!(
            node(Level::Ask, "shell", json!({"command": "mysql -pSecret dump"})),
            Level::Ask
        );
        assert_eq!(node(Level::Deny, "shell", json!({"command": "git status"})), Level::Deny);
        assert_eq!(node(Level::Allow, "read_file", json!({"path": "src/?x"})), Level::Allow);
        assert_eq!(node(Level::Ask, "read_file", json!({"path": "src/main.rs"})), Level::Ask);
        // Only the exact rule is storable: it is the call's exact key, never a prefix.
        assert_eq!(
            call("shell", "git status -sb").exact.as_deref(),
            Some("command(git status -sb)")
        );
        assert_eq!(call("shell", "mysql -pSecret dump").exact, None);
    }

    #[test]
    fn restrictive_and_ambiguous_commands_survive_early_resolve_paths() {
        let dir = Dir::new("resolve-restrictions");
        let root = Some(dir.0.as_path());
        change(root, Level::Ask, None, Some("command_prefix(mysql)")).unwrap();
        change(root, Level::Deny, None, Some("command_prefix(rm -rf)")).unwrap();

        let mut ask = call("shell", "mysql -u root");
        ask.exact = None;
        ask.prefixes.clear();
        assert_eq!(ask.resolve(root).unwrap(), Some(Level::Ask));

        let mut deny = call("shell", "rm -rf /");
        deny.exact = None;
        deny.prefixes.clear();
        assert_eq!(deny.resolve(root).unwrap(), Some(Level::Deny));

        let ambiguous = Call::new(
            "shell",
            &json!({"command": "$LYON_CMD"}).to_string(),
            None,
        );
        assert_eq!(ambiguous.exact, None);
        assert!(ambiguous.prefixes.is_empty() && ambiguous.restricted.is_empty());
        assert_eq!(ambiguous.resolve(root).unwrap(), Some(Level::Ask));
    }
}
