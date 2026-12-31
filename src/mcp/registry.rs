// Part registry of `mcp.rs`, textually included via `include!` so every item keeps its
// module, paths and visibility. Edit here; do not declare this file as a module.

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
    sanitize_schema_node(schema, true)
}

/// One schema object with the forbidden keywords dropped at this depth and every depth
/// below (property and array item schemas), and `required` pruned to declared properties.
/// The top level is the tool's object; a nested node keeps its own type, and an object
/// node still lists its properties.
fn sanitize_schema_node(schema: &Value, top: bool) -> Value {
    let Some(map) = schema.as_object() else { return schema.clone() };
    let mut obj = map.clone();
    if top {
        obj.insert("type".into(), json!("object"));
    }
    for forbidden in ["oneOf", "anyOf", "allOf", "enum", "const", "not"] {
        obj.remove(forbidden);
    }
    let object = top || obj.get("type").and_then(Value::as_str) == Some("object");
    if object && !obj.get("properties").is_some_and(Value::is_object) {
        obj.insert("properties".into(), json!({}));
    }
    if let Some(props) = obj.get_mut("properties").and_then(Value::as_object_mut) {
        for (_, value) in props.iter_mut() {
            *value = sanitize_schema_node(value, false);
        }
    }
    match obj.get_mut("items") {
        Some(Value::Array(items)) => {
            for item in items {
                *item = sanitize_schema_node(item, false);
            }
        }
        Some(items) => *items = sanitize_schema_node(items, false),
        None => (),
    }
    if object
        && let Some(req) = obj.get("required").and_then(Value::as_array).cloned()
        && let Some(props) = obj.get("properties").and_then(Value::as_object)
    {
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
    Value::Object(obj)
}

#[cfg(test)]
mod schema_tests {
    use super::sanitize_tool_schema;
    use serde_json::json;

    #[test]
    fn mcp_recursive_schema_sanitize_rb7() {
        let schema = json!({
            "type": "object",
            "oneOf": [{"type": "object"}],
            "required": ["path", "ghost"],
            "properties": {
                "path": {"type": "string", "enum": ["a", "b"]},
                "mode": {"anyOf": [{"type": "string"}], "type": "string"},
                "filters": {"type": "array", "items": {"type": "object", "required": ["k", "lost"], "const": {}, "properties": {"k": {"type": "string"}}}},
                "nested": {"type": "object", "required": ["inner"], "properties": {"inner": {"type": "number", "not": {}}}}
            }
        });
        let clean = sanitize_tool_schema(&schema);
        assert_eq!(clean["type"], "object");
        assert!(clean.get("oneOf").is_none());
        assert_eq!(clean["required"], json!(["path"]));
        assert_eq!(clean["properties"]["path"]["type"], "string");
        assert!(clean["properties"]["path"].get("enum").is_none());
        assert!(clean["properties"]["mode"].get("anyOf").is_none());
        assert_eq!(clean["properties"]["mode"]["type"], "string");
        let items = &clean["properties"]["filters"]["items"];
        assert_eq!(items["required"], json!(["k"]));
        assert!(items.get("const").is_none());
        assert_eq!(items["properties"]["k"]["type"], "string");
        let nested = &clean["properties"]["nested"];
        assert_eq!(nested["required"], json!(["inner"]));
        assert!(nested["properties"]["inner"].get("not").is_none());
        // A nested scalar keeps its shape; the tool's own top level is always an object
        // listing its properties, empty when the server declared none.
        let scalar = sanitize_tool_schema(&json!({"type": "object", "properties": {"n": {"type": "string"}}}));
        assert_eq!(scalar["properties"]["n"]["type"], "string");
        assert!(sanitize_tool_schema(&json!({}))["properties"].as_object().is_some_and(|p| p.is_empty()));
    }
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
