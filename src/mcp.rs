use futures_util::future::join_all;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex as AsyncMutex;

mod http;
#[cfg(test)]
pub(crate) use http::test_probe as http_test_probe;

const CONFIG_LIMIT: usize = 1024 * 1024;
const MESSAGE_LIMIT: usize = 64 * 1024;
const DISCOVERY_LIMIT: usize = 512 * 1024;
/// The most one `tools/call` answer may take on the wire: two images of `IMAGE_LIMIT` bytes
/// in base64 and the text around them.
const RESULT_LIMIT: usize = 12 * 1024 * 1024;
/// The handshake, the tool listing and every other bookkeeping exchange with a server.
const TIMEOUT: Duration = Duration::from_secs(15);
/// How long one `tools/call` may take; media generation routinely needs half a minute.
const TOOL_TIMEOUT: Duration = Duration::from_secs(120);
/// The same for a tool whose name says it renders media.
const SLOW_TOOL_TIMEOUT: Duration = Duration::from_secs(300);
/// Tool names containing one of these words get [`SLOW_TOOL_TIMEOUT`] rather than [`TOOL_TIMEOUT`].
const SLOW_TOOL_WORDS: [&str; 5] = ["image", "video", "audio", "render", "generate"];
/// What `tool_timeout_secs` in mcp.json and `LYON_MCP_TOOL_TIMEOUT` may hold, in whole seconds.
const TOOL_TIMEOUT_RANGE: (u64, u64) = (1, 3600);
const TOOL_TIMEOUT_RULE: &str = "MCP tool_timeout_secs must be a whole number of seconds from 1 to 3600";
const RETRY_COOLDOWN: Duration = Duration::from_secs(30);
const PAGE_LIMIT: usize = 32;
const TOOL_LIMIT: usize = 128;
const SKIP_LIMIT: usize = 1024;
const NAME_LIMIT: usize = 64;
/// The only protocol version Lyon speaks; servers answering anything else are dropped.
const PROTOCOL_VERSION: &str = "2025-06-18";
/// Decoded bytes one image may hold, and how many a single tool result may carry.
const IMAGE_LIMIT: usize = 4 * 1024 * 1024;
const IMAGES: usize = 2;
/// The image types Lyon forwards to the model, as `mimeType` names them.
const IMAGE_TYPES: [&str; 4] = ["image/png", "image/jpeg", "image/webp", "image/gif"];
#[cfg(unix)]
const DEFAULT_PATH: &str = "/usr/bin:/bin";
#[cfg(windows)]
const DEFAULT_PATH: &str = r"C:\Windows\System32;C:\Windows";
const THROUGH_LINKS: &str = "MCP configuration path must not pass through links or non-directories";
/// Words in an environment or flag name that mark its value as a credential.
const SENSITIVE: [&str; 7] = [
    "COOKIE",
    "TOKEN",
    "KEY",
    "SECRET",
    "PASS",
    "AUTH",
    "CREDENTIAL",
];
/// Flag suffixes whose value names a path, URL or type rather than the credential itself.
const PUBLIC: [&str; 10] = [
    "METHOD", "TYPE", "PATH", "FILE", "URL", "DIR", "NAME", "TIMEOUT", "FORMAT", "THROUGH",
];
/// Vendor key prefixes and the shortest tail of letters, digits, `_` and `-` that completes one.
const KEY_PREFIXES: &[(&str, usize)] = &[
    ("sk-", 16),
    ("ghp_", 20),
    ("gho_", 20),
    ("ghu_", 20),
    ("ghs_", 20),
    ("ghr_", 20),
    ("github_pat_", 20),
    ("glpat-", 16),
    ("xoxa-", 10),
    ("xoxb-", 10),
    ("xoxp-", 10),
    ("xoxr-", 10),
    ("xoxs-", 10),
    ("AKIA", 16),
    ("ASIA", 16),
    ("AIza", 30),
    ("hf_", 20),
    ("nvapi-", 40),
    ("dop_v1_", 20),
    ("shpat_", 20),
    ("ya29.", 20),
];
const OPAQUE_LEAST: usize = 32;
const NAME_RULE: &str =
    "invalid MCP server name; use up to 64 ASCII letters, digits, dots, hyphens or underscores";
const SUMMARY_TOOLS: usize = 8;

#[derive(Clone)]
struct ServerConfig {
    name: String,
    /// Set only for a named source in the registry snapshot used for execution.
    identity: Option<[u8; 32]>,
    transport: Transport,
    /// Every `tools/call` to this server waits this long instead of [`TOOL_TIMEOUT`] or
    /// [`SLOW_TOOL_TIMEOUT`]; `LYON_MCP_TOOL_TIMEOUT` still overrides it.
    tool_timeout_secs: Option<u64>,
}

#[derive(Clone)]
enum Transport {
    Stdio(StdioConfig),
    Http(http::Config),
}

#[derive(Clone)]
struct StdioConfig {
    command: String,
    args: Vec<String>,
    env: BTreeMap<String, String>,
}

fn sensitive(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    SENSITIVE.iter().any(|part| name.contains(part))
}

/// Splits `-Dkey=value` and `--token` into a flag name without dashes and its inline value.
/// Single-letter flags such as `-p` are too ambiguous to read.
fn flag(arg: &str) -> Option<(&str, Option<&str>)> {
    let name = arg.strip_prefix('-')?.trim_start_matches('-');
    let (name, inline) = match name.split_once('=') {
        Some(("", _)) => return None,
        Some((name, value)) => (name, Some(value)),
        None => (name, None),
    };
    (name.len() >= 2).then_some((name, inline))
}

/// A flag whose value is the credential itself rather than where it lives or how it is used.
fn secret_flag(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    let last = name.rsplit(['-', '_', '.']).next().unwrap_or_default();
    sensitive(&name) && !PUBLIC.contains(&last)
}

/// Recognises a credential by shape alone: vendor-prefixed keys, JWTs and opaque tokens.
pub(crate) fn credential(text: &str) -> bool {
    let plain = |part: &str| {
        part.bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
    };
    if KEY_PREFIXES.iter().any(|(prefix, least)| {
        text.strip_prefix(prefix).is_some_and(|tail| {
            tail.len() >= *least && plain(tail) && tail.contains(|c: char| c.is_ascii_digit())
        })
    }) {
        return true;
    }
    let jwt: Vec<&str> = text.split('.').collect();
    if jwt.len() == 3
        && jwt[0].starts_with("eyJ")
        && jwt.iter().all(|part| {
            part.len() >= 8
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_-=".contains(&byte))
        })
    {
        return true;
    }
    let hex = text.bytes().all(|byte| byte.is_ascii_hexdigit());
    text.len() >= OPAQUE_LEAST
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-+=".contains(&byte))
        && (hex
            || (text.bytes().any(|byte| byte.is_ascii_digit())
                && text.bytes().any(|byte| byte.is_ascii_uppercase())
                && text.bytes().any(|byte| byte.is_ascii_lowercase())))
}

/// Credential-shaped tokens and passwords embedded in URLs, borrowed from `text`.
fn fragments(text: &str) -> Vec<(&str, bool)> {
    let mut found = Vec::new();
    if credential(text) {
        found.push((text, false));
    }
    if let Some((_, rest)) = text.split_once("://")
        && let Some((userinfo, _)) = rest
            .split(['/', '?', '#'])
            .next()
            .unwrap_or_default()
            .rsplit_once('@')
        && let Some((_, password)) = userinfo.split_once(':')
        && !password.is_empty()
    {
        found.push((password, true));
    }
    found
}

/// Secrets carried by argv, each paired with whether a match counts at any length: values
/// bound to credential flags or sensitive headers always do, credential-shaped tokens from
/// four characters on. Flags, paths, ports and other benign values yield nothing.
fn arg_secrets(args: &[String]) -> Vec<(&str, bool)> {
    let mut secrets = Vec::new();
    for (index, arg) in args.iter().enumerate() {
        let Some((name, inline)) = flag(arg) else {
            secrets.extend(fragments(arg));
            continue;
        };
        let name = name.to_ascii_uppercase();
        let bound = inline.or_else(|| {
            args.get(index + 1)
                .map(String::as_str)
                .filter(|next| !next.starts_with('-'))
        });
        if let Some(value) = bound.filter(|value| !value.is_empty()) {
            if secret_flag(&name) {
                secrets.push((value, true));
            }
            if name.contains("HEADER")
                && let Some((header, rest)) = value.split_once(':')
                && sensitive(header)
            {
                secrets.push((value, true));
                let rest = rest.trim_start();
                if header.trim().eq_ignore_ascii_case("cookie") {
                    for pair in rest.split(';') {
                        if let Some((_, value)) = pair.split_once('=') {
                            let value = value.trim().trim_matches('"');
                            if !value.is_empty() {
                                secrets.push((value, true));
                            }
                        }
                    }
                }
                match rest
                    .strip_prefix("Bearer ")
                    .or_else(|| rest.strip_prefix("Basic "))
                {
                    Some(token) => secrets.push((token, true)),
                    None if !rest.is_empty() => secrets.push((rest, true)),
                    None => (),
                }
            }
        }
        if let Some(inline) = inline {
            secrets.extend(fragments(inline));
        }
    }
    secrets
}

struct Secrets<'a>(Vec<(&'a str, bool)>);

impl<'a> Secrets<'a> {
    fn new(config: &'a ServerConfig, session: Option<&'a Session>) -> Self {
        if let Some(Connection::Http(client)) = session.map(|s| &s.connection) {
            return Self(client.secrets());
        }
        let Transport::Stdio(local) = &config.transport else {
            return Self(Vec::new());
        };
        Self(
            local
                .env
                .iter()
                .filter(|(_, value)| !value.is_empty())
                .map(|(key, value)| (value.as_str(), sensitive(key)))
                .chain(arg_secrets(&local.args))
                .collect(),
        )
    }

    fn contains_secret(&self, text: &str) -> bool {
        self.0.iter().copied().any(|(value, any_length)| {
            text == value || ((any_length || value.len() >= 4) && text.contains(value))
        })
    }

    fn leaks(&self, value: &Value) -> bool {
        match value {
            Value::String(text) => self.contains_secret(text),
            Value::Array(items) => items.iter().any(|item| self.leaks(item)),
            Value::Object(fields) => fields
                .iter()
                .any(|(key, item)| self.contains_secret(key) || self.leaks(item)),
            _ => false,
        }
    }
}

fn fields<'a>(
    value: &'a Value,
    allowed: &[&str],
) -> crate::Result<&'a serde_json::Map<String, Value>> {
    let object = value.as_object().ok_or("invalid MCP configuration")?;
    if object.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err("unsupported MCP configuration field".into());
    }
    Ok(object)
}

fn valid_server_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= NAME_LIMIT
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-.".contains(&byte))
}

fn valid_env(name: &str) -> bool {
    let mut chars = name.bytes();
    chars
        .next()
        .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
        && chars.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn string<'a>(value: Option<&'a Value>, error: &'static str) -> crate::Result<&'a str> {
    value
        .and_then(Value::as_str)
        .filter(|text| !text.contains('\0'))
        .ok_or_else(|| error.into())
}

fn parse(bytes: &[u8]) -> crate::Result<Vec<ServerConfig>> {
    let value: Value = crate::platform::config_json(bytes).ok_or("invalid MCP configuration")?;
    parse_servers(&value)
}

fn parse_source(bytes: &[u8], kind: &str, path: &Path) -> crate::Result<Vec<ServerConfig>> {
    let document: Value = crate::platform::config_json(bytes).ok_or("invalid MCP configuration")?;
    let mut configs = parse_servers(&document)?;
    for config in &mut configs {
        let server = &document["mcpServers"][&config.name];
        let mut hash = Sha256::new();
        hash.update(b"lyon-mcp-v1\0");
        hash.update(kind);
        hash.update([0]);
        hash.update(path.as_os_str().as_encoded_bytes());
        hash.update([0]);
        hash.update(serde_json::to_vec(&(&config.name, server))?);
        // Freeze environment-backed HTTP auth for this registry, including reconnects.
        if let Some(key) = server["bearer_env"].as_str() {
            let Ok(token) = std::env::var(key) else { continue };
            if token.is_empty() || token.chars().any(char::is_whitespace) { continue; }
            let mut entry = server.clone();
            entry.as_object_mut().unwrap().remove("bearer_env");
            entry["headers"]["authorization"] = json!(format!("Bearer {token}"));
            let Ok(remote) = http::Config::parse(entry.as_object().unwrap()) else { continue };
            config.transport = Transport::Http(remote);
            hash.update([0]);
            hash.update(token);
        }
        config.identity = Some(hash.finalize().into());
    }
    Ok(configs)
}

fn parse_servers(value: &Value) -> crate::Result<Vec<ServerConfig>> {
    let servers = match fields(value, &["mcpServers"])?.get("mcpServers") {
        None => return Ok(Vec::new()),
        Some(servers) => servers.as_object().ok_or("mcpServers must be an object")?,
    };
    let mut configs = Vec::new();
    for (name, server) in servers {
        let entry = server.as_object().ok_or("MCP server must be an object")?;
        let (remote, local) = (entry.contains_key("url"), entry.contains_key("command"));
        if remote && local {
            return Err("MCP server must set either command or url".into());
        }
        if !valid_server_name(name) {
            return Err(NAME_RULE.into());
        }
        if remote {
            fields(
                server,
                &["url", "headers", "bearer_env", "enabled", "disabled", "tool_timeout_secs"],
            )?;
        } else {
            fields(
                server,
                &["command", "args", "env", "enabled", "disabled", "tool_timeout_secs"],
            )?;
        }
        let enabled = match (entry.get("enabled"), entry.get("disabled")) {
            (None, None) => true,
            (Some(Value::Bool(enabled)), None) => *enabled,
            (None, Some(Value::Bool(disabled))) => !*disabled,
            (Some(_), Some(_)) => {
                return Err("MCP server must not set both enabled and disabled".into());
            }
            _ => return Err("MCP server enabled and disabled must be booleans".into()),
        };
        if !enabled {
            continue;
        }
        if configs.len() >= 16 {
            return Err("too many MCP servers".into());
        }
        let tool_timeout_secs = match entry.get("tool_timeout_secs") {
            None => None,
            Some(value) => Some(
                value
                    .as_u64()
                    .filter(|secs| in_tool_timeout_range(*secs))
                    .ok_or(TOOL_TIMEOUT_RULE)?,
            ),
        };
        if remote {
            configs.push(ServerConfig {
                identity: None,
                name: name.clone(),
                transport: Transport::Http(http::Config::parse(entry)?),
                tool_timeout_secs,
            });
            continue;
        }
        let command = string(entry.get("command"), "MCP command must be a string")?;
        if command.is_empty()
            || command.len() > 4096
            || command.chars().any(char::is_control)
            || (command.contains('/') && !command.starts_with('/'))
        {
            return Err(
                "MCP command must be an absolute path or a bare name without control characters"
                    .into(),
            );
        }
        let args = match entry.get("args") {
            None => Vec::new(),
            Some(Value::Array(args)) => args
                .iter()
                .map(|arg| string(Some(arg), "MCP args must be strings").map(str::to_owned))
                .collect::<crate::Result<_>>()?,
            Some(_) => return Err("MCP args must be an array of strings".into()),
        };
        let mut env = BTreeMap::new();
        match entry.get("env") {
            None => (),
            Some(Value::Object(values)) => {
                for (key, value) in values {
                    if !valid_env(key) {
                        return Err("MCP env keys must be environment variable names".into());
                    }
                    env.insert(
                        key.clone(),
                        string(Some(value), "MCP env values must be strings")?.to_owned(),
                    );
                }
            }
            Some(_) => return Err("MCP env must be an object".into()),
        }
        configs.push(ServerConfig {
            identity: None,
            name: name.clone(),
            transport: Transport::Stdio(StdioConfig {
                command: command.to_owned(),
                args,
                env,
            }),
            tool_timeout_secs,
        });
    }
    Ok(configs)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct McpRow {
    pub name: String,
    pub status: String,
    pub tools: Vec<String>,
    pub enabled: Option<bool>,
}

fn rows(data: &[u8], registry: Option<&Registry>) -> crate::Result<Vec<McpRow>> {
    let value: Value = crate::platform::config_json(data).ok_or_else(|| crate::t!("MCP 配置格式错误"))?;
    let enabled = parse_servers(&value)?;
    let tools = registry.map(Registry::tools_by_server);
    let mut rows = Vec::new();
    if let Some(servers) = value["mcpServers"].as_object() {
        for (name, server) in servers {
            let remote = server.get("url").is_some();
            let active = enabled.iter().any(|config| config.name == *name);
            let listed = tools.as_ref().and_then(|tools| tools.get(name.as_str()));
            let status = if !active {
                crate::t!("stdio · 已禁用").to_owned()
            } else if let Some(reason) = registry.and_then(|registry| registry.failed(name)) {
                crate::t!("stdio · 启动失败：{reason}", reason = reason)
            } else {
                match listed {
                    Some(names) if !names.is_empty() => {
                        let mut summary = names
                            .iter()
                            .copied()
                            .take(SUMMARY_TOOLS)
                            .collect::<Vec<_>>()
                            .join(", ");
                        if names.len() > SUMMARY_TOOLS {
                            summary.push_str(&format!(" …(+{})", names.len() - SUMMARY_TOOLS));
                        }
                        crate::i18n::render(
                            "stdio · {} 工具：{summary}",
                            &[&names.len()],
                            &[("summary", &summary)],
                        )
                    }
                    Some(_) => crate::t!("stdio · 未提供工具").to_owned(),
                    None => crate::t!("stdio · 按需连接").to_owned(),
                }
            };
            rows.push(McpRow {
                name: name.clone(),
                status: if remote {
                    status.replacen("stdio", "HTTP", 1)
                } else {
                    status
                },
                tools: listed.map_or_else(Vec::new, |names| {
                    names.iter().copied().map(str::to_owned).collect()
                }),
                enabled: Some(active),
            });
        }
    }
    Ok(rows)
}

pub(crate) fn describe(data: &[u8], registry: Option<&Registry>) -> crate::Result<String> {
    render_rows(rows(data, registry)?, registry)
}

pub(crate) fn doctor(data: &[u8], registry: &Registry) -> crate::Result<String> {
    let mut report = rows(data, Some(registry))?;
    for row in &mut report {
        if row.enabled != Some(true) { continue; }
        let server = registry.servers.iter().find(|s| s.config.name == row.name);
        let status = &mut row.status;
        if let Some(server) = server {
            if server.saw_sse() {
                *status = status.replacen("HTTP", "HTTP/sse", 1);
            }
            status.push_str(" · ✓ OK");
            if row.tools.is_empty() { status.push_str(" · tools/list: 0"); }
        } else {
            let hint = if status.starts_with("HTTP") {
                crate::t!("检查 URL、网络和认证环境变量")
            } else {
                crate::t!("检查命令、参数和 PATH")
            };
            status.push_str(&format!(" · ✗ tools/list: 0 · {hint} → /mcp doctor"));
        }
    }
    render_rows(report, Some(registry))
}

fn render_rows(rows: Vec<McpRow>, registry: Option<&Registry>) -> crate::Result<String> {
    let mut lines = rows
        .iter()
        .map(|row| format!("{} · {}", row.name, row.status))
        .collect::<Vec<_>>();
    let count = lines.len();
    if let Some(error) = registry.and_then(|registry| registry.failure.as_deref()) {
        lines.push(format!("✗ {error}"));
    }
    Ok(format!("MCP {count}\n{}", lines.join("\n")))
}

pub(crate) fn configured_rows() -> crate::Result<Vec<McpRow>> {
    let mut entries = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    let paths = std::iter::once(path()?).chain(crate::plugins::discover(crate::plugins::installed_mcp_files));
    for source in paths {
        if let Some(data) = read(&source)? {
            for row in rows(&data, None)? {
                if seen.insert(row.name.clone()) { entries.push(row); }
            }
        }
    }
    Ok(entries)
}

pub(crate) async fn panel_rows(path: &Path, discover: bool) -> crate::Result<Vec<McpRow>> {
    let Some(data) = read(path)? else {
        return Ok(Vec::new());
    };
    let registry = if discover {
        Some(Registry::discover_config(&data).await)
    } else {
        None
    };
    rows(&data, registry.as_ref())
}

pub(crate) fn path() -> crate::Result<PathBuf> {
    crate::profiles::config_path().map(|path| path.with_file_name("mcp.json"))
}

pub(crate) fn read(path: &Path) -> crate::Result<Option<Vec<u8>>> {
    if !path.is_absolute() {
        return Err("MCP configuration path must be absolute".into());
    }
    let Some(file) = crate::platform::open_config(path).map_err(|error| {
        if link_error(error.as_ref()) {
            THROUGH_LINKS
        } else {
            "MCP configuration must be a regular file with a single link"
        }
    })?
    else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    file.take(CONFIG_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "could not read MCP configuration")?;
    if bytes.len() > CONFIG_LIMIT {
        return Err("MCP configuration exceeds 1 MiB".into());
    }
    Ok(Some(bytes))
}

fn link_error(error: &(dyn std::error::Error + Send + Sync + 'static)) -> bool {
    crate::platform::refusal(error) == Some(crate::platform::Refusal::Link)
}

#[allow(dead_code)]
fn load(path: crate::Result<PathBuf>) -> crate::Result<Vec<ServerConfig>> {
    let mut servers = match read(&path?)? {
        None => Vec::new(),
        Some(bytes) => parse(&bytes)?,
    };
    let mut seen: std::collections::BTreeSet<String> =
        servers.iter().map(|s| s.name.clone()).collect();
    for plugin_mcp in crate::plugins::discover(crate::plugins::installed_mcp_files) {
        if let Ok(Some(raw)) = read(&plugin_mcp)
            && let Ok(extra) = parse(&raw)
        {
            for srv in extra {
                if seen.insert(srv.name.clone()) {
                    servers.push(srv);
                }
            }
        }
    }
    Ok(servers)
}

fn update_servers(
    path: &Path,
    change: impl FnOnce(&mut serde_json::Map<String, Value>) -> crate::Result<()>,
) -> crate::Result<()> {
    let _lock = crate::platform::config_lock(path).map_err(|error| {
        if link_error(error.as_ref()) {
            THROUGH_LINKS.into()
        } else {
            error
        }
    })?;
    let mut document = match read(path)? {
        None => json!({"mcpServers": {}}),
        Some(bytes) => {
            let value: Value =
                crate::platform::config_json(&bytes).ok_or("invalid MCP configuration")?;
            parse_servers(&value)?;
            value
        }
    };
    let servers = document
        .as_object_mut()
        .ok_or("invalid MCP configuration")?
        .entry("mcpServers")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or("mcpServers must be an object")?;
    change(servers)?;
    parse_servers(&document)?;
    let mut bytes = serde_json::to_string_pretty(&document)?;
    bytes.push('\n');
    if bytes.len() > CONFIG_LIMIT {
        return Err("MCP configuration exceeds 1 MiB".into());
    }
    crate::platform::atomic_config(path, bytes.as_bytes())
}

pub(crate) fn add(path: &Path, name: &str, command: &str, args: &[String]) -> crate::Result<()> {
    if !valid_server_name(name) {
        return Err(NAME_RULE.into());
    }
    let mut entry = json!({"command": command});
    if !args.is_empty() {
        entry["args"] = json!(args);
    }
    parse_servers(&json!({"mcpServers": {name: entry}}))?;
    update_servers(path, |servers| {
        if servers.contains_key(name) {
            return Err(format!("MCP server '{name}' is already configured").into());
        }
        servers.insert(name.to_owned(), entry);
        Ok(())
    })
}

pub(crate) fn remove(path: &Path, name: &str) -> crate::Result<()> {
    if !valid_server_name(name) {
        return Err(NAME_RULE.into());
    }
    if read(path)?.is_none() {
        return Err(format!("MCP server '{name}' is not configured").into());
    }
    update_servers(path, |servers| {
        servers
            .remove(name)
            .map(|_| ())
            .ok_or_else(|| format!("MCP server '{name}' is not configured").into())
    })
}

pub(crate) fn set_enabled(path: &Path, name: &str, enabled: bool) -> crate::Result<()> {
    if !valid_server_name(name) {
        return Err(NAME_RULE.into());
    }
    if read(path)?.is_none() {
        return Err(format!("MCP server '{name}' is not configured").into());
    }
    update_servers(path, |servers| -> crate::Result<()> {
        let server = servers
            .get_mut(name)
            .ok_or_else(|| format!("MCP server '{name}' is not configured"))?;
        let entry = server
            .as_object_mut()
            .ok_or("MCP server must be an object")?;
        if let Some(Value::Bool(flag)) = entry.get_mut("enabled") {
            *flag = enabled;
        } else if let Some(Value::Bool(flag)) = entry.get_mut("disabled") {
            *flag = !enabled;
        } else {
            entry.insert("enabled".to_owned(), Value::Bool(enabled));
        }
        Ok(())
    })
}

// Never relay raw stderr into the transcript or model: it can contain
// tokens, arbitrary control sequences and copies of request bodies.
struct StderrDrain {
    task: tokio::task::JoinHandle<()>,
    hint: Arc<std::sync::Mutex<Option<&'static str>>>,
}

/// The one phrase of a server's stderr that may reach the transcript, from a fixed
/// list matched on lowercased text; `None` when nothing known is in it. Raw text is
/// never kept: it can carry tokens, control sequences and copies of request bodies.
pub(crate) fn stderr_hint(text: &str) -> Option<&'static str> {
    const HINTS: &[&str] = &[
        "permission denied",
        "module not found",
        "cannot find module",
        "no such file or directory",
        "address already in use",
        "connection refused",
        "command not found",
        "syntax error",
        "syntaxerror",
        "modulenotfounderror",
        "module not founderror",
    ];
    let text = text.to_ascii_lowercase();
    HINTS.iter().copied().find(|hint| text.contains(hint))
}

impl StderrDrain {
    fn start(mut pipe: tokio::process::ChildStderr) -> Self {
        let hint = Arc::new(std::sync::Mutex::new(None));
        let slot = hint.clone();
        let task = tokio::spawn(async move {
            let mut bytes = [0; 4096];
            // The tail of the previous read is looked at again, so a phrase that a
            // read boundary splits (`permission de|nied`) is still recognised.
            let mut carry = Vec::new();
            while let Ok(n) = tokio::io::AsyncReadExt::read(&mut pipe, &mut bytes).await {
                if n == 0 { break; }
                let mut text = carry;
                text.extend_from_slice(&bytes[..n]);
                let reason = stderr_hint(&String::from_utf8_lossy(&text));
                carry = text[text.len().saturating_sub(24)..].to_vec();
                let mut previous = slot.lock().unwrap_or_else(|e| e.into_inner());
                *previous = reason.or(*previous).or(Some("output redacted"));
            }
        });
        Self { task, hint }
    }
}

impl Drop for StderrDrain {
    fn drop(&mut self) { self.task.abort(); }
}

struct StdioSession {
    stderr: StderrDrain,
    child: Child,
    group: crate::platform::Group,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl Drop for StdioSession {
    fn drop(&mut self) {
        self.group.kill();
        let _ = self.child.start_kill();
    }
}

fn command_path(command: &std::process::Command) -> Option<&OsStr> {
    command
        .get_envs()
        .find(|(name, _)| {
            name.to_str()
                .is_some_and(|name| name.eq_ignore_ascii_case("PATH"))
        })
        .and_then(|(_, value)| value)
}

fn child_path(kept: Option<&OsStr>, inherited: Option<OsString>) -> OsString {
    kept.filter(|value| !value.is_empty())
        .map(OsStr::to_os_string)
        .or_else(|| inherited.filter(|value| !value.is_empty()))
        .unwrap_or_else(|| DEFAULT_PATH.into())
}

impl StdioSession {
    fn spawn(config: &StdioConfig) -> crate::Result<Self> {
        let mut command = Command::new(&config.command);
        command.args(&config.args).env_clear();
        #[cfg(not(windows))]
        crate::platform::apply_extra_env(command.as_std_mut());
        #[cfg(windows)]
        crate::platform::keep_basics(&mut command);
        let kept = command_path(command.as_std_mut()).map(OsStr::to_os_string);
        command.env(
            "PATH",
            child_path(kept.as_deref(), std::env::var_os("PATH")),
        );
        command
            .envs(&config.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        crate::platform::own_group(&mut command);
        let mut child = command
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| format!("could not be started ({:?})", error.kind()))?;
        let group = crate::platform::Group::of(&child).ok_or("could not be started")?;
        let stdin = child.stdin.take().ok_or("could not be started")?;
        let stdout = child.stdout.take().ok_or("could not be started")?;
        let stderr = StderrDrain::start(child.stderr.take().ok_or("missing stderr")?);
        Ok(Self {
            stderr,
            child,
            group,
            stdin,
            stdout: BufReader::new(stdout),
        })
    }

    async fn send(&mut self, message: &str) -> Result<(), &'static str> {
        let mut line = message.to_owned();
        line.push('\n');
        self.stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|_| "closed its input")?;
        self.stdin.flush().await.map_err(|_| "closed its input")
    }
}

enum Connection {
    Stdio(StdioSession),
    Http(http::Client),
}

struct Session {
    connection: Connection,
    next_id: u64,
}

impl Session {
    fn spawn(config: &ServerConfig) -> crate::Result<Self> {
        let connection = match &config.transport {
            Transport::Stdio(local) => Connection::Stdio(StdioSession::spawn(local)?),
            Transport::Http(remote) => Connection::Http(http::Client::new(remote)?),
        };
        Ok(Self {
            connection,
            next_id: 0,
        })
    }

    async fn send(&mut self, message: &Value) -> Result<(), &'static str> {
        match &mut self.connection {
            Connection::Stdio(local) => local.send(&message.to_string()).await,
            Connection::Http(remote) => remote.post(message).await.map(|_| ()),
        }
    }

    /// Answers a request the server sends while Lyon waits for its own response.
    async fn answer(&mut self, id: &Value, method: &str) -> Result<(), &'static str> {
        let mut reply = json!({"jsonrpc":"2.0", "id": id});
        if method == "ping" {
            reply["result"] = json!({});
        } else {
            reply["error"] = json!({"code": -32601, "message": "method not found"});
        }
        self.send(&reply).await
    }

    /// One exchange, cut off after `timeout`. A cut-off exchange leaves the connection in an
    /// unknown state, so the caller drops the session rather than reusing it.
    async fn request(
        &mut self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<Value, Failure> {
        tokio::time::timeout(timeout, self.exchange(method, params))
            .await
            .unwrap_or(Err(Failure::TimedOut))
    }

    async fn exchange(&mut self, method: &str, params: Option<Value>) -> Result<Value, Failure> {
        let id = self.next_id;
        self.next_id += 1;
        let mut message = json!({"jsonrpc":"2.0", "id": id, "method": method});
        if let Some(params) = params {
            message["params"] = params;
        }
        let limit = match method {
            "tools/list" => DISCOVERY_LIMIT,
            "tools/call" => RESULT_LIMIT,
            _ => MESSAGE_LIMIT,
        };
        let mut response = match &mut self.connection {
            Connection::Stdio(local) => {
                local.send(&message.to_string()).await?;
                None
            }
            Connection::Http(remote) => {
                Some(http::Messages::new(remote.post(&message).await?, limit, remote)?)
            }
        };
        let mut remaining = limit;
        for _ in 0..SKIP_LIMIT {
            let message = if let Some(response) = &mut response {
                response.next().await?
            } else {
                let Connection::Stdio(local) = &mut self.connection else {
                    unreachable!()
                };
                let line = read_line(&mut local.stdout, limit).await?;
                remaining = remaining
                    .checked_sub(line.len())
                    .ok_or("output exceeds limit")?;
                if line.trim().is_empty() {
                    continue;
                }
                serde_json::from_str(&line)
                    .map_err(|_| Failure::Broken("sent an unreadable message"))?
            };
            if message["jsonrpc"] != "2.0" {
                return Err(Failure::Broken("returned an invalid JSON-RPC version"));
            }
            if let Some(method) = message["method"].as_str() {
                match message.get("id") {
                    None | Some(Value::Null) => continue,
                    Some(id) if id.is_number() || id.is_string() => {
                        self.answer(id, method).await?;
                        continue;
                    }
                    _ => return Err(Failure::Broken("returned an invalid request")),
                }
            }
            if message["id"].as_u64() != Some(id)
                || message.get("method").is_some()
                || (message.get("error").is_some() && message.get("result").is_some())
            {
                return Err(Failure::Broken("returned an invalid response"));
            }
            if let Some(error) = message.get("error") {
                let code = error.get("code").and_then(Value::as_i64).filter(|code| {
                    let Connection::Http(client) = &self.connection else {
                        return true;
                    };
                    !Secrets(client.secrets()).contains_secret(&code.to_string())
                });
                return Err(Failure::Remote(code));
            }
            return message
                .get("result")
                .cloned()
                .ok_or(Failure::Broken("returned an invalid response"));
        }
        Err(Failure::Broken("sent too many unsolicited messages"))
    }
}

enum Failure {
    Remote(Option<i64>),
    Broken(&'static str),
    /// The exchange did not finish within its timeout; the session is dropped like after
    /// [`Failure::Broken`] because a late answer would otherwise be read as the next reply.
    TimedOut,
}

impl From<&'static str> for Failure {
    fn from(reason: &'static str) -> Self {
        Failure::Broken(reason)
    }
}

impl Failure {
    fn reason(self) -> String {
        match self {
            Failure::Remote(Some(code)) => format!("returned error {code}"),
            Failure::Remote(None) => "returned an error".into(),
            Failure::Broken(reason) => (*reason).into(),
            Failure::TimedOut => "timed out".into(),
        }
    }

    fn ends_session(&self) -> bool {
        matches!(self, Failure::Broken(_) | Failure::TimedOut)
    }
}

async fn read_line(
    reader: &mut BufReader<ChildStdout>,
    limit: usize,
) -> Result<String, &'static str> {
    let mut line = Vec::new();
    loop {
        let chunk = reader.fill_buf().await.map_err(|_| "could not be read")?;
        if chunk.is_empty() {
            return Err(if line.is_empty() {
                "exited"
            } else {
                "exited mid-message"
            });
        }
        let end = chunk.iter().position(|&byte| byte == b'\n');
        let (taken, content) = match end {
            Some(end) => (end + 1, end),
            None => (chunk.len(), chunk.len()),
        };
        if line.len() + content > limit {
            return Err("output exceeds limit");
        }
        line.extend_from_slice(&chunk[..taken]);
        reader.consume(taken);
        if end.is_some() {
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            return String::from_utf8(line).map_err(|_| "sent an unreadable message");
        }
    }
}

struct RawTool {
    name: String,
    description: String,
    schema: Value,
}

impl RawTool {
    fn parse(value: &Value) -> crate::Result<Self> {
        let tool = value.as_object().ok_or("listed an invalid tool")?;
        let name = tool
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .ok_or("listed a tool without a name")?;
        let description = match tool.get("description") {
            None => String::new(),
            Some(Value::String(description)) => description.clone(),
            Some(_) => return Err("listed an invalid tool".into()),
        };
        let schema = match tool.get("inputSchema") {
            None => json!({"type": "object"}),
            Some(schema) if schema.is_object() => schema.clone(),
            Some(_) => return Err("listed an invalid tool".into()),
        };
        Ok(Self {
            name: name.to_owned(),
            description,
            schema,
        })
    }
}

async fn start_server(
    config: &ServerConfig,
    timeout: Duration,
    tools: bool,
) -> crate::Result<(Session, Vec<RawTool>)> {
    let mut session = Session::spawn(config)?;
    let initialized = session
        .request(
            "initialize",
            Some(json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {"name": "lyon-rust", "version": env!("CARGO_PKG_VERSION")}
            })),
            timeout,
        )
        .await
        .map_err(|failure| {
            let mut reason = failure.reason();
            if let Connection::Stdio(local) = &session.connection
                && let Some(hint) = *local.stderr.hint.lock().unwrap_or_else(|e| e.into_inner())
            {
                reason.push_str(&format!(" (stderr: {hint})"));
            }
            reason
        })?;
    let version = initialized.get("protocolVersion").and_then(Value::as_str);
    if version.is_none_or(str::is_empty) {
        return Err("returned an invalid initialize response".into());
    }
    if version != Some(PROTOCOL_VERSION) {
        return Err("returned an unsupported protocol version".into());
    }
    tokio::time::timeout(
        timeout,
        session.send(&json!({"jsonrpc":"2.0", "method":"notifications/initialized"})),
    )
    .await
    .map_err(|_| "timed out")??;
    let mut listed = Vec::new();
    if tools
        && initialized
            .get("capabilities")
            .is_some_and(|capabilities| capabilities.get("tools").is_some_and(|t| !t.is_null()))
    {
        let mut cursor: Option<String> = None;
        for _ in 0..PAGE_LIMIT {
            let result = session
                .request(
                    "tools/list",
                    cursor.as_ref().map(|cursor| json!({"cursor": cursor})),
                    timeout,
                )
                .await
                .map_err(Failure::reason)?;
            let page = result.as_object().ok_or("returned an invalid tool list")?;
            match page.get("tools") {
                None => (),
                Some(Value::Array(items)) => listed.extend(
                    items
                        .iter()
                        .map(RawTool::parse)
                        .collect::<crate::Result<Vec<_>>>()?,
                ),
                Some(_) => return Err("returned an invalid tool list".into()),
            }
            if listed.len() > TOOL_LIMIT {
                return Err("lists too many tools".into());
            }
            cursor = match page.get("nextCursor") {
                None | Some(Value::Null) => None,
                Some(Value::String(next)) if !next.is_empty() => Some(next.clone()),
                Some(_) => return Err("returned an invalid tool list".into()),
            };
            if cursor.is_none() {
                break;
            }
        }
        if cursor.is_some() {
            return Err("listed too many pages of tools".into());
        }
    }
    Ok((session, listed))
}

fn safe(segment: &str) -> String {
    segment
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn clip(text: &str, limit: usize) -> String {
    let mut end = limit.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

fn digest(server: &str, tool: &str) -> String {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in server.bytes().chain(std::iter::once(0)).chain(tool.bytes()) {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100_0000_01b3);
    }
    format!("{hash:016x}")
}

fn tool_name(server: &str, tool: &str) -> String {
    let (safe_server, safe_tool) = (safe(server), safe(tool));
    let plain = format!("mcp__{safe_server}__{safe_tool}");
    // A plain name is reversible only when neither part contains the separator or can
    // merge with it across an underscore boundary. Hashed names carry a second `__`
    // before the digest, so they cannot collide with any plain name.
    let unambiguous = !server.contains("__")
        && !tool.contains("__")
        && !server.ends_with('_')
        && !tool.starts_with('_');
    if plain.len() <= NAME_LIMIT
        && safe_server == server
        && safe_tool == tool
        && unambiguous
    {
        return plain;
    }
    let server_part = clip(&safe_server, 16);
    let tool_part = clip(&safe_tool, NAME_LIMIT - 5 - 2 - 2 - 16 - server_part.len());
    format!(
        "mcp__{server_part}__{tool_part}__{}",
        digest(server, tool)
    )
}

fn arguments(args: &str) -> crate::Result<Value> {
    if args.trim().is_empty() {
        return Ok(json!({}));
    }
    match serde_json::from_str::<Value>(args) {
        Ok(value) if value.is_object() => Ok(value),
        _ => Err("arguments must be a JSON object".into()),
    }
}

/// An image a tool returned, kept as the base64 the server sent it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    pub mime: String,
    pub data: String,
}

/// What a tool call leaves for the model: the text, in which every image is a placeholder
/// naming its type, and the images themselves, which never enter the text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolResult {
    pub text: String,
    pub images: Vec<Image>,
    pub is_error: bool,
}

impl ToolResult {
    fn redacted(is_error: bool) -> Self {
        Self {
            text: "[redacted]".into(),
            images: Vec::new(),
            is_error,
        }
    }
}

fn is_tool_error(result: &Value) -> bool {
    result.get("isError") == Some(&Value::Bool(true))
}

/// Standard base64 decoding to at most `IMAGE_LIMIT` bytes: the 64-letter alphabet, `=` only
/// as padding at the end (at most two of it) and no lone character left after the padding.
fn valid_base64(data: &str) -> bool {
    let body = data.trim_end_matches('=');
    let padding = data.len() - body.len();
    padding <= 2
        && !body.is_empty()
        && body.len() % 4 != 1
        && body.len() * 3 / 4 <= IMAGE_LIMIT
        && body
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"+/".contains(&byte))
}

/// The canonical MIME type and data of an image item of a type Lyon forwards; `None` for
/// any other `mimeType`, which is no image to Lyon.
fn image(item: &serde_json::Map<String, Value>) -> Option<(&'static str, &str)> {
    let mime = item.get("mimeType").and_then(Value::as_str)?;
    let mime = IMAGE_TYPES
        .iter()
        .copied()
        .find(|known| mime.trim().eq_ignore_ascii_case(known))?;
    Some((
        mime,
        item.get("data").and_then(Value::as_str).unwrap_or_default(),
    ))
}

fn omitted(kind: &str) -> String {
    format!(
        "[{} content omitted]",
        if kind.is_empty() { "unknown" } else { kind }
    )
}

/// Reduces a `tools/call` result to what the model and the store keep plus the images to
/// forward: at most `IMAGES` of the types in `IMAGE_TYPES`, each valid base64 of at most
/// `IMAGE_LIMIT` bytes.
fn content(result: &Value) -> crate::Result<ToolResult> {
    let invalid = "MCP server returned an invalid tool result";
    if !result.is_object() {
        return Err(invalid.into());
    }
    let is_error = is_tool_error(result);
    let mut parts = Vec::new();
    let mut images = Vec::new();
    let mut prose = false;
    if let Some(items) = result.get("content") {
        let items = items.as_array().ok_or(invalid)?;
        for item in items {
            let item = item.as_object().ok_or(invalid)?;
            let kind = item.get("type").and_then(Value::as_str).unwrap_or_default();
            match kind {
                "text" => {
                    if let Some(Value::String(text)) = item.get("text") {
                        parts.push(text.clone());
                        prose = true;
                    }
                }
                "resource" => {
                    let resource = item.get("resource").and_then(Value::as_object);
                    match resource.and_then(|resource| resource.get("text")) {
                        Some(Value::String(text)) => {
                            parts.push(text.clone());
                            prose = true;
                        }
                        _ => {
                            let uri = resource
                                .and_then(|resource| resource.get("uri"))
                                .and_then(Value::as_str)
                                .unwrap_or("?");
                            parts.push(format!("[resource {uri}]"));
                        }
                    }
                }
                "image" if !is_error && images.len() < IMAGES => match image(item) {
                    Some((mime, data)) if valid_base64(data) => {
                        parts.push(format!("[image: {mime}]"));
                        images.push(Image {
                            mime: mime.to_owned(),
                            data: data.to_owned(),
                        });
                    }
                    Some(_) => parts.push("[invalid image content omitted]".into()),
                    None => parts.push(omitted(kind)),
                },
                _ => parts.push(omitted(kind)),
            }
        }
    }
    let mut text = parts.join("\n");
    if !prose && let Some(structured) = result.get("structuredContent") {
        text = structured.to_string();
    }
    if text.is_empty() {
        text = "(no content)".into();
    }
    if is_error {
        text = format!("MCP tool error: {text}");
    }
    Ok(ToolResult { text, images, is_error })
}

#[cfg(test)]
fn text(result: &Value) -> crate::Result<String> {
    content(result).map(|out| out.text)
}

fn failure(name: &str, reason: &str) -> String {
    format!("MCP server '{name}': {reason}")
}

/// Whether a `tool_timeout_secs` value or `LYON_MCP_TOOL_TIMEOUT` is within range.
fn in_tool_timeout_range(secs: u64) -> bool {
    TOOL_TIMEOUT_RANGE.0 <= secs && secs <= TOOL_TIMEOUT_RANGE.1
}

/// `LYON_MCP_TOOL_TIMEOUT` in whole seconds when it holds a value in range; anything else
/// is ignored in favour of the server's `tool_timeout_secs` and the defaults.
fn global_tool_timeout() -> Option<u64> {
    std::env::var("LYON_MCP_TOOL_TIMEOUT")
        .ok()
        .and_then(|raw| parse_tool_timeout(&raw))
}

/// A `LYON_MCP_TOOL_TIMEOUT` value: whole seconds within range, blanks around them allowed.
fn parse_tool_timeout(text: &str) -> Option<u64> {
    text.trim()
        .parse()
        .ok()
        .filter(|secs| in_tool_timeout_range(*secs))
}

/// How long a `tools/call` of `tool` on `server` may take: `global` when set, else the server's
/// `tool_timeout_secs`, else [`SLOW_TOOL_TIMEOUT`] for a media tool and [`TOOL_TIMEOUT`] for
/// every other. The handshake and tool listing keep [`TIMEOUT`].
fn tool_timeout(server: &ServerConfig, tool: &str, global: Option<u64>) -> Duration {
    if let Some(secs) = global.or(server.tool_timeout_secs) {
        return Duration::from_secs(secs);
    }
    let lower = tool.to_ascii_lowercase();
    if SLOW_TOOL_WORDS.iter().any(|word| lower.contains(word)) {
        SLOW_TOOL_TIMEOUT
    } else {
        TOOL_TIMEOUT
    }
}

/// Unlike a handshake timeout, a timed-out `tools/call` may already have had side effects.
#[derive(Debug)]
pub(crate) struct ToolCallTimeout(String);

impl ToolCallTimeout {
    pub(crate) fn new(server: &str, tool: &str, timeout: Duration) -> Self {
        let reason = format!(
            "tool '{tool}' timed out after {}s; to wait longer set \"tool_timeout_secs\" ({}-{}) on this server in mcp.json or LYON_MCP_TOOL_TIMEOUT (seconds) for every server",
            timeout.as_secs(),
            TOOL_TIMEOUT_RANGE.0,
            TOOL_TIMEOUT_RANGE.1,
        );
        Self(failure(server, &reason))
    }
}

impl std::fmt::Display for ToolCallTimeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ToolCallTimeout {}

#[derive(Clone)]
struct Server {
    config: ServerConfig,
    /// Shared by every clone of the [`Registry`], so calls to one server serialize while
    /// calls to different servers proceed independently.
    session: Arc<AsyncMutex<Option<Session>>>,
    saw_sse: Arc<AtomicBool>,
}
include!("mcp/registry.rs");

#[cfg(test)]
#[path = "mcp/tests/mod.rs"]
mod tests;
