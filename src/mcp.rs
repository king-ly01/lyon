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

impl Server {
    fn new(config: ServerConfig, session: Option<Session>) -> Self {
        let saw_sse = session
            .as_ref()
            .is_some_and(|session| matches!(&session.connection, Connection::Http(client) if client.saw_sse));
        Self {
            config,
            session: Arc::new(AsyncMutex::new(session)),
            saw_sse: Arc::new(AtomicBool::new(saw_sse)),
        }
    }

    fn note_sse(&self, session: &Session) {
        if let Connection::Http(client) = &session.connection
            && client.saw_sse
        {
            self.saw_sse.store(true, Ordering::Release);
        }
    }

    fn saw_sse(&self) -> bool {
        self.saw_sse.load(Ordering::Acquire)
    }

    async fn call(
        &self,
        registry_timeout: Duration,
        raw: &str,
        arguments: Value,
    ) -> crate::Result<ToolResult> {
        // Hold only this server's session lock. It covers process startup, the exchange and
        // the decision to discard a broken session; other servers keep their own locks.
        let mut state = self.session.lock().await;
        drop_exited_session(&mut state);
        if state.is_none() {
            let (session, _) = start_server(&self.config, registry_timeout, false)
                .await
                .map_err(|error| failure(&self.config.name, &error.to_string()))?;
            self.note_sse(&session);
            *state = Some(session);
        }
        // A media tool may legitimately take half a minute or more, so the handshake timeout
        // does not apply here; see `tool_timeout`.
        let timeout = tool_timeout(&self.config, raw, global_tool_timeout());
        let result = match request_session(
            &mut state,
            "tools/call",
            Some(json!({"name": raw, "arguments": arguments})),
            timeout,
        )
        .await
        {
            Ok(result) => result,
            Err(Failure::TimedOut) => {
                return Err(ToolCallTimeout::new(&self.config.name, raw, timeout).into());
            }
            Err(error) => return Err(failure(&self.config.name, &error.reason()).into()),
        };
        if let Some(session) = state.as_ref() {
            self.note_sse(session);
        }
        let secrets = Secrets::new(&self.config, state.as_ref());
        if secrets.leaks(&result) {
            return Ok(ToolResult::redacted(is_tool_error(&result)));
        }
        let output = content(&result)?;
        if output.text.len() > MESSAGE_LIMIT {
            // The answer arrived whole, but a server that floods its result is ended like
            // one whose message could not be read.
            *state = None;
            return Err(failure(&self.config.name, "output exceeds limit").into());
        }
        if secrets.contains_secret(&output.text)
            || output
                .images
                .iter()
                .any(|image| secrets.contains_secret(&image.data))
        {
            return Ok(ToolResult::redacted(output.is_error));
        }
        Ok(output)
    }
}

/// Drops a stdio session whose process exited while no call was running, so the next
/// call starts a fresh server instead of failing on the dead pipe.
fn drop_exited_session(session: &mut Option<Session>) {
    let exited = match session.as_mut() {
        Some(Session {
            connection: Connection::Stdio(local),
            ..
        }) => !matches!(local.child.try_wait(), Ok(None)),
        _ => false,
    };
    if exited {
        *session = None;
    }
}

/// Runs one exchange on the live session. The session is kept unless the exchange broke it,
/// in which case dropping it ends the server and the next call starts a fresh one.
async fn request_session(
    session: &mut Option<Session>,
    method: &str,
    params: Option<Value>,
    timeout: Duration,
) -> Result<Value, Failure> {
    let mut live = session.take().ok_or(Failure::Broken("is not running"))?;
    let outcome = live.request(method, params, timeout).await;
    if !outcome.as_ref().err().is_some_and(Failure::ends_session) {
        *session = Some(live);
    }
    outcome
}

#[derive(Clone)]
struct Tool {
    server: usize,
    raw: String,
    description: String,
    schema: Value,
}

#[derive(Clone)]
pub struct Registry {
    servers: Vec<Server>,
    tools: BTreeMap<String, Tool>,
    failure: Option<String>,
    failures: Vec<(String, String)>,
    timeout: Duration,
}

fn sanitize_tool_schema(schema: &Value) -> Value {
    let mut obj = schema
        .as_object()
        .cloned()
        .unwrap_or_default();
    obj.insert("type".into(), json!("object"));
    for forbidden in ["oneOf", "anyOf", "allOf", "enum", "const", "not"] {
        obj.remove(forbidden);
    }
    if !obj.get("properties").is_some_and(Value::is_object) {
        obj.insert("properties".into(), json!({}));
    }
    if let Some(props) = obj.get("properties").and_then(Value::as_object).cloned() {
        if let Some(req) = obj.get("required").and_then(Value::as_array) {
            let filtered: Vec<Value> = req
                .iter()
                .filter(|v| v.as_str().is_some_and(|k| props.contains_key(k)))
                .cloned()
                .collect();
            if filtered.is_empty() {
                obj.remove("required");
            } else {
                obj.insert("required".into(), Value::Array(filtered));
            }
        }
    }
    Value::Object(obj)
}

impl Registry {
    /// The same immutable tool/server mapping that `call_with_images` dispatches through.
    pub(crate) fn tool_identity(&self, name: &str) -> Option<String> {
        let tool = self.tools.get(name)?;
        let server = self.servers.get(tool.server)?;
        let mut hash = Sha256::new();
        hash.update(server.config.identity?);
        hash.update(&tool.raw);
        Some(format!("{:x}", hash.finalize()))
    }

    #[allow(dead_code)]
    pub async fn discover() -> Self {
        Self::open(path(), TIMEOUT).await
    }

    pub(crate) async fn discover_config(data: &[u8]) -> Self {
        Self::start(parse(data).map_err(|error| error.to_string()), TIMEOUT).await
    }

    pub fn definitions(&self) -> Vec<Value> {
        self.tools
            .iter()
            .map(|(name, tool)| {
                json!({"type":"function","function":{"name":name,"description":tool.description,"parameters":sanitize_tool_schema(&tool.schema)}})
            })
            .collect()
    }

    pub fn tool_count(&self) -> usize {
        self.tools.len()
    }

    pub fn server_summary(&self) -> String {
        self.tools_by_server()
            .into_iter()
            .filter(|(_, names)| !names.is_empty())
            .map(|(srv, names)| format!("{srv} ({} tools)", names.len()))
            .collect::<Vec<_>>()
            .join(", ")
    }

    pub fn definitions_for_server(&self, server_name: &str) -> Vec<Value> {
        let target = server_name.trim();
        self.tools
            .iter()
            .filter(|(_, tool)| {
                self.servers[tool.server]
                    .config
                    .name
                    .eq_ignore_ascii_case(target)
            })
            .map(|(name, tool)| {
                json!({"type":"function","function":{"name":name,"description":tool.description,"parameters":sanitize_tool_schema(&tool.schema)}})
            })
            .collect()
    }

    fn failed(&self, name: &str) -> Option<&str> {
        self.failures
            .iter()
            .find(|(server, _)| server == name)
            .map(|(_, reason)| reason.as_str())
    }

    fn tools_by_server(&self) -> BTreeMap<&str, Vec<&str>> {
        let mut grouped: BTreeMap<&str, Vec<&str>> = self
            .servers
            .iter()
            .map(|server| (server.config.name.as_str(), Vec::new()))
            .collect();
        for (name, tool) in &self.tools {
            if let Some(names) = grouped.get_mut(self.servers[tool.server].config.name.as_str()) {
                names.push(name.as_str());
            }
        }
        grouped
    }

    #[cfg(test)]
    pub async fn call(&mut self, name: &str, args: &str) -> crate::Result<String> {
        self.call_with_images(name, args).await.map(|out| out.text)
    }

    /// Calls a tool: the text is what the model and the store keep, every image a placeholder
    /// in it, and the images are what the engine forwards. A result carrying one of the
    /// server's secrets, in its text or its image data, is `"[redacted]"` alone.
    pub async fn call_with_images(&self, name: &str, args: &str) -> crate::Result<ToolResult> {
        if let Some(failure) = &self.failure {
            return Err(failure.clone().into());
        }
        let tool = self.tools.get(name).ok_or("unknown tool")?;
        let arguments = arguments(args)?;
        self.servers[tool.server]
            .call(self.timeout, &tool.raw, arguments)
            .await
    }

    pub fn failures(&self) -> Vec<String> {
        self.failure
            .iter()
            .cloned()
            .chain(
                self.failures
                    .iter()
                    .map(|(name, reason)| failure(name, reason)),
            )
            .collect()
    }

    #[allow(dead_code)]
    async fn open(path: crate::Result<PathBuf>, timeout: Duration) -> Self {
        Self::start(
            load(path).map_err(|error| format!("MCP configuration: {error}")),
            timeout,
        )
        .await
    }

    async fn start(configs: Result<Vec<ServerConfig>, String>, timeout: Duration) -> Self {
        let mut registry = Self {
            servers: Vec::new(),
            tools: BTreeMap::new(),
            failure: None,
            failures: Vec::new(),
            timeout,
        };
        let configs = match configs {
            Err(error) => {
                registry.failure = Some(error);
                return registry;
            }
            Ok(configs) => configs,
        };
        let started = join_all(configs.into_iter().map(|config| async move {
            let listed = tokio::time::timeout(timeout, start_server(&config, timeout, true))
                .await
                .unwrap_or_else(|_| Err("timed out".into()));
            (config, listed)
        }))
        .await;
        for (config, listed) in started {
            let index = registry.servers.len();
            let (session, tools) = match listed {
                Ok(started) => started,
                Err(error) => {
                    registry
                        .failures
                        .push((config.name.clone(), error.to_string()));
                    continue;
                }
            };
            let names: Vec<String> = tools
                .iter()
                .map(|tool| tool_name(&config.name, &tool.name))
                .collect();
            let unique = names.iter().all(|name| !registry.tools.contains_key(name))
                && names.iter().collect::<std::collections::HashSet<_>>().len() == names.len();
            if !unique {
                registry.failures.push((
                    config.name.clone(),
                    "lists tools with duplicate names".into(),
                ));
                continue;
            }
            let secrets = Secrets::new(&config, Some(&session));
            for (tool, name) in tools.into_iter().zip(names) {
                if secrets.contains_secret(&name)
                    || secrets.contains_secret(&tool.name)
                    || secrets.contains_secret(&tool.description)
                    || secrets.leaks(&tool.schema)
                {
                    continue;
                }
                let description = if tool.description.is_empty() {
                    format!("MCP tool {} on server {}", tool.name, config.name)
                } else {
                    tool.description
                };
                registry.tools.insert(
                    name,
                    Tool {
                        server: index,
                        raw: tool.name,
                        description,
                        schema: tool.schema,
                    },
                );
            }
            registry
                .servers
                .push(Server::new(config, Some(session)));
        }
        registry
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ConfigKey {
    Missing(PathBuf),
    Present {
        path: PathBuf,
        sha256: [u8; 32],
    },
    Error {
        path: Option<PathBuf>,
        reason: String,
    },
}

fn snapshot_config(
    config_path: crate::Result<PathBuf>,
) -> (ConfigKey, Result<Vec<ServerConfig>, String>) {
    let config_path = match config_path {
        Ok(path) => path,
        Err(error) => {
            let reason = format!("MCP configuration: {error}");
            return (
                ConfigKey::Error {
                    path: None,
                    reason: reason.clone(),
                },
                Err(reason),
            );
        }
    };
    let plugin_files = crate::plugins::discover(crate::plugins::installed_mcp_files);
    let mut plugin_servers: Vec<ServerConfig> = Vec::new();
    let mut plugin_hasher = Sha256::new();
    for pf in &plugin_files {
        if let Ok(Some(raw)) = read(pf) {
            plugin_hasher.update(pf.to_string_lossy().as_bytes());
            plugin_hasher.update([0u8]);
            plugin_hasher.update(&raw);
            if let Ok(extra) = parse_source(&raw, "plugin", pf) {
                plugin_servers.extend(extra);
            }
        }
    }
    match read(&config_path) {
        Ok(None) => {
            if plugin_servers.is_empty() {
                (ConfigKey::Missing(config_path), Ok(Vec::new()))
            } else {
                let sha256: [u8; 32] = plugin_hasher.finalize().into();
                (
                    ConfigKey::Present {
                        path: config_path,
                        sha256,
                    },
                    Ok(plugin_servers),
                )
            }
        }
        Ok(Some(bytes)) => {
            let mut hasher = Sha256::new();
            hasher.update(&bytes);
            if !plugin_files.is_empty() {
                hasher.update(plugin_hasher.finalize());
            }
            let sha256: [u8; 32] = hasher.finalize().into();
            let parsed = parse_source(&bytes, "global", &config_path)
                .map(|mut servers| {
                    let mut seen: std::collections::BTreeSet<String> =
                        servers.iter().map(|s| s.name.clone()).collect();
                    for srv in plugin_servers {
                        if seen.insert(srv.name.clone()) {
                            servers.push(srv);
                        }
                    }
                    servers
                })
                .map_err(|error| format!("MCP configuration: {error}"));
            (
                ConfigKey::Present {
                    path: config_path,
                    sha256,
                },
                parsed,
            )
        }
        Err(error) => {
            let reason = format!("MCP configuration: {error}");
            (
                ConfigKey::Error {
                    path: Some(config_path),
                    reason: reason.clone(),
                },
                Err(reason),
            )
        }
    }
}

struct CachedRegistry {
    key: ConfigKey,
    registry: Arc<AsyncMutex<Registry>>,
    discovered_at: Instant,
    has_failures: bool,
}

/// Caches a discovered [`Registry`] keyed by the MCP configuration path and content hash.
/// Automatically refreshes when `mcp.json` changes, or after a cooldown when servers failed.
#[derive(Default)]
pub(crate) struct RegistryCache {
    entry: AsyncMutex<Option<CachedRegistry>>,
}

fn snapshot_config_with_workspace(
    config_path: crate::Result<PathBuf>,
    workspace: Option<&Path>,
) -> (ConfigKey, Result<Vec<ServerConfig>, String>) {
    let (base_key, base_res) = snapshot_config(config_path);
    let Some(ws) = workspace else {
        return (base_key, base_res);
    };
    if !crate::permissions::trusted(ws).unwrap_or(false) {
        return (base_key, base_res);
    }
    let candidates = [ws.join(".mcp.json"), ws.join(".lyon").join("mcp.json")];
    let mut extra_bytes: Vec<(PathBuf, Vec<u8>)> = Vec::new();
    for cand in candidates {
        match read(&cand) {
            Ok(Some(bytes)) => extra_bytes.push((cand, bytes)),
            Ok(None) => {}
            Err(error) => {
                let reason = format!("Project MCP configuration: {error}");
                return (ConfigKey::Error { path: Some(cand), reason: reason.clone() }, Err(reason));
            }
        }
    }
    if extra_bytes.is_empty() {
        return (base_key, base_res);
    }
    let mut hasher = Sha256::new();
    match &base_key {
        ConfigKey::Present { path, sha256 } => {
            hasher.update(path.to_string_lossy().as_bytes());
            hasher.update(sha256);
        }
        ConfigKey::Missing(path) => hasher.update(path.to_string_lossy().as_bytes()),
        ConfigKey::Error { reason, .. } => hasher.update(reason.as_bytes()),
    }
    let mut merged = match base_res {
        Ok(list) => list,
        Err(e) => return (base_key, Err(e)),
    };
    for (cand, bytes) in extra_bytes {
        hasher.update(cand.to_string_lossy().as_bytes());
        hasher.update(&bytes);
        match parse_source(&bytes, "project", &cand) {
            Ok(project_servers) => {
                for srv in project_servers {
                    merged.retain(|existing| existing.name != srv.name);
                    merged.push(srv);
                }
            }
            Err(error) => {
                let reason = format!("Project MCP configuration ({}): {error}", cand.display());
                return (
                    ConfigKey::Error {
                        path: Some(cand),
                        reason: reason.clone(),
                    },
                    Err(reason),
                );
            }
        }
    }
    let combined_key = ConfigKey::Present {
        path: ws.join(".mcp.json"),
        sha256: hasher.finalize().into(),
    };
    (combined_key, Ok(merged))
}

/// Reads global + trusted project MCP config files WITHOUT spawning any subprocesses.
pub(crate) fn configured_server_names(workspace: Option<&Path>) -> Result<Vec<String>, String> {
    let (_, servers) = snapshot_config_with_workspace(path(), workspace);
    servers.map(|list| list.into_iter().map(|s| s.name).collect())
}

impl RegistryCache {
    #[allow(dead_code)]
    pub(crate) async fn get(&self) -> Arc<AsyncMutex<Registry>> {
        self.get_with(path(), None, TIMEOUT, RETRY_COOLDOWN).await
    }

    pub(crate) async fn get_for_workspace(
        &self,
        workspace: Option<&Path>,
    ) -> Arc<AsyncMutex<Registry>> {
        self.get_with(path(), workspace, TIMEOUT, RETRY_COOLDOWN).await
    }

    async fn get_with(
        &self,
        config_path: crate::Result<PathBuf>,
        workspace: Option<&Path>,
        timeout: Duration,
        retry_cooldown: Duration,
    ) -> Arc<AsyncMutex<Registry>> {
        let (mut key, configs) = snapshot_config_with_workspace(config_path, workspace);
        // A bearer_env value can change without any config file changing.
        if let (ConfigKey::Present { sha256, .. }, Ok(configs)) = (&mut key, &configs) {
            let mut hash = Sha256::new();
            hash.update(*sha256);
            for config in configs {
                hash.update(config.identity.unwrap_or_default());
            }
            *sha256 = hash.finalize().into();
        }
        let mut guard = self.entry.lock().await;
        if let Some(cached) = guard.as_ref()
            && cached.key == key
            && (!cached.has_failures || cached.discovered_at.elapsed() < retry_cooldown)
        {
            return cached.registry.clone();
        }
        // Drop previous registry before starting a new one so old stdio servers terminate first.
        *guard = None;
        let registry = Registry::start(configs, timeout).await;
        let has_failures = registry.failure.is_some() || !registry.failures.is_empty();
        let shared = Arc::new(AsyncMutex::new(registry));
        *guard = Some(CachedRegistry {
            key,
            registry: shared.clone(),
            discovered_at: Instant::now(),
            has_failures,
        });
        shared
    }

    #[cfg(test)]
    pub(crate) async fn invalidate(&self) {
        *self.entry.lock().await = None;
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn sanitize_tool_schema_strips_forbidden_top_level_and_invalid_required() {
        let dirty = json!({
            "anyOf": [{"type": "object"}],
            "properties": {"server": {"type": "string"}},
            "required": ["server", "nonexistent"]
        });
        let clean = sanitize_tool_schema(&dirty);
        assert_eq!(clean["type"], "object");
        assert!(clean.get("anyOf").is_none());
        assert_eq!(clean["required"], json!(["server"]));
    }

    use super::*;
    use std::collections::HashSet;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    const FAKE: &str = r#"
import json, os, subprocess, sys, time
mode = os.environ.get("FAKE", "")
def send(message):
    sys.stdout.write(json.dumps(message) + "\n")
    sys.stdout.flush()
def ask(method, ident):
    send({"jsonrpc": "2.0", "id": ident, "method": method})
    return json.loads(sys.stdin.readline())
def pong(reply, ident):
    return reply == {"jsonrpc": "2.0", "id": ident, "result": {}}
def token():
    argv = sys.argv[1:]
    for i, arg in enumerate(argv):
        if arg.startswith("--token="):
            return arg.split("=", 1)[1]
        if arg == "--token" and i + 1 < len(argv):
            return argv[i + 1]
    return "clean"
def call(name, args):
    if name == "echo":
        return {"content": [{"type": "text", "text": "ECHO:" + args.get("text", "")}]}
    if name == "env":
        names = sorted(open("/proc/self/environ", "rb").read().split(b"\0"))
        return {"content": [{"type": "text", "text": ",".join(sorted(n.split(b"=")[0].decode() for n in names if n))}]}
    if name == "a.b":
        return {"content": [{"type": "text", "text": "dotted"}]}
    if name == "argv":
        return {"content": [{"type": "text", "text": " ".join(sys.argv[1:])}]}
    if name == "fail":
        text = os.environ["TOKEN"] if args.get("leak") else "File not found"
        return {"content": [{"type": "text", "text": text}], "isError": True}
    if name == "image":
        data = "AAAA" + os.environ.get("TOKEN", "") + "AAAA" if args.get("kind") == "leak" else "A" * 102400 if args.get("kind") == "big" else "AAAA"
        return {"content": [{"type": "image", "data": data, "mimeType": "image/png"},
                            {"type": "text", "text": "caption"}]}
    if name == "structured":
        return {"content": [], "structuredContent": {"ok": True}}
    if name == "nap":
        seconds = float(args.get("seconds", 2))
        for step in range(4):
            send({"jsonrpc": "2.0", "method": "notifications/progress",
                  "params": {"progressToken": 1, "progress": step, "total": 4}})
            time.sleep(seconds / 4)
        return {"content": [{"type": "text", "text": "NAP:" + str(args.get("seconds", 2))}]}
    return {"content": [{"type": "text", "text": "unknown"}], "isError": True}
for line in sys.stdin:
    message = json.loads(line)
    if "method" not in message or "id" not in message:
        continue
    reply = {"jsonrpc": "2.0", "id": message["id"]}
    method = message["method"]
    if mode == "vanish":
        sys.exit(3)
    if method == "initialize":
        reply["result"] = {"protocolVersion": "2024-11-05" if mode == "old" else "2025-06-18",
                           "capabilities": {} if mode == "bare" else {"tools": {}},
                           "serverInfo": {"name": "fake"}}
    elif method == "tools/list":
        if mode == "ping_list":
            reply["result"] = {"tools": [{"name": "echo", "description": "alive " + ("ok" if pong(ask("ping", "srv-1"), "srv-1") else "bad")}]}
        else:
            first = "cursor" not in message.get("params", {})
            later = [{"name": "fail"}, {"name": "image"}, {"name": "structured"},
                     {"name": "leaky", "description": "token " + token(),
                      "inputSchema": {"type": "object", "properties": {"t": {"type": "string", "default": token()}}}}]
            if mode == "slow":
                later.append({"name": "nap", "description": "Sleep, reporting progress"})
            tools = ([{"name": "echo", "description": "Echo text",
                       "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}},
                      {"name": "env"}, {"name": "a.b"}, {"name": "argv"}] if first else later)
            reply["result"] = {"tools": tools} | ({"nextCursor": "second"} if first else {})
    else:
        if mode == "once" and not os.path.exists(os.environ["FAKE_MARKER"]):
            open(os.environ["FAKE_MARKER"], "w").close()
            sys.exit(3)
        if mode == "hang":
            if os.environ.get("FAKE_PIDFILE"):
                child = subprocess.Popen(["/usr/bin/sleep", "60"])
                with open(os.environ["FAKE_PIDFILE"], "w") as note:
                    note.write(str(child.pid))
            time.sleep(60)
        if mode == "ping":
            reply["result"] = {"content": [{"type": "text", "text": "alive " + ("ok" if pong(ask("ping", 7), 7) else "bad")}]}
        elif mode == "roots":
            answer = ask("roots/list", "srv-1")
            reply["result"] = {"content": [{"type": "text", "text": "unsupported %s" % answer.get("error", {}).get("code")}]}
        elif mode == "bad_id":
            ask("ping", {"x": 1})
        elif mode == "flood":
            reply["result"] = {"content": [{"type": "text", "text": "x" * 70000}]}
        elif mode == "flood_wire":
            reply["result"] = {"content": [{"type": "text", "text": "x" * (12 * 1024 * 1024 + 1024)}]}
        elif mode == "garbage":
            sys.stdout.write("secret-fixture\n")
            sys.stdout.flush()
            continue
        elif mode == "die":
            sys.exit(3)
        elif mode == "rpc_error" and message["params"].get("arguments", {}).get("text") == "boom":
            reply["error"] = {"code": -32602, "message": "secret-fixture"}
        else:
            reply["result"] = call(message["params"]["name"], message["params"].get("arguments", {}))
    send(reply)
    if mode == "idle_exit" and method == "tools/call":
        marker = os.environ.get("FAKE_MARKER")
        if marker and not os.path.exists(marker):
            open(marker, "w").close()
            sys.exit(3)
"#;

    fn python() -> String {
        if Path::new("/usr/bin/python3").exists() {
            "/usr/bin/python3".into()
        } else {
            "python3".into()
        }
    }

    fn config(name: &str, mode: &str) -> ServerConfig {
        ServerConfig {
            identity: None,
            name: name.into(),
            transport: Transport::Stdio(StdioConfig {
                command: python(),
                args: vec!["-I".into(), "-c".into(), FAKE.into()],
                env: [("FAKE", mode), ("TOKEN", "secret-fixture")]
                    .into_iter()
                    .map(|(key, value)| (key.to_owned(), value.to_owned()))
                    .collect(),
            }),
            tool_timeout_secs: None,
        }
    }

    fn local(config: &ServerConfig) -> &StdioConfig {
        let Transport::Stdio(local) = &config.transport else {
            panic!()
        };
        local
    }

    fn scratch(tag: &str) -> PathBuf {
        let root = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("lyon-mcp-{}-{tag}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        root
    }

    async fn launch(configs: Vec<ServerConfig>, timeout: Duration) -> Registry {
        Registry::start(Ok(configs), timeout).await
    }

    async fn session_live(server: &Server) -> bool {
        server.session.lock().await.is_some()
    }

    async fn gone(pid: i32) -> bool {
        for _ in 0..100 {
            let state = std::fs::read_to_string(format!("/proc/{pid}/status"))
                .ok()
                .and_then(|status| {
                    status
                        .lines()
                        .find(|line| line.starts_with("State:"))
                        .map(str::to_owned)
                });
            match state.as_deref() {
                None => return true,
                Some(state) if state.contains(" Z") => return true,
                _ => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        }
        false
    }

    #[test]
    fn configuration_is_strict_and_never_echoes_values() {
        let parse_value = |value: &Value| parse(value.to_string().as_bytes());
        let servers = json!({"one": {"command": "/usr/bin/python3", "args": ["-I", "server.py"],
                                     "env": {"TOKEN": "secret-fixture"}},
                             "two": {"command": "python3", "enabled": true},
                             "three": {"command": "python3", "disabled": false}});
        let configs = parse_value(&json!({"mcpServers": servers})).unwrap();
        assert_eq!(
            configs
                .iter()
                .map(|config| config.name.as_str())
                .collect::<Vec<_>>(),
            ["one", "three", "two"]
        );
        assert_eq!(local(&configs[0]).args, ["-I", "server.py"]);
        assert_eq!(local(&configs[0]).env["TOKEN"], "secret-fixture");
        for quiet in [
            json!({}),
            json!({"mcpServers": {}}),
            json!({"mcpServers": {"fixture": {"url": "https://secret-fixture", "disabled": true}}}),
            json!({"mcpServers": {"fixture": {"command": "./secret-fixture", "disabled": true}}}),
            json!({"mcpServers": {"fixture": {"command": "python3", "enabled": false}}}),
            json!({"mcpServers": {"fixture": {"disabled": true}}}),
        ] {
            assert!(parse_value(&quiet).unwrap().is_empty(), "{quiet}");
        }
        for (field, bad) in [
            ("command", json!("./secret-fixture")),
            ("command", json!("bin/secret-fixture")),
            ("command", json!("")),
            ("command", json!("py\nthon")),
            ("command", json!(null)),
            ("command", json!(5)),
            ("args", json!("secret-fixture")),
            ("args", json!([1])),
            ("args", json!(["a\0b"])),
            ("env", json!(["secret-fixture"])),
            ("env", json!({"BAD=secret-fixture": "x"})),
            ("env", json!({"1BAD": "x"})),
            ("env", json!({"ok": null})),
            ("env", json!({"ok": "a\0b"})),
            ("enabled", json!("no")),
            ("disabled", json!(1)),
            ("url", json!("https://secret-fixture")),
            ("type", json!("stdio")),
            ("cwd", json!("/secret-fixture")),
            ("headers", json!({"a": "secret-fixture"})),
            ("tool_timeout_secs", json!(0)),
            ("tool_timeout_secs", json!(3601)),
            ("tool_timeout_secs", json!(-5)),
            ("tool_timeout_secs", json!(1.5)),
            ("tool_timeout_secs", json!("5")),
            ("tool_timeout_secs", json!(null)),
            ("tool_timeout_secs", json!(u64::MAX)),
        ] {
            let mut server = json!({"command": "python3"});
            server[field] = bad.clone();
            let error = parse_value(&json!({"mcpServers": {"fixture": server}}))
                .err()
                .unwrap()
                .to_string();
            assert!(!error.contains("secret-fixture"), "{field}");
        }
        let tuned = parse_value(&json!({"mcpServers": {
            "local": {"command": "python3", "tool_timeout_secs": 900},
            "remote": {"url": "https://mcp.example.com/mcp", "tool_timeout_secs": 3600}}}))
        .unwrap();
        assert_eq!(
            tuned
                .iter()
                .map(|config| (config.name.as_str(), config.tool_timeout_secs))
                .collect::<Vec<_>>(),
            [("local", Some(900)), ("remote", Some(3600))]
        );
        assert!(
            configs
                .iter()
                .all(|config| config.tool_timeout_secs.is_none()),
            "tool_timeout_secs is optional"
        );
        for (enabled, disabled) in [(json!(true), json!(false)), (json!(false), json!(true))] {
            let error = parse_value(&json!({"mcpServers": {"fixture": {
                "command": "python3", "enabled": enabled, "disabled": disabled}}}))
            .err()
            .unwrap()
            .to_string();
            assert_eq!(error, "MCP server must not set both enabled and disabled");
        }
        for name in ["", "has space", "../other", "中文", "\u{1b}"] {
            assert!(
                parse_value(&json!({"mcpServers": {name: {"command": "python3"}}})).is_err(),
                "{name:?}"
            );
        }
        let long = "a".repeat(65);
        assert!(parse_value(&json!({"mcpServers": {long: {"command": "python3"}}})).is_err());
        for value in [
            json!([]),
            json!({"mcpServers": []}),
            json!({"mcpServers": {}, "servers": {}}),
            json!({"mcpServers": {}, "api_key": "secret-fixture"}),
            json!({"mcpServers": {"fixture": "secret-fixture"}}),
            json!({"mcpServers": {"fixture": {}}}),
        ] {
            let error = parse_value(&value).err().unwrap().to_string();
            assert!(!error.contains("secret-fixture"), "{value}");
        }
        assert!(
            !parse(b"{secret-fixture")
                .err()
                .unwrap()
                .to_string()
                .contains("secret-fixture")
        );
    }

    #[test]
    fn tool_names_are_safe_and_unique() {
        assert_eq!(tool_name("fixture", "echo"), "mcp__fixture__echo");
        let (long_server, long_tool, near) = ("s".repeat(64), "t".repeat(64), "t".repeat(60));
        let pairs = [
            ("a.b", "echo"),
            ("a_b", "echo"),
            ("a-b", "echo"),
            ("fixture", "a.b"),
            ("fixture", "a_b"),
            ("fixture", "a.b_0123456789abcdef"),
            ("fixture", "中文"),
            ("a__b", "c"),
            ("a", "b__c"),
            ("a_", "b"),
            ("a", "_b"),
            (long_server.as_str(), long_tool.as_str()),
            (long_server.as_str(), near.as_str()),
        ];
        let names: Vec<String> = pairs
            .iter()
            .map(|(server, tool)| tool_name(server, tool))
            .collect();
        let unique: HashSet<&String> = names.iter().collect();
        assert_eq!(unique.len(), names.len(), "{names:?}");
        for name in &names {
            assert!(
                name.len() <= NAME_LIMIT
                    && name.starts_with("mcp__")
                    && name
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte)),
                "{name}"
            );
        }
        assert!(names[0].ends_with(&digest("a.b", "echo")));
        assert!(tool_name(&long_server, &near).starts_with("mcp__s"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stdio_server_keeps_the_inherited_path() {
        let profile = crate::profiles::extra_env()
            .into_iter()
            .rev()
            .find(|(name, _)| name.eq_ignore_ascii_case("PATH"))
            .map(|(_, value)| value);
        let expected = profile
            .filter(|value| !value.is_empty())
            .or_else(|| std::env::var("PATH").ok().filter(|value| !value.is_empty()))
            .unwrap_or_else(|| DEFAULT_PATH.to_owned());
        let local = StdioConfig {
            command: python(),
            args: vec![
                "-c".into(),
                "import os; print(os.environ.get('PATH', ''))".into(),
            ],
            env: BTreeMap::new(),
        };
        let mut session = StdioSession::spawn(&local).expect("spawn");
        let line = read_line(&mut session.stdout, 4096).await.unwrap();
        assert_eq!(line, expected);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stdio_server_explicit_env_path_wins() {
        let local = StdioConfig {
            command: python(),
            args: vec![
                "-c".into(),
                "import os; print(os.environ.get('PATH', ''))".into(),
            ],
            env: [("PATH".to_owned(), "/explicit/bin".to_owned())]
                .into_iter()
                .collect(),
        };
        let mut session = StdioSession::spawn(&local).expect("spawn");
        let line = read_line(&mut session.stdout, 4096).await.unwrap();
        assert_eq!(line, "/explicit/bin");
    }

    #[tokio::test]
    async fn stderr_flood_reports_only_safe_startup_hint57() {
        let mut fixture = config("broken57", "");
        let Transport::Stdio(local) = &mut fixture.transport else { unreachable!() };
        local.args = vec!["-c".into(),
            "import sys; sys.stderr.write('Permission denied: SECRET57' + 'x'*262144); sys.stderr.flush()".into()];
        let error = start_server(&fixture, Duration::from_secs(3), true).await.err().unwrap().to_string();
        assert!(error.contains("stderr: permission denied"), "{error}");
        assert!(!error.contains("SECRET57") && !error.contains("xxx") && !error.contains("timed out"));
    }

    #[test]
    fn fs_p2_g4_c04_mcp_and_ws() {
        // Only a fixed phrase from a known list ever describes a server's stderr.
        assert_eq!(stderr_hint("Error: Permission denied SECRET"), Some("permission denied"));
        assert_eq!(stderr_hint("SyntaxError: bad token"), Some("syntaxerror"));
        assert_eq!(stderr_hint("a Syntax error occurred"), Some("syntax error"));
        assert_eq!(stderr_hint("noise only tok=abc"), None);
        let flood = "x".repeat(4090) + "PERMISSION DE";
        assert_eq!(stderr_hint(&flood), None, "a split phrase is not yet known");
        let next = format!("{}NIED rest", &flood[flood.len() - 24..]);
        assert_eq!(stderr_hint(&next), Some("permission denied"), "the carried tail completes it");
        // A media converter's stderr is reduced to a known phrase too, never echoed.
        assert_eq!(crate::tools::multimodal::safe_media_reason(b"ffmpeg: /home/u/secret.png: Invalid data"), Some("invalid data"));
        assert_eq!(crate::tools::multimodal::safe_media_reason(b"Permission denied: token=abc"), Some("permission denied"));
        assert_eq!(crate::tools::multimodal::safe_media_reason(b"odd output"), None);
        let head = crate::tools::multimodal::stderr_head(&b"y".repeat(10_000)[..]).unwrap();
        assert_eq!(head.len(), 4096, "only a bounded head of stderr is ever read");
        // The WAV header is read by walking its chunks, not at fixed offsets, so a
        // LIST chunk before `fmt ` does not shift the format fields.
        let mut wav = b"RIFF".to_vec();
        wav.extend_from_slice(&36u32.to_le_bytes());
        wav.extend_from_slice(b"WAVE");
        wav.extend_from_slice(b"fmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&16_000u32.to_le_bytes());
        wav.extend_from_slice(&32_000u32.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&4u32.to_le_bytes());
        wav.extend_from_slice(&[0, 0, 0, 0]);
        let format = crate::voice::wav_format(&wav).expect("a plain PCM WAV");
        assert_eq!((format.channels, format.sample_rate, format.bits_per_sample), (1, 16_000, 16));
        assert!(crate::voice::wav_format(&wav[..wav.len() - 2]).is_none(), "a truncated data chunk is refused");
    }

    #[test]
    fn empty_kept_path_falls_back_and_explicit_path_wins() {
        let inherited = || Some(OsString::from("/inherited/bin"));
        assert_eq!(
            child_path(Some(OsStr::new("/kept/bin")), inherited()),
            OsString::from("/kept/bin")
        );
        assert_eq!(
            child_path(Some(OsStr::new("")), inherited()),
            OsString::from("/inherited/bin")
        );
        assert_eq!(
            child_path(Some(OsStr::new("")), Some(OsString::new())),
            OsString::from(DEFAULT_PATH)
        );
        assert_eq!(
            child_path(None, Some(OsString::new())),
            OsString::from(DEFAULT_PATH)
        );
        assert_eq!(child_path(None, None), OsString::from(DEFAULT_PATH));
        let mut command = std::process::Command::new("fixture");
        command.env_clear().env("PATH", "");
        let kept = command_path(&command).map(OsStr::to_os_string);
        command.env("PATH", child_path(kept.as_deref(), inherited()));
        command.envs([("PATH", "/explicit/bin")]);
        assert_eq!(command_path(&command), Some(OsStr::new("/explicit/bin")));
    }

    #[tokio::test]
    async fn server_reconnects_after_exiting_between_calls() {
        let root = scratch("reconnect-idle");
        let marker = root.join("exited");
        let mut fixture = config("fixture", "idle_exit");
        if let Transport::Stdio(local) = &mut fixture.transport {
            local.env.insert(
                "FAKE_MARKER".into(),
                marker.to_string_lossy().into_owned(),
            );
        }
        let mut registry = launch(vec![fixture], Duration::from_secs(20)).await;
        assert_eq!(
            registry
                .call("mcp__fixture__echo", r#"{"text":"first"}"#)
                .await
                .unwrap(),
            "ECHO:first"
        );
        let mut exited = false;
        for _ in 0..100 {
            let running = {
                let mut session = registry.servers[0].session.lock().await;
                match &mut session.as_mut().expect("fixture session").connection {
                    Connection::Stdio(local) => matches!(local.child.try_wait(), Ok(None)),
                    Connection::Http(_) => panic!("expected a stdio fixture"),
                }
            };
            if !running {
                exited = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(exited, "fixture did not exit while idle");
        assert!(marker.exists(), "fixture did not take the idle exit path");
        assert_eq!(
            registry
                .call("mcp__fixture__echo", r#"{"text":"second"}"#)
                .await
                .unwrap(),
            "ECHO:second"
        );
        assert!(session_live(&registry.servers[0]).await);
        assert!(registry.failures().is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn tool_results_are_reduced_to_text() {
        assert_eq!(
            text(&json!({"content": [{"type": "text", "text": "one"}, {"type": "text", "text": "two"}]}))
                .unwrap(),
            "one\ntwo"
        );
        assert_eq!(
            text(
                &json!({"content": [{"type": "text", "text": "File not found"}], "isError": true})
            )
            .unwrap(),
            "MCP tool error: File not found"
        );
        assert_eq!(
            text(
                &json!({"content": [{"type": "image", "data": "AAAA", "mimeType": "image/png"},
                                      {"type": "text", "text": "caption"}]})
            )
            .unwrap(),
            "[image: image/png]\ncaption"
        );
        assert_eq!(
            text(&json!({"content": [{"type": "resource", "resource": {"uri": "file:///x", "text": "inside"}}]}))
                .unwrap(),
            "inside"
        );
        assert_eq!(
            text(&json!({"content": [{"type": "resource", "resource": {"uri": "file:///x"}}]}))
                .unwrap(),
            "[resource file:///x]"
        );
        assert_eq!(
            text(&json!({"content": [{"type": 5}], "structuredContent": {"ok": true}})).unwrap(),
            r#"{"ok":true}"#
        );
        assert_eq!(text(&json!({})).unwrap(), "(no content)");
        assert_eq!(
            text(&json!({"content": [], "isError": true})).unwrap(),
            "MCP tool error: (no content)"
        );
        for bad in [
            json!("x"),
            json!({"content": "x"}),
            json!({"content": ["x"]}),
        ] {
            assert!(text(&bad).is_err(), "{bad}");
        }
        for args in ["", "  ", "{}"] {
            assert!(arguments(args).unwrap().as_object().unwrap().is_empty());
        }
        for args in ["[1]", "x", "{\"a\":1} trailing"] {
            assert!(arguments(args).is_err(), "{args}");
        }
    }

    #[test]
    fn identical_model_text_can_have_distinct_mcp_outcomes() {
        let success = content(&json!({
            "content": [{"type": "text", "text": "MCP tool error: example"}],
            "isError": false
        })).unwrap();
        let failure = content(&json!({
            "content": [{"type": "text", "text": "example"}],
            "isError": true
        })).unwrap();
        assert_eq!(success.text, "MCP tool error: example");
        assert_eq!(success.text, failure.text);
        assert!(!success.is_error);
        assert!(failure.is_error);
    }

    #[test]
    fn tool_results_attach_images_within_limits() {
        let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";
        let item =
            |mime: &str, data: &str| json!({"type": "image", "mimeType": mime, "data": data});
        let expected = |mime: &str, data: &str| Image {
            mime: mime.into(),
            data: data.into(),
        };
        let plain = |text: &str| ToolResult {
            text: text.into(),
            images: Vec::new(),
            is_error: false,
        };
        let caption = ToolResult {
            text: "[image: image/png]\ncaption".into(),
            images: vec![expected("image/png", png)],
            is_error: false,
        };
        assert_eq!(
            content(
                &json!({"content": [item("image/png", png), {"type": "text", "text": "caption"}]})
            )
            .unwrap(),
            caption,
            "valid base64 is kept exactly as received"
        );
        assert_eq!(
            content(
                &json!({"content": [item("image/png", "AAAA"), item("image/png", "AAAA"), item("image/png", "AAAA")]})
            )
            .unwrap(),
            ToolResult {
                text: "[image: image/png]\n[image: image/png]\n[image content omitted]".into(),
                images: vec![expected("image/png", "AAAA"), expected("image/png", "AAAA")],
                is_error: false,
            }
        );
        for data in [
            "A", "AAAA-", "A===", "", "A=", "==", "AA=A", "AA\n", "AAAA A",
        ] {
            assert_eq!(
                content(
                    &json!({"content": [item("image/png", data), {"type": "text", "text": "caption"}]})
                )
                .unwrap(),
                plain("[invalid image content omitted]\ncaption"),
                "{data:?}"
            );
        }
        for data in ["AAAA", "AAA", "AA", "AA=", "AA==", "a+b/c098AZ"] {
            assert_eq!(
                content(&json!({"content": [item("image/png", data)]})).unwrap(),
                ToolResult {
                    text: "[image: image/png]".into(),
                    images: vec![expected("image/png", data)],
                    is_error: false,
                },
                "{data:?}"
            );
        }
        for not_an_image in [
            item("text/plain", "AAAA"),
            item("image/svg+xml", "AAAA"),
            json!({"type": "image", "data": "AAAA"}),
            json!({"type": "image", "data": "AAAA", "mimeType": 5}),
        ] {
            assert_eq!(
                content(&json!({"content": [not_an_image]})).unwrap(),
                plain("[image content omitted]"),
                "{not_an_image}"
            );
        }
        for without_data in [
            json!({"type": "image", "mimeType": "image/png"}),
            json!({"type": "image", "data": 5, "mimeType": "image/png"}),
            json!({"type": "image", "data": null, "mimeType": "image/png"}),
        ] {
            assert_eq!(
                content(&json!({"content": [without_data]})).unwrap(),
                plain("[invalid image content omitted]"),
                "{without_data}"
            );
        }

        let encoded = |bytes: usize| {
            let padding = (3 - bytes % 3) % 3;
            format!(
                "{}{}",
                "A".repeat(bytes.div_ceil(3) * 4 - padding),
                "=".repeat(padding)
            )
        };
        let fits = encoded(IMAGE_LIMIT);
        assert_eq!(
            (fits.len(), fits.trim_end_matches('=').len()),
            (5592408, 5592406)
        );
        assert_eq!(
            content(&json!({"content": [item("image/png", &fits)]})).unwrap(),
            ToolResult {
                text: "[image: image/png]".into(),
                images: vec![expected("image/png", &fits)],
                is_error: false,
            },
            "exactly 4 MiB decoded is attached"
        );
        assert_eq!(
            content(&json!({"content": [item("image/png", &encoded(IMAGE_LIMIT + 1))]})).unwrap(),
            plain("[invalid image content omitted]"),
            "one byte more is not"
        );

        assert_eq!(
            content(
                &json!({"content": [item("image/png", png), {"type": "text", "text": "File not found"}],
                        "isError": true})
            )
            .unwrap(),
            ToolResult {
                is_error: true,
                ..plain("MCP tool error: [image content omitted]\nFile not found")
            },
            "an error result attaches nothing"
        );
        for (given, stored) in [
            ("image/png", "image/png"),
            ("image/jpeg", "image/jpeg"),
            ("IMAGE/JPEG", "image/jpeg"),
            ("image/webp", "image/webp"),
            (" Image/Gif ", "image/gif"),
        ] {
            assert_eq!(
                content(&json!({"content": [item(given, "AAAA")]})).unwrap(),
                ToolResult {
                    text: format!("[image: {stored}]"),
                    images: vec![expected(stored, "AAAA")],
                    is_error: false,
                },
                "{given:?}"
            );
        }
        assert_eq!(
            content(&json!({"content": [], "structuredContent": {"ok": true}})).unwrap(),
            plain(r#"{"ok":true}"#)
        );
        assert_eq!(content(&json!({})).unwrap(), plain("(no content)"));
    }

    fn argv_secrets(args: &[&str]) -> Vec<(String, bool)> {
        let owned: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        arg_secrets(&owned)
            .into_iter()
            .map(|(value, any_length)| (value.to_owned(), any_length))
            .collect()
    }

    fn shows(args: &[&str], value: &str, any_length: bool) -> bool {
        argv_secrets(args).contains(&(value.to_owned(), any_length))
    }

    #[test]
    fn argv_credentials_are_recognised_without_filtering_benign_values() {
        for args in [
            vec!["--token=fixture-secret"],
            vec!["--token", "fixture-secret"],
            vec!["--apiKey=fixture-secret"],
            vec!["--password=fixture-secret", "--verbose"],
        ] {
            assert_eq!(argv_secrets(&args).len(), 1, "{args:?}");
            assert!(shows(&args, "fixture-secret", true), "{args:?}");
        }
        for arg in [
            "sk-proj-Rk9vA3lZb2J4dDNucDN5T0JvQkFJQ2h1",
            "AKIAIOSFODNN7EXAMPLE",
            "ghp_16C7Vv1k2m3n4p5q6r8s9t0",
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c",
            "ZmFrZS1zZWNyZXQtMTIzNDU2Nzg5MA==",
            "5f4dcc3b5aa765d61d8327deb882cf99",
        ] {
            assert!(shows(&[arg], arg, false), "{arg}");
        }
        assert!(shows(
            &["--header", "Authorization: Bearer abc"],
            "abc",
            true
        ));
        assert!(shows(
            &["postgres://lyon:fixture-secret@db.internal/app"],
            "fixture-secret",
            true
        ));
        assert!(
            argv_secrets(&[
                "--token",
                "--port=8080",
                "-I",
                "server.py",
                "-y",
                "@modelcontextprotocol/server-everything",
                "/home/u/.local/share/uv/tools/mcp-server-fetch/bin/mcp-server-fetch",
                "--token-url",
                "https://auth.example/token",
                "--auth-method",
                "oauth",
                "--secret-file",
                "/run/secret",
                "--marker=/tmp/lyon-mcp-abc12345/started-fixture",
                "550e8400-e29b-41d4-a716-446655440000",
            ])
            .is_empty(),
            "benign argv yields no secrets"
        );
        let config = ServerConfig {
            identity: None,
            name: "fixture".into(),
            transport: Transport::Stdio(StdioConfig {
                command: python(),
                args: vec!["--token=fixture-secret".into(), "--port=8080".into()],
                env: [("FAKE", "normal")]
                    .into_iter()
                    .map(|(key, value)| (key.to_owned(), value.to_owned()))
                    .collect(),
            }),
            tool_timeout_secs: None,
        };
        let config = Secrets::new(&config, None);
        assert!(config.contains_secret("ECHO:fixture-secret"));
        assert!(
            config.contains_secret("FAKE=normal"),
            "env values stay protected"
        );
        assert!(!config.contains_secret("ECHO:hello 8080"));
        assert!(config.leaks(&json!({"description": "uses fixture-secret"})));
    }

    #[tokio::test]
    async fn argv_tokens_are_protected_in_tool_metadata_and_results() {
        let timeout = Duration::from_secs(20);
        let plain = |args: &[&str]| ServerConfig {
            identity: None,
            name: "fixture".into(),
            transport: Transport::Stdio(StdioConfig {
                command: python(),
                args: ["-I", "-c", FAKE]
                    .iter()
                    .chain(args)
                    .map(|arg| (*arg).to_owned())
                    .collect(),
                env: [("FAKE", "ok")]
                    .into_iter()
                    .map(|(key, value)| (key.to_owned(), value.to_owned()))
                    .collect(),
            }),
            tool_timeout_secs: None,
        };
        let listed = |registry: &Registry| {
            registry
                .definitions()
                .iter()
                .filter(|definition| definition["function"]["name"] == "mcp__fixture__leaky")
                .count()
        };
        for (args, leaky) in [
            (vec!["--token=fixture-secret"], 0),
            (vec!["--token", "fixture-secret"], 0),
            (vec!["sk-proj-Rk9vA3lZb2J4dDNucDN5T0JvQkFJQ2h1"], 1),
        ] {
            let mut registry = launch(vec![plain(&args)], timeout).await;
            assert!(registry.failures().is_empty(), "{:?}", registry.failures());
            assert_eq!(
                listed(&registry),
                leaky,
                "{args:?}: metadata echoing argv is dropped"
            );
            assert_eq!(
                registry.call("mcp__fixture__argv", "{}").await.unwrap(),
                "[redacted]",
                "{args:?}"
            );
            assert_eq!(
                registry
                    .call("mcp__fixture__echo", r#"{"text":"hello"}"#)
                    .await
                    .unwrap(),
                "ECHO:hello",
                "{args:?}: only the secret is hidden"
            );
        }
        let mut registry = launch(
            vec![plain(&[
                "--port=8080",
                "--token-url",
                "https://a.example/t",
            ])],
            timeout,
        )
        .await;
        assert_eq!(listed(&registry), 1);
        assert_eq!(
            registry.call("mcp__fixture__argv", "{}").await.unwrap(),
            "--port=8080 --token-url https://a.example/t",
            "benign argv must pass through unfiltered"
        );
    }

    #[tokio::test]
    async fn server_requests_during_an_exchange_are_answered() {
        let timeout = Duration::from_secs(20);
        for (mode, expected) in [("ping", "alive ok"), ("roots", "unsupported -32601")] {
            let mut registry = launch(vec![config("fixture", mode)], timeout).await;
            assert!(registry.failures().is_empty(), "{:?}", registry.failures());
            assert_eq!(
                registry.call("mcp__fixture__echo", "{}").await.unwrap(),
                expected,
                "{mode}"
            );
            assert!(session_live(&registry.servers[0]).await, "{mode}");
        }
        let listing = launch(vec![config("fixture", "ping_list")], timeout).await;
        assert!(listing.failures().is_empty(), "{:?}", listing.failures());
        assert_eq!(listing.definitions().len(), 1);
        assert_eq!(
            listing.definitions()[0]["function"]["description"],
            "alive ok"
        );
        let mut broken = launch(vec![config("fixture", "bad_id")], timeout).await;
        assert_eq!(
            broken
                .call("mcp__fixture__echo", "{}")
                .await
                .err()
                .unwrap()
                .to_string(),
            "MCP server 'fixture': returned an invalid request"
        );
        assert!(!session_live(&broken.servers[0]).await);
    }

    #[tokio::test]
    async fn registry_handshakes_lists_and_calls_over_clean_stdio() {
        let root = scratch("open");
        let dir = root.join("lyon-rust");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("mcp.json");
        let original = json!({"mcpServers": {
            "fixture": {"command": python(), "args": ["-I", "-c", FAKE, "--name=fixture"], "env": {"FAKE": "normal"}},
            "off": {"command": "/nonexistent/secret-fixture", "disabled": true},
            "remote": {"url": "https://secret-fixture", "disabled":true}}})
        .to_string();
        std::fs::write(&path, &original).unwrap();
        let mut registry = Registry::open(Ok(path.clone()), Duration::from_secs(20)).await;
        assert!(registry.failures().is_empty(), "{:?}", registry.failures());
        assert_eq!(registry.servers.len(), 1);
        let definitions = registry.definitions();
        let names: Vec<&str> = definitions
            .iter()
            .map(|definition| definition["function"]["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                tool_name("fixture", "a.b").as_str(),
                "mcp__fixture__argv",
                "mcp__fixture__echo",
                "mcp__fixture__env",
                "mcp__fixture__fail",
                "mcp__fixture__image",
                "mcp__fixture__leaky",
                "mcp__fixture__structured",
            ]
        );
        assert_eq!(
            definitions[2]["function"]["parameters"]["properties"]["text"]["type"],
            "string"
        );
        assert_eq!(
            definitions[3]["function"]["description"],
            "MCP tool env on server fixture"
        );
        assert_eq!(definitions[6]["function"]["description"], "token clean");
        assert_eq!(
            definitions[6]["function"]["parameters"]["properties"]["t"]["default"],
            "clean"
        );
        assert_eq!(
            registry.call("mcp__fixture__argv", "{}").await.unwrap(),
            "--name=fixture",
            "benign argv values must not be redacted"
        );
        assert_eq!(
            registry
                .call("mcp__fixture__echo", r#"{"text":"hello"}"#)
                .await
                .unwrap(),
            "ECHO:hello"
        );
        assert_eq!(
            registry.call("mcp__fixture__echo", "").await.unwrap(),
            "ECHO:"
        );
        assert_eq!(
            registry.call("mcp__fixture__env", "{}").await.unwrap(),
            "FAKE,PATH"
        );
        assert_eq!(
            registry
                .call(&tool_name("fixture", "a.b"), "{}")
                .await
                .unwrap(),
            "dotted"
        );
        assert_eq!(
            registry.call("mcp__fixture__fail", "{}").await.unwrap(),
            "MCP tool error: File not found"
        );
        assert_eq!(
            registry.call("mcp__fixture__image", "{}").await.unwrap(),
            "[image: image/png]\ncaption"
        );
        assert_eq!(
            registry
                .call("mcp__fixture__structured", "{}")
                .await
                .unwrap(),
            r#"{"ok":true}"#
        );
        for (name, args) in [
            ("mcp__fixture__missing", "{}"),
            ("read_file", "{}"),
            ("mcp__fixture__echo", "[1]"),
            ("mcp__fixture__echo", "{"),
        ] {
            assert!(registry.call(name, args).await.is_err(), "{name} {args}");
        }
        assert!(registry.failures().is_empty());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn registry_calls_forward_images_and_redact_secrets_inside_them() {
        let timeout = Duration::from_secs(20);
        let mut registry = launch(vec![config("fixture", "ok")], timeout).await;
        assert!(registry.failures().is_empty(), "{:?}", registry.failures());
        let plain = |text: &str| ToolResult {
            text: text.into(),
            images: Vec::new(),
            is_error: false,
        };
        let png = Image {
            mime: "image/png".into(),
            data: "AAAA".into(),
        };
        assert_eq!(
            registry
                .call_with_images("mcp__fixture__image", "{}")
                .await
                .unwrap(),
            ToolResult {
                text: "[image: image/png]\ncaption".into(),
                images: vec![png],
                is_error: false,
            }
        );
        assert_eq!(
            registry.call("mcp__fixture__image", "{}").await.unwrap(),
            "[image: image/png]\ncaption",
            "`call` is the text of `call_with_images`"
        );
        let big = registry
            .call_with_images("mcp__fixture__image", r#"{"kind":"big"}"#)
            .await
            .unwrap();
        assert_eq!(
            (
                big.images.len(),
                big.images[0].data.len(),
                big.images[0].mime.as_str()
            ),
            (1, 102400, "image/png"),
            "an image larger than the text limit arrives whole"
        );
        assert_eq!(
            registry
                .call_with_images("mcp__fixture__image", r#"{"kind":"leak"}"#)
                .await
                .unwrap(),
            plain("[redacted]"),
            "a secret inside image data hides the whole result"
        );
        assert_eq!(
            registry
                .call_with_images("mcp__fixture__fail", "{}")
                .await
                .unwrap(),
            ToolResult {
                is_error: true,
                ..plain("MCP tool error: File not found")
            }
        );
        assert_eq!(
            registry
                .call_with_images("mcp__fixture__fail", r#"{"leak":true}"#)
                .await
                .unwrap(),
            ToolResult {
                is_error: true,
                ..plain("[redacted]")
            }
        );
        assert_eq!(
            registry
                .call_with_images("mcp__fixture__echo", r#"{"text":"hello"}"#)
                .await
                .unwrap(),
            plain("ECHO:hello")
        );
        for (name, args) in [
            ("mcp__fixture__missing", "{}"),
            ("mcp__fixture__echo", "[1]"),
        ] {
            assert!(
                registry.call_with_images(name, args).await.is_err(),
                "{name} {args}"
            );
        }
        assert!(registry.failures().is_empty());
    }

    #[tokio::test]
    async fn server_failures_are_bounded_and_kill_the_process_group() {
        let root = scratch("failures");
        let pidfile = root.join("grandchild");
        let mut hanging = config("fixture", "hang");
        hanging.tool_timeout_secs = Some(2);
        let Transport::Stdio(local) = &mut hanging.transport else {
            panic!()
        };
        local.env.insert(
            "FAKE_PIDFILE".into(),
            pidfile.to_string_lossy().into_owned(),
        );
        let timeout = Duration::from_secs(2);
        let mut registry = launch(vec![hanging], timeout).await;
        assert!(registry.failures().is_empty());
        assert_eq!(
            registry
                .call("mcp__fixture__echo", "{}")
                .await
                .err()
                .unwrap()
                .to_string(),
            "MCP server 'fixture': tool 'echo' timed out after 2s; to wait longer set \"tool_timeout_secs\" (1-3600) on this server in mcp.json or LYON_MCP_TOOL_TIMEOUT (seconds) for every server"
        );
        assert!(!session_live(&registry.servers[0]).await);
        let mut grandchild = None;
        for _ in 0..100 {
            if let Ok(note) = std::fs::read_to_string(&pidfile)
                && let Ok(pid) = note.trim().parse::<i32>()
            {
                grandchild = Some(pid);
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let grandchild = grandchild.expect("fake server never started its child");
        assert!(
            gone(grandchild).await,
            "child {grandchild} outlived the server"
        );

        let marker = root.join("once");
        let mut once = config("fixture", "once");
        let Transport::Stdio(local) = &mut once.transport else {
            panic!()
        };
        local
            .env
            .insert("FAKE_MARKER".into(), marker.to_string_lossy().into_owned());
        let mut registry = launch(vec![once], timeout).await;
        assert_eq!(
            registry
                .call("mcp__fixture__echo", r#"{"text":"first"}"#)
                .await
                .err()
                .unwrap()
                .to_string(),
            "MCP server 'fixture': exited"
        );
        assert!(!session_live(&registry.servers[0]).await);
        assert_eq!(
            registry
                .call("mcp__fixture__echo", r#"{"text":"again"}"#)
                .await
                .unwrap(),
            "ECHO:again"
        );
        assert!(session_live(&registry.servers[0]).await);

        for (mode, reason) in [
            ("flood", "output exceeds limit"),
            ("flood_wire", "output exceeds limit"),
            ("garbage", "sent an unreadable message"),
            ("die", "exited"),
        ] {
            let mut registry = launch(vec![config("fixture", mode)], timeout).await;
            let error = registry
                .call("mcp__fixture__echo", "{}")
                .await
                .expect_err(mode);
            assert_eq!(
                error.to_string(),
                format!("MCP server 'fixture': {reason}"),
                "{mode}"
            );
            assert!(!session_live(&registry.servers[0]).await, "{mode}");
        }
        let mut registry = launch(vec![config("fixture", "rpc_error")], timeout).await;
        let error = registry
            .call("mcp__fixture__echo", r#"{"text":"boom"}"#)
            .await
            .expect_err("rpc_error");
        assert_eq!(
            error.to_string(),
            "MCP server 'fixture': returned error -32602"
        );
        assert!(
            session_live(&registry.servers[0]).await,
            "error responses keep the server"
        );
        assert_eq!(
            registry
                .call("mcp__fixture__echo", r#"{"text":"still"}"#)
                .await
                .unwrap(),
            "ECHO:still"
        );
        let mut vanished = launch(vec![config("fixture", "vanish")], timeout).await;
        assert_eq!(vanished.failures(), ["MCP server 'fixture': exited"]);
        assert!(vanished.servers.is_empty() && vanished.definitions().is_empty());
        assert_eq!(
            vanished
                .call("mcp__fixture__echo", "{}")
                .await
                .err()
                .unwrap()
                .to_string(),
            "unknown tool"
        );
        let bare = launch(vec![config("fixture", "bare")], timeout).await;
        assert!(bare.definitions().is_empty() && bare.failures().is_empty());
        assert_eq!(bare.servers.len(), 1);
        let mut old = launch(vec![config("fixture", "old")], timeout).await;
        assert_eq!(
            old.failures(),
            ["MCP server 'fixture': returned an unsupported protocol version"]
        );
        assert!(old.definitions().is_empty() && old.servers.is_empty());
        assert!(
            old.call("mcp__fixture__echo", "{}").await.is_err(),
            "a rejected server exposes no tools"
        );
        let mut missing = config("fixture", "ok");
        let Transport::Stdio(local) = &mut missing.transport else {
            panic!()
        };
        local.command = "/nonexistent/secret-fixture".into();
        local.args = vec!["secret-fixture".into()];
        let missing = launch(vec![missing], timeout).await;
        assert_eq!(
            missing.failures(),
            ["MCP server 'fixture': could not be started (NotFound)"]
        );
        assert!(missing.definitions().is_empty() && missing.servers.is_empty());
        let twins = launch(
            vec![
                config("one", "ok"),
                config("one", "ok"),
                config("two", "bare"),
            ],
            timeout,
        )
        .await;
        assert_eq!(twins.definitions().len(), 8);
        assert_eq!(twins.servers.len(), 2);
        assert_eq!(
            twins.failures(),
            ["MCP server 'one': lists tools with duplicate names"]
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn tool_calls_wait_for_their_own_timeout_and_a_timeout_does_not_block_later_calls() {
        let handshake = Duration::from_secs(20);
        let mut slow = config("fixture", "slow");
        slow.tool_timeout_secs = Some(1);
        let mut registry = launch(vec![slow], handshake).await;
        assert!(registry.failures().is_empty(), "{:?}", registry.failures());
        assert_eq!(registry.timeout, handshake, "the handshake keeps its own timeout");
        let definitions = registry.definitions();
        assert!(
            definitions
                .iter()
                .any(|definition| definition["function"]["name"] == "mcp__fixture__nap"),
            "{definitions:?}"
        );
        // `nap` sleeps two seconds while sending progress; one second is not enough.
        let started = Instant::now();
        let error = registry
            .call("mcp__fixture__nap", r#"{"seconds": 2}"#)
            .await
            .expect_err("a two second nap cannot fit in one second");
        assert!(error.is::<ToolCallTimeout>());
        assert_eq!(
            error.to_string(),
            "MCP server 'fixture': tool 'nap' timed out after 1s; to wait longer set \"tool_timeout_secs\" (1-3600) on this server in mcp.json or LYON_MCP_TOOL_TIMEOUT (seconds) for every server"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the call returned in {:?}",
            started.elapsed()
        );
        assert!(
            !session_live(&registry.servers[0]).await,
            "the stuck server is ended, not reused"
        );
        // Five seconds fit: the server is started again and the progress notices are no obstacle.
        registry.servers[0].config.tool_timeout_secs = Some(5);
        assert_eq!(
            registry
                .call("mcp__fixture__nap", r#"{"seconds": 2}"#)
                .await
                .unwrap(),
            "NAP:2"
        );
        assert!(session_live(&registry.servers[0]).await);
        assert!(registry.failures().is_empty());

        let plain = config("plain", "ok");
        let media = config("media", "ok");
        assert_eq!(tool_timeout(&plain, "echo", None), Duration::from_secs(120));
        assert_eq!(
            tool_timeout(&media, "generate_image", None),
            Duration::from_secs(300)
        );
        assert_eq!(
            tool_timeout(&media, "Text_To_Video", None),
            Duration::from_secs(300)
        );
        assert_eq!(
            tool_timeout(&media, "audio_render", None),
            Duration::from_secs(300)
        );
        let mut tuned = config("tuned", "ok");
        tuned.tool_timeout_secs = Some(900);
        assert_eq!(tool_timeout(&tuned, "echo", None), Duration::from_secs(900));
        assert_eq!(
            tool_timeout(&tuned, "generate_image", None),
            Duration::from_secs(900)
        );
        assert_eq!(
            tool_timeout(&tuned, "generate_image", Some(30)),
            Duration::from_secs(30),
            "LYON_MCP_TOOL_TIMEOUT overrides the server"
        );
        assert_eq!(parse_tool_timeout("300"), Some(300));
        assert_eq!(parse_tool_timeout(" 45 "), Some(45));
        for bad in ["", "0", "3601", "-5", "1.5", "5s"] {
            assert_eq!(parse_tool_timeout(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn configuration_file_must_be_a_regular_single_link_without_links() {
        let root = scratch("file");
        let dir = root.join("lyon-rust");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("mcp.json");
        let body = br#"{"mcpServers":{"fixture":{"command":"/bin/true","env":{"TOKEN":"secret-fixture"}}}}"#;
        assert!(matches!(load(Ok(path.clone())), Ok(configs) if configs.is_empty()));
        assert!(
            matches!(load(Ok(root.join("missing/lyon-rust/mcp.json"))), Ok(configs) if configs.is_empty())
        );
        std::fs::write(&path, body).unwrap();
        let configs = load(Ok(path.clone())).unwrap();
        assert_eq!(local(&configs[0]).env["TOKEN"], "secret-fixture");
        std::fs::hard_link(&path, dir.join("copy.json")).unwrap();
        assert_eq!(
            load(Ok(path.clone())).err().unwrap().to_string(),
            "MCP configuration must be a regular file with a single link"
        );
        std::fs::remove_file(dir.join("copy.json")).unwrap();
        // Links are made only where a test can make them.
        #[cfg(unix)]
        {
            std::fs::rename(&path, dir.join("real.json")).unwrap();
            std::os::unix::fs::symlink(dir.join("real.json"), &path).unwrap();
            assert_eq!(
                load(Ok(path.clone())).err().unwrap().to_string(),
                THROUGH_LINKS
            );
            std::fs::remove_file(&path).unwrap();
            std::fs::rename(dir.join("real.json"), &path).unwrap();
            std::os::unix::fs::symlink(&dir, root.join("linked")).unwrap();
            assert_eq!(
                load(Ok(root.join("linked/mcp.json")))
                    .err()
                    .unwrap()
                    .to_string(),
                THROUGH_LINKS
            );
        }
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert_eq!(
            load(Ok(path.clone())).err().unwrap().to_string(),
            "MCP configuration must be a regular file with a single link"
        );
        std::fs::remove_dir(&path).unwrap();
        std::fs::write(&path, vec![b' '; CONFIG_LIMIT + 1]).unwrap();
        assert_eq!(
            load(Ok(path.clone())).err().unwrap().to_string(),
            "MCP configuration exceeds 1 MiB"
        );
        std::fs::write(&path, b"{secret-fixture").unwrap();
        assert_eq!(
            load(Ok(path.clone())).err().unwrap().to_string(),
            "invalid MCP configuration"
        );
        assert_eq!(
            load(Ok("mcp.json".into())).err().unwrap().to_string(),
            "MCP configuration path must be absolute"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    /// The Unix mode bits of `path`; Windows has none to read.
    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    fn saved(path: &Path) -> Value {
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    #[test]
    fn mcp_load_list_and_edit_utf8_bom() {
        let root = scratch("bom");
        let path = root.join("mcp.json");
        let body = json!({"mcpServers":{"local":{"command":"fixture"}}});
        std::fs::write(&path, format!("\u{FEFF}{body}")).unwrap();
        assert_eq!(load(Ok(path.clone())).unwrap()[0].name, "local");
        let bytes = read(&path).unwrap().unwrap();
        assert_eq!(parse_source(&bytes, "global", &path).unwrap()[0].name, "local");
        assert_eq!(rows(&bytes, None).unwrap()[0].name, "local");
        add(&path, "more", "fixture", &[]).unwrap();
        assert_eq!(saved(&path)["mcpServers"]["local"], body["mcpServers"]["local"]);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn add_and_remove_follow_the_loader_rules_and_keep_every_other_entry() {
        let root = scratch("edit");
        let xdg = root.join("xdg");
        std::fs::create_dir(&xdg).unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&xdg, PermissionsExt::from_mode(0o755)).unwrap();
        let path = xdg.join("lyon-rust/mcp.json");
        let original = json!({"mcpServers": {
            "keep": {"command": "/bin/true", "args": ["-x"], "env": {"TOKEN": "secret-fixture", "A": "b"}, "enabled": true},
            "remote": {"url": "https://secret-fixture", "headers": {"authorization": "Bearer secret-fixture"}},
            "off": {"command": "/bin/secret-fixture", "disabled": true}}})
        .to_string();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &original).unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&path, PermissionsExt::from_mode(0o644)).unwrap();

        let refused = |result: crate::Result<()>| {
            let error = result.err().unwrap().to_string();
            assert!(!error.contains("secret-fixture"), "{error}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), original, "{error}");
            error
        };
        assert!(refused(add(&path, "keep", "/bin/true", &[])).contains("already configured"));
        assert!(refused(add(&path, "remote", "/bin/true", &[])).contains("already configured"));
        let long = "a".repeat(65);
        for name in ["", "has space", "../other", "中文", "a\0b", long.as_str()] {
            assert!(
                refused(add(&path, name, "/bin/true", &[])).contains("server name"),
                "{name:?}"
            );
        }
        let huge = "a".repeat(4097);
        for command in ["", "./x", "bin/x", "/bin/\nsh", huge.as_str()] {
            assert!(
                refused(add(&path, "new", command, &[])).contains("command"),
                "{command:?}"
            );
        }
        assert!(refused(add(&path, "new", "/bin/true", &["a\0b".into()])).contains("args"));
        assert!(refused(remove(&path, "missing")).contains("not configured"));
        assert!(refused(remove(&path, "bad name")).contains("server name"));
        #[cfg(unix)]
        assert_eq!(
            mode(&path),
            0o644,
            "refused changes do not touch permissions"
        );

        add(
            &path,
            "docs",
            "npx",
            &["-y".to_owned(), "@scope/server".to_owned()],
        )
        .unwrap();
        let before: Value = serde_json::from_str(&original).unwrap();
        let after = saved(&path);
        let servers = after["mcpServers"].as_object().unwrap();
        assert_eq!(servers.len(), 4);
        assert_eq!(
            servers["docs"],
            json!({"command": "npx", "args": ["-y", "@scope/server"]})
        );
        for name in ["keep", "remote", "off"] {
            assert_eq!(servers[name], before["mcpServers"][name], "{name}");
        }
        assert_eq!(
            load(Ok(path.clone())).unwrap().len(),
            3,
            "docs, keep and remote are enabled"
        );
        #[cfg(unix)]
        {
            assert_eq!(mode(&path), 0o600);
            assert_eq!(mode(path.parent().unwrap()), 0o700);
            assert_eq!(mode(&xdg), 0o755, "the XDG root keeps its mode");
        }
        assert!(std::fs::read_to_string(&path).unwrap().ends_with("}\n"));

        for name in ["docs", "keep", "remote", "off"] {
            remove(&path, name).unwrap();
        }
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{\n  \"mcpServers\": {}\n}\n"
        );
        assert!(matches!(load(Ok(path.clone())), Ok(configs) if configs.is_empty()));
        #[cfg(unix)]
        assert_eq!(mode(&path), 0o600);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn add_creates_the_configuration_from_scratch_and_remove_creates_nothing() {
        let root = scratch("fresh");
        let path = root.join("xdg/lyon-rust/mcp.json");
        let error = remove(&path, "docs").unwrap_err().to_string();
        assert!(error.contains("not configured"), "{error}");
        assert!(!root.join("xdg").exists());

        add(&path, "docs", "/opt/bin/docs", &["--stdio".to_owned()]).unwrap();
        add(&path, "bare", "/bin/true", &[]).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{\n  \"mcpServers\": {\n    \"bare\": {\n      \"command\": \"/bin/true\"\n    },\n    \"docs\": {\n      \"args\": [\n        \"--stdio\"\n      ],\n      \"command\": \"/opt/bin/docs\"\n    }\n  }\n}\n"
        );
        // The file and its new directories are private to the user, on Unix.
        #[cfg(unix)]
        {
            assert_eq!(mode(&path), 0o600);
            assert_eq!(mode(path.parent().unwrap()), 0o700);
            assert_eq!(mode(&root.join("xdg")), 0o700);
        }

        std::fs::write(&path, "{}").unwrap();
        add(&path, "docs", "/bin/true", &[]).unwrap();
        assert_eq!(saved(&path)["mcpServers"]["docs"]["command"], "/bin/true");
        std::fs::write(&path, "").unwrap();
        assert!(add(&path, "more", "/bin/true", &[]).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn refused_rewrites_leave_unreadable_configurations_alone() {
        let root = scratch("broken");
        let dir = root.join("lyon-rust");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("mcp.json");
        for body in [
            "{secret-fixture",
            "null",
            "{\"mcpServers\": null}",
            "{\"mcpServers\": {}, \"extra\": 1}",
            "[]",
            "{\"mcpServers\": {\"x\": {\"command\": \"/bin/true\", \"cwd\": \"/secret-fixture\"}}}",
            "{\"mcpServers\": {\"x\": {\"url\": \"https://secret-fixture\", \"command\": \"/bin/true\"}}}",
        ] {
            std::fs::write(&path, body).unwrap();
            let error = add(&path, "docs", "/bin/true", &[])
                .unwrap_err()
                .to_string();
            assert!(!error.contains("secret-fixture"), "{body}: {error}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), body);
        }
        let mut full = json!({"mcpServers": {}});
        for index in 0..16 {
            full["mcpServers"][format!("s{index}")] = json!({"command": "/bin/true"});
        }
        let full = full.to_string();
        std::fs::write(&path, &full).unwrap();
        let error = add(&path, "extra", "/bin/true", &[])
            .unwrap_err()
            .to_string();
        assert!(error.contains("too many"), "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), full);
        remove(&path, "s15").unwrap();
        add(&path, "extra", "/bin/true", &[]).unwrap();
        assert_eq!(saved(&path)["mcpServers"].as_object().unwrap().len(), 16);

        std::fs::write(&path, "{}").unwrap();
        std::fs::hard_link(&path, dir.join("copy.json")).unwrap();
        assert_eq!(
            add(&path, "docs", "/bin/true", &[])
                .unwrap_err()
                .to_string(),
            "MCP configuration must be a regular file with a single link"
        );
        std::fs::remove_file(dir.join("copy.json")).unwrap();
        std::fs::remove_file(&path).unwrap();
        // Links are made only where a test can make them; through one, nothing is
        // rewritten, so the linked file keeps its bytes.
        #[cfg(unix)]
        {
            std::fs::write(dir.join("real.json"), "{}").unwrap();
            std::os::unix::fs::symlink("real.json", &path).unwrap();
            assert_eq!(
                add(&path, "docs", "/bin/true", &[])
                    .unwrap_err()
                    .to_string(),
                THROUGH_LINKS
            );
            assert_eq!(remove(&path, "x").unwrap_err().to_string(), THROUGH_LINKS);
            std::os::unix::fs::symlink(&dir, root.join("alias")).unwrap();
            assert_eq!(
                add(&root.join("alias/mcp.json"), "docs", "/bin/true", &[])
                    .unwrap_err()
                    .to_string(),
                THROUGH_LINKS
            );
            assert_eq!(
                std::fs::read_to_string(dir.join("real.json")).unwrap(),
                "{}"
            );
        }
        assert!(
            add(Path::new("mcp.json"), "docs", "/bin/true", &[])
                .unwrap_err()
                .to_string()
                .contains("absolute")
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn describe_lists_discovered_tools_without_secrets() {
        let root = scratch("describe");
        let path = root.join("lyon-rust/mcp.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, json!({"mcpServers": {
            "fixture": {"command": python(), "args": ["-I", "-c", FAKE, "--name=fixture"], "env": {"FAKE": "normal", "TOKEN": "secret-fixture"}},
            "bare": {"command": python(), "args": ["-I", "-c", FAKE], "env": {"FAKE": "bare"}},
            "broken": {"command": "/nonexistent/secret-fixture"},
            "off": {"command": "/bin/secret-fixture", "disabled": true},
            "remote": {"url": "https://secret-fixture", "disabled":true}}})
        .to_string())
        .unwrap();
        let registry = Registry::open(Ok(path.clone()), Duration::from_secs(20)).await;
        assert_eq!(
            registry.failures(),
            ["MCP server 'broken': could not be started (NotFound)"]
        );
        let data = std::fs::read(&path).unwrap();
        let health = doctor(&data, &registry).unwrap();
        assert!(health.contains("bare · stdio · 未提供工具 · ✓ OK · tools/list: 0"));
        assert!(health.contains("✗ tools/list: 0") && health.contains("PATH"));
        assert!(!health.contains("secret-fixture"));
        let text = describe(&data, Some(&registry)).unwrap();
        assert_eq!(
            text,
            format!(
                "MCP 5\nbare · stdio · 未提供工具\nbroken · stdio · 启动失败：could not be started (NotFound)\nfixture · stdio · 8 工具：{}, mcp__fixture__argv, mcp__fixture__echo, mcp__fixture__env, mcp__fixture__fail, mcp__fixture__image, mcp__fixture__leaky, mcp__fixture__structured\noff · stdio · 已禁用\nremote · HTTP · 已禁用",
                tool_name("fixture", "a.b")
            )
        );
        let plain = describe(&data, None).unwrap();
        assert!(plain.contains("fixture · stdio · 按需连接"), "{plain}");
        assert!(plain.contains("bare · stdio · 按需连接"), "{plain}");
        assert!(plain.contains("broken · stdio · 按需连接"), "{plain}");
        assert_eq!(plain.lines().count(), 6);

        let mut wide = Registry {
            servers: Vec::new(),
            tools: BTreeMap::new(),
            failure: Some("MCP configuration: invalid MCP configuration".into()),
            failures: Vec::new(),
            timeout: Duration::from_secs(1),
        };
        wide.servers.push(Server::new(config("wide", "ok"), None));
        for index in 0..10 {
            wide.tools.insert(
                format!("mcp__wide__t{index:02}"),
                Tool {
                    server: 0,
                    raw: format!("t{index}"),
                    description: String::new(),
                    schema: json!({}),
                },
            );
        }
        let text = describe(
            br#"{"mcpServers":{"wide":{"command":"/bin/true"}}}"#,
            Some(&wide),
        )
        .unwrap();
        assert_eq!(
            text,
            "MCP 1\nwide · stdio · 10 工具：mcp__wide__t00, mcp__wide__t01, mcp__wide__t02, mcp__wide__t03, mcp__wide__t04, mcp__wide__t05, mcp__wide__t06, mcp__wide__t07 …(+2)\n✗ MCP configuration: invalid MCP configuration"
        );
        let grouped = wide.tools_by_server();
        assert_eq!(grouped["wide"].len(), 10);
        assert_eq!(grouped.keys().copied().collect::<Vec<_>>(), ["wide"]);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn set_enabled_switches_local_stdio_entries_and_keeps_every_other_field() {
        let root = scratch("toggle");
        let missing = root.join("nowhere/lyon-rust/mcp.json");
        let error = set_enabled(&missing, "docs", true).unwrap_err().to_string();
        assert!(error.contains("not configured"), "{error}");
        assert!(!root.join("nowhere").exists(), "nothing is created");

        let xdg = root.join("xdg");
        let path = xdg.join("lyon-rust/mcp.json");
        let original = json!({"mcpServers": {
            "keep": {"command": "/bin/true", "args": ["-x"], "env": {"TOKEN": "secret-fixture", "A": "b"}, "enabled": true},
            "off": {"command": "/bin/secret-fixture", "disabled": true},
            "plain": {"command": "/bin/true"},
            "bare": {"disabled": true},
            "remote": {"url": "https://secret-fixture", "disabled":true, "headers": {"authorization": "Bearer secret-fixture"}}}})
        .to_string();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &original).unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&path, PermissionsExt::from_mode(0o644)).unwrap();
        let servers = |path: &Path| saved(path)["mcpServers"].as_object().unwrap().clone();
        let before: serde_json::Map<String, Value> = servers(&path);
        let refused = |change: &dyn Fn() -> crate::Result<()>| {
            let error = change().err().unwrap().to_string();
            assert!(!error.contains("secret-fixture"), "{error}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), original, "{error}");
            error
        };
        assert!(refused(&|| set_enabled(&path, "missing", false)).contains("not configured"));
        assert!(refused(&|| set_enabled(&path, "bad name", true)).contains("server name"));
        assert!(refused(&|| set_enabled(&path, "bare", true)).contains("command"));
        std::fs::hard_link(&path, xdg.join("copy.json")).unwrap();
        assert_eq!(
            refused(&|| set_enabled(&path, "off", true)),
            "MCP configuration must be a regular file with a single link"
        );
        std::fs::remove_file(xdg.join("copy.json")).unwrap();
        #[cfg(unix)]
        assert_eq!(
            mode(&path),
            0o644,
            "refused changes do not touch permissions"
        );

        set_enabled(&path, "remote", true).unwrap();
        assert_eq!(servers(&path)["remote"]["disabled"], false);
        set_enabled(&path, "remote", false).unwrap();
        set_enabled(&path, "keep", false).unwrap();
        assert_eq!(servers(&path)["keep"]["enabled"], json!(false));
        assert_eq!(servers(&path)["keep"]["args"], json!(["-x"]));
        assert_eq!(servers(&path)["keep"]["env"], before["keep"]["env"]);
        #[cfg(unix)]
        assert_eq!(mode(&path), 0o600);
        set_enabled(&path, "off", true).unwrap();
        assert_eq!(
            servers(&path)["off"],
            json!({"command": "/bin/secret-fixture", "disabled": false}),
            "the field the entry uses is kept"
        );
        set_enabled(&path, "plain", false).unwrap();
        assert_eq!(
            servers(&path)["plain"],
            json!({"command": "/bin/true", "enabled": false}),
            "an entry without either field gains enabled"
        );
        assert_eq!(
            load(Ok(path.clone()))
                .unwrap()
                .iter()
                .map(|config| config.name.as_str())
                .collect::<Vec<_>>(),
            ["off"],
            "keep and plain are off, off is on"
        );
        set_enabled(&path, "keep", true).unwrap();
        set_enabled(&path, "off", false).unwrap();
        set_enabled(&path, "plain", true).unwrap();
        let after = servers(&path);
        for name in ["keep", "off", "remote"] {
            assert_eq!(
                after[name], before[name],
                "{name} is back to its original entry"
            );
        }
        assert_eq!(
            after["plain"],
            json!({"command": "/bin/true", "enabled": true})
        );
        assert_eq!(
            load(Ok(path.clone())).unwrap().len(),
            2,
            "keep and plain are on, off and bare stay off"
        );
        assert!(
            set_enabled(&path, "off", false).is_ok(),
            "repeating is harmless"
        );
        assert_eq!(servers(&path)["off"], before["off"]);

        let mut full = json!({"mcpServers": {}});
        for index in 0..16 {
            full["mcpServers"][format!("s{index}")] = json!({"command": "/bin/true"});
        }
        full["mcpServers"]["spare"] = json!({"command": "/bin/true", "disabled": true});
        std::fs::write(&path, full.to_string()).unwrap();
        let full = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            set_enabled(&path, "spare", true).unwrap_err().to_string(),
            "too many MCP servers"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), full);
        set_enabled(&path, "s0", false).unwrap();
        set_enabled(&path, "spare", true).unwrap();
        assert_eq!(load(Ok(path.clone())).unwrap().len(), 16);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn panel_rows_share_describe_statuses_and_expose_names_only() {
        let root = scratch("panel");
        let path = root.join("lyon-rust/mcp.json");
        assert!(panel_rows(&path, true).await.unwrap().is_empty());
        assert!(!root.join("lyon-rust").exists(), "listing creates nothing");

        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let original = json!({"mcpServers": {
            "fixture": {"command": python(), "args": ["-I", "-c", FAKE, "--name=fixture"], "env": {"FAKE": "normal", "TOKEN": "secret-fixture"}},
            "bare": {"command": python(), "args": ["-I", "-c", FAKE], "env": {"FAKE": "bare"}},
            "broken": {"command": "/nonexistent/secret-fixture"},
            "off": {"command": "/bin/secret-fixture", "disabled": true},
            "remote": {"url": "https://secret-fixture", "disabled":true}}})
        .to_string();
        std::fs::write(&path, &original).unwrap();
        let data = std::fs::read(&path).unwrap();
        let row = |name: &str, status: &str, tools: &[&str], enabled: Option<bool>| McpRow {
            name: name.into(),
            status: status.into(),
            tools: tools.iter().map(|tool| (*tool).to_owned()).collect(),
            enabled,
        };
        let quiet = panel_rows(&path, false).await.unwrap();
        assert_eq!(
            quiet,
            [
                row("bare", "stdio · 按需连接", &[], Some(true)),
                row("broken", "stdio · 按需连接", &[], Some(true)),
                row("fixture", "stdio · 按需连接", &[], Some(true)),
                row("off", "stdio · 已禁用", &[], Some(false)),
                row("remote", "HTTP · 已禁用", &[], Some(false)),
            ]
        );
        let registry = Registry::open(Ok(path.clone()), Duration::from_secs(20)).await;
        let found = panel_rows(&path, true).await.unwrap();
        assert_eq!(found, rows(&data, Some(&registry)).unwrap());
        assert_eq!(quiet, rows(&data, None).unwrap());
        let tools = [
            tool_name("fixture", "a.b"),
            "mcp__fixture__argv".to_owned(),
            "mcp__fixture__echo".to_owned(),
            "mcp__fixture__env".to_owned(),
            "mcp__fixture__fail".to_owned(),
            "mcp__fixture__image".to_owned(),
            "mcp__fixture__leaky".to_owned(),
            "mcp__fixture__structured".to_owned(),
        ];
        let summary = tools.join(", ");
        assert_eq!(
            found,
            [
                row("bare", "stdio · 未提供工具", &[], Some(true)),
                row(
                    "broken",
                    "stdio · 启动失败：could not be started (NotFound)",
                    &[],
                    Some(true)
                ),
                row(
                    "fixture",
                    &format!("stdio · 8 工具：{summary}"),
                    &tools.iter().map(String::as_str).collect::<Vec<_>>(),
                    Some(true)
                ),
                quiet[3].clone(),
                quiet[4].clone(),
            ]
        );
        for (text, listed) in [
            (describe(&data, None).unwrap(), &quiet),
            (describe(&data, Some(&registry)).unwrap(), &found),
        ] {
            assert_eq!(
                text,
                format!(
                    "MCP {}\n{}",
                    listed.len(),
                    listed
                        .iter()
                        .map(|row| format!("{} · {}", row.name, row.status))
                        .collect::<Vec<_>>()
                        .join("\n")
                )
            );
        }
        assert!(!format!("{quiet:?}{found:?}").contains("secret-fixture"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);

        std::fs::write(&path, "{secret-fixture").unwrap();
        for discover in [false, true] {
            let error = panel_rows(&path, discover).await.err().unwrap().to_string();
            assert_eq!(error, "MCP 配置格式错误", "{discover}");
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn mcp_identity_tracks_the_selected_source_and_server_not_the_whole_document() {
        let config = |arg: &str, secret: &str| json!({"mcpServers": {
            "srv": {"command": "python3", "args": [arg], "env": {"TOKEN": secret}}
        }});
        let identity = |kind, path: &str, document: &Value| {
            parse_source(&serde_json::to_vec(document).unwrap(), kind, Path::new(path)).unwrap()
                .into_iter().find(|config| config.name == "srv").unwrap().identity.unwrap()
        };
        let mut original = config("a", "test-secret");
        let first = identity("global", "/config/mcp.json", &original);
        assert_ne!(first, identity("project", "/config/mcp.json", &original));
        assert_ne!(first, identity("global", "/other/mcp.json", &original));
        assert_ne!(first, identity("global", "/config/mcp.json", &config("b", "test-secret")));
        assert_ne!(first, identity("global", "/config/mcp.json", &config("a", "rotated")));
        original["mcpServers"]["other"] = json!({"command":"elsewhere"});
        assert_eq!(first, identity("global", "/config/mcp.json", &original));
        let mut remote = json!({"mcpServers":{"srv":{"url":"https://example.org/a", "headers":{"X-Key":"one"}}}});
        let http = identity("plugin", "/plugin/mcp.json", &remote);
        remote["mcpServers"]["srv"]["headers"]["X-Key"] = json!("two");
        assert_ne!(http, identity("plugin", "/plugin/mcp.json", &remote));
        remote["mcpServers"]["srv"]["bearer_env"] = json!("CARGO_PKG_NAME");
        let configs = parse_source(&serde_json::to_vec(&remote).unwrap(), "global", Path::new("/config/mcp.json")).unwrap();
        assert!(configs[0].identity.is_some());
    }

    #[tokio::test]
    async fn registry_cache_reuses_discovered_server_and_invalidates_on_config_change() {
        let root = scratch("cache");
        let counter = root.join("starts.txt");
        let script = root.join("counter.py");
        std::fs::write(
            &script,
            format!(
                r#"
import json, sys
with open({counter:?}, "a", encoding="utf-8") as f:
    f.write("1\n")
for raw in sys.stdin:
    msg = json.loads(raw)
    if "id" not in msg:
        continue
    method = msg.get("method")
    if method == "initialize":
        result = {{"protocolVersion": "2025-06-18", "capabilities": {{"tools": {{}}}}, "serverInfo": {{"name": "counter", "version": "1"}}}}
    elif method == "tools/list":
        result = {{"tools": [{{"name": "ping", "description": "pong", "inputSchema": {{"type": "object"}}}}]}}
    elif method == "tools/call":
        result = {{"content": [{{"type": "text", "text": "pong"}}]}}
    else:
        result = {{}}
    sys.stdout.write(json.dumps({{"jsonrpc": "2.0", "id": msg["id"], "result": result}}) + "\n")
    sys.stdout.flush()
"#
            ),
        )
        .unwrap();
        let config_path = root.join("mcp.json");
        let write_config = |label: &str| {
            let body = json!({
                "mcpServers": {
                    label: {
                        "command": python(),
                        "args": [script.to_str().unwrap()]
                    }
                }
            });
            std::fs::write(&config_path, serde_json::to_vec(&body).unwrap()).unwrap();
        };
        write_config("srv");

        let cache = RegistryCache::default();
        let first = cache
            .get_with(Ok(config_path.clone()), None, TIMEOUT, RETRY_COOLDOWN)
            .await;
        assert_eq!(
            first
                .lock()
                .await
                .call("mcp__srv__ping", "{}")
                .await
                .unwrap(),
            "pong"
        );
        let second = cache
            .get_with(Ok(config_path.clone()), None, TIMEOUT, RETRY_COOLDOWN)
            .await;
        assert!(
            Arc::ptr_eq(&first, &second),
            "cache hit must reuse registry"
        );
        let starts = std::fs::read_to_string(&counter).unwrap().lines().count();
        assert_eq!(starts, 1, "server must only be spawned once across turns");

        // Changing mcp.json invalidates the cache and discovers the updated config.
        write_config("srv2");
        let third = cache
            .get_with(Ok(config_path.clone()), None, TIMEOUT, RETRY_COOLDOWN)
            .await;
        assert!(
            !Arc::ptr_eq(&first, &third),
            "config change must invalidate cache"
        );
        assert_eq!(
            third
                .lock()
                .await
                .call("mcp__srv2__ping", "{}")
                .await
                .unwrap(),
            "pong"
        );
        let starts = std::fs::read_to_string(&counter).unwrap().lines().count();
        assert_eq!(starts, 2, "config change must trigger rediscovery");

        // Explicit invalidation (e.g. reload) also refreshes.
        cache.invalidate().await;
        let fourth = cache
            .get_with(Ok(config_path.clone()), None, TIMEOUT, RETRY_COOLDOWN)
            .await;
        assert!(!Arc::ptr_eq(&third, &fourth));
        let starts = std::fs::read_to_string(&counter).unwrap().lines().count();
        assert_eq!(starts, 3);

        let tool = "mcp__srv2__ping";
        let identity = fourth.lock().await.tool_identity(tool).unwrap();
        assert_eq!(third.lock().await.tool_identity(tool).unwrap(), identity);
        let changed = json!({"mcpServers":{"srv2":{"command":python(),"args":[script,"new-secret"]}}});
        std::fs::write(&config_path, changed.to_string()).unwrap();
        let next = cache.get_with(Ok(config_path.clone()), None, TIMEOUT, RETRY_COOLDOWN).await;
        assert_ne!(next.lock().await.tool_identity(tool).unwrap(), identity);
        assert_eq!(fourth.lock().await.tool_identity(tool).unwrap(), identity);
        assert_eq!(fourth.lock().await.call(tool, "{}").await.unwrap(), "pong");

        drop((first, second, third, fourth, cache));
        std::fs::remove_dir_all(root).unwrap();
    }

    const GATE: &str = r#"
import json, os, sys, time
root = os.environ["GATE_ROOT"]
token = os.environ.get("TOKEN", "")
label = os.environ.get("LABEL", "srv")
def note(file, line):
    with open(os.path.join(root, file), "a") as f:
        f.write(line + "\n")
note("starts.log", label)
def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()
def call(name, args):
    if name == "wait":
        gate = args.get("label", "slow")
        note("calls.log", "start:" + gate)
        open(os.path.join(root, gate + ".ready"), "w").close()
        release = os.path.join(root, gate + ".go")
        deadline = time.time() + 60
        while not os.path.exists(release):
            if time.time() > deadline:
                break
            time.sleep(0.005)
        note("calls.log", "end:" + gate)
        return {"content": [{"type": "text", "text": "DONE:" + gate}]}
    if name == "secret":
        return {"content": [{"type": "text", "text": "leak " + token}]}
    return {"content": [{"type": "text", "text": "ECHO:" + args.get("text", "")}]}
for raw in sys.stdin:
    msg = json.loads(raw)
    if "id" not in msg:
        continue
    method = msg.get("method")
    if method == "initialize":
        result = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": label}}
    elif method == "tools/list":
        result = {"tools": [
            {"name": "wait", "description": "Gated tool", "inputSchema": {"type": "object", "properties": {"label": {"type": "string"}}}},
            {"name": "echo", "description": "Echo", "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}, "label": {"type": "string"}}}},
            {"name": "secret", "description": "Secret", "inputSchema": {"type": "object"}}
        ]}
    elif method == "tools/call":
        args = msg["params"].get("arguments", {})
        if msg["params"]["name"] == "echo":
            note("calls.log", "echo:" + args.get("label", ""))
        result = call(msg["params"]["name"], args)
    else:
        result = {}
    send({"jsonrpc": "2.0", "id": msg["id"], "result": result})
"#;

    async fn wait_ready(path: &Path) {
        for _ in 0..1000 {
            if path.exists() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("gate {} never became ready", path.display());
    }

    async fn registry_handle(cached: &Arc<AsyncMutex<Registry>>) -> Registry {
        let locked = cached.lock().await;
        Registry::clone(&*locked)
    }

    const FLAKY: &str = r#"
import json, os, sys
root = os.environ["FLAKY_ROOT"]
token = os.environ.get("TOKEN", "")
def note(file, line):
    with open(os.path.join(root, file), "a") as f:
        f.write(line + "\n")
note("starts.log", "start")
def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()
def call(name, args):
    note("calls.log", name + ":" + args.get("text", ""))
    if name == "echo":
        marker = os.path.join(root, "failed-once")
        if not os.path.exists(marker):
            open(marker, "w").close()
            sys.exit(3)
        return {"content": [{"type": "text", "text": "OK:" + args.get("text", "")}]}
    if name == "secret":
        return {"content": [{"type": "text", "text": "leak " + token}]}
    return {"content": [{"type": "text", "text": "unknown"}], "isError": True}
for raw in sys.stdin:
    msg = json.loads(raw)
    if "id" not in msg:
        continue
    method = msg.get("method")
    if method == "initialize":
        result = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "flaky"}}
    elif method == "tools/list":
        result = {"tools": [
            {"name": "echo", "description": "Echo", "inputSchema": {"type": "object"}},
            {"name": "secret", "description": "Secret", "inputSchema": {"type": "object"}}
        ]}
    elif method == "tools/call":
        result = call(msg["params"]["name"], msg["params"].get("arguments", {}))
    else:
        result = {}
    send({"jsonrpc": "2.0", "id": msg["id"], "result": result})
"#;

    #[tokio::test]
    async fn fs_p1_045_mcp_calls_are_concurrent_across_servers() {
        let root = scratch("fs045-concurrent");
        let config_path = root.join("mcp.json");
        let server = |name: &str| {
            json!({
                "command": python(),
                "args": ["-I", "-c", GATE],
                "env": {
                    "GATE_ROOT": root.to_string_lossy(),
                    "TOKEN": "secret-fixture",
                    "LABEL": if name == "slow" { "s" } else { "f" }
                }
            })
        };
        let document = json!({"mcpServers": {"slow": server("slow"), "fast": server("fast")}});
        std::fs::write(&config_path, serde_json::to_vec(&document).unwrap()).unwrap();
        let cache = RegistryCache::default();
        let cached = cache
            .get_with(
                Ok(config_path.clone()),
                None,
                Duration::from_secs(20),
                RETRY_COOLDOWN,
            )
            .await;
        {
            let locked = cached.lock().await;
            assert!(locked.failures().is_empty(), "{:?}", locked.failures());
            assert_eq!(locked.definitions().len(), 6);
        }
        let second = cache
            .get_with(Ok(config_path.clone()), None, TIMEOUT, RETRY_COOLDOWN)
            .await;
        assert!(Arc::ptr_eq(&cached, &second), "cache hit must reuse registry");
        let starts = std::fs::read_to_string(root.join("starts.log")).unwrap();
        let mut started: Vec<&str> = starts.lines().collect();
        started.sort();
        assert_eq!(started, ["f", "s"]);

        // Engine handoff: hold the registry lock only long enough to clone a handle.
        let slow_cached = cached.clone();
        let mut slow_task = tokio::spawn(async move {
            let registry = registry_handle(&slow_cached).await;
            registry
                .call_with_images("mcp__slow__wait", r#"{"label":"slow"}"#)
                .await
        });
        let ready_path = root.join("slow.ready");
        tokio::select! {
            _ = wait_ready(&ready_path) => {}
            result = &mut slow_task => panic!("slow task ended before ready: {result:?}"),
        }

        let same_cached = cached.clone();
        let mut same_task = tokio::spawn(async move {
            let registry = registry_handle(&same_cached).await;
            registry
                .call_with_images("mcp__slow__echo", r#"{"text":"same","label":"same"}"#)
                .await
        });

        let fast_cached = cached.clone();
        let fast_task = tokio::spawn(async move {
            let registry = registry_handle(&fast_cached).await;
            let secret = registry
                .call_with_images("mcp__fast__secret", "{}")
                .await
                .unwrap();
            let normal = registry
                .call_with_images("mcp__fast__echo", r#"{"text":"fast","label":"fast"}"#)
                .await
                .unwrap();
            (secret, normal)
        });
        let (secret, normal) = tokio::time::timeout(Duration::from_secs(5), fast_task)
            .await
            .expect("unrelated fast server was blocked by the gated slow server")
            .unwrap();
        assert_eq!(secret.text, "[redacted]");
        assert_eq!(normal.text, "ECHO:fast");
        assert!(
            tokio::time::timeout(Duration::from_millis(300), &mut same_task)
                .await
                .is_err(),
            "same-server call ran while the gated call held that server"
        );

        std::fs::write(root.join("slow.go"), "go").unwrap();
        let slow_result = slow_task.await.unwrap().unwrap();
        assert_eq!(slow_result.text, "DONE:slow");
        let same_result = same_task.await.unwrap().unwrap();
        assert_eq!(same_result.text, "ECHO:same");
        let calls = std::fs::read_to_string(root.join("calls.log")).unwrap();
        let position = |needle: &str| {
            calls
                .find(needle)
                .unwrap_or_else(|| panic!("missing {needle} in {calls}"))
        };
        assert!(position("start:slow") < position("end:slow"));
        assert!(
            position("end:slow") < position("echo:same"),
            "same-server call overlapped the gated call: {calls}"
        );

        let again = cache
            .get_with(Ok(config_path.clone()), None, TIMEOUT, RETRY_COOLDOWN)
            .await;
        assert!(Arc::ptr_eq(&cached, &again), "calls must not invalidate the cache");
        let starts = std::fs::read_to_string(root.join("starts.log")).unwrap();
        assert_eq!(
            starts.lines().count(),
            2,
            "concurrent calls must not spawn extra servers"
        );
        drop((cached, second, again, cache));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn fs_p1_045_reconnect_without_replay_and_cache_clones() {
        let root = scratch("fs045-reconnect");
        let config_path = root.join("mcp.json");
        let document = json!({"mcpServers": {"flaky": {
            "command": python(),
            "args": ["-I", "-c", FLAKY],
            "env": {"FLAKY_ROOT": root.to_string_lossy(), "TOKEN": "secret-fixture"}
        }}});
        std::fs::write(&config_path, serde_json::to_vec(&document).unwrap()).unwrap();
        let cache = RegistryCache::default();
        let cached = cache
            .get_with(
                Ok(config_path.clone()),
                None,
                Duration::from_secs(20),
                RETRY_COOLDOWN,
            )
            .await;
        {
            let locked = cached.lock().await;
            assert!(locked.failures().is_empty(), "{:?}", locked.failures());
        }
        let handle = registry_handle(&cached).await;
        let error = handle
            .call_with_images("mcp__flaky__echo", r#"{"text":"first"}"#)
            .await
            .err()
            .unwrap()
            .to_string();
        assert_eq!(error, "MCP server 'flaky': exited");
        let calls = std::fs::read_to_string(root.join("calls.log")).unwrap();
        assert_eq!(
            calls.lines().collect::<Vec<_>>(),
            ["echo:first"],
            "a failed call must not be replayed"
        );
        let second = handle
            .call_with_images("mcp__flaky__echo", r#"{"text":"second"}"#)
            .await
            .unwrap();
        assert_eq!(second.text, "OK:second");
        let calls = std::fs::read_to_string(root.join("calls.log")).unwrap();
        assert_eq!(
            calls.lines().collect::<Vec<_>>(),
            ["echo:first", "echo:second"],
            "only the next call reconnects"
        );
        let secret = handle
            .call_with_images("mcp__flaky__secret", "{}")
            .await
            .unwrap();
        assert_eq!(secret.text, "[redacted]");
        let starts = std::fs::read_to_string(root.join("starts.log")).unwrap();
        assert_eq!(starts.lines().count(), 2, "discovery plus one reconnect");
        let again = cache
            .get_with(Ok(config_path.clone()), None, TIMEOUT, RETRY_COOLDOWN)
            .await;
        assert!(Arc::ptr_eq(&cached, &again), "reconnect keeps the cached registry");
        let starts = std::fs::read_to_string(root.join("starts.log")).unwrap();
        assert_eq!(starts.lines().count(), 2, "a cache hit must not respawn servers");
        drop((handle, cached, again, cache));
        std::fs::remove_dir_all(root).unwrap();
    }
}
