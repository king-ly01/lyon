use crate::{
    Effort, Result,
    model::{Api, Model, Options, wire},
    platform,
};
use clap::ValueEnum;
use serde_json::{Map, Value, json};
use std::{
    collections::BTreeMap,
    io::Read,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

const KEY_FILE_LIMIT: u64 = 4096;
const KEY_DIR: &str = "keys";
const MODEL_CACHE_FILE: &str = "model-cache.json";
const MODEL_CACHE_LIMIT: u64 = 2 * 1024 * 1024;
const MODEL_CACHE_TTL_SECS: u64 = 300;
const PROBE_CACHE_FILE: &str = "model_probe.json";
const PROBE_CACHE_LIMIT: u64 = 256 * 1024;
/// How long a probe result stands in for a live check of the same profile and model.
pub(crate) const PROBE_TTL_SECS: u64 = 24 * 60 * 60;
const PROBE_CONCURRENCY: usize = 4;
const PROBE_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Provider {
    pub id: &'static str,
    pub label: &'static str,
    pub base_url: &'static str,
    pub no_proxy: bool,
    /// The protocol a native preset is pinned to; `None` for the OpenAI-compatible
    /// presets, whose profiles stay auto.
    pub api: Option<Api>,
    /// The credential variables a direct `--api` selection may read at this preset's
    /// own origin, in order.
    pub key_env: &'static [&'static str],
}

const fn preset(id: &'static str, label: &'static str, base_url: &'static str,
                  api: Option<Api>, key_env: &'static [&'static str]) -> Provider {
    Provider { id, label, base_url, no_proxy: false, api, key_env }
}

pub const PROVIDERS: &[Provider] = &[
    preset("openai", "OpenAI", "https://api.openai.com/v1", None, &[]),
    preset("deepseek", "DeepSeek", "https://api.deepseek.com/v1", None, &[]),
    preset("volcengine-ark", "火山方舟", "https://ark.cn-beijing.volces.com/api/v3", None, &[]),
    preset("zhipu", "智谱 GLM", "https://open.bigmodel.cn/api/paas/v4", None, &[]),
    preset("openrouter", "OpenRouter", "https://openrouter.ai/api/v1", None, &[]),
    // The legacy Ollama `/v1` entry; profiles saved under the old id are untouched.
    preset("ollama-openai", "Ollama（OpenAI 兼容）", "http://127.0.0.1:11434/v1", None, &[]),
    preset("anthropic", "Anthropic Messages", "https://api.anthropic.com/v1", Some(Api::Anthropic), &["ANTHROPIC_API_KEY"]),
    preset("gemini", "Google Gemini", "https://generativelanguage.googleapis.com/v1beta", Some(Api::Gemini), &["GEMINI_API_KEY", "GOOGLE_API_KEY"]),
    preset("azure", "Azure OpenAI Chat", "", Some(Api::Azure), &["AZURE_OPENAI_API_KEY"]),
    preset("azure-responses", "Azure OpenAI Responses", "", Some(Api::AzureResponses), &["AZURE_OPENAI_API_KEY"]),
    preset("ollama", "Ollama 原生", "http://127.0.0.1:11434", Some(Api::Ollama), &[]),
    preset("bedrock", "AWS Bedrock Converse", "", Some(Api::Bedrock), &[]),
    // The one entry that asks for the protocol; `custom` below stays legacy auto.
    preset("custom-native", "自定义原生协议端点", "", None, &[]),
    preset("custom", "自定义 OpenAI 兼容端点", "", None, &[]),
];

pub fn can_reuse(provider: &Provider, base: &str, api: Api) -> bool {
    let pin = (provider.api.is_some() || provider.id == "custom-native").then_some(api);
    reusable(provider, base.trim().trim_end_matches('/'), pin).is_ok_and(|key| key.is_some())
}

enum Credential {
    Env(String),
    File(String),
}

enum Secret {
    Key(String),
    Reference(Credential),
}

pub struct Pending {
    provider: &'static Provider,
    base_url: String,
    secret: Option<Secret>,
    /// Only an explicit protocol is persisted.
    api: Option<Api>,
    /// The protocol tuning the wizard collected; saved with the profile.
    options: Options,
    /// Models discovered during `/connect`; persisted to `model-cache.json` only on save.
    discovered: Vec<String>,
}

struct Profile {
    api: Option<Api>,
    base_url: String,
    model: String,
    credential: Option<Credential>,
    no_proxy: bool,
    /// What `/effort` saved for this profile; `None` follows the global preference.
    effort: Option<Effort>,
    /// Per-model effort overrides under this profile (e.g. different models on one gateway).
    model_efforts: BTreeMap<String, Effort>,
    /// Model ids on this profile's endpoint that a `-p` turn moves to, in order, when the
    /// main model runs out of quota or cannot be reached.
    fallback: Vec<String>,
    /// Validated role-specific fallback chains (explore/core/audit) scoped to this profile.
    role_fallbacks: BTreeMap<String, Vec<String>>,
    /// Environment every child process gets under this profile, over the global `env`.
    env: BTreeMap<String, String>,
    /// Where this profile's child processes find their temp directory.
    tmpdir: Option<String>,
    /// Protocol tuning saved with the profile; a protocol that does not use a field
    /// never sends it.
    options: Options,
}

impl Profile {
    fn probe_id(&self, name: &str) -> String {
        let account = self.cache_key().unwrap_or_else(|| "unauth".to_owned());
        crate::model::probe_id(name, &self.model, &self.base_url, self.api_for(&self.model), &account)
    }

    fn cache_key(&self) -> Option<String> {
        let key = match &self.credential {
            None => None,
            Some(source) => Some(source.read(credential).ok().filter(|k| valid_credential(k))?),
        };
        scope(self.api_for(&self.model), &self.base_url, key.as_deref(), &self.options)
    }

    /// The protocol of `model` on this endpoint: the pinned one, else what the base
    /// URL and model family say, re-evaluated for every model.
    fn api_for(&self, model: &str) -> Api {
        self.api.unwrap_or_else(|| {
            reqwest::Url::parse(&self.base_url).map_or(Api::Chat, |url| Api::detect(&url, model))
        })
    }
}

/// The model-cache identity of a listing: the legacy endpoint scope for the OpenAI
/// codecs, a native scope over api, root, version, region, auth and credential for the
/// others; `None` where the protocol needs a key the profile does not have.
fn scope(api: Api, base: &str, key: Option<&str>, options: &Options) -> Option<String> {
    if api.legacy_codec() { return Some(cache_scope(base, key)); }
    if api.requires_key() && key.is_none() { return None; }
    let root = wire::root(api, base).ok()?;
    let options = options.clone().retain(api).ok()?;
    Some(format!("native-{}", wire::list_scope(api, &root, &options, key)))
}

/// Whether a saved profile pins its protocol explicitly, so no ambient selector
/// may override it.
pub(crate) fn pins_api(name: &str) -> bool {
    load().is_ok_and(|config| {
        config
            .profiles
            .get(name)
            .is_some_and(|profile| profile.api.is_some())
    })
}

/// Whether `name` is a saved profile.
pub(crate) fn is_profile(name: &str) -> bool {
    load().is_ok_and(|config| config.profiles.contains_key(name))
}

/// The preset pinned to `api`, if there is one.
pub(crate) fn provider(api: Api) -> Option<&'static Provider> {
    PROVIDERS.iter().find(|provider| provider.api == Some(api))
}

/// The fixed text an invalid protocol selector fails with; never the input.
const API_LABELS: &str = "profile api must be chat, responses, anthropic, gemini, azure, azure-responses, ollama or bedrock";

/// The protocol tuning of a profile: every field optional, each checked on its own
/// with fixed text. A profile that pins its protocol may carry only what that
/// protocol sends.
fn parse_options(fields: &Map<String, Value>, api: Option<Api>) -> Result<Options> {
    let mut options = Options::default();
    match fields.get("api_version") {
        None => (),
        Some(Value::String(text)) if wire::valid_api_version(text) => {
            options.api_version = Some(text.clone())
        }
        Some(_) => {
            return Err("profile api_version must be a date like 2024-10-21, optionally -preview".into());
        }
    }
    match fields.get("auth") {
        None => (),
        Some(Value::String(text)) => {
            options.auth = Some(
                wire::AuthMode::parse(text)
                    .filter(|mode| *mode != wire::AuthMode::Auto)
                    .ok_or("profile auth must be api-key, bearer or sigv4")?,
            );
        }
        Some(_) => return Err("profile auth must be api-key, bearer or sigv4".into()),
    }
    match fields.get("region") {
        None => (),
        Some(Value::String(text)) if wire::valid_region(text) => { options.region = Some(text.clone()) }
        Some(_) => return Err("profile region must be an AWS region like us-east-1".into()),
    }
    let bounded = |value: &Value, limit: u32| {
        value
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .filter(|n| (1..=limit).contains(n))
    };
    match fields.get("max_tokens") {
        None => (),
        Some(value) => match bounded(value, wire::MAX_TOKENS_LIMIT) {
            Some(max_tokens) => options.max_tokens = Some(max_tokens),
            None => {
                return Err("profile max_tokens must be an integer between 1 and 1048576".into());
            }
        },
    }
    match fields.get("prompt_cache") {
        None => (),
        Some(Value::Bool(value)) => options.prompt_cache = Some(*value),
        Some(_) => return Err("profile prompt_cache must be a boolean".into()),
    }
    match fields.get("num_ctx") {
        None => (),
        Some(value) => match bounded(value, wire::NUM_CTX_LIMIT) {
            Some(num_ctx) => options.num_ctx = Some(num_ctx),
            None => {
                return Err("profile num_ctx must be an integer between 1 and 2147483647".into());
            }
        },
    }
    match fields.get("keep_alive") {
        None => (),
        Some(Value::String(text)) if wire::valid_keep_alive(text) => {
            options.keep_alive = Some(text.clone())
        }
        Some(_) => {
            return Err("profile keep_alive must be 0, -1, or a positive number with s, m or h".into());
        }
    }
    if let Some(api) = api { options.check_compatible(api)?; }
    Ok(options)
}

/// The saved spelling of a profile's protocol tuning; absent fields stay absent.
fn put_options(fields: &mut Map<String, Value>, options: &Options) {
    if let Some(version) = &options.api_version { fields.insert("api_version".into(), json!(version)); }
    if let Some(auth) = options.auth { fields.insert("auth".into(), json!(auth.label())); }
    if let Some(region) = &options.region { fields.insert("region".into(), json!(region)); }
    if let Some(max_tokens) = options.max_tokens {
        fields.insert("max_tokens".into(), json!(max_tokens));
    }
    if let Some(prompt_cache) = options.prompt_cache {
        fields.insert("prompt_cache".into(), json!(prompt_cache));
    }
    if let Some(num_ctx) = options.num_ctx { fields.insert("num_ctx".into(), json!(num_ctx)); }
    if let Some(keep_alive) = &options.keep_alive {
        fields.insert("keep_alive".into(), json!(keep_alive));
    }
}

#[derive(Default)]
pub(crate) struct Config {
    metadata_only: bool,
    default: Option<String>,
    /// Last model switched to via `/models` or `/connect`; restored on next startup.
    last_profile: Option<String>,
    last_model: Option<String>,
    /// The effort behind every profile without its own, and of a model connected
    /// without a profile.
    effort: Option<Effort>,
    profiles: BTreeMap<String, Profile>,
    /// Environment every child process gets, whatever the profile.
    env: BTreeMap<String, String>,
    /// The temp directory of every profile without its own.
    tmpdir: Option<String>,
}

#[cfg(test)]
fn names() -> Result<Vec<String>> { Ok(availability()?.into_iter().map(|(name, _)| name).collect()) }

#[cfg(test)]
pub fn availability() -> Result<Vec<(String, bool)>> {
    Ok(load()?.profiles.iter().map(|(name, profile)| (name.clone(), ready(profile))).collect())
}

pub fn choices() -> Result<Vec<(String, String)>> {
    let config = load()?;
    Ok(config
        .profiles
        .iter()
        .map(|(name, profile)| {
            let mut detail = format!("{} · {}", profile.model, host(&profile.base_url));
            if config.default.as_deref() == Some(name.as_str()) { detail.push_str(" · [默认]"); }
            detail.push_str(if ready(profile) { " · ✓ 可连接" } else { " · ✗ 不可用" });
            (name.clone(), detail)
        })
        .collect())
}

fn ready(profile: &Profile) -> bool {
    profile.credential.as_ref().is_none_or(|source| {
        source
            .read(credential)
            .is_ok_and(|key| valid_credential(&key))
    })
}

fn host(base: &str) -> String {
    let Ok(url) = reqwest::Url::parse(base) else {
        return base.to_owned();
    };
    match (url.host_str(), url.port()) {
        (Some(host), Some(port)) => format!("{host}:{port}"),
        (Some(host), None) => host.to_owned(),
        _ => base.to_owned(),
    }
}

pub fn default_name() -> Result<Option<String>> { Ok(load()?.default) }

/// Persists the last model switched to so the next launch restores it automatically.
pub fn remember_last(profile_name: &str, model_name: &str) -> Result<()> {
    let path = config_path()?;
    let _lock = platform::config_lock(&path)?;
    let mut config = read(&path)?;
    let Some(profile) = config.profiles.get(profile_name) else {
        return Ok(());
    };
    let override_model = (model_name != profile.model).then(|| model_name.to_owned());
    if config.last_profile.as_deref() == Some(profile_name) && config.last_model == override_model {
        return Ok(());
    }
    config.last_profile = Some(profile_name.to_owned());
    config.last_model = override_model;
    write(&path, &config.bytes()?)
}

pub(crate) const CUSTOM: &str = "自定义";

pub(crate) fn endpoint_kind(origin: &str) -> &'static str {
    match reqwest::Url::parse(origin).ok().and_then(|u| u.host_str().map(str::to_owned)).as_deref() {
        Some("localhost" | "127.0.0.1" | "[::1]") => "本地",
        Some("api.openai.com") => "OpenAI",
        _ => CUSTOM,
    }
}

pub(crate) struct Facts {
    pub endpoint: &'static str,
    pub credential: Option<&'static str>,
}

pub(crate) fn facts(name: &str) -> Option<Facts> {
    let config = load().ok()?;
    let profile = config.profiles.get(name)?;
    Some(Facts { endpoint: endpoint_kind(&profile.base_url), credential: profile.credential.as_ref().map(|c| match c {
        Credential::Env(_) => "key_env", Credential::File(_) => "key_file",
    }) })
}

pub fn resolve(name: &str) -> Result<Model> { load()?.resolve(name, credential) }

pub fn resolve_spec(spec: &str, current: Option<&str>) -> Result<Model> {
    load()?.route(spec, current, &load_model_cache())
}

/// Inspect configured routing without consulting key files or credential variables.
pub(crate) fn selection(metadata_only: bool) -> Result<Config> {
    let mut config = load()?;
    if metadata_only {
        config.metadata_only = true;
        for profile in config.profiles.values_mut() { profile.credential = None; }
    }
    Ok(config)
}

impl Config {
    pub(crate) fn named(&self, name: &str) -> Result<Model> { self.resolve(name, credential) }

    /// Resolves the startup model: prefers the last model the user switched to (if its
    /// profile still exists), falling back to the explicit `default` profile.
    pub(crate) fn startup(&self) -> Result<Option<Model>> {
        if let Some(profile) = &self.last_profile
            && self.profiles.contains_key(profile)
        {
            return match &self.last_model {
                Some(model_id) => self.resolve_with_model(profile, model_id, credential).map(Some),
                None => self.resolve(profile, credential).map(Some),
            };
        }
        self.default.as_deref().map(|name| self.resolve(name, credential)).transpose()
    }

    pub(crate) fn selected(&self, name: &str, id: Option<&str>) -> Result<Model> {
        match id {
            Some(id) => self.resolve_with_model(name, id, credential),
            None => self.named(name),
        }
    }

    pub(crate) fn spec(&self, spec: &str) -> Result<Model> {
        self.route(spec, None, &load_model_cache())
    }

    fn route(&self, spec: &str, current: Option<&str>, cache: &ModelCache) -> Result<Model> {
        let spec = spec.trim();
        if let Some((name, id)) = spec.strip_prefix('@').and_then(|s| s.split_once('/'))
            && self.profiles.contains_key(name) {
            return self.resolve_with_model(name, id, credential);
        }
        if self.profiles.contains_key(spec) { return self.named(spec); }
        let current = current.or(self.last_profile.as_deref())
            .filter(|name| self.profiles.contains_key(*name)).or(self.default.as_deref());
        let mut matches = BTreeMap::new();
        for (name, profile) in &self.profiles {
            let key = if self.metadata_only {
                format!("metadata:{name}")
            } else if let Some(key) = profile.cache_key() {
                key
            } else {
                format!("unavailable:{name}")
            };
            let remembered = self.last_profile.as_ref() == Some(name) && self.last_model.as_deref() == Some(spec);
            if remembered || profile.model == spec || cache.get(&key).is_some_and(|e| e.models.iter().any(|m| m == spec)) {
                if Some(name.as_str()) == current {
                    return self.resolve_with_model(name, spec, credential);
                }
                matches.entry(key).or_insert(name);
            }
        }
        if matches.len() > 1 {
            return Err("ambiguous model ID; specify --profile or profile/model".into());
        }
        if let Some(name) = matches.values().next() {
            return self.resolve_with_model(name, spec, credential);
        }
        // A bare `-m <model>` names no profile: a profile that lists the model in its own
        // saved fallback chain or model-effort table is the one that knows the endpoint.
        let named: Vec<&String> = self
            .profiles
            .iter()
            .filter(|(_, profile)| {
                profile.fallback.iter().any(|entry| entry.trim() == spec)
                    || profile.model_efforts.contains_key(spec)
            })
            .map(|(name, _)| name)
            .collect();
        match named.as_slice() {
            [] => {}
            [name] => return self.resolve_with_model(name, spec, credential),
            _ => return Err("ambiguous model ID; specify --profile or profile/model".into()),
        }
        if let Some((name, id)) = spec.split_once('/') && self.profiles.contains_key(name) {
            return self.resolve_with_model(name, id, credential);
        }
        if let Some(name) = current { return self.resolve_with_model(name, spec, credential); }
        self.named(spec)
    }
}

/// The models a profile names as its fallbacks, each on the profile's own endpoint and
/// key, in order; none for a profile that is not configured.
pub fn fallbacks(profile: &str) -> Result<Vec<Model>> { load()?.fallbacks(profile) }

/// Role-specific fallbacks (`audit`/`reviewer` never inherit generic execution fallbacks).
pub fn role_fallbacks(profile: &str, role: &str) -> Result<Vec<Model>> {
    let normalized = match role { "review" | "reviewer" => "audit", other => other };
    load()?.role_fallbacks(profile, normalized)
}

/// Resolves one `--fallback-model` entry for the model it backs up. A profile name or
/// `<profile>/<model_id>` reads as `-m` reads it; a bare model id stays beside the main
/// model, on its profile when it has one, otherwise as `endpoint` builds it (the main
/// model's own address and key), so the fallback shares the provider.
pub fn resolve_fallback(primary: &Model, spec: &str, endpoint: impl FnOnce() -> Result<Model>) -> Result<Model> {
    let config = load()?;
    match config.fallback_beside(primary, spec, endpoint) {
        Some(model) => model,
        None => config.route(spec, primary.profile.as_deref(), &load_model_cache()),
    }
}

/// Saved profiles followed by cached upstream models from each ready configured provider,
/// deduplicated per `(endpoint, model_id)` so users can browse and switch any provider
/// model from `/models` without creating duplicate profiles.
#[derive(Default)]
pub struct ModelChoice {
    pub api: Api,
    pub current: bool,
    pub default: bool,
    #[allow(dead_code)]
    pub ready: bool,
    pub base_url: String,
    pub host: String,
    pub key: String,
    pub profile: String,
    pub model: String,
    pub display: String,
    pub detail: String,
}

pub fn picker_choices() -> Result<Vec<ModelChoice>> {
    let config = load()?;
    let cache = load_model_cache();
    Ok(build_picker_choices(&config, &cache))
}

fn build_picker_choices(config: &Config, cache: &ModelCache) -> Vec<ModelChoice> {
    let mut out = Vec::new();
    let active = config.last_profile.as_deref().filter(|name| config.profiles.contains_key(*name))
        .or(config.default.as_deref());
    let mut seen_models = std::collections::HashSet::new();
    let mut rep_by_endpoint: BTreeMap<String, (&str, &Profile)> = BTreeMap::new();
    let distinct_hosts: std::collections::BTreeSet<String> =
        config.profiles.values().map(|p| host(&p.base_url)).filter(|h| !h.is_empty()).collect();
    let multi_host = distinct_hosts.len() > 1;
    for (name, profile) in &config.profiles {
        let host_label = host(&profile.base_url);
        let scope = profile.cache_key();
        let is_ready = scope.is_some();
        let mut parts = Vec::new();
        if !profile.model.is_empty() && profile.model != *name {
            parts.push(format!("→ {}", profile.model));
        }
        if multi_host && !host_label.is_empty() { parts.push(host_label.clone()); }
        if config.default.as_deref() == Some(name.as_str()) { parts.push("[默认]".to_owned()); }
        if !is_ready { parts.push("✗ 不可用".to_owned()); }
        let detail = parts.join(" · ");
        out.push(ModelChoice {
            key: name.clone(),
            profile: name.clone(),
            model: profile.model.clone(),
            display: name.clone(),
            detail,
            host: host_label,
            ready: is_ready,
            ..Default::default()
        });
        let Some(endpoint) = scope else { continue };
        seen_models.insert((endpoint.clone(), profile.model.clone()));
        if active == Some(name.as_str()) || !rep_by_endpoint.contains_key(&endpoint) {
            rep_by_endpoint.insert(endpoint, (name.as_str(), profile));
        }
    }
    let multi_endpoint = rep_by_endpoint.len() > 1;
    for (endpoint, (profile_name, profile)) in rep_by_endpoint {
        let Some(entry) = cache.get(&endpoint) else {
            continue;
        };
        let host_label = host(&profile.base_url);
        let detail = if multi_host {
            if multi_endpoint { format!("{host_label} · {profile_name}") } else { host_label.clone() }
        } else {
            String::new()
        };
        for model_id in &entry.models {
            if seen_models.contains(&(endpoint.clone(), model_id.clone())) { continue; }
            out.push(ModelChoice {
                key: format!("{profile_name}/{model_id}"),
                profile: profile_name.into(),
                model: model_id.clone(),
                display: model_id.clone(),
                detail: detail.clone(),
                host: host_label.clone(),
                ready: true,
                ..Default::default()
            });
        }
    }
    if let (Some(name), Some(id)) = (active, config.last_model.as_deref())
        && config.last_profile.as_deref() == Some(name)
        && !out.iter().any(|row| row.profile == name && row.model == id)
    {
        let host_label = config.profiles.get(name).map(|p| host(&p.base_url)).unwrap_or_default();
        let detail = if multi_host && !host_label.is_empty() { host_label.clone() } else { String::new() };
        out.push(ModelChoice {
            key: format!("{name}/{id}"),
            profile: name.into(),
            model: id.into(),
            display: id.into(),
            detail,
            host: host_label,
            ready: true,
            ..Default::default()
        });
    }
    let ids: std::collections::HashSet<_> = out.iter().map(|row| row.model.clone()).collect();
    for row in &mut out {
        let profile = &config.profiles[&row.profile];
        row.api = profile.api_for(&row.model);
        row.base_url = reqwest::Url::parse(&profile.base_url)
            .map(|url| url.origin().ascii_serialization()).unwrap_or_default();
        row.default = config.default.as_ref() == Some(&row.profile) && row.model == profile.model;
        let last = config.last_model.as_deref().filter(|_| config.last_profile.as_ref() == Some(&row.profile));
        row.current = active == Some(&row.profile) && row.model == last.unwrap_or(&profile.model);
        if row.key.contains('/') && ids.contains(&row.key) { row.key.insert(0, '@'); }
    }
    out
}

/// True when any ready configured provider has no cached model list or a stale one.
pub fn cache_needs_refresh() -> bool {
    let Ok(config) = load() else {
        return false;
    };
    let cache = load_model_cache();
    let now = now_secs();
    config
        .profiles
        .values()
        .filter_map(Profile::cache_key)
        .any(|key| match cache.get(&key) {
                None => true,
                Some(entry) => {
                    entry.models.is_empty()
                        || now.saturating_sub(entry.updated_at) >= MODEL_CACHE_TTL_SECS
                }
        })
}

/// Replace each ready account’s snapshot after a non-empty listing. Errors never erase
/// previously cached models. Returns `(refreshed_endpoints, total_cached_models)`.
pub async fn refresh_cached_models() -> Result<(usize, usize)> {
    let config = load()?;
    let mut targets: BTreeMap<String, (String, Option<String>, bool, Api, Options)> = BTreeMap::new();
    for profile in config.profiles.values() {
        let key = match &profile.credential {
            None => None,
            Some(source) => match source.read(credential) {
                Ok(key) if valid_credential(&key) => Some(key),
                _ => continue,
            },
        };
        let api = profile.api_for(&profile.model);
        // A native protocol that needs a key the profile lacks is not asked at all.
        let Some(endpoint) = scope(api, &profile.base_url, key.as_deref(), &profile.options) else {
            continue;
        };
        targets.insert(endpoint, (profile.base_url.clone(), key, profile.no_proxy, api, profile.options.clone()));
    }
    let mut refreshed = 0usize;
    for (endpoint, (base_url, key, no_proxy, api, options)) in &targets {
        if let Ok((models, adopted)) = Model::discover_with(*api, base_url, key.as_deref(), *no_proxy, options).await
            && !models.is_empty()
        {
            let v1 = api.legacy_codec() && adopted == format!("{}/v1", crate::model::normalize_base(base_url));
            save_cached_models(endpoint, &models, v1)?;
            refreshed += 1;
        }
    }
    let cache = load_model_cache();
    let total: usize = targets.keys().filter_map(|endpoint| cache.get(endpoint)).map(|entry| entry.models.len()).sum();
    Ok((refreshed, total))
}

#[derive(Default)]
struct EndpointCache {
    updated_at: u64,
    v1: bool,
    models: Vec<String>,
}

type ModelCache = BTreeMap<String, EndpointCache>;

pub(crate) fn now_secs() -> u64 { std::time::UNIX_EPOCH.elapsed().map(|d| d.as_secs()).unwrap_or(0) }

pub(crate) fn discovered_v1(base: &str, key: Option<&str>) -> bool {
    load_model_cache().get(&cache_scope(base, key)).is_some_and(|e| e.v1)
}

fn cache_scope(base: &str, key: Option<&str>) -> String {
    use sha2::{Digest, Sha256};
    let base = crate::model::normalize_base(base);
    match key {
        Some(key) => format!("auth:{:x}", Sha256::digest(format!("{base}\0{key}"))),
        None => base,
    }
}

fn normalize_endpoint_key(base_url: &str) -> String { base_url.trim().trim_end_matches('/').to_owned() }

fn model_cache_path() -> Result<PathBuf> {
    config_path().map(|path| path.with_file_name(MODEL_CACHE_FILE))
}

fn load_model_cache() -> ModelCache {
    model_cache_path().map(|path| load_model_cache_at(&path)).unwrap_or_default()
}

fn load_model_cache_at(path: &Path) -> ModelCache {
    let Ok(Some(file)) = platform::open_config(path) else {
        return ModelCache::new();
    };
    let mut bytes = Vec::new();
    if file.take(MODEL_CACHE_LIMIT + 1).read_to_end(&mut bytes).is_err() || bytes.len() as u64 > MODEL_CACHE_LIMIT {
        return ModelCache::new();
    }
    let Some(value) = crate::platform::config_json::<Value>(&bytes) else {
        return ModelCache::new();
    };
    let Some(endpoints) = value.get("endpoints").and_then(Value::as_object) else {
        return ModelCache::new();
    };
    let mut out = ModelCache::new();
    for (url, entry) in endpoints {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let updated_at = obj.get("updated_at").and_then(Value::as_u64).unwrap_or(0);
        let Some(arr) = obj.get("models").and_then(Value::as_array) else {
            continue;
        };
        let mut models: Vec<String> = arr
            .iter()
            .filter_map(Value::as_str)
            .filter(|id| !id.is_empty() && !id.chars().any(char::is_control))
            .map(str::to_owned)
            .collect();
        models.sort();
        models.dedup();
        if !models.is_empty() {
            out.insert(
                normalize_endpoint_key(url),
                EndpointCache { updated_at, models, v1: obj.get("v1").and_then(Value::as_bool).unwrap_or(false) },
            );
        }
    }
    out
}

fn save_cached_models(base_url: &str, discovered: &[String], v1: bool) -> Result<()> {
    let path = model_cache_path()?;
    save_cached_models_at(&path, base_url, discovered, v1)
}

fn save_cached_models_at(path: &Path, base_url: &str, discovered: &[String], v1: bool) -> Result<()> {
    let clean: Vec<String> = discovered
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
        .map(str::to_owned)
        .collect();
    if clean.is_empty() { return Ok(()); }
    let key = normalize_endpoint_key(base_url);
    if key.is_empty() { return Ok(()); }
    let _lock = platform::config_lock(path)?;
    let mut cache = load_model_cache_at(path);
    let entry = cache.entry(key).or_default();
    entry.v1 = v1;
    entry.models = clean;
    entry.models.sort();
    entry.models.dedup();
    entry.updated_at = now_secs();
    let mut endpoints = Map::new();
    for (url, item) in cache {
        endpoints.insert(
            url,
            json!({
                "updated_at": item.updated_at,
                "v1": item.v1,
                "models": item.models,
            }),
        );
    }
    let bytes = serde_json::to_vec_pretty(&json!({ "endpoints": endpoints }))?;
    if bytes.len() as u64 > MODEL_CACHE_LIMIT {
        return Err("model cache exceeds 2 MiB; previous snapshot retained".into());
    }
    platform::atomic_config(path, &bytes)
}

pub fn set_default(name: &str) -> Result<()> { edit(name, Config::set_default) }

pub fn remove(name: &str) -> Result<()> { edit(name, Config::remove) }

/// The effort saved for the profile a session is connected through, or the preference
/// of every session without one when `profile` is `None`.
#[cfg(test)]
pub fn set_effort(profile: Option<&str>, effort: Effort) -> Result<()> {
    set_model_effort(profile, None, effort)
}

/// Saves `effort` for `(profile, model)` (only a model-less edit changes the profile default),
/// or saves the global preference when `profile` is `None`.
pub fn set_model_effort(profile: Option<&str>, model: Option<&str>, effort: Effort) -> Result<()> {
    if let Some(name) = profile {
        return edit(name, |config, name| config.set_model_effort(name, model, effort));
    }
    // The preference is the one setting saved into a configuration that does not exist
    // yet; the lock creates its directory privately and the write stays `0600`.
    edit_config(&config_path()?, |config| {
        config.effort = Some(effort);
        Ok(())
    })
}

/// The effort a session starts with when neither its profile nor the command line names
/// one; `None` when nothing is saved or the configuration cannot be read.
pub fn preference() -> Option<Effort> { load().ok()?.effort }

/// Whether a model is asked to reason by default: the reasoning families in its ID.
pub(crate) fn reasoning_model(name: &str) -> bool {
    crate::model::detect_capabilities(Api::Chat, name).supports_reasoning
}

/// Variables a configured `env` may never set: the ones the shell, hook and MCP spawn
/// paths set themselves (or Lyon reads to start), so a profile cannot redirect `PATH`,
/// `HOME` or the temp directory the sandbox chose; `LYON_*` and the profiles' credential
/// variables are refused as well.
const RESERVED_ENV: &[&str] = &[
    "PATH",
    "HOME",
    "USERPROFILE",
    "SYSTEMROOT",
    "SYSTEMDRIVE",
    "COMSPEC",
    "PATHEXT",
    "WINDIR",
    "PROGRAMDATA",
    "PROGRAMFILES",
    "PROGRAMFILES(X86)",
    "COMMONPROGRAMFILES",
    "LOCALAPPDATA",
    "APPDATA",
    "TEMP",
    "TMP",
    "TMPDIR",
    "PYTHONUTF8",
    "PYTHONIOENCODING",
    // The native providers' credentials and the AWS region: a profile `env` never
    // redirects which key or region a request is signed with.
    "ANTHROPIC_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "AZURE_OPENAI_API_KEY",
    "OPENAI_API_KEY",
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "AWS_BEARER_TOKEN_BEDROCK",
    "AWS_REGION",
    "AWS_DEFAULT_REGION",
];

type ChildEnv = Vec<(String, String)>;
static EXTRA_ENV: std::sync::LazyLock<std::sync::RwLock<ChildEnv>> =
    std::sync::LazyLock::new(|| std::sync::RwLock::new(resolve_child_env(None, std::env::current_dir().ok().as_deref(), false)));

pub fn set_env_profile(name: Option<&str>, workspace: &Path, allow_tmp: bool) {
    let env = resolve_child_env(name, Some(workspace), allow_tmp);
    *EXTRA_ENV.write().unwrap() = env;
}

pub fn extra_env() -> ChildEnv { EXTRA_ENV.read().unwrap().clone() }

fn resolve_child_env(active: Option<&str>, workspace: Option<&Path>, allow_tmp: bool) -> ChildEnv {
    let Ok(config) = load() else { return Vec::new() };
    let profile = active.or(config.last_profile.as_deref()).or(config.default.as_deref());
    child_env(&config, profile, workspace, platform::home().as_deref(), allow_tmp)
}

/// The global `env` under the profile's own, without the reserved names, then
/// `TMPDIR`/`TMP`/`TEMP` pointing at the profile's or the global `tmpdir` when that
/// directory exists and is writable. `~` and a leading `{workspace}` expand in values.
fn child_env(
    config: &Config,
    profile: Option<&str>,
    workspace: Option<&Path>,
    home: Option<&Path>,
    allow_tmp: bool,
) -> Vec<(String, String)> {
    let profile = profile.and_then(|name| config.profiles.get(name));
    let mut merged = config.env.clone();
    if let Some(profile) = profile {
        merged.extend(profile.env.iter().map(|(k, v)| (k.clone(), v.clone())));
    }
    let secrets: Vec<&str> = config
        .profiles
        .values()
        .filter_map(|profile| match &profile.credential {
            Some(Credential::Env(name)) => Some(name.as_str()),
            _ => None,
        })
        .collect();
    let mut out: Vec<(String, String)> = merged
        .into_iter()
        .filter(|(name, _)| !reserved_env(name, &secrets))
        .map(|(name, value)| (name, expand_value(&value, workspace, home)))
        .collect();
    let tmpdir = profile.and_then(|profile| profile.tmpdir.as_deref()).or(config.tmpdir.as_deref());
    if allow_tmp && let Some(dir) = tmpdir.and_then(|raw| expand_path(raw, workspace, home)).filter(|dir| writable_dir(dir)) {
        let dir = dir.to_string_lossy().into_owned();
        out.extend(["TMPDIR", "TMP", "TEMP"].map(|name| (name.to_owned(), dir.clone())));
    }
    out
}

fn reserved_env(name: &str, secrets: &[&str]) -> bool {
    let upper = name.to_ascii_uppercase();
    RESERVED_ENV.contains(&upper.as_str())
        || upper.starts_with("LYON_")
        || secrets.iter().any(|secret| secret.eq_ignore_ascii_case(name))
}

fn expand_value(raw: &str, workspace: Option<&Path>, home: Option<&Path>) -> String {
    expand_path(raw, workspace, home).map(|path| path.to_string_lossy().into_owned()).unwrap_or_else(|| raw.to_owned())
}

/// `~` to the home directory and a leading `{workspace}` to the workspace root, then
/// `None` unless the result is absolute.
fn expand_path(raw: &str, workspace: Option<&Path>, home: Option<&Path>) -> Option<PathBuf> {
    let (root, rest) = match raw.strip_prefix("~/") {
        Some(rest) => (home?, rest),
        None if raw == "~" => (home?, ""),
        None => match raw.strip_prefix("{workspace}/") {
            Some(rest) => (workspace?, rest),
            None if raw == "{workspace}" => (workspace?, ""),
            None => {
                let path = PathBuf::from(raw);
                return path.is_absolute().then_some(path);
            }
        },
    };
    Some(if rest.is_empty() { root.to_path_buf() } else { root.join(rest) })
}

/// Creates the directory when missing and reports whether a file can be created in it.
fn writable_dir(dir: &Path) -> bool {
    if std::fs::create_dir_all(dir).is_err() { return false; }
    let probe = dir.join(format!(".lyon-tmpdir-{}-{}", std::process::id(), platform::serial()));
    let writable = std::fs::OpenOptions::new().write(true).create_new(true).open(&probe).is_ok();
    if writable { let _ = std::fs::remove_file(&probe); }
    writable
}

/// What probing a profile's model established.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeStatus {
    Ok,
    Quota,
    Auth,
    Timeout,
    Other,
}

impl ProbeStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Quota => "quota",
            Self::Auth => "auth",
            Self::Timeout => "timeout",
            Self::Other => "other",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Quota => "配额耗尽",
            Self::Auth => "鉴权失败",
            Self::Timeout => "超时",
            Self::Other => "其他",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        [Self::Ok, Self::Quota, Self::Auth, Self::Timeout, Self::Other].into_iter().find(|status| status.as_str() == value)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeResult {
    target: String,
    pub profile: String,
    pub model: String,
    pub status: ProbeStatus,
    pub http: Option<u16>,
    pub detail: String,
    pub elapsed_ms: u64,
}

impl ProbeResult {
    /// One tab-separated line: profile, model, status, then the HTTP code and what
    /// happened.
    pub fn line(&self) -> String {
        let mut detail = Vec::new();
        if let Some(http) = self.http { detail.push(format!("HTTP {http}")); }
        if !self.detail.is_empty() { detail.push(self.detail.clone()); }
        detail.push(format!("{}ms", self.elapsed_ms));
        format!("{}\t{}\t{}\t{}", self.profile, self.model, self.status.label(), detail.join(" · "))
    }

    pub fn to_json(&self) -> Value {
        json!({
            "profile": self.profile,
            "model": self.model,
            "status": self.status.as_str(),
            "http": self.http,
            "detail": self.detail,
            "elapsed_ms": self.elapsed_ms,
        })
    }
}

/// Classes a model error by its text: the model layer's `model HTTP <n> ...` (a
/// completion) and `model list HTTP status <n>` (a listing) forms, its timeouts and the
/// credential refusals. 401/403 are authentication failures, 402/429 and every quota
/// wording a spent quota; anything else keeps its HTTP code.
pub fn classify_error(message: &str) -> (ProbeStatus, Option<u16>) {
    let http = ["model list HTTP status ", "model HTTP status ", "model HTTP "].iter().find_map(|prefix| {
        message
            .match_indices(prefix)
            .find_map(|(at, _)| {
                message[at + prefix.len()..].chars().take_while(char::is_ascii_digit).collect::<String>().parse::<u16>().ok()
            })
            .filter(|code| (100..=599).contains(code))
    });
    let lower = message.to_ascii_lowercase();
    let quota = matches!(http, Some(402 | 429))
        || [
            "quota exhausted",
            "quota_exceeded",
            "quota_exhausted",
            "insufficient_quota",
            "insufficient quota",
            "insufficient_balance",
            "billing_hard_limit_reached",
            "account restricted",
        ]
        .iter()
        .any(|needle| lower.contains(needle));
    let status = if quota {
        ProbeStatus::Quota
    } else if matches!(http, Some(401 | 403)) || lower.contains("credential") {
        ProbeStatus::Auth
    } else if http.is_none() && (lower.contains("timeout") || lower.contains("timed out")) {
        ProbeStatus::Timeout
    } else {
        ProbeStatus::Other
    };
    (status, http)
}

/// Probe the image path itself. A model-list GET is neither necessary nor evidence.
pub(crate) async fn probe_vision() -> Result<Vec<Value>> {
    use crate::vision::{self, Status};
    use futures_util::{StreamExt, stream};

    let config = load()?;
    let requests = config.profiles.iter().map(|(name, profile)| {
        let target = config.named(name);
        async move {
            let mut updates = Vec::new();
            let start = Instant::now();
            let (mut model, status) = match target {
                Ok(model) => {
                    let status = vision::probe(&model).await;
                    (model, status)
                }
                Err(_) => {
                    // Invalidate previous evidence even when the profile cannot authenticate.
                    let api = profile.api_for(&profile.model);
                    let mut model = Model::configure_with(
                        &profile.base_url,
                        None,
                        &profile.model,
                        profile.no_proxy,
                        api,
                        profile.options.clone().retain(api)?,
                    )?;
                    model.profile = Some(name.clone());
                    (model, Status::Error)
                }
            };
            let configured = model.api;
            let actual = model.effective_api();
            if actual != configured {
                updates.push((model.vision_id(), Status::Unknown));
                model.set_api(actual)?;
            }
            updates.push((model.vision_id(), status));
            let row = json!({
                "profile": model.diagnostic_profile(),
                "model": model.diagnostic_name(),
                "configured_api": configured.label(), "api": actual.label(),
                "vision": status.label(), "vision_tested": status.tested(),
                "vision_verified": status == Status::Verified,
                "elapsed_ms": start.elapsed().as_millis() as u64,
            });
            Result::Ok((row, updates))
        }
    });
    let mut probes = stream::iter(requests).buffered(PROBE_CONCURRENCY);
    let mut rows = Vec::new();
    let mut records = Vec::new();
    while let Some(result) = probes.next().await {
        let (row, updates) = result?;
        rows.push(row);
        records.extend(updates);
    }
    if !records.is_empty() && vision::save(&records).is_err() { eprintln!("Lyon: 无法保存视觉探测结果"); }
    Ok(rows)
}

/// Asks every configured profile's endpoint for its model list, four at a time and at
/// most eight seconds each, and records the outcome in `model_probe.json`. A profile
/// whose credential is missing counts as an authentication failure.
pub async fn probe_profiles() -> Result<Vec<ProbeResult>> {
    let config = load()?;
    let semaphore = std::sync::Arc::new(tokio::sync::Semaphore::new(PROBE_CONCURRENCY));
    let mut tasks = tokio::task::JoinSet::new();
    for (name, profile) in &config.profiles {
        let key = profile.credential.as_ref().map(|source| {
            match source.read(credential) {
                Err(error) => Err(error),
                Ok(key) if valid_credential(&key) => Ok(key),
                Ok(_) => Err(
                    "profile credential must be nonempty and valid for an HTTP header".into()
                ),
            }
        });
        let target = profile.probe_id(name);
        let name = name.clone();
        let model = profile.model.clone();
        let base_url = profile.base_url.clone();
        let no_proxy = profile.no_proxy;
        let api = profile.api_for(&model);
        let options = profile.options.clone();
        let permit =
            semaphore.clone().acquire_owned().await.map_err(|error| format!("model probe semaphore closed: {error}"))?;
        tasks.spawn(async move {
            let _permit = permit;
            let started = Instant::now();
            let (status, http, detail) = match &key {
                Some(Err(refusal)) => (ProbeStatus::Auth, None, refusal.to_string()),
                Some(Ok(key)) => {
                    probe_endpoint(
                        &base_url,
                        Some(key.as_str()),
                        no_proxy,
                        &model,
                        api,
                        &options,
                    )
                    .await
                }
                None => probe_endpoint(&base_url, None, no_proxy, &model, api, &options).await,
            };
            ProbeResult {
                target,
                profile: name,
                model,
                status,
                http,
                detail,
                elapsed_ms: started.elapsed().as_millis() as u64,
            }
        });
    }
    let mut results = Vec::new();
    while let Some(joined) = tasks.join_next().await {
        results.push(joined.map_err(|error| format!("model probe task failed: {error}"))?);
    }
    results.sort_by(|a, b| a.profile.cmp(&b.profile));
    let _ = save_probe_results(&results);
    Ok(results)
}

async fn probe_endpoint(
    base: &str,
    key: Option<&str>,
    no_proxy: bool,
    model: &str,
    api: Api,
    options: &Options,
) -> (ProbeStatus, Option<u16>, String) {
    // A protocol without a listing is never asked: no control-plane or OpenAI call
    // stands in for it.
    if !api.listable() {
        return (ProbeStatus::Other, None, crate::t!("此协议不支持模型列表，请手动填写模型 ID").to_owned());
    }
    match tokio::time::timeout(PROBE_TIMEOUT, Model::discover_with(api, base, key, no_proxy, options)).await {
        Ok(Ok((models, _))) => {
            if models.iter().any(|id| id == model) {
                (ProbeStatus::Ok, None, format!("{} models listed", models.len()))
            } else {
                (ProbeStatus::Other, None, format!("model not among the {} listed", models.len()))
            }
        }
        Ok(Err(error)) => {
            let detail = error.to_string();
            let (status, http) = classify_error(&detail);
            (status, http, detail)
        }
        Err(_) => (ProbeStatus::Timeout, None, format!("probe timeout ({}s)", PROBE_TIMEOUT.as_secs())),
    }
}

fn probe_cache_path() -> Result<PathBuf> { platform::data_root().map(|dir| dir.join(PROBE_CACHE_FILE)) }

/// Replaces the probe cache with one run's results.
pub fn save_probe_results(results: &[ProbeResult]) -> Result<()> {
    save_probe_results_at(&probe_cache_path()?, results, now_secs())
}

fn save_probe_results_at(path: &Path, results: &[ProbeResult], now: u64) -> Result<()> {
    let mut records = Map::new();
    for result in results {
        records.insert(
            result.profile.clone(),
            json!({
                "target": result.target,
                "model": result.model,
                "status": result.status.as_str(),
                "http": result.http,
                "probed_at": now,
            }),
        );
    }
    let mut bytes = serde_json::to_vec(&Value::Object(records))?;
    bytes.push(b'\n');
    if bytes.len() as u64 > PROBE_CACHE_LIMIT {
        return Err("model probe cache exceeds 256 KiB".into());
    }
    platform::atomic_config(path, &bytes).map_err(|_| "could not write model probe cache".into())
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ProbeRecord {
    target: String,
    model: String,
    status: ProbeStatus,
    probed_at: u64,
}

type ProbeCache = BTreeMap<String, ProbeRecord>;

fn load_probe_cache_at(path: &Path) -> ProbeCache {
    let mut cache = ProbeCache::new();
    let Ok(Some(file)) = platform::open_config(path) else {
        return cache;
    };
    let mut bytes = Vec::new();
    if file.take(PROBE_CACHE_LIMIT + 1).read_to_end(&mut bytes).is_err() || bytes.len() as u64 > PROBE_CACHE_LIMIT {
        return cache;
    }
    let Some(Value::Object(records)) = crate::platform::config_json::<Value>(&bytes) else {
        return cache;
    };
    for (name, value) in records {
        let Some(record) = value.as_object() else {
            continue;
        };
        let (Some(target), Some(model), Some(status), Some(probed_at)) = (
            record.get("target").and_then(Value::as_str),
            record.get("model").and_then(Value::as_str),
            record.get("status").and_then(Value::as_str).and_then(ProbeStatus::parse),
            record.get("probed_at").and_then(Value::as_u64),
        ) else {
            continue;
        };
        if valid_name(&name) {
            cache.insert(name.clone(), ProbeRecord { target: target.into(), model: model.into(), status, probed_at });
        }
    }
    cache
}

/// The ready profiles whose most recent probe was ok for the model they now name,
/// within the cache's 24 hours, the default profile first; `exclude` is left out.
pub fn fresh_probe_ok(exclude: &str) -> Vec<(String, String)> {
    let cache = probe_cache_path().ok().map(|path| load_probe_cache_at(&path)).unwrap_or_default();
    let config = load().unwrap_or_default();
    fresh_probe_ok_from(&config, &cache, now_secs(), exclude)
}

fn fresh_probe_ok_from(config: &Config, cache: &ProbeCache, now: u64, exclude: &str) -> Vec<(String, String)> {
    let mut fresh: Vec<(String, String)> = config
        .profiles
        .iter()
        .filter(|(name, profile)| name.as_str() != exclude && ready(profile))
        .filter_map(|(name, profile)| {
            let record = cache.get(name)?;
            (record.status == ProbeStatus::Ok
                && record.model == profile.model
                && record.target == profile.probe_id(name)
                && now.checked_sub(record.probed_at).is_some_and(|age| age < PROBE_TTL_SECS))
                .then(|| (name.clone(), profile.model.clone()))
        })
        .collect();
    let default = config.default.as_deref();
    fresh.sort_by(|(a, _), (b, _)| {
        (Some(b.as_str()) == default).cmp(&(Some(a.as_str()) == default))
    });
    fresh
}

fn edit(name: &str, change: impl FnOnce(&mut Config, &str) -> Result<()>) -> Result<()> {
    if !valid_name(name) { return Err("invalid profile name".into()); }
    let path = config_path()?;
    if platform::open_config(&path)?.is_none() { return Err("profile not found".into()); }
    edit_config(&path, |config| change(config, name))
}

fn edit_config(path: &Path, change: impl FnOnce(&mut Config) -> Result<()>) -> Result<()> {
    let _lock = platform::config_lock(path)?;
    let mut config = read(path)?;
    change(&mut config)?;
    write(path, &config.bytes()?)
}

/// The preset's own protocol with default tuning: what the tests of the legacy presets
/// start from. The wizard itself always goes through `prepare_native`.
#[cfg(test)]
pub fn prepare(provider: &'static Provider, base: &str, input: &str) -> Result<Pending> {
    prepare_native(provider, base, input, provider.api.unwrap_or(Api::Chat), Options::default())
}

/// `prepare` with the credential resolver the tests control.
#[cfg(test)]
fn prepare_with(
    provider: &'static Provider,
    base: &str,
    input: &str,
    credential: impl Fn(&str) -> Result<String>,
) -> Result<Pending> {
    prepare_with_options(provider, base, input, credential, provider.api, Options::default())
}

/// `prepare` with the protocol the wizard settled on and the tuning it collected: a
/// native preset pins its protocol, `custom-native` pins the chosen one, and a preset
/// that stays auto saves nothing, whatever the address looks like.
pub fn prepare_native(provider: &'static Provider, base: &str, input: &str, api: Api, options: Options) -> Result<Pending> {
    let pinned = (provider.api.is_some() || provider.id == "custom-native").then_some(api);
    prepare_with_options(provider, base, input, credential, pinned, options)
}
include!("profiles/prepare.rs");

#[cfg(test)]
#[path = "profiles/tests/mod.rs"]
mod tests;
#[cfg(test)]
#[path = "profiles/tests/w4_02_role_fallback.rs"]
mod w4_02_role_fallback_tests;
