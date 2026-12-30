// Part prepare of `profiles.rs`, textually included via `include!` so every item keeps its
// module, paths and visibility. Edit here; do not declare this file as a module.

fn prepare_with_options(
    provider: &'static Provider,
    base: &str,
    input: &str,
    credential: impl Fn(&str) -> Result<String>,
    pinned: Option<Api>,
    options: Options,
) -> Result<Pending> {
    let base_url = normalize_base(provider, base)?;
    let api = pinned.unwrap_or(Api::Chat);
    let options = options.retain(api)?;
    // The placeholder key checks the route; SigV4 never carries one.
    let placeholder = (wire::AuthMode::Sigv4 != wire::resolve_auth(api, &options)).then(|| "validation".to_owned());
    Model::configure_with(&base_url, placeholder, "validation", false, api, options.clone())?;
    let input = input.trim();
    // SigV4 signs with the ambient AWS credentials: a saved key is never lent to it.
    let secret = if input.is_empty() {
        if wire::resolve_auth(api, &options) == wire::AuthMode::Sigv4 { None } else { reusable(provider, &base_url, pinned)? }
    } else if let Some(name) = input.strip_prefix('$') {
        if !valid_env(name) {
            return Err("key input must be a literal key or $ENVIRONMENT_VARIABLE_NAME".into());
        }
        if !valid_credential(&credential(name)?) {
            return Err("profile credential must be nonempty and valid for an HTTP header".into());
        }
        Some(Secret::Reference(Credential::Env(name.to_owned())))
    } else {
        if input.len() as u64 > KEY_FILE_LIMIT || !valid_credential(input) {
            return Err("profile credential must be nonempty and valid for an HTTP header".into());
        }
        Some(Secret::Key(input.to_owned()))
    };
    // A literal key must also be a valid header for this route.
    if let Some(key) = secret.as_ref().map(|_| "validation".to_owned())
        && options.auth != Some(wire::AuthMode::Sigv4)
    {
        Model::configure_with(&base_url, Some(key), "validation", false, api, options.clone())?;
    }
    Ok(Pending {
        provider,
        base_url,
        secret,
        // Only an explicit selection is persisted; a preset that stays auto lets the
        // address and the model decide at run time.
        api: pinned,
        options,
        discovered: Vec::new(),
    })
}

fn normalize_base(provider: &Provider, base: &str) -> Result<String> {
    let base = crate::model::normalize_base(base);
    if base.is_empty() {
        if provider.base_url.is_empty() {
            return Err("endpoint address is required for this provider".into());
        }
        return Ok(provider.base_url.to_owned());
    }
    Ok(base.to_owned())
}

fn reusable(provider: &Provider, base_url: &str, pin: Option<Api>) -> Result<Option<Secret>> {
    let config = load()?;
    Ok(config.profiles.iter().find_map(|(name, profile)| {
        // A key is lent only within the same protocol family, so a native preset
        // never picks up what a compatible endpoint at the same address saved.
        let same_family = match (pin, profile.api) {
            (None, None) => true,
            (Some(preset), Some(saved)) => preset == saved,
            _ => false,
        };
        if !same_family
            || profile.base_url.trim_end_matches('/') != base_url
            || !(name == provider.id
                || name.strip_prefix(provider.id).is_some_and(|tail| tail.starts_with('-'))
                || base_url == provider.base_url)
        {
            return None;
        }
        match &profile.credential {
            Some(Credential::File(path)) => Some(Secret::Reference(Credential::File(path.clone()))),
            _ => None,
        }
    }))
}

impl Pending {
    /// The protocol the connection speaks: the preset's or chosen pin, else what
    /// the address says.
    pub fn api(&self) -> Api {
        self.api.unwrap_or_else(|| {
            reqwest::Url::parse(&self.base_url).map_or(Api::Chat, |url| Api::detect(&url, ""))
        })
    }

    /// The models of the endpoint; the base is kept as discovery adopted it, so a bare
    /// host whose models live under `/v1` is saved with that path.
    pub async fn list(&mut self) -> Result<Vec<String>> {
        let reference;
        let key = match &self.secret {
            None => None,
            Some(Secret::Key(key)) => Some(key.as_str()),
            Some(Secret::Reference(source)) => {
                reference = source.read(credential)?;
                if !valid_credential(&reference) { return Err("invalid profile credential".into()); }
                Some(reference.as_str())
            }
        };
        let (models, base) =
            Model::discover_with(self.api(), &self.base_url, key, self.provider.no_proxy, &self.options).await?;
        self.base_url = base;
        self.discovered = models.clone();
        Ok(models)
    }

    /// The endpoint the profile will be saved with.
    pub fn base_url(&self) -> &str { &self.base_url }

    pub fn save(self, model: &str) -> Result<Model> {
        let model = model.trim();
        if model.is_empty() || model.chars().any(char::is_control) {
            return Err("model must be nonempty printable text".into());
        }
        if model.starts_with('/') {
            return Err("模型 ID 不能以 / 开头（如需执行命令请先按 Esc 退出向导）".into());
        }
        let path = config_path()?;
        let _lock = platform::config_lock(&path)?;
        let mut config = read(&path)?;
        let name = config.fresh_name(self.provider.id);
        let mut new_key = None;
        let stored = match self.secret {
            None => None,
            Some(Secret::Reference(source)) => Some(source),
            Some(Secret::Key(key)) => {
                if model.contains(&key) || self.base_url.contains(&key) {
                    return Err("credential cannot be part of model or address".into());
                }
                let file = key_path(&path, self.provider, &config)?;
                let reference = file.to_str().ok_or("config path must be UTF-8")?.to_owned();
                new_key = Some((file, key));
                Some(Credential::File(reference))
            }
        };
        let discovered = self.discovered;
        config.profiles.insert(
            name.clone(),
            Profile {
                api: self.api,
                base_url: self.base_url,
                model: model.to_owned(),
                credential: stored,
                no_proxy: self.provider.no_proxy,
                effort: None,
                model_efforts: BTreeMap::new(),
                fallback: Vec::new(),
                role_fallbacks: BTreeMap::new(),
                env: BTreeMap::new(),
                tmpdir: None,
                options: self.options.clone().retain(self.api.unwrap_or(Api::Chat))?,
            },
        );
        if config.default.is_none() { config.default = Some(name.clone()); }
        let bytes = config.bytes()?;
        // Roll back only this attempt's new key. The config lock also protects
        // name allocation, and a failed post-rename sync may mean it is referenced.
        let commit = || -> Result<Model> {
            if let Some((file, key)) = &new_key { store_key(file, key.as_bytes())?; }
            let resolved = config.resolve(&name, credential)?;
            write(&path, &bytes)?;
            Ok(resolved)
        };
        let resolved = commit().inspect_err(|_| {
            if let Some((file, key)) = &new_key
                && read(&path).is_ok_and(|current| !current.profiles.contains_key(&name))
                && let Some(parent) = file.parent()
                && let Some(leaf) = file.file_name()
                && let Ok(dir) = platform::open_absolute_dir(parent)
                && let Ok(Some((stored, _))) = dir.open_file(leaf)
            {
                let mut value = Vec::new();
                if stored.take(KEY_FILE_LIMIT + 1).read_to_end(&mut value).is_ok() && value == key.as_bytes() {
                    let _ = dir.remove(leaf);
                }
            }
        })?;
        drop(_lock);
        if !discovered.is_empty() {
            let profile = &config.profiles[&name];
            if let Some(endpoint) = scope(profile.api_for(model), &profile.base_url, resolved.key.as_deref(), &profile.options) {
                let _ = save_cached_models(&endpoint, &discovered, false);
            }
        }
        Ok(resolved)
    }
}

fn key_path(config: &Path, provider: &Provider, entries: &Config) -> Result<PathBuf> {
    let directory = config.with_file_name(KEY_DIR);
    let mut suffix = 1;
    loop {
        let id = provider.id;
        let filename = if suffix == 1 { format!("{id}.key") } else { format!("{id}-{suffix}.key") };
        let path = directory.join(filename);
        let referenced = entries.profiles.values().any(
            |p| matches!(&p.credential, Some(Credential::File(file)) if Path::new(file) == path),
        );
        if platform::open_config(&path)?.is_none() && !referenced { return Ok(path); }
        suffix += 1;
    }
}

fn store_key(path: &Path, key: &[u8]) -> Result<()> {
    platform::atomic_config(path, key).map_err(|_| "could not store the profile key")?;
    let stored = file_credential(path.to_str().ok_or("key path must be UTF-8")?)?;
    if stored.as_bytes() != key { return Err("stored profile key did not read back".into()); }
    Ok(())
}

pub(crate) fn config_path() -> Result<PathBuf> {
    platform::config_root().map(|root| root.join("profiles.json"))
}

fn load() -> Result<Config> { read(&config_path()?) }

fn read(path: &Path) -> Result<Config> {
    let Some(file) = platform::open_config(path).map_err(|_| "could not read profiles configuration")? else {
        return Ok(Config::default());
    };
    let mut bytes = Vec::new();
    file.take(1024 * 1024 + 1).read_to_end(&mut bytes).map_err(|_| "could not read profiles configuration")?;
    if bytes.len() > 1024 * 1024 { return Err("profiles configuration exceeds 1 MiB".into()); }
    Config::parse(&bytes)
}

fn write(path: &Path, bytes: &[u8]) -> Result<()> {
    #[cfg(test)]
    if std::env::var_os("LYON_TEST_REJECT_PROFILE52").is_some() { return Err("injected profile write failure".into()); }
    platform::atomic_config(path, bytes).map_err(|_| "could not write profiles configuration".into())
}

fn object<'a>(value: &'a Value, fields: &[&str]) -> Result<&'a Map<String, Value>> {
    let object = value.as_object().ok_or("invalid profiles configuration")?;
    if object.keys().any(|key| !fields.contains(&key.as_str())) {
        return Err("unsupported profiles configuration field; store credentials in key_env or key_file only".into());
    }
    Ok(object)
}

pub(crate) fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name.bytes().all(|c| c.is_ascii_alphanumeric() || b"_-.".contains(&c))
        && name.as_bytes()[0].is_ascii_alphanumeric()
}

fn valid_env(name: &str) -> bool {
    let mut chars = name.bytes();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == b'_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

/// An `effort` setting: one of the `/effort` names, read like the command reads them.
fn parse_effort(value: &Value, field: &str) -> Result<Effort> {
    value
        .as_str()
        .and_then(|name| Effort::from_str(name, false).ok())
        .ok_or_else(|| format!("{field} must be none, minimal, low, medium, high, xhigh or max").into())
}

/// A `tmpdir` setting: `~`, a path below `~`, a path starting with `{workspace}` or an
/// absolute one, so the expansion is always a known absolute directory.
fn parse_tmpdir(value: &Value, field: &str) -> Result<String> {
    match value.as_str() {
        Some(path)
            if (path == "~"
                || path.starts_with("~/")
                || path.starts_with("{workspace}")
                || Path::new(path).is_absolute())
                && !path.chars().any(char::is_control) =>
        {
            Ok(path.to_owned())
        }
        Some(_) => Err(format!("{field} must be an absolute directory or start with ~/ or {{workspace}}").into()),
        None => Err(format!("{field} must be a string").into()),
    }
}

/// An `env` setting: variable names as `key_env` accepts them and values free of control
/// characters, so every entry can go straight into a child environment.
fn parse_env(value: &Value, field: &str) -> Result<BTreeMap<String, String>> {
    let Some(entries) = value.as_object() else {
        return Err(format!("{field} must be an object of variable names to values").into());
    };
    let mut env = BTreeMap::new();
    for (name, value) in entries {
        if !valid_env(name) {
            return Err(format!("{field} keys must be environment variable names").into());
        }
        let Some(value) = value.as_str().filter(|v| !v.chars().any(char::is_control)) else {
            return Err(format!("{field}.{name} must be a string without control characters").into());
        };
        env.insert(name.clone(), value.to_owned());
    }
    Ok(env)
}

fn put_env_fields(fields: &mut Map<String, Value>, env: &BTreeMap<String, String>, tmpdir: Option<&str>) {
    if !env.is_empty() { fields.insert("env".into(), json!(env)); }
    if let Some(tmpdir) = tmpdir { fields.insert("tmpdir".into(), json!(tmpdir)); }
}

fn credential(key: &str) -> Result<String> {
    std::env::var(key).map_err(|_| "profile credential environment variable is unavailable".into())
}

fn file_credential(value: &str) -> Result<String> {
    let path = match value.strip_prefix("~/") {
        Some(rest) => {
            let home = platform::home().ok_or("home directory required to expand ~ in profile key_file")?;
            let relative = Path::new(rest.trim_start_matches('/'));
            if relative.components().any(|c| matches!(c, std::path::Component::Prefix(_) | std::path::Component::RootDir)) {
                return Err("invalid path after ~/ in profile key_file".into());
            }
            home.join(relative)
        }
        None => PathBuf::from(value),
    };
    let file = platform::open_absolute(&path)
        .map_err(|_| "profile key_file must be an existing readable regular file with a single hard link")?;
    // Only Unix has mode bits for group and others; a Windows profile relies on the ACLs
    // of the user's own directories.
    #[cfg(unix)]
    {
        let metadata = file.metadata().map_err(|_| "could not inspect profile key_file")?;
        if metadata.mode() & 0o77 != 0 {
            return Err("profile key_file must not be accessible by group or others".into());
        }
    }
    let mut bytes = Vec::new();
    file.take(KEY_FILE_LIMIT + 1).read_to_end(&mut bytes).map_err(|_| "could not read profile key_file")?;
    if bytes.len() as u64 > KEY_FILE_LIMIT {
        return Err("profile key_file must not exceed 4096 bytes".into());
    }
    let text = String::from_utf8(bytes).map_err(|_| "profile key_file must be valid UTF-8")?;
    Ok(text.trim_ascii().to_owned())
}

impl Credential {
    fn read(&self, credential: impl FnOnce(&str) -> Result<String>) -> Result<String> {
        match self {
            Self::Env(key) => credential(key),
            Self::File(path) => file_credential(path),
        }
    }
}

fn valid_credential(key: &str) -> bool {
    !key.trim().is_empty() && reqwest::header::HeaderValue::from_str(&format!("Bearer {key}")).is_ok()
}

impl Config {
    fn bytes(&self) -> Result<Vec<u8>> {
        let mut bytes = serde_json::to_vec(&self.to_value())?;
        bytes.push(b'\n');
        if bytes.len() > 1024 * 1024 { return Err("profiles configuration exceeds 1 MiB".into()); }
        Ok(bytes)
    }

    fn parse(bytes: &[u8]) -> Result<Self> {
        let value: Value =
            platform::config_json(bytes).ok_or("invalid profiles JSON; expected default and profiles fields")?;
        let root = object(&value, &["default", "last_profile", "last_model", "effort", "profiles", "env", "tmpdir"])?;
        let env = match root.get("env") {
            None => BTreeMap::new(),
            Some(value) => parse_env(value, "env")?,
        };
        let tmpdir = match root.get("tmpdir") {
            None => None,
            Some(value) => Some(parse_tmpdir(value, "tmpdir")?),
        };
        let last_profile = match root.get("last_profile") {
            None | Some(Value::Null) => None,
            Some(Value::String(name)) if valid_name(name) => Some(name.clone()),
            Some(_) => return Err("last_profile must be a valid profile name".into()),
        };
        let last_model = match root.get("last_model") {
            None | Some(Value::Null) => None,
            Some(Value::String(id)) if !id.is_empty() && !id.chars().any(char::is_control) => {
                Some(id.clone())
            }
            Some(_) => return Err("last_model must be nonempty printable text".into()),
        };
        let effort = match root.get("effort") {
            None => None,
            Some(value) => Some(parse_effort(value, "effort")?),
        };
        let entries = root.get("profiles").and_then(Value::as_object).ok_or("profiles must be an object")?;
        let mut profiles = BTreeMap::new();
        for (name, value) in entries {
            if !valid_name(name) {
                return Err("invalid profile name; use up to 128 ASCII letters, digits, dots, hyphens or underscores, starting with a letter or digit".into());
            }
            let fields = object(
                value,
                &[
                    "base_url",
                    "model",
                    "key_env",
                    "key_file",
                    "no_proxy",
                    "api",
                    "effort",
                    "model_efforts",
                    "fallback",
                    "role_fallbacks",
                    "env",
                    "tmpdir",
                    "api_version",
                    "auth",
                    "region",
                    "max_tokens",
                    "prompt_cache",
                    "num_ctx",
                    "keep_alive",
                ],
            )?;
            let api = match fields.get("api") {
                None => None,
                Some(Value::String(text)) => Some(Api::parse(text).ok_or(API_LABELS)?),
                Some(_) => return Err(API_LABELS.into()),
            };
            let options = parse_options(fields, api)?;
            let base_url = fields.get("base_url").and_then(Value::as_str).ok_or("profile base_url must be a string")?;
            let model = fields.get("model").and_then(Value::as_str).ok_or("profile model must be a string")?;
            let key_env = match fields.get("key_env") {
                None => None,
                Some(Value::String(key)) if valid_env(key) => Some(key.clone()),
                Some(_) => {
                    return Err("profile key_env must be an environment variable name".into());
                }
            };
            let key_file = match fields.get("key_file") {
                None => None,
                Some(Value::String(path))
                    if path.starts_with("~/") || Path::new(path).is_absolute() =>
                {
                    Some(path.clone())
                }
                Some(_) => {
                    return Err("profile key_file must be an absolute path or start with ~/".into());
                }
            };
            let credential = match (key_env, key_file) {
                (None, None) => None,
                (Some(env), None) => Some(Credential::Env(env)),
                (None, Some(path)) => Some(Credential::File(path)),
                (Some(_), Some(_)) => {
                    return Err("profile may set key_env or key_file, not both".into());
                }
            };
            let no_proxy = match fields.get("no_proxy") {
                None => false,
                Some(Value::Bool(value)) => *value,
                Some(_) => return Err("profile no_proxy must be a boolean".into()),
            };
            let effort = match fields.get("effort") {
                None => None,
                Some(value) => Some(parse_effort(value, "profile effort")?),
            };
            let model_efforts = match fields.get("model_efforts") {
                None => BTreeMap::new(),
                Some(Value::Object(map)) => {
                    let mut parsed = BTreeMap::new();
                    for (mid, val) in map {
                        if mid.trim().is_empty() || mid.chars().any(char::is_control) {
                            return Err("profile model_efforts keys must be valid model ids".into());
                        }
                        parsed.insert(mid.clone(), parse_effort(val, "profile model_efforts")?);
                    }
                    parsed
                }
                Some(_) => return Err("profile model_efforts must be an object".into()),
            };
            let fallback = match fields.get("fallback") {
                None => Vec::new(),
                Some(Value::Array(list)) => list
                    .iter()
                    .map(|entry| entry.as_str().map(str::trim))
                    .map(|entry| {
                        entry
                            .filter(|entry| !entry.is_empty() && !entry.chars().any(char::is_control))
                            .map(str::to_owned)
                            .ok_or_else(|| "profile fallback must be a list of model names".into())
                    })
                    .collect::<Result<Vec<_>>>()?,
                Some(_) => return Err("profile fallback must be a list of model names".into()),
            };
            let role_fallbacks = match fields.get("role_fallbacks") {
                None => BTreeMap::new(),
                Some(Value::Object(map)) => {
                    let mut parsed = BTreeMap::new();
                    for (role, value) in map {
                        if !matches!(role.as_str(), "explore" | "core" | "audit") {
                            return Err("role_fallbacks accepts only explore, core or audit".into());
                        }
                        let list = match value {
                            Value::Array(list) => list.iter().map(|entry| entry.as_str().map(str::trim))
                                .map(|entry| entry.filter(|entry| !entry.is_empty() && !entry.chars().any(char::is_control)).map(str::to_owned)
                                    .ok_or_else(|| "profile role_fallbacks must be a list of model names".into()))
                                .collect::<Result<Vec<_>>>()?,
                            _ => return Err("profile role_fallbacks must be a list of model names".into()),
                        };
                        if !list.is_empty() { parsed.insert(role.clone(), list); }
                    }
                    parsed
                }
                Some(_) => return Err("profile role_fallbacks must be an object".into()),
            };
            let profile_env = match fields.get("env") {
                None => BTreeMap::new(),
                Some(value) => parse_env(value, "profile env")?,
            };
            let profile_tmpdir = match fields.get("tmpdir") {
                None => None,
                Some(value) => Some(parse_tmpdir(value, "profile tmpdir")?),
            };
            if base_url.trim() != base_url
                || base_url.chars().any(char::is_control)
                || model.trim().is_empty()
                || model.chars().any(char::is_control)
            {
                return Err("invalid profile endpoint or model".into());
            }
            // The saved route must build: the pinned or detected protocol over this
            // address, with the placeholder key any credential would be.
            let resolved = api.unwrap_or_else(|| {
                reqwest::Url::parse(base_url).map_or(Api::Chat, |url| Api::detect(&url, model))
            });
            Model::configure_with(
                base_url,
                credential.as_ref().map(|_| "validation".into()),
                model,
                no_proxy,
                resolved,
                options.clone(),
            )?;
            profiles.insert(
                name.clone(),
                Profile {
                    api,
                    base_url: base_url.into(),
                    model: model.into(),
                    credential,
                    no_proxy,
                    effort,
                    model_efforts,
                    fallback,
                    role_fallbacks,
                    env: profile_env,
                    tmpdir: profile_tmpdir,
                    options,
                },
            );
        }
        let default = match root.get("default") {
            None => None,
            Some(Value::String(name)) if profiles.contains_key(name) => Some(name.clone()),
            Some(_) => return Err("default must name a configured profile".into()),
        };
        Ok(Self { metadata_only: false, default, last_profile, last_model, effort, profiles, env, tmpdir })
    }

    fn to_value(&self) -> Value {
        let mut root = Map::new();
        if let Some(default) = &self.default { root.insert("default".into(), json!(default)); }
        if let Some(last_profile) = &self.last_profile {
            root.insert("last_profile".into(), json!(last_profile));
        }
        if let Some(last_model) = &self.last_model {
            root.insert("last_model".into(), json!(last_model));
        }
        if let Some(effort) = self.effort { root.insert("effort".into(), json!(crate::label(effort))); }
        put_env_fields(&mut root, &self.env, self.tmpdir.as_deref());
        let mut profiles = Map::new();
        for (name, profile) in &self.profiles {
            let mut fields = Map::new();
            fields.insert("base_url".into(), json!(profile.base_url));
            fields.insert("model".into(), json!(profile.model));
            if let Some(api) = profile.api { fields.insert("api".into(), json!(api.label())); }
            put_options(&mut fields, &profile.options);
            if let Some(effort) = profile.effort {
                fields.insert("effort".into(), json!(crate::label(effort)));
            }
            if !profile.model_efforts.is_empty() {
                let mut me = Map::new();
                for (mid, &eff) in &profile.model_efforts {
                    me.insert(mid.clone(), json!(crate::label(eff)));
                }
                fields.insert("model_efforts".into(), Value::Object(me));
            }
            match &profile.credential {
                Some(Credential::Env(name)) => { fields.insert("key_env".into(), json!(name)); }
                Some(Credential::File(path)) => { fields.insert("key_file".into(), json!(path)); }
                None => (),
            }
            if profile.no_proxy { fields.insert("no_proxy".into(), json!(true)); }
            if !profile.fallback.is_empty() {
                fields.insert("fallback".into(), json!(profile.fallback));
            }
            if !profile.role_fallbacks.is_empty() {
                fields.insert("role_fallbacks".into(), json!(profile.role_fallbacks));
            }
            put_env_fields(&mut fields, &profile.env, profile.tmpdir.as_deref());
            profiles.insert(name.clone(), Value::Object(fields));
        }
        root.insert("profiles".into(), Value::Object(profiles));
        Value::Object(root)
    }

    fn fresh_name(&self, id: &str) -> String {
        let mut name = id.to_owned();
        let mut suffix = 1;
        while self.profiles.contains_key(&name) {
            suffix += 1;
            name = format!("{id}-{suffix}");
        }
        name
    }

    fn set_default(&mut self, name: &str) -> Result<()> {
        if !self.profiles.contains_key(name) { return Err("profile not found".into()); }
        self.default = Some(name.to_owned());
        self.last_profile = None;
        self.last_model = None;
        Ok(())
    }

    fn remove(&mut self, name: &str) -> Result<()> {
        if self.profiles.remove(name).is_none() { return Err("profile not found".into()); }
        if self.default.as_deref() == Some(name) { self.default = None; }
        if self.last_profile.as_deref() == Some(name) {
            self.last_profile = None;
            self.last_model = None;
        }
        Ok(())
    }

    fn set_model_effort(&mut self, name: &str, model: Option<&str>, effort: Effort) -> Result<()> {
        let entry = self.profiles.get_mut(name).ok_or("profile not found")?;
        if let Some(mid) = model.map(str::trim) {
            if mid.is_empty() || mid.chars().any(char::is_control) {
                return Err("model must be nonempty printable text".into());
            }
            entry.model_efforts.insert(mid.to_owned(), effort);
        } else {
            entry.effort = Some(effort);
        }
        Ok(())
    }

    fn resolve(&self, name: &str, credential: impl FnOnce(&str) -> Result<String>) -> Result<Model> {
        self.resolve_inner(name, None, credential)
    }

    fn resolve_with_model(
        &self,
        name: &str,
        model_id: &str,
        credential: impl FnOnce(&str) -> Result<String>,
    ) -> Result<Model> {
        let model_id = model_id.trim();
        if model_id.is_empty() || model_id.chars().any(char::is_control) {
            return Err("model must be nonempty printable text".into());
        }
        self.resolve_inner(name, Some(model_id), credential)
    }

    fn fallbacks(&self, profile: &str) -> Result<Vec<Model>> {
        match self.profiles.get(profile) {
            Some(saved) => saved.fallback.iter().map(|spec| self.resolve_with_model(profile, spec, credential)).collect(),
            None => Ok(Vec::new()),
        }
    }

    fn role_fallbacks(&self, profile: &str, role: &str) -> Result<Vec<Model>> {
        match self.profiles.get(profile).and_then(|saved| saved.role_fallbacks.get(role)) {
            Some(list) => list.iter().map(|spec| self.resolve_with_model(profile, spec, credential)).collect(),
            None => Ok(Vec::new()),
        }
    }

    /// The fallback `spec` resolved beside `primary`, or `None` when `spec` names a
    /// profile or `<profile>/<model_id>` and is left to `resolve_spec`.
    fn fallback_beside(
        &self,
        primary: &Model,
        spec: &str,
        endpoint: impl FnOnce() -> Result<Model>,
    ) -> Option<Result<Model>> {
        let spec = spec.trim();
        let names_profile = self.profiles.contains_key(spec);
        let names_member = spec.strip_prefix('@').unwrap_or(spec)
            .split_once('/')
            .is_some_and(|(name, _)| self.profiles.contains_key(name));
        if names_profile || names_member { return None; }
        Some(match primary.profile.as_deref() {
            Some(profile) => self.resolve_with_model(profile, spec, credential),
            None => endpoint(),
        })
    }

    fn resolve_inner(
        &self,
        name: &str,
        model_override: Option<&str>,
        credential: impl FnOnce(&str) -> Result<String>,
    ) -> Result<Model> {
        if !valid_name(name) { return Err("invalid profile name".into()); }
        let profile = self.profiles.get(name).ok_or("profile not found")?;
        let key = profile.credential.as_ref().map(|source| source.read(credential)).transpose()?;
        if let Some(key) = &key
            && !valid_credential(key)
        {
            return Err("profile credential must be nonempty and valid for an HTTP header".into());
        }
        let chosen_model = model_override.unwrap_or(&profile.model);
        let api = profile.api_for(chosen_model);
        // Saved tuning for another protocol is ignored here; the credential family
        // is not.
        let options = profile.options.clone().retain(api)?;
        let mut base = crate::model::normalize_base(&profile.base_url);
        if api.legacy_codec()
            && !self.metadata_only
            && reqwest::Url::parse(&base).is_ok_and(|url| url.path() == "/")
            && discovered_v1(&base, key.as_deref())
        {
            base.push_str("/v1");
        }
        let mut model = Model::configure_with(&base, key, chosen_model, profile.no_proxy, api, options)?;
        model.profile = Some(name.to_owned());
        // Per-model override > profile default > global preference > model's own default.
        // Wire encoders clamp/translate to what each provider's protocol natively accepts.
        let explicit = profile
            .model_efforts
            .get(chosen_model)
            .copied()
            .or(profile.effort)
            .or(self.effort);
        if api != Api::Ollama && reasoning_model(chosen_model) { model.effort = Effort::High; }
        model.apply_effort(explicit);
        Ok(model)
    }
}
#[cfg(all(test, unix))]
#[test]
fn batch45_key_padding() {
    use std::os::unix::fs::OpenOptionsExt;
    let path = std::env::temp_dir().join(format!("key45-{}", std::process::id()));
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .mode(0o600)
        .create_new(true)
        .open(&path)
        .unwrap();
    std::io::Write::write_all(&mut f, b" \ttest_key \r\n").unwrap();
    drop(f);
    let key = file_credential(path.to_str().unwrap());
    std::fs::remove_file(path).unwrap();
    assert_eq!(key.unwrap(), "test_key");
}

#[cfg(all(test, unix))]
#[test]
fn round46_key_boundaries() {
    use std::os::unix::fs::OpenOptionsExt;
    let p = std::env::temp_dir().join(format!("credential46-{}", std::process::id()));
    std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&p).unwrap();
    let read = || file_credential(p.to_str().unwrap());
    for bytes in [b"abc".as_slice(), b"  abc\t\r\n", b"\tabc "] {
        std::fs::write(&p, bytes).unwrap();
        assert_eq!(read().unwrap(), "abc");
        assert_eq!(std::fs::read(&p).unwrap(), bytes);
    }
    std::fs::write(&p, vec![b'a'; 4096]).unwrap();
    assert_eq!(read().unwrap().len(), 4096);
    for bytes in [vec![b'a'; 4097], vec![255]] {
        std::fs::write(&p, bytes).unwrap();
        assert!(read().is_err());
    }
    std::fs::remove_file(p).unwrap();
}

#[cfg(all(test, unix))]
#[test]
fn profile52_private_key() {
    use std::os::unix::fs::PermissionsExt;
    if std::env::var_os("LYON52_PRIVATE").is_none() {
        let root = std::env::temp_dir().join(format!("lyon52-private-{}",std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "profiles::profile52_private_key"]).env_clear().env("HOME", &root)
            .env("XDG_CONFIG_HOME", &root).env("LYON52_PRIVATE", "1").status().unwrap();
        std::fs::remove_dir_all(root).unwrap();
        assert!(status.success());
        return;
    }
    let file = platform::home().unwrap().join("fixture");
    std::fs::write(&file,"fixture52-key\n").unwrap();
    for mode in [0o600, 0o644, 0o600] {
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode)).unwrap();
        if mode == 0o600 { assert_eq!(file_credential("~/fixture").unwrap(), "fixture52-key"); }
        else { assert!(file_credential("~/fixture").is_err()); }
    }
    assert!(file_credential("~/missing").is_err());
    let preset = PROVIDERS.iter().find(|p| p.id == "custom-native").unwrap();
    let base = "http://127.0.0.1:1/v1";
    prepare_native(preset, base, "fixture52-key", Api::Anthropic, Options::default()).unwrap().save("fixture").unwrap();
    assert!(can_reuse(preset, base, Api::Anthropic));
    assert!(!can_reuse(preset, base, Api::Gemini));
    assert!(!can_reuse(preset, "http://127.0.0.1:2/v1", Api::Anthropic));
}
