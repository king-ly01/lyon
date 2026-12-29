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
            let options = parse_options(&fields, api)?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    fn parse(value: Value) -> Result<Config> {
        Config::parse(value.to_string().as_bytes())
    }

    fn key_dir(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("lyon-profiles-{tag}-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        root
    }

    /// `bytes` at `path` with the Unix mode `mode`; Windows has no mode to set.
    fn key_file(path: &Path, bytes: &[u8], mode: u32) -> PathBuf {
        std::fs::write(path, bytes).unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        #[cfg(not(unix))]
        let _ = mode;
        path.to_path_buf()
    }

    #[test]
    fn round40_model_efforts_do_not_change_defaults() -> Result<()> {
        let p = json!({"base_url":"http://127.0.0.1:8123/v1", "model":"gpt-5", "effort":"low"});
        let mut cfg = parse(json!({"profiles":{"a":p,"b":p}}))?;
        cfg.set_model_effort("a", Some(" gpt-5 "), Effort::Minimal)?;
        let mut cfg = parse(cfg.to_value())?;
        assert_eq!(cfg.profiles["a"].effort, Some(Effort::Low));
        assert_eq!(cfg.profiles["a"].model_efforts["gpt-5"], Effort::Minimal);
        assert!(cfg.profiles["b"].model_efforts.is_empty());
        let saved = cfg.to_value();
        for invalid in [" ", "a\nb"] {
            assert!(cfg.set_model_effort("a", Some(invalid), Effort::Max).is_err());
            assert_eq!(cfg.to_value(), saved);
        }
        cfg.set_model_effort("a", None, Effort::Medium)?;
        assert_eq!(cfg.profiles["a"].effort, Some(Effort::Medium));
        assert_eq!(cfg.profiles["a"].model_efforts["gpt-5"], Effort::Minimal);
        Ok(())
    }

    #[test]
    fn profiles_load_utf8_bom() {
        let root = key_dir("bom");
        let path = root.join("profiles.json");
        let data = json!({"default":"local", "profiles":{
            "local":{"base_url":"http://127.0.0.1:11434/v1", "model":"a"}
        }});
        std::fs::write(&path, format!("\u{FEFF}{data}")).unwrap();
        assert_eq!(read(&path).unwrap().default.as_deref(), Some("local"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn validates_schema_and_never_echoes_configuration() {
        for value in [
            json!({}),
            json!([]),
            json!({"profiles": {}, "api_key": "secret-fixture"}),
            json!({"profiles": {}, "default": "missing"}),
            json!({"profiles": {}, "default": null}),
        ] {
            let error = parse(value).err().unwrap().to_string();
            assert!(!error.contains("secret-fixture"));
        }
        for (field, bad) in [
            ("api_key", json!("secret-fixture")),
            ("api", json!("secret-fixture")),
            ("api", json!(null)),
            ("api", json!(1)),
            ("key_env", json!("BAD=secret-fixture")),
            ("key_env", json!(null)),
            ("key_env", json!("1BAD")),
            ("no_proxy", json!("secret-fixture")),
            ("no_proxy", json!(1)),
            ("no_proxy", json!(null)),
            ("model", json!("\u{1b}secret-fixture")),
            ("base_url", json!("https://secret-fixture@example.org")),
            ("base_url", json!("https://example.org?secret-fixture")),
            ("base_url", json!("file:///secret-fixture")),
            ("base_url", json!("http://example.org/v1")),
        ] {
            let mut profile =
                json!({"base_url":"https://example.org/v1", "model":"test", "key_env":"TEST_KEY"});
            profile[field] = bad;
            let error = parse(json!({"profiles":{"local":profile}}))
                .err()
                .unwrap()
                .to_string();
            assert!(!error.contains("secret-fixture"));
        }
        for bad in [
            json!("relative/secret-fixture"),
            json!("~other/secret-fixture"),
            json!(42),
            json!(null),
        ] {
            let mut profile = json!({"base_url":"https://example.org/v1", "model":"test"});
            profile["key_file"] = bad;
            let error = parse(json!({"profiles":{"local":profile}}))
                .err()
                .unwrap()
                .to_string();
            assert!(!error.contains("secret-fixture"));
        }
        let both = json!({"profiles":{"local":{
            "base_url":"https://example.org/v1", "model":"test",
            "key_env":"TEST_KEY", "key_file":"/absolute/secret-fixture"
        }}});
        assert_eq!(
            parse(both).err().unwrap().to_string(),
            "profile may set key_env or key_file, not both"
        );
        for (field, value) in [
            ("key_file", json!("/run/secrets/lyon-key")),
            ("key_file", json!("~/.lyon/key")),
            ("no_proxy", json!(true)),
            ("no_proxy", json!(false)),
        ] {
            let mut profile = json!({"base_url":"https://example.org/v1", "model":"test"});
            profile[field] = value;
            assert!(parse(json!({"profiles":{"local":profile}})).is_ok());
        }
        for name in ["", "../other", "has space", "\u{1b}", "-start", "中文"] {
            assert!(
                parse(
                    json!({"profiles":{name:{"base_url":"http://localhost/v1", "model":"test"}}})
                )
                .is_err()
            );
        }
        assert!(
            !Config::parse(b"{secret-fixture")
                .err()
                .unwrap()
                .to_string()
                .contains("secret-fixture")
        );
    }

    #[test]
    fn credentials_are_explicit_and_validated_only_on_resolve() {
        let config = parse(json!({"default":"local", "profiles":{
            "local":{"base_url":"http://127.0.0.1/v1", "model":"test", "key_env":"LOCAL_KEY"},
            "public":{"base_url":"https://example.org/v1", "model":"test"}
        }}))
        .unwrap();
        assert_eq!(config.default.as_deref(), Some("local"));
        assert!(
            config
                .resolve("public", |_| panic!("must not read implicit credentials"))
                .is_ok()
        );
        assert!(
            config
                .resolve("local", |key| {
                    assert_eq!(key, "LOCAL_KEY");
                    Ok("fixture".into())
                })
                .is_ok()
        );
        assert!(
            config
                .resolve("local", |_| Err("missing fixture env".into()))
                .is_err()
        );
        for value in ["", "   ", "fixture\r\nInjected: bad", "\0"] {
            assert!(config.resolve("local", |_| Ok(value.into())).is_err());
        }
        assert!(
            config
                .resolve("absent", |_| panic!("must not read credentials"))
                .is_err()
        );
    }

    #[test]
    fn key_file_must_be_a_private_regular_file_with_a_valid_key() {
        // Mode bits and links exist only on Unix; where they do not, the fixtures that
        // relied on them are left out rather than read as something else.
        #[cfg(unix)]
        use std::os::unix::fs::symlink;
        let root = key_dir("key");
        let long = [b'k'; 4097];
        for (name, bytes, mode) in [
            ("good", &b"file-fixture-credential\r\n"[..], 0o600),
            ("readonly", b"file-fixture-credential", 0o400),
            ("crlf", b"\r\nfile-fixture-credential\r\n\r\n", 0o600),
            ("limit", &long[..4096], 0o600),
            #[cfg(unix)]
            ("group", b"secret-fixture", 0o640),
            #[cfg(unix)]
            ("other", b"secret-fixture", 0o604),
            #[cfg(unix)]
            ("world", b"secret-fixture", 0o666),
            ("empty", b"", 0o600),
            ("crlf-only", b"\r\n", 0o600),
            ("injection", b"secret-fixture\r\nInjected: yes", 0o600),
            ("nul", b"secret-fixture\0", 0o600),
            ("not-utf8", b"\xff\xfe", 0o600),
            ("too-long", &long, 0o600),
        ] {
            key_file(&root.join(name), bytes, mode);
        }
        std::fs::hard_link(
            key_file(&root.join("original"), b"linked-fixture", 0o600),
            root.join("hardlink"),
        )
        .unwrap();
        #[cfg(unix)]
        {
            symlink(root.join("good"), root.join("symlink")).unwrap();
            symlink(root.join("missing"), root.join("dangling")).unwrap();
            symlink(&root, root.join("parent-link")).unwrap();
        }
        std::fs::create_dir(root.join("directory")).unwrap();
        for name in [
            "good",
            "readonly",
            "crlf",
            "limit",
            #[cfg(unix)]
            "group",
            #[cfg(unix)]
            "other",
            #[cfg(unix)]
            "world",
            "empty",
            "crlf-only",
            "injection",
            "nul",
            "not-utf8",
            "too-long",
            "hardlink",
            #[cfg(unix)]
            "symlink",
            #[cfg(unix)]
            "dangling",
            #[cfg(unix)]
            "parent-link/good",
            "directory",
            "missing",
        ] {
            let accepted = matches!(name, "good" | "readonly" | "crlf" | "limit");
            let path = root.join(name);
            let config = parse(json!({"profiles":{"local":{
                "base_url":"http://127.0.0.1/v1", "model":"test", "key_file": path
            }}}))
            .unwrap();
            let result = config.resolve("local", |_| {
                panic!("key_file must not read the environment")
            });
            assert_eq!(result.is_ok(), accepted, "{name}");
            if let Err(error) = result {
                let error = error.to_string();
                assert!(
                    !error.contains("secret-fixture")
                        && !error.contains("file-fixture-credential")
                        && !error.contains("linked-fixture")
                        && !error.contains(root.to_str().unwrap()),
                    "{name}: {error}"
                );
            }
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    fn provider(id: &str) -> &'static Provider {
        PROVIDERS.iter().find(|p| p.id == id).unwrap()
    }

    #[test]
    fn providers_are_ordered_validated_and_keep_their_settings() {
        assert_eq!(
            PROVIDERS.iter().map(|p| p.id).collect::<Vec<_>>(),
            [
                "openai",
                "deepseek",
                "volcengine-ark",
                "zhipu",
                "openrouter",
                "ollama-openai",
                "anthropic",
                "gemini",
                "azure",
                "azure-responses",
                "ollama",
                "bedrock",
                "custom-native",
                "custom"
            ]
        );
        assert_eq!(
            PROVIDERS.iter().map(|p| p.base_url).collect::<Vec<_>>(),
            [
                "https://api.openai.com/v1",
                "https://api.deepseek.com/v1",
                "https://ark.cn-beijing.volces.com/api/v3",
                "https://open.bigmodel.cn/api/paas/v4",
                "https://openrouter.ai/api/v1",
                "http://127.0.0.1:11434/v1",
                "https://api.anthropic.com/v1",
                "https://generativelanguage.googleapis.com/v1beta",
                "",
                "",
                "http://127.0.0.1:11434",
                "",
                "",
                "",
            ]
        );
        assert_eq!(
            PROVIDERS.iter().map(|p| p.label).collect::<Vec<_>>(),
            [
                "OpenAI",
                "DeepSeek",
                "火山方舟",
                "智谱 GLM",
                "OpenRouter",
                "Ollama（OpenAI 兼容）",
                "Anthropic Messages",
                "Google Gemini",
                "Azure OpenAI Chat",
                "Azure OpenAI Responses",
                "Ollama 原生",
                "AWS Bedrock Converse",
                "自定义原生协议端点",
                "自定义 OpenAI 兼容端点"
            ]
        );
        // The OpenAI-compatible presets and the two custom entries stay auto; every
        // native preset pins exactly one protocol, and `custom` stays last.
        assert_eq!(
            PROVIDERS
                .iter()
                .filter_map(|p| p.api.map(|api| (p.id, api)))
                .collect::<Vec<_>>(),
            [
                ("anthropic", Api::Anthropic),
                ("gemini", Api::Gemini),
                ("azure", Api::Azure),
                ("azure-responses", Api::AzureResponses),
                ("ollama", Api::Ollama),
                ("bedrock", Api::Bedrock),
            ]
        );
        assert_eq!(PROVIDERS.last().unwrap().id, "custom");
        for api in [
            Api::Anthropic,
            Api::Gemini,
            Api::Azure,
            Api::AzureResponses,
            Api::Ollama,
            Api::Bedrock,
        ] {
            assert_eq!(
                super::provider(api).map(|p| p.api),
                Some(Some(api)),
                "{}",
                api.label()
            );
        }
        assert!(PROVIDERS.iter().all(|p| !p.no_proxy));
        for provider in PROVIDERS {
            assert!(valid_name(provider.id), "{}", provider.id);
            if provider.base_url.is_empty() {
                assert!(matches!(
                    provider.id,
                    "azure" | "azure-responses" | "bedrock" | "custom-native" | "custom"
                ));
                continue;
            }
            let api = provider.api.unwrap_or(Api::Chat);
            assert!(
                Model::configure(
                    provider.base_url,
                    Some("fixture".into()),
                    "test",
                    false,
                    api
                )
                .is_ok(),
                "{}",
                provider.id
            );
            assert_eq!(
                normalize_base(provider, "").unwrap(),
                provider.base_url,
                "{}",
                provider.id
            );
        }
    }

    #[test]
    fn prepare_validates_keys_env_references_and_endpoints_without_echoing() {
        let openai = provider("openai");
        let custom = provider("custom");
        let pending = prepare_with(openai, "", "  direct-fixture-key \n", |_| {
            panic!("a typed key must not read the environment")
        })
        .unwrap();
        assert_eq!(pending.base_url, openai.base_url);
        assert!(
            matches!(&pending.secret, Some(Secret::Key(key)) if key == "direct-fixture-key"),
            "typed keys are trimmed and kept in memory only"
        );
        assert!(
            prepare_with(openai, "", &"k".repeat(4096), |_| unreachable!()).is_ok(),
            "a key up to the key file limit is accepted"
        );

        let pending = prepare_with(
            custom,
            " https://proxy.example/api/v1/ ",
            "$MY_KEY",
            |name| {
                assert_eq!(name, "MY_KEY");
                Ok("env-fixture-key".into())
            },
        )
        .unwrap();
        assert_eq!(pending.base_url, "https://proxy.example/api/v1");
        assert!(
            matches!(&pending.secret, Some(Secret::Reference(Credential::Env(name))) if name == "MY_KEY")
        );

        let pending = prepare_with(
            custom,
            "http://127.0.0.1:11434",
            "loopback-fixture-key\r\n",
            |_| unreachable!("a typed key must not read the environment"),
        )
        .unwrap();
        assert!(
            matches!(&pending.secret, Some(Secret::Key(key)) if key == "loopback-fixture-key"),
            "loopback endpoints accept keys and input is trimmed"
        );

        let long = "k".repeat(4097);
        for input in [
            "$",
            "$1BAD",
            "$BAD-NAME",
            "$BAD=secret-fixture",
            "bad\r\nsecret-fixture",
            "\0",
            long.as_str(),
        ] {
            let error = prepare_with(openai, "", input, |_| Ok("env-fixture-key".into()))
                .err()
                .unwrap()
                .to_string();
            assert!(
                !error.contains("secret-fixture") && !error.contains("env-fixture-key"),
                "{error}"
            );
        }
        assert_eq!(
            prepare_with(openai, "", "$MY_KEY", |_| Err("unavailable".into()))
                .err()
                .unwrap()
                .to_string(),
            "unavailable"
        );
        let error = prepare_with(
            openai,
            "",
            "$MY_KEY",
            |_| Ok("env\r\nsecret-fixture".into()),
        )
        .err()
        .unwrap()
        .to_string();
        assert!(!error.contains("secret-fixture"), "{error}");

        for (provider, base, input) in [
            (openai, "http://evil.example/v1", "direct-fixture-key"),
            (custom, "", "direct-fixture-key"),
            (custom, "   ", ""),
            (custom, "not a url secret-fixture", ""),
            (custom, "file:///secret-fixture", ""),
            (openai, "https://user:secret-fixture@api.openai.com/v1", ""),
            (openai, "https://api.openai.com/v1?secret-fixture", ""),
        ] {
            let error = prepare_with(provider, base, input, |_| {
                panic!("must not read the environment")
            })
            .err()
            .unwrap()
            .to_string();
            assert!(
                !error.contains("secret-fixture") && !error.contains("direct-fixture-key"),
                "{error}"
            );
        }
        assert_eq!(
            prepare_with(custom, "", "", |_| unreachable!())
                .err()
                .unwrap()
                .to_string(),
            "endpoint address is required for this provider"
        );
        assert_eq!(
            prepare_with(
                openai,
                "http://evil.example/v1",
                "direct-fixture-key",
                |_| unreachable!()
            )
            .err()
            .unwrap()
            .to_string(),
            "authenticated remote model endpoints require HTTPS"
        );
    }

    #[test]
    fn base_addresses_lose_a_copied_endpoint_path() {
        let custom = provider("custom");
        for (typed, kept) in [
            (
                "https://proxy.example/v1/chat/completions/",
                "https://proxy.example/v1",
            ),
            ("https://proxy.example/models", "https://proxy.example"),
            ("https://proxy.example/responses", "https://proxy.example"),
            (
                "https://proxy.example/api/v3/",
                "https://proxy.example/api/v3",
            ),
        ] {
            assert_eq!(normalize_base(custom, typed).unwrap(), kept, "{typed}");
            assert_eq!(
                prepare_with(custom, typed, "", |_| unreachable!())
                    .unwrap()
                    .base_url,
                kept,
                "a profile keeps the clean base: {typed}"
            );
        }
    }

    #[tokio::test]
    async fn listing_keeps_the_v1_base_discovery_adopted() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            for (status, body) in [
                ("404 Not Found", ""),
                ("200 OK", r#"{"data":[{"id":"a-model"}]}"#),
            ] {
                let (mut socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                    .unwrap();
                let mut head = Vec::new();
                let mut byte = [0];
                while !head.ends_with(b"\r\n\r\n") {
                    socket.read_exact(&mut byte).unwrap();
                    head.push(byte[0]);
                }
                write!(
                    socket,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        let mut pending = prepare_with(
            provider("custom"),
            &origin,
            "typed-fixture-key",
            |_| unreachable!(),
        )
        .unwrap();
        assert_eq!(pending.base_url(), origin);
        assert_eq!(pending.list().await.unwrap(), ["a-model"]);
        assert_eq!(
            pending.base_url(),
            format!("{origin}/v1"),
            "the base discovery adopted is the base the profile saves"
        );
        handle.join().unwrap();
    }

    #[test]
    fn detail_shows_host_and_port_without_the_path() {
        assert_eq!(host("https://api.openai.com/v1"), "api.openai.com");
        assert_eq!(
            host("https://ark.cn-beijing.volces.com/api/v3"),
            "ark.cn-beijing.volces.com"
        );
        assert_eq!(host("http://127.0.0.1:11434/v1"), "127.0.0.1:11434");
        assert_eq!(host("http://[::1]:11434/v1"), "[::1]:11434");
        assert_eq!(host("http://localhost:80/v1"), "localhost");
        assert_eq!(host("not a url"), "not a url");
    }

    #[test]
    fn configuration_round_trips_and_edits_preserve_other_profiles() {
        let empty = parse(json!({"profiles":{}})).unwrap();
        assert_eq!(empty.to_value(), json!({"profiles":{}}), "no null default");
        let config = parse(json!({"default":"alpha", "profiles":{
            "alpha":{"base_url":"https://example.org/v1", "model":"a", "key_env":"A_KEY", "api":"chat"},
            "local":{"base_url":"http://127.0.0.1:11434/v1", "model":"b", "key_file":"/run/secrets/k", "no_proxy":true,"api":"responses"},
            "plain":{"base_url":"https://other.org/v1", "model":"c"}
        }}))
        .unwrap();
        let mut edited = parse(config.to_value()).unwrap();
        assert_eq!(edited.to_value(), config.to_value());
        assert_eq!(edited.fresh_name("openai"), "openai");
        assert_eq!(edited.fresh_name("alpha"), "alpha-2");
        edited.profiles.insert(
            "alpha-2".into(),
            Profile {
                api: None,
                base_url: "https://example.org/v1".into(),
                model: "a".into(),
                credential: None,
                no_proxy: false,
                effort: None,
                model_efforts: BTreeMap::new(),
                fallback: Vec::new(),
                role_fallbacks: BTreeMap::new(),
                env: BTreeMap::new(),
                tmpdir: None,
                options: Options::default(),
            },
        );
        assert_eq!(edited.fresh_name("alpha"), "alpha-3");
        assert_eq!(
            edited.set_default("missing").unwrap_err().to_string(),
            "profile not found"
        );
        assert_eq!(
            edited.remove("missing").unwrap_err().to_string(),
            "profile not found"
        );
        assert_eq!(edited.default.as_deref(), Some("alpha"));
        edited.set_default("local").unwrap();
        assert_eq!(edited.default.as_deref(), Some("local"));
        edited.remove("plain").unwrap();
        assert_eq!(
            edited.default.as_deref(),
            Some("local"),
            "other default kept"
        );
        let mut round = parse(edited.to_value()).unwrap();
        assert_eq!(round.to_value(), edited.to_value());
        assert_eq!(round.profiles.len(), 3);
        assert_eq!(round.profiles["local"].api, Some(Api::Responses));
        assert_eq!(round.profiles["alpha"].api, Some(Api::Chat));
        assert_eq!(round.profiles["alpha-2"].api, None);
        assert!(matches!(
            round.profiles["alpha"].credential,
            Some(Credential::Env(ref name)) if name == "A_KEY"
        ));
        assert!(round.profiles["alpha-2"].credential.is_none());
        assert!(!round.profiles["alpha-2"].no_proxy);
        assert!(matches!(
            round.profiles["local"].credential,
            Some(Credential::File(ref path)) if path == "/run/secrets/k"
        ));
        assert!(round.profiles["local"].no_proxy);
        assert!(!round.profiles["alpha"].no_proxy);
        round.remove("local").unwrap();
        assert_eq!(round.default, None, "removing the default clears it");
        assert_eq!(round.profiles.len(), 2);
    }

    #[test]
    fn fallback_round_trips_and_resolves_beside_the_main_model() {
        let config = parse(json!({"profiles":{
            "main":{"base_url":"https://example.org/v1", "model":"a", "fallback":["b", "other/c"]},
            "other":{"base_url":"https://other.org/v1", "model":"c"}
        }}))
        .unwrap();
        assert_eq!(config.profiles["main"].fallback, ["b", "other/c"]);
        let round = parse(config.to_value()).unwrap();
        assert_eq!(round.to_value(), config.to_value());
        assert!(
            round.to_value()["profiles"]["other"].get("fallback").is_none(),
            "an empty list is not written"
        );
        let fallbacks = config.fallbacks("main").unwrap();
        assert_eq!(
            fallbacks.iter().map(|model| model.name.as_str()).collect::<Vec<_>>(),
            ["b", "other/c"]
        );
        assert!(fallbacks
            .iter()
            .all(|model| model.profile.as_deref() == Some("main")));
        assert!(config.fallbacks("missing").unwrap().is_empty());

        // A bare id stays beside the main model; a profile name or `<profile>/<model_id>`
        // is a spec for another profile.
        let primary = config.resolve("main", credential).unwrap();
        let beside = config
            .fallback_beside(&primary, "d", || unreachable!("a profile has an endpoint"))
            .unwrap()
            .unwrap();
        assert_eq!(beside.name, "d");
        assert_eq!(beside.profile.as_deref(), Some("main"));
        for spec in ["other", "other/c"] {
            assert!(
                config
                    .fallback_beside(&primary, spec, || unreachable!("left to resolve_spec"))
                    .is_none(),
                "{spec}"
            );
        }
        let plain = Model::new("https://example.org/v1", None, "a").unwrap();
        let beside = config
            .fallback_beside(&plain, "b", || Model::new("https://example.org/v1", None, "b"))
            .unwrap()
            .unwrap();
        assert_eq!(beside.name, "b");
        assert!(beside.profile.is_none());

        for bad in [
            json!("b"),
            json!(1),
            json!(null),
            json!([""]),
            json!([" "]),
            json!([1]),
            json!(["b\u{1b}"]),
        ] {
            let error = parse(json!({"profiles":{"main":{
                "base_url":"https://example.org/v1", "model":"a", "fallback": bad
            }}}))
            .err()
            .unwrap()
            .to_string();
            assert_eq!(
                error,
                "profile fallback must be a list of model names",
                "{bad}"
            );
        }
    }

    #[test]
    fn tri48_fallback_beside_without_primary_profile_resolves_aliases() {
        let config = parse(json!({"profiles":{
            "other":{"base_url":"https://other.org/v1", "model":"c"}
        }}))
        .unwrap();
        let plain = Model::new("https://example.org/v1", None, "a").unwrap();
        for spec in ["other", "other/c"] {
            assert!(
                config
                    .fallback_beside(&plain, spec, || unreachable!("left to resolve_spec"))
                    .is_none(),
                "{spec}"
            );
        }
        let beside = config
            .fallback_beside(&plain, "b", || Model::new("https://example.org/v1", None, "b"))
            .unwrap()
            .unwrap();
        assert_eq!(beside.name, "b");
        assert!(beside.profile.is_none());
    }

    #[test]
    fn effort_round_trips_at_both_levels_and_is_omitted_when_absent() {
        let bare =
            parse(json!({"profiles":{"local":{"base_url":"http://127.0.0.1/v1", "model":"test"}}}))
                .unwrap();
        assert_eq!(
            bare.to_value(),
            json!({"profiles":{"local":{"base_url":"http://127.0.0.1/v1", "model":"test"}}}),
            "no null effort"
        );
        assert!(bare.effort.is_none() && bare.profiles["local"].effort.is_none());
        let config = parse(json!({"effort":"low", "profiles":{
            "local":{"base_url":"http://127.0.0.1/v1", "model":"test", "effort":"max"},
            "other":{"base_url":"http://127.0.0.1/v1", "model":"test"}
        }}))
        .unwrap();
        assert_eq!(config.effort, Some(Effort::Low));
        assert_eq!(config.profiles["local"].effort, Some(Effort::Max));
        assert!(config.profiles["other"].effort.is_none());
        let round = parse(config.to_value()).unwrap();
        assert_eq!(round.to_value(), config.to_value());
        assert_eq!(round.to_value()["effort"], "low");
        assert_eq!(round.to_value()["profiles"]["local"]["effort"], "max");
        assert!(
            round.to_value()["profiles"]["other"]
                .get("effort")
                .is_none()
        );
        for name in ["none", "low", "medium", "high", "max"] {
            let config = parse(json!({"effort": name, "profiles":{
                "local":{"base_url":"http://127.0.0.1/v1", "model":"test", "effort": name}
            }}))
            .unwrap();
            assert_eq!(config.to_value()["effort"], name);
            assert_eq!(config.to_value()["profiles"]["local"]["effort"], name);
        }
        for bad in [
            json!("extreme"),
            json!("HIGH"),
            json!(""),
            json!(null),
            json!(1),
            json!(["high"]),
            json!("secret-fixture"),
        ] {
            for (field, document) in [
                ("effort", json!({"effort": bad, "profiles":{}})),
                (
                    "profile effort",
                    json!({"profiles":{"local":{
                        "base_url":"http://127.0.0.1/v1", "model":"test", "effort": bad
                    }}}),
                ),
            ] {
                assert_eq!(
                    parse(document).err().unwrap().to_string(),
                    format!("{field} must be none, minimal, low, medium, high, xhigh or max"),
                    "{bad}"
                );
            }
        }
        assert!(
            parse(json!({"efforts":"high", "profiles":{}})).is_err(),
            "the schema stays strict"
        );
        assert!(
            parse(json!({"profiles":{"local":{
                "base_url":"http://127.0.0.1/v1", "model":"test", "efforts":"high"
            }}}))
            .is_err()
        );
    }

    #[test]
    fn model_families_are_matched_case_insensitively() {
        for (name, reasoning, responses) in [
            ("gpt-5", true, true),
            ("GPT-5-Mini", true, true),
            ("openai/gpt-5.1", true, true),
            ("gpt-6", true, true),
            ("o3-mini", true, true),
            ("o4-mini", true, true),
            ("codex-mini-latest", true, true),
            ("o1-preview", true, false),
            ("DeepSeek-R1", true, false),
            ("QwQ-32B", true, false),
            ("kimi-k2-thinking", true, false),
            ("alpha", false, false),
            ("slash-test", false, false),
            ("fixture", false, false),
            ("test", false, false),
            ("gpt-4o", false, false),
            ("llama3", false, false),
        ] {
            assert_eq!(reasoning_model(name), reasoning, "{name}");
            assert_eq!(wire::responses_family(name), responses, "{name}");
        }
    }

    #[test]
    fn resolve_takes_the_profile_effort_then_the_preference_then_the_model() {
        let effort = |preference: Option<&str>, model: &str, profile: Option<&str>| {
            let mut document = json!({"profiles":{"local":{
                "base_url":"http://127.0.0.1/v1", "model":model
            }}});
            if let Some(effort) = preference {
                document["effort"] = json!(effort);
            }
            if let Some(effort) = profile {
                document["profiles"]["local"]["effort"] = json!(effort);
            }
            parse(document)
                .unwrap()
                .resolve("local", |_| unreachable!("no credential to read"))
                .unwrap()
                .effort
        };
        for model in [
            "gpt-5",
            "GPT-5-Mini",
            "openai/gpt-5.1",
            "gpt-6",
            "o1-preview",
            "o3-mini",
            "o4-mini",
            "codex-mini-latest",
            "DeepSeek-R1",
            "QwQ-32B",
            "kimi-k2-thinking",
        ] {
            assert_eq!(effort(None, model, None), Effort::High, "{model}");
        }
        for model in ["alpha", "slash-test", "fixture", "test", "gpt-4o", "llama3"] {
            assert_eq!(effort(None, model, None), Effort::None, "{model}");
        }
        assert_eq!(
            effort(Some("low"), "gpt-5", None),
            Effort::Low,
            "the preference beats the model"
        );
        assert_eq!(effort(Some("low"), "alpha", None), Effort::Low);
        assert_eq!(effort(None, "gpt-5", Some("max")), Effort::Max);
        assert_eq!(
            effort(Some("low"), "gpt-5", Some("max")),
            Effort::Max,
            "the profile beats the preference"
        );
        assert_eq!(
            effort(Some("low"), "gpt-5", Some("none")),
            Effort::None,
            "a saved none is kept"
        );
        assert_eq!(
            effort(Some("none"), "gpt-5", None),
            Effort::None,
            "a saved none is kept over the model"
        );
    }

    #[test]
    fn public_api_child() {
        let Ok(case) = std::env::var("LYON_PROFILES_TEST_CASE") else {
            return;
        };
        match case.as_str() {
            "missing" => {
                assert!(names().unwrap().is_empty());
                assert!(default_name().unwrap().is_none());
                assert!(resolve("local").is_err());
            }
            "configured" => {
                assert_eq!(names().unwrap(), ["alpha", "local"]);
                assert_eq!(default_name().unwrap().as_deref(), Some("local"));
                assert!(resolve("alpha").is_ok());
                assert!(resolve("local").is_ok());
            }
            "missing_key" => {
                assert_eq!(names().unwrap(), ["alpha", "local"]);
                assert!(resolve("local").is_err());
            }
            "key_file_ready" => {
                assert_eq!(
                    availability().unwrap(),
                    [("alpha", true), ("local", true)]
                        .map(|(name, ready)| (name.to_owned(), ready))
                );
                assert!(resolve("local").is_ok());
            }
            "key_file_exposed" => {
                assert_eq!(
                    availability().unwrap(),
                    [("alpha", true), ("local", false)]
                        .map(|(name, ready)| (name.to_owned(), ready))
                );
                let error = resolve("local").err().unwrap().to_string();
                assert!(!error.contains("fixture-not-a-real-key"));
            }
            "invalid" => {
                assert!(names().is_err());
                assert!(
                    preference().is_none(),
                    "an unreadable preference must not fail startup"
                );
            }
            _ => panic!("unknown case"),
        }
    }

    fn endpoint() -> (
        std::net::SocketAddr,
        std::sync::mpsc::Receiver<(String, Value)>,
    ) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let mut headers = Vec::new();
            let mut byte = [0];
            while !headers.ends_with(b"\r\n\r\n") {
                socket.read_exact(&mut byte).unwrap();
                headers.push(byte[0]);
            }
            let headers = String::from_utf8(headers).unwrap();
            let length: usize = headers
                .lines()
                .find_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    key.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse().unwrap())
                })
                .unwrap();
            let mut body = vec![0; length];
            socket.read_exact(&mut body).unwrap();
            let response = r#"{"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"ok"}}]}"#;
            write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}", response.len()).unwrap();
            tx.send((headers, serde_json::from_slice(&body).unwrap()))
                .unwrap();
        });
        (address, rx)
    }

    #[tokio::test]
    async fn resolved_profile_sends_bound_credentials_and_model_to_its_endpoint() {
        let file = key_file(
            &key_dir("bound").join("key"),
            b"bound-fixture-credential\r\n",
            0o600,
        );
        for (field, value) in [("key_env", json!("BOUND_KEY")), ("key_file", json!(file))] {
            let (address, captured) = endpoint();
            let config = parse(json!({"profiles":{"bound":{
                "base_url":format!("http://{address}/custom/v1"),
                "model":"bound-model",
                field: value
            }}}))
            .unwrap();
            let model = config
                .resolve("bound", |name| {
                    assert_eq!(name, "BOUND_KEY");
                    Ok("bound-fixture-credential".into())
                })
                .unwrap();
            let (tx, mut rx) = tokio::sync::mpsc::channel(1);
            assert_eq!(
                model.complete(&[], &[], &tx).await.unwrap()["content"],
                "ok"
            );
            assert_eq!(
                rx.recv().await.unwrap(),
                crate::progress::Event::Delta("ok".into())
            );
            let (headers, body) = captured.recv().unwrap();
            assert!(headers.starts_with("POST /custom/v1/chat/completions HTTP/1.1"));
            assert!(
                headers
                    .to_ascii_lowercase()
                    .contains("authorization: bearer bound-fixture-credential\r\n")
            );
            assert_eq!(body["model"], "bound-model");
        }
        std::fs::remove_dir_all(file.parent().unwrap()).unwrap();
    }

    #[test]
    fn public_api_uses_dedicated_read_only_config_and_live_env() {
        let root = std::env::temp_dir().join(format!("lyon-profiles-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let config = |case: &str| {
            let local = if case.starts_with("key_file") {
                json!({"base_url":"http://127.0.0.1/v1", "model":"test", "key_file":"~/lyon-profile-key"})
            } else {
                json!({"base_url":"http://127.0.0.1/v1", "model":"test", "key_env":"LYON_PROFILE_FIXTURE_KEY"})
            };
            json!({"default":"local", "profiles":{
                "local": local,
                "alpha":{"base_url":"https://example.org/v1", "model":"test", "no_proxy":true}
            }})
            .to_string()
        };
        for (case, use_xdg) in [
            ("missing", true),
            ("configured", true),
            ("configured", false),
            ("missing_key", true),
            ("key_file_ready", true),
            ("key_file_exposed", false),
            ("invalid", true),
        ] {
            let home = root.join(format!("{case}-{use_xdg}"));
            let xdg = home.join("xdg");
            let config_root = if use_xdg {
                xdg.clone()
            } else {
                home.join(".config")
            };
            let dir = config_root.join("lyon-rust");
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("profiles.json");
            if case == "invalid" {
                std::fs::write(&path, "invalid secret-fixture").unwrap();
            } else if case != "missing" {
                std::fs::write(&path, config(case)).unwrap();
            }
            if case.starts_with("key_file") {
                key_file(
                    &home.join("lyon-profile-key"),
                    b"fixture-not-a-real-key\n",
                    if case == "key_file_ready" {
                        0o600
                    } else {
                        0o644
                    },
                );
            }
            let before = std::fs::read(&path).ok();
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "profiles::tests::public_api_child",
                    "--nocapture",
                ])
                .env("HOME", &home)
                .env(
                    "XDG_CONFIG_HOME",
                    if use_xdg {
                        xdg.as_os_str()
                    } else {
                        std::ffi::OsStr::new("")
                    },
                )
                .env("LYON_PROFILES_TEST_CASE", case)
                .env_remove("LYON_PROFILE_FIXTURE_KEY");
            if case == "configured" {
                command.env("LYON_PROFILE_FIXTURE_KEY", "fixture-not-a-real-key");
            }
            let output = command.output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stdout)
            );
            assert_eq!(std::fs::read(&path).ok(), before);
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn no_proxy_child() {
        if std::env::var_os("LYON_PROFILES_NO_PROXY").is_none() {
            return;
        }
        let (direct, _direct_request) = endpoint();
        let (listing, requests) = model_server(1);
        const DIRECT_PROVIDER: Provider = Provider {
            id: "direct-gateway",
            label: "Direct Gateway",
            base_url: "https://gateway.example.com/v1",
            no_proxy: true,
            api: None,
            key_env: &[],
        };
        let mut pending = prepare(
            &DIRECT_PROVIDER,
            &format!("http://{listing}/v1"),
            "fixture-token",
        )
        .unwrap();
        assert_eq!(pending.list().await.unwrap(), ["a-model", "b-model"]);
        assert!(captured(&requests).0.starts_with("GET /v1/models "));
        let (local, requests) = model_server(2);
        let base = format!("http://{local}/v1");
        prepare(provider("custom"), &base, "local-secret")
            .unwrap()
            .list()
            .await
            .unwrap();
        assert!(captured(&requests).0.starts_with("GET /v1/models "));
        let local = Model::new(&base, Some("local-secret".into()), "test").unwrap();
        chat(&local).await;
        assert!(
            captured(&requests)
                .0
                .starts_with("POST /v1/chat/completions ")
        );
        let (proxied, _proxied_request) = endpoint();
        let dir = PathBuf::from(std::env::var_os("XDG_CONFIG_HOME").unwrap()).join("lyon-rust");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("profiles.json"),
            json!({"profiles":{
                "direct":{"base_url":format!("http://{direct}/v1"), "model":"test", "no_proxy":true},
                "proxied":{"base_url":format!("http://{proxied}/v1"), "model":"test"}
            }})
            .to_string(),
        )
        .unwrap();
        for (name, ready) in [("direct", true), ("proxied", false)] {
            let (tx, _rx) = tokio::sync::mpsc::channel(4);
            let result = resolve(name).unwrap().complete(&[], &[], &tx).await;
            assert_eq!(result.is_ok(), ready, "{name}");
        }
    }

    #[test]
    fn no_proxy_profile_connects_directly_despite_proxy_environment() {
        use std::io::{Read, Write};
        let proxy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = proxy.local_addr().unwrap();
        let (tx, contacted) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let (mut socket, _) = proxy.accept().unwrap();
            let mut head = [0u8; 4];
            if socket.read_exact(&mut head).is_ok() {
                let _ = tx.send(());
            }
            let _ = socket.write_all(
                b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        });
        let home = key_dir("proxy").join("home");
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "profiles::tests::no_proxy_child", "--nocapture"])
            .env("LYON_PROFILES_NO_PROXY", "1")
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join("xdg"))
            .env("http_proxy", format!("http://{address}"))
            .env_remove("HTTP_PROXY")
            .env_remove("HTTPS_PROXY")
            .env_remove("https_proxy")
            .env_remove("ALL_PROXY")
            .env_remove("all_proxy")
            .env_remove("NO_PROXY")
            .env_remove("no_proxy");
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(contacted.try_recv().is_ok());
        drop(std::net::TcpStream::connect(address));
        handle.join().unwrap();
        std::fs::remove_dir_all(home.parent().unwrap()).unwrap();
    }

    fn model_server(
        requests: usize,
    ) -> (
        std::net::SocketAddr,
        std::sync::mpsc::Receiver<(String, Value)>,
    ) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for turn in 0..requests {
                let Ok((mut socket, _)) = listener.accept() else {
                    break;
                };
                socket
                    .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                    .unwrap();
                let mut head = Vec::new();
                let mut byte = [0];
                while !head.ends_with(b"\r\n\r\n") {
                    socket.read_exact(&mut byte).unwrap();
                    head.push(byte[0]);
                }
                let head = String::from_utf8(head).unwrap();
                let length: usize = head
                    .lines()
                    .find_map(|line| {
                        let (key, value) = line.split_once(':')?;
                        key.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse().unwrap())
                    })
                    .unwrap_or(0);
                let mut body = vec![0; length];
                socket.read_exact(&mut body).unwrap();
                let body = if length == 0 {
                    Value::Null
                } else {
                    serde_json::from_slice(&body).unwrap()
                };
                let responses = head.starts_with("POST /v1/responses ");
                let response = if responses && turn == 0 {
                    concat!(
                        "data: {\"type\":\"response.output_item.added\",\"output_index\":1,\"item\":{\"type\":\"function_call\",\"id\":\"fc_1\",\"call_id\":\"call_1\",\"name\":\"lookup\",\"arguments\":\"\"}}\n\n",
                        "data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":1,\"delta\":\"{\"}\n\n",
                        "data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":1,\"delta\":\"}\"}\n\n",
                        "data: {\"type\":\"response.function_call_arguments.done\",\"output_index\":1,\"arguments\":\"{}\"}\n\n",
                        "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[{\"type\":\"reasoning\"},{\"type\":\"function_call\",\"call_id\":\"call_1\",\"name\":\"lookup\",\"arguments\":\"{}\"}],\"usage\":{\"input_tokens\":5,\"output_tokens\":2}}}\n\n"
                    )
                } else if responses {
                    "event: response.output_text.delta\ndata: {\"delta\":\"ok\"}\n\nevent: response.completed\ndata: {\"response\":{\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok\"}]}]}}\n\n"
                } else if head.starts_with("GET ") {
                    r#"{"object":"list","data":[{"id":"b-model"},{"id":"a-model"},{"id":"a-model"}]}"#
                } else {
                    r#"{"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"ok"}}]}"#
                };
                let mime = if responses {
                    "text/event-stream"
                } else {
                    "application/json"
                };
                let status = if head.starts_with("GET /models ") { "404 Not Found" } else { "200 OK" };
                write!(socket, "HTTP/1.1 {status}\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}", response.len()).unwrap();
                tx.send((head, body)).unwrap();
            }
        });
        (address, rx)
    }

    fn captured(rx: &std::sync::mpsc::Receiver<(String, Value)>) -> (String, Value) {
        rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap()
    }

    #[tokio::test]
    async fn responses_profile_replays_images_and_tool_results_across_turns() {
        let (address, requests) = model_server(3);
        let config = parse(json!({"default":"test","profiles":{"test":{
            "api":"responses","base_url":format!("http://{address}/v1/responses"),
            "no_proxy":true,"key_env":"TEST_KEY","model":"test-model"
        }}}))
        .unwrap();
        let mut model = config
            .resolve("test", |_| Ok("fixture-key".into()))
            .unwrap();
        model.effort = crate::Effort::High;
        model.project = "project prompt".into();
        let tools = [
            json!({"type":"function","function":{"name":"lookup","description":"Look up","parameters":{"type":"object"}}}),
        ];
        let mut history = vec![
            json!({"role":"user","content":[{"type":"text","text":"look"},
            {"type":"image_url","image_url":{"url":"data:image/png;base64,AA==","detail":"low"}}]}),
        ];
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let (mut call, usage) = model
            .complete_with_usage(&history, &tools, &tx)
            .await
            .unwrap();
        assert_eq!((usage.prompt, usage.completion, usage.total()), (5, 2, 7));
        assert_eq!(
            call["tool_calls"],
            json!([{"type":"function","id":"call_1","function":{"name":"lookup","arguments":"{}"}}])
        );
        let (head, first) = captured(&requests);
        assert!(head.starts_with("POST /v1/responses HTTP/1.1"));
        assert!(
            head.to_lowercase()
                .contains("authorization: bearer fixture-key")
        );
        assert_eq!(first["model"], "test-model");
        assert_eq!(first["stream"], true);
        assert_eq!(first["reasoning"], json!({"effort":"high","summary":"auto"}));
        assert!(first.get("messages").is_none() && first.get("reasoning_effort").is_none());
        assert_eq!(
            first["tools"],
            json!([{"type":"function","name":"lookup","description":"Look up","parameters":{"type":"object"},"strict":false}])
        );
        assert_eq!(first["instructions"], "project prompt");
        assert_eq!(
            first["input"],
            json!([{"role":"user","content":[
            {"type":"input_text","text":"look"},{"type":"input_image","image_url":"data:image/png;base64,AA==","detail":"low"}]}])
        );
        call["lyon_elapsed_ms"] = json!(30);
        history.push(call);
        history.push(json!({"role":"tool","tool_call_id":"call_1","content":"result"}));
        let answer = model.complete(&history, &tools, &tx).await.unwrap();
        assert_eq!(answer, json!({"role":"assistant","content":"ok"}));
        assert_eq!(
            rx.try_recv().unwrap(),
            crate::progress::Event::Delta("ok".into())
        );
        let (_, second) = captured(&requests);
        assert_eq!(
            second["input"][1],
            json!({"type":"function_call","call_id":"call_1","name":"lookup","arguments":"{}"})
        );
        assert_eq!(
            second["input"][2],
            json!({"type":"function_call_output","call_id":"call_1","output":"result"})
        );
        history.push(answer);
        history.push(json!({"role":"user","content":"again"}));
        model.effort = crate::Effort::None;
        model.clone().complete(&history, &[], &tx).await.unwrap();
        let (_, third) = captured(&requests);
        assert_eq!(third["input"][3], history[3]);
        assert_eq!(third["input"][4], history[4]);
        assert!(!third.to_string().contains("lyon_elapsed_ms"));
        assert!(third.get("tools").is_none() && third.get("reasoning").is_none());
    }

    async fn chat(model: &Model) -> Value {
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        model.complete(&[], &[], &tx).await.unwrap()
    }

    async fn bearer(model: &Model, rx: &std::sync::mpsc::Receiver<(String, Value)>) -> String {
        assert_eq!(chat(model).await["content"], "ok");
        let (head, _) = captured(rx);
        head.to_ascii_lowercase()
            .lines()
            .find_map(|line| line.strip_prefix("authorization: "))
            .unwrap_or_default()
            .to_owned()
    }

    #[tokio::test]
    async fn interactive_child() {
        let Ok(case) = std::env::var("LYON_PROFILES_INTERACTIVE") else {
            return;
        };
        let root = PathBuf::from(std::env::var_os("XDG_CONFIG_HOME").unwrap()).join("lyon-rust");
        let config = root.join("profiles.json");
        let contents =
            || -> Value { serde_json::from_slice(&std::fs::read(&config).unwrap()).unwrap() };
        let openai = provider("openai");
        let custom = provider("custom");
        match case.as_str() {
            "round46_native" => {
                let (address, requests) = model_server(1);
                let base = format!("http://{address}/v1");
                let mut pending = prepare_native(provider("custom-native"), &base, "fixture-key46", Api::Anthropic, Options::default()).unwrap();
                pending.list().await.unwrap();
                let (head, _) = captured(&requests);
                assert!(head.starts_with("GET /v1/models"));
                assert!(!config.exists());
                pending.save("a-model").unwrap();
                let saved = load().unwrap();
                assert!(can_reuse(provider("custom-native"), &base, Api::Anthropic));
                assert!(!can_reuse(provider("custom-native"), &base, Api::Gemini));
                let repeated = prepare_native(provider("custom-native"), &base, "", Api::Anthropic, Options::default()).unwrap();
                assert!(matches!(repeated.secret, Some(Secret::Reference(Credential::File(_)))));
                let key = saved.profiles["custom-native"].cache_key().unwrap();
                assert!(key.starts_with("native-"));
                let cache = load_model_cache();
                assert_eq!(cache.len(), 1);
                assert!(cache[&key].models.iter().any(|s| s == "b-model"));
                assert!(!std::fs::read_to_string(model_cache_path().unwrap()).unwrap().contains("fixture-key46"));
                assert!(requests.try_recv().is_err());
                for (id, api) in [("gemini", Api::Gemini), ("ollama", Api::Ollama), ("anthropic", Api::Anthropic)] {
                    let mut pending = prepare_native(provider(id), &base, "test-key46", api, Options::default()).unwrap();
                    pending.discovered = vec![format!("{id}-model")];
                    pending.save("selected").unwrap();
                    let key = load().unwrap().profiles[id].cache_key().unwrap();
                    assert_eq!(load_model_cache()[&key].models, [format!("{id}-model")]);
                }
            }
            "refresh_v1" => {
                let (address, requests) = model_server(4);
                let live = prepare(custom, &format!("http://{address}"), "fixture-token")
                    .unwrap().save("initial").unwrap();
                let before = contents();
                assert_eq!(refresh_cached_models().await.unwrap(), (1, 2));
                assert!(captured(&requests).0.starts_with("GET /models "));
                assert!(captured(&requests).0.starts_with("GET /v1/models "));
                for model in [live, resolve_spec("a-model", None).unwrap()] {
                    chat(&model).await;
                    assert!(captured(&requests).0.starts_with("POST /v1/chat/completions "));
                }
                assert_eq!(contents(), before);
            }
            "direct" => {
                let (address, requests) = model_server(2);
                let mut pending = prepare(
                    openai,
                    &format!("http://{address}/v1/"),
                    "  direct-fixture-key \n",
                )
                .unwrap();
                assert_eq!(pending.list().await.unwrap(), ["a-model", "b-model"]);
                let (head, body) = captured(&requests);
                assert!(head.starts_with("GET /v1/models HTTP/1.1"));
                assert!(
                    head.to_ascii_lowercase()
                        .contains("authorization: bearer direct-fixture-key\r\n")
                );
                assert!(body.is_null(), "listing sends no body");
                assert!(!root.exists(), "nothing is written before save");

                let model = pending.save(" a-model ").unwrap();
                assert_eq!(model.profile.as_deref(), Some("openai"));
                assert_eq!(bearer(&model, &requests).await, "bearer direct-fixture-key");
                let value = contents();
                assert_eq!(value["default"], "openai", "first profile becomes default");
                assert_eq!(
                    value["profiles"]["openai"]["base_url"],
                    format!("http://{address}/v1")
                );
                assert_eq!(value["profiles"]["openai"]["model"], "a-model");
                assert!(value["profiles"]["openai"].get("no_proxy").is_none());
                let key = value["profiles"]["openai"]["key_file"].as_str().unwrap();
                assert!(
                    key.starts_with(root.join("keys").to_str().unwrap()),
                    "{key}"
                );
                assert_eq!(std::fs::read(key).unwrap(), b"direct-fixture-key");
                // Only Unix has mode bits to keep private.
                #[cfg(unix)]
                {
                    let mode =
                        |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
                    assert_eq!(mode(Path::new(key)), 0o600);
                    assert_eq!(mode(&root.join("keys")), 0o700);
                    assert_eq!(mode(&root) & 0o077, 0o000, "config dir is private");
                }
                assert_eq!(default_name().unwrap().as_deref(), Some("openai"));
                assert_eq!(
                    choices().unwrap(),
                    [(
                        "openai".to_owned(),
                        format!("a-model · 127.0.0.1:{} · [默认] · ✓ 可连接", address.port())
                    )]
                );
                assert_eq!(availability().unwrap(), [("openai".to_owned(), true)]);
                assert_eq!(
                    resolve("openai").unwrap().profile.as_deref(),
                    Some("openai")
                );
            }
            "direct_no_proxy" => {
                const DIRECT_PROVIDER: Provider = Provider {
                    id: "direct-gateway",
                    label: "Direct Gateway",
                    base_url: "https://gateway.example.com/v1",
                    no_proxy: true,
                    api: None,
                    key_env: &[],
                };
                prepare(&DIRECT_PROVIDER, "", "direct-fixture-key")
                    .unwrap()
                    .save("ep-fixture")
                    .unwrap();
                let value = contents();
                assert_eq!(value["profiles"]["direct-gateway"]["no_proxy"], true);
                assert_eq!(
                    value["profiles"]["direct-gateway"]["base_url"],
                    "https://gateway.example.com/v1"
                );
                let key = value["profiles"]["direct-gateway"]["key_file"]
                    .as_str()
                    .unwrap();
                assert!(key.ends_with("/keys/direct-gateway.key"), "{key}");
                assert_eq!(std::fs::read(key).unwrap(), b"direct-fixture-key");
                assert_eq!(
                    resolve("direct-gateway").unwrap().profile.as_deref(),
                    Some("direct-gateway")
                );
            }
            "names" => {
                prepare(openai, "", "first-fixture-key")
                    .unwrap()
                    .save("m1")
                    .unwrap();
                prepare(openai, "", "second-fixture-key")
                    .unwrap()
                    .save("m2")
                    .unwrap();
                let third = prepare(openai, "https://other.example/v1", "")
                    .unwrap()
                    .save("m3")
                    .unwrap();
                assert_eq!(third.profile.as_deref(), Some("openai-3"));
                prepare(provider("deepseek"), "", "")
                    .unwrap()
                    .save("m4")
                    .unwrap();
                let value = contents();
                assert_eq!(value["default"], "openai", "default is not replaced");
                assert_eq!(
                    names().unwrap(),
                    ["deepseek", "openai", "openai-2", "openai-3"]
                );
                assert_eq!(
                    value["profiles"]["openai-3"],
                    json!({"base_url":"https://other.example/v1", "model":"m3"})
                );
                assert_eq!(
                    value["profiles"]["deepseek"],
                    json!({"base_url":"https://api.deepseek.com/v1", "model":"m4"})
                );
                assert_ne!(
                    value["profiles"]["openai"]["key_file"],
                    value["profiles"]["openai-2"]["key_file"],
                    "new credentials must not replace other profiles"
                );
                assert_eq!(
                    std::fs::read(value["profiles"]["openai"]["key_file"].as_str().unwrap())
                        .unwrap(),
                    b"first-fixture-key"
                );
            }
            "reuse" => {
                prepare(openai, "", "first-fixture-key")
                    .unwrap()
                    .save("m1")
                    .unwrap();
                assert!(can_reuse(openai, "https://api.openai.com/v1/", Api::Chat));
                assert!(!can_reuse(openai, "https://api.openai.com.example.org/v1", Api::Chat));
                let reused = prepare(openai, "https://api.openai.com/v1/", "")
                    .unwrap()
                    .save("m2")
                    .unwrap();
                assert_eq!(reused.profile.as_deref(), Some("openai-2"));
                prepare(provider("ollama-openai"), "", "")
                    .unwrap()
                    .save("m3")
                    .unwrap();
                let value = contents();
                assert_eq!(
                    value["profiles"]["openai"]["key_file"],
                    value["profiles"]["openai-2"]["key_file"],
                    "blank input reuses the saved key for the same base"
                );
                assert_eq!(
                    std::fs::read(value["profiles"]["openai"]["key_file"].as_str().unwrap())
                        .unwrap(),
                    b"first-fixture-key"
                );
                assert_eq!(
                    value["profiles"]["ollama-openai"],
                    json!({"base_url":"http://127.0.0.1:11434/v1", "model":"m3"}),
                    "no saved key means unauthenticated"
                );
            }
            "custom_isolation" => {
                let (a, captured_a) = model_server(2);
                let (b, captured_b) = model_server(1);
                prepare(custom, &format!("http://{a}/v1"), "key-for-a")
                    .unwrap()
                    .save("ma")
                    .unwrap();
                prepare(custom, &format!("http://{b}/v1"), "key-for-b")
                    .unwrap()
                    .save("mb")
                    .unwrap();
                prepare(custom, &format!("http://{a}/v1"), "")
                    .unwrap()
                    .save("mc")
                    .unwrap();
                let value = contents();
                let key = |name: &str| value["profiles"][name]["key_file"].as_str().unwrap();
                assert_ne!(key("custom"), key("custom-2"));
                assert_eq!(std::fs::read(key("custom")).unwrap(), b"key-for-a");
                assert_eq!(std::fs::read(key("custom-2")).unwrap(), b"key-for-b");
                assert_eq!(
                    value["profiles"]["custom-3"],
                    json!({"base_url":format!("http://{a}/v1"), "model":"mc", "key_file":key("custom")})
                );
                assert_eq!(
                    bearer(&resolve("custom").unwrap(), &captured_a).await,
                    "bearer key-for-a"
                );
                assert_eq!(
                    bearer(&resolve("custom-2").unwrap(), &captured_b).await,
                    "bearer key-for-b"
                );
                assert_eq!(
                    bearer(&resolve("custom-3").unwrap(), &captured_a).await,
                    "bearer key-for-a"
                );
            }
            "env" => {
                let (address, requests) = model_server(2);
                let mut pending = prepare(
                    custom,
                    &format!("http://{address}/v1"),
                    "$LYON_PROFILE_INTERACTIVE_KEY",
                )
                .unwrap();
                assert_eq!(pending.list().await.unwrap(), ["a-model", "b-model"]);
                let (head, _) = captured(&requests);
                assert!(
                    head.to_ascii_lowercase()
                        .contains("authorization: bearer env-fixture-key\r")
                );
                pending.save("a-model").unwrap();
                assert_eq!(
                    contents(),
                    json!({"default":"custom", "profiles":{"custom":{
                        "base_url":format!("http://{address}/v1"), "model":"a-model",
                        "key_env":"LYON_PROFILE_INTERACTIVE_KEY"
                    }}})
                );
                assert!(!root.join("keys").exists(), "$ENV never writes a key file");
                assert_eq!(availability().unwrap(), [("custom".to_owned(), true)]);
                assert_eq!(
                    bearer(&resolve("custom").unwrap(), &requests).await,
                    "bearer env-fixture-key"
                );
            }
            "env_missing" => {
                let error = prepare(
                    custom,
                    "http://127.0.0.1:1/v1",
                    "$LYON_PROFILE_INTERACTIVE_MISSING",
                )
                .err()
                .unwrap()
                .to_string();
                assert_eq!(
                    error,
                    "profile credential environment variable is unavailable"
                );
                assert!(!root.exists());
            }
            "choices" => {
                std::fs::create_dir_all(&root).unwrap();
                std::fs::write(
                    &config,
                    json!({"default":"alpha", "profiles":{
                        "alpha":{"base_url":"https://api.openai.com/v1", "model":"gpt-4o"},
                        "local":{"base_url":"http://127.0.0.1:11434/v1", "model":"llama3", "key_env":"LYON_PROFILE_INTERACTIVE_MISSING"}
                    }})
                    .to_string(),
                )
                .unwrap();
                assert_eq!(
                    choices().unwrap(),
                    [
                        (
                            "alpha".to_owned(),
                            "gpt-4o · api.openai.com · [默认] · ✓ 可连接".to_owned()
                        ),
                        (
                            "local".to_owned(),
                            "llama3 · 127.0.0.1:11434 · ✗ 不可用".to_owned()
                        )
                    ]
                );
                assert_eq!(
                    availability().unwrap(),
                    [("alpha".to_owned(), true), ("local".to_owned(), false)]
                );
            }
            "remove" => {
                let key = root.join("keys/openai.key");
                std::fs::create_dir_all(key.parent().unwrap()).unwrap();
                key_file(&key, b"kept-fixture-key", 0o600);
                let beta = json!({"base_url":"https://api.openai.com/v1", "model":"gpt-4o", "key_env":"LYON_PROFILE_INTERACTIVE_KEY", "no_proxy":true});
                let original = json!({"default":"alpha", "profiles":{
                    "alpha":{"base_url":"http://127.0.0.1:11434/v1", "model":"llama3", "key_file": key},
                    "beta": beta.clone()
                }});
                std::fs::write(&config, original.to_string()).unwrap();
                assert_eq!(
                    remove("missing").err().unwrap().to_string(),
                    "profile not found"
                );
                assert_eq!(
                    remove("../escape").err().unwrap().to_string(),
                    "invalid profile name"
                );
                assert_eq!(
                    set_default("missing").err().unwrap().to_string(),
                    "profile not found"
                );
                assert_eq!(
                    set_default("bad name").err().unwrap().to_string(),
                    "invalid profile name"
                );
                assert_eq!(
                    std::fs::read(&config).unwrap(),
                    original.to_string().as_bytes()
                );
                remove("alpha").unwrap();
                assert_eq!(contents(), json!({"profiles":{"beta": beta}}));
                assert_eq!(
                    default_name().unwrap(),
                    None,
                    "default cleared with its profile"
                );
                assert_eq!(
                    std::fs::read(&key).unwrap(),
                    b"kept-fixture-key",
                    "keys are preserved"
                );
                set_default("beta").unwrap();
                assert_eq!(contents()["default"], "beta");
                assert_eq!(resolve("beta").unwrap().profile.as_deref(), Some("beta"));
                remove("beta").unwrap();
                assert_eq!(contents(), json!({"profiles":{}}));
                assert_eq!(names().unwrap(), Vec::<String>::new());
                assert_eq!(std::fs::read(&key).unwrap(), b"kept-fixture-key");
            }
            "links" => {
                let keys = root.join("keys");
                std::fs::create_dir_all(&keys).unwrap();
                let target = root.join("target");
                std::fs::write(&target, b"original").unwrap();
                // A symbolic link can only be made where a test may make one; a hard
                // link can be made everywhere.
                #[cfg(unix)]
                let links: [fn(&Path, &Path) -> std::io::Result<()>; 2] = [
                    |target: &Path, file: &Path| std::os::unix::fs::symlink(target, file),
                    |target: &Path, file: &Path| std::fs::hard_link(target, file),
                ];
                #[cfg(not(unix))]
                let links: [fn(&Path, &Path) -> std::io::Result<()>; 1] =
                    [|target: &Path, file: &Path| std::fs::hard_link(target, file)];
                for file in [keys.join("custom.key"), config.clone()] {
                    for link in links {
                        link(&target, &file).unwrap();
                        let pending = prepare(custom, "http://localhost/v1", "test-token").unwrap();
                        assert!(pending.save("model").is_err());
                        assert_eq!(std::fs::read(&target).unwrap(), b"original");
                        std::fs::remove_file(&file).unwrap();
                        assert!(!config.exists());
                        assert_eq!(std::fs::read_dir(&keys).unwrap().count(), 0);
                    }
                }
            }
            "no_writes" => {
                drop(prepare(openai, "", "direct-fixture-key").unwrap());
                drop(prepare(custom, "https://proxy.example/v1", "").unwrap());
                assert!(!root.exists(), "prepare writes nothing");
                assert!(names().unwrap().is_empty());
                assert_eq!(
                    set_default("openai").err().unwrap().to_string(),
                    "profile not found"
                );
                assert!(!root.exists(), "failed edits write nothing");
            }
            "effort" => {
                assert!(preference().is_none(), "nothing saved yet");
                assert_eq!(
                    set_effort(Some("missing"), Effort::High)
                        .err()
                        .unwrap()
                        .to_string(),
                    "profile not found"
                );
                assert_eq!(
                    set_effort(Some("bad name"), Effort::High)
                        .err()
                        .unwrap()
                        .to_string(),
                    "invalid profile name"
                );
                assert!(!root.exists(), "failed edits write nothing");
                set_effort(None, Effort::Low).unwrap();
                assert_eq!(contents(), json!({"effort":"low", "profiles":{}}));
                assert_eq!(preference(), Some(Effort::Low));
                // Only Unix has mode bits to keep private.
                #[cfg(unix)]
                {
                    let mode =
                        |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
                    assert_eq!(mode(&config), 0o600);
                    assert_eq!(mode(&root) & 0o077, 0o000, "config dir is private");
                }
                for model in ["gpt-5", "o3-mini", "manual"] {
                    prepare(openai, "", "").unwrap().save(model).unwrap();
                }
                let mut explicit = prepare(openai, "", "").unwrap();
                explicit.api = Some(Api::Chat);
                explicit.save("codex-mini-latest").unwrap();
                let value = contents();
                assert_eq!(
                    value["effort"], "low",
                    "saving a profile keeps the preference"
                );
                for name in ["openai", "openai-2"] {
                    assert!(value["profiles"][name].get("api").is_none());
                    assert_eq!(resolve(name).unwrap().api, Api::Responses);
                }
                assert_eq!(value["profiles"]["openai-4"]["api"], "chat");
                assert_eq!(
                    value["profiles"]["openai-3"],
                    json!({"base_url":"https://api.openai.com/v1", "model":"manual"}),
                    "other models keep the chat API"
                );
                assert_eq!(
                    resolve("openai").unwrap().effort,
                    Effort::Low,
                    "the preference beats the model"
                );
                set_effort(Some("openai"), Effort::Max).unwrap();
                set_effort(None, Effort::Medium).unwrap();
                let value = contents();
                assert_eq!(value["effort"], "medium");
                assert_eq!(value["profiles"]["openai"]["effort"], "max");
                assert!(value["profiles"]["openai-2"].get("effort").is_none());
                assert_eq!(preference(), Some(Effort::Medium));
                for (name, effort) in [
                    ("openai", Effort::Max),
                    ("openai-2", Effort::Medium),
                    ("openai-3", Effort::Medium),
                    ("openai-4", Effort::Medium),
                ] {
                    assert_eq!(
                        resolve(name).unwrap().effort,
                        effort,
                        "{name}: the profile beats the preference"
                    );
                }
                let before = std::fs::read(&config).unwrap();
                assert_eq!(
                    set_effort(Some("missing"), Effort::High)
                        .err()
                        .unwrap()
                        .to_string(),
                    "profile not found"
                );
                assert_eq!(
                    std::fs::read(&config).unwrap(),
                    before,
                    "failed edits write nothing"
                );
            }
            "effort_model" => {
                // Per-model reasoning effort: public edit -> on-disk `model_efforts` ->
                // read back through the real loader for that model only.
                prepare(openai, "https://api.openai.com/v1", "sk-effort-model")
                    .unwrap()
                    .save("gpt-4o")
                    .unwrap();
                assert!(contents()["profiles"]["openai"].get("model_efforts").is_none());
                let before = std::fs::read(&config).unwrap();
                assert_eq!(
                    set_model_effort(Some("missing"), Some("gpt-5"), Effort::Low)
                        .err()
                        .unwrap()
                        .to_string(),
                    "profile not found"
                );
                assert_eq!(
                    set_model_effort(Some("bad name"), Some("gpt-5"), Effort::Low)
                        .err()
                        .unwrap()
                        .to_string(),
                    "invalid profile name"
                );
                assert_eq!(
                    set_model_effort(Some("openai"), Some("\u{1b}"), Effort::Low)
                        .err()
                        .unwrap()
                        .to_string(),
                    "model must be nonempty printable text"
                );
                assert_eq!(
                    std::fs::read(&config).unwrap(),
                    before,
                    "the rejected edits above wrote nothing"
                );
                set_model_effort(Some("openai"), Some("gpt-5"), Effort::Minimal).unwrap();
                assert_eq!(contents()["profiles"]["openai"]["model_efforts"]["gpt-5"], "minimal");
                assert!(
                    contents()["profiles"]["openai"].get("effort").is_none(),
                    "per-model edit must not touch the profile default"
                );
                set_effort(Some("openai"), Effort::Medium).unwrap();
                assert_eq!(contents()["profiles"]["openai"]["effort"], "medium");
                assert_eq!(
                    contents()["profiles"]["openai"]["model_efforts"]["gpt-5"],
                    "minimal",
                    "profile edit must keep model overrides"
                );
                let by_model = resolve_spec("openai/gpt-5", None).unwrap();
                assert_eq!(by_model.profile.as_deref(), Some("openai"));
                assert_eq!(
                    by_model.effort,
                    Effort::Minimal,
                    "per-model setting must win over the profile default"
                );
                let other = resolve_spec("openai/gpt-4o", None).unwrap();
                assert_eq!(
                    other.effort,
                    Effort::Medium,
                    "another model falls back to the profile default"
                );
                set_model_effort(Some("openai"), None, Effort::Low).unwrap();
                assert_eq!(contents()["profiles"]["openai"]["effort"], "low");
                assert_eq!(contents()["profiles"]["openai"]["model_efforts"]["gpt-5"], "minimal");
                // Only Unix has mode bits to keep private.
                #[cfg(unix)]
                {
                    let mode =
                        |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
                    assert_eq!(mode(&config), 0o600);
                }
            }
            _ => panic!("unknown case"),
        }
    }

    #[test]
    fn interactive_flow_runs_in_isolated_children() {
        let root = key_dir("interactive");
        for case in [
            "round46_native",
            "refresh_v1",
            "direct",
            "direct_no_proxy",
            "names",
            "reuse",
            "custom_isolation",
            "env",
            "env_missing",
            "choices",
            "remove",
            "links",
            "no_writes",
            "effort",
            "effort_model",
        ] {
            let home = root.join(case);
            std::fs::create_dir_all(&home).unwrap();
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "profiles::tests::interactive_child",
                    "--nocapture",
                ])
                .env("HOME", &home)
                .env("XDG_CONFIG_HOME", home.join("xdg"))
                .env("LYON_PROFILES_INTERACTIVE", case)
                .env("LYON_PROFILE_INTERACTIVE_KEY", "env-fixture-key")
                .env_remove("LYON_PROFILE_INTERACTIVE_MISSING")
                .env_remove("http_proxy")
                .env_remove("HTTP_PROXY")
                .env_remove("https_proxy")
                .env_remove("HTTPS_PROXY")
                .env_remove("all_proxy")
                .env_remove("ALL_PROXY");
            let output = command.output().unwrap();
            assert!(
                output.status.success(),
                "{case}\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn missing_profile_key_never_redirects_to_the_default() {
        let cfg = parse(json!({"default":"alpha", "last_profile":"beta", "profiles":{
            "alpha":{"base_url":"https://alpha.invalid/v1", "model":"normal"},
            "beta":{"base_url":"https://beta.invalid/v1", "model":"solo", "key_env":"LYON_TEST_MISSING_BETA_98575"}
        }})).unwrap();
        assert!(cfg.startup().is_err());
        assert!(cfg.route("solo", Some("alpha"), &ModelCache::new()).is_err());
    }

    #[test]
    fn model_route_prefers_full_ids_and_active_account_and_rejects_ambiguity() {
        let dir = key_dir("routes");
        let a = key_file(&dir.join("a"), b"fixture-key-a", 0o600);
        let b = key_file(&dir.join("b"), b"fixture-key-b", 0o600);
        let cfg = parse(json!({"default":"vendor", "last_profile":"b", "profiles":{
            "vendor":{"base_url":"https://vendor.invalid/v1", "model":"id", "api":"chat"},
            "a":{"base_url":"https://same.invalid/v1", "key_file":a, "model":"shared"},
            "b":{"base_url":"https://same.invalid/v1", "key_file":b, "model":"shared"}
        }})).unwrap();
        let ka = cfg.profiles["a"].cache_key().unwrap();
        let kb = cfg.profiles["b"].cache_key().unwrap();
        assert_ne!(ka, kb);
        assert!(!ka.contains("fixture-key"));
        let cache = ModelCache::from([(ka, EndpointCache {
            models: vec!["vendor/id".into(), "model with spaces".into()], ..Default::default()
        })]);
        let route = |spec, current| cfg.route(spec, current, &cache);
        let bound = cfg.named("a").unwrap();
        assert!(bound.override_base("https://same.invalid/alt").is_ok());
        assert!(bound.override_base("https://same.invalid:9443/v1").is_err());
        assert!(bound.override_base("https://other.invalid/v1").is_err());
        assert_eq!(route("shared", None).unwrap().profile.as_deref(), Some("b"));
        assert!(route("shared", Some("vendor")).is_err());
        assert_eq!(route("vendor/id", None).unwrap().name, "vendor/id");
        assert_eq!(route("@vendor/id", None).unwrap().name, "id");
        assert_eq!(route("a/model with spaces", None).unwrap().name, "model with spaces");
        assert_eq!(route("a/gpt-5", None).unwrap().api, Api::Responses);
        assert_eq!(cfg.selected("a", Some("gpt-5")).unwrap().api, Api::Responses);
        assert_eq!(route("vendor/gpt-5", None).unwrap().api, Api::Chat);
        let rows = build_picker_choices(&cfg, &cache);
        assert_eq!(rows.iter().filter(|r|r.current).count(), 1);
        assert!(rows.iter().any(|r|r.current && r.profile=="b"));
        assert!(rows.iter().any(|r|r.default && r.profile=="vendor"));
        assert!(!rows.iter().any(|r|r.profile=="b" && r.model=="vendor/id"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn round46_cache_tail_and_budget() {
        let dir = key_dir("cache-tail46");
        let path = dir.join(MODEL_CACHE_FILE);
        let mut ids = (0..650).map(|n| format!("a-{n}")).collect::<Vec<_>>();
        ids.push("x-ai/last".into());
        save_cached_models_at(&path, "fixture", &ids, false).unwrap();
        let cache = load_model_cache_at(&path);
        assert_eq!(cache["fixture"].models.len(), 651);
        assert_eq!(cache["fixture"].models.last().unwrap(), "x-ai/last");
        let before = std::fs::read(&path).unwrap();
        assert!(save_cached_models_at(&path, "fixture", &["x".repeat(MODEL_CACHE_LIMIT as usize)], false).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), before);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn model_cache_replaces_on_success_and_picker_resolves_provider_models() {
        let dir = key_dir("model-cache");
        let cache_file = dir.join(MODEL_CACHE_FILE);
        let endpoint = "https://gateway.example/v1/";
        save_cached_models_at(
            &cache_file,
            endpoint,
            &[
                "gpt-6.3-astra".into(),
                "glm-5.4".into(),
                "claude-sonnet".into(),
            ], false,
        )
        .unwrap();
        // A successful snapshot retires missing IDs.
        save_cached_models_at(
            &cache_file,
            "https://gateway.example/v1",
            &["glm-5.4".into(), "deepseek-r1".into()], false,
        )
        .unwrap();
        // An empty response must also leave the cache intact.
        save_cached_models_at(&cache_file, endpoint, &[], false).unwrap();

        let cache = load_model_cache_at(&cache_file);
        let stored = &cache["https://gateway.example/v1"].models;
        assert_eq!(
            stored,
            &vec![
                "deepseek-r1".to_owned(),
                "glm-5.4".to_owned(),
            ]
        );

        let config = parse(json!({
            "default": "custom",
            "profiles": {
                "custom": {
                    "base_url": "https://gateway.example/v1",
                    "model": "glm-5.4"
                }
            }
        }))
        .unwrap();
        let choices = build_picker_choices(&config, &cache);
        let keys: Vec<&str> = choices.iter().map(|row| row.key.as_str()).collect();
        assert_eq!(
            keys,
            vec![
                "custom",
                "custom/deepseek-r1",
            ]
        );

        let overridden = config
            .resolve_with_model("custom", "gpt-6.3-astra", |_| Ok(String::new()))
            .unwrap();
        assert_eq!(overridden.profile.as_deref(), Some("custom"));
        assert_eq!(overridden.name, "gpt-6.3-astra");
        assert_eq!(overridden.effort, Effort::High);

        // Persisting last_profile + last_model survives serialization and resets on set_default/remove.
        let mut remembered = parse(json!({
            "default": "custom",
            "last_profile": "custom",
            "last_model": "gpt-6.3-astra",
            "profiles": {
                "custom": {
                    "base_url": "https://gateway.example/v1",
                    "model": "glm-5.4"
                }
            }
        }))
        .unwrap();
        let roundtrip = Config::parse(&remembered.bytes().unwrap()).unwrap();
        assert_eq!(roundtrip.last_profile.as_deref(), Some("custom"));
        assert_eq!(roundtrip.last_model.as_deref(), Some("gpt-6.3-astra"));
        remembered.set_default("custom").unwrap();
        assert_eq!(remembered.last_profile, None);
        assert_eq!(remembered.last_model, None);

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn build_picker_choices_deduplicates_name_and_hides_single_host_and_ready_noise() {
        let single = parse(json!({
            "default": "glm-5.4",
            "profiles": {
                "business-gpt-6-astra": {
                    "base_url": "https://tsen.ai-union.club/v1",
                    "model": "business-gpt-6-astra"
                },
                "glm-5.4": {
                    "base_url": "https://tsen.ai-union.club/v1",
                    "model": "glm-5.4"
                },
                "custom": {
                    "base_url": "https://tsen.ai-union.club/v1",
                    "model": "staff-gpt-6.3-astra"
                },
                "legacy": {
                    "base_url": "https://tsen.ai-union.club/v1",
                    "model": "legacy",
                    "key_env": "LYON_TEST_UNSET_KEY_FOR_PICKER"
                }
            }
        }))
        .unwrap();
        let mut cache = ModelCache::default();
        cache.insert(
            "https://tsen.ai-union.club/v1".into(),
            EndpointCache {
                updated_at: now_secs(),
                v1: false,
                models: vec!["ark-deepseek-v4-flash".into(), "glm-5.4".into()],
            },
        );
        let rows = build_picker_choices(&single, &cache);
        let by_key = |k: &str| rows.iter().find(|r| r.key == k).unwrap();
        assert_eq!(by_key("business-gpt-6-astra").detail, "");
        assert_eq!(by_key("business-gpt-6-astra").host, "tsen.ai-union.club");
        assert!(by_key("business-gpt-6-astra").ready);
        assert_eq!(by_key("glm-5.4").detail, "[默认]");
        assert_eq!(by_key("custom").detail, "→ staff-gpt-6.3-astra");
        assert_eq!(by_key("legacy").detail, "✗ 不可用");
        assert!(!by_key("legacy").ready);
        let cached = rows
            .iter()
            .find(|r| r.model == "ark-deepseek-v4-flash")
            .unwrap();
        assert_eq!(cached.display, "ark-deepseek-v4-flash");
        assert_eq!(cached.detail, "");
        assert_eq!(cached.host, "tsen.ai-union.club");

        let multi = parse(json!({
            "default": "a",
            "profiles": {
                "a": { "base_url": "https://tsen.ai-union.club/v1", "model": "a" },
                "b": { "base_url": "https://api.example.com/v1", "model": "gpt-6" }
            }
        }))
        .unwrap();
        let mrows = build_picker_choices(&multi, &ModelCache::default());
        assert_eq!(
            mrows.iter().find(|r| r.key == "a").unwrap().detail,
            "tsen.ai-union.club · [默认]"
        );
        assert_eq!(
            mrows.iter().find(|r| r.key == "b").unwrap().detail,
            "→ gpt-6 · api.example.com"
        );
    }

    fn env_config(workspace: &str) -> Config {
        parse(json!({
            "default": "alpha",
            "env": {
                "SHARED": "global",
                "PATH": "/evil/bin",
                "path": "/evil/bin",
                "LYON_RUST_MODEL": "x",
                "NO_COLOR": "1"
            },
            "tmpdir": format!("{workspace}/lyon-global"),
            "profiles": {
                "alpha": {
                    "base_url": "http://127.0.0.1:11434/v1",
                    "model": "a",
                    "key_env": "ALPHA_KEY",
                    "env": {
                        "SHARED": "profile",
                        "ALPHA_KEY": "leaked",
                        "alpha_key": "leaked",
                        "AWS_ACCESS_KEY_ID": "leaked",
                        "aws_secret_access_key": "leaked",
                        "AWS_SESSION_TOKEN": "leaked",
                        "AWS_BEARER_TOKEN_BEDROCK": "leaked",
                        "ANTHROPIC_API_KEY": "leaked",
                        "GEMINI_API_KEY": "leaked",
                        "GOOGLE_API_KEY": "leaked",
                        "AZURE_OPENAI_API_KEY": "leaked",
                        "OPENAI_API_KEY": "leaked",
                        "LYON_API_KEY": "leaked",
                        "AWS_REGION": "leaked",
                        "EDITOR": "{workspace}/bin/ed",
                        "TOOLS": "~/tools",
                        "PLAIN": "as-is"
                    },
                    "tmpdir": "~/lyon-alpha"
                },
                "beta": {
                    "base_url": "http://127.0.0.1:11434/v1",
                    "model": "b"
                }
            }
        }))
        .unwrap()
    }

    fn env_map(entries: Vec<(String, String)>) -> BTreeMap<String, String> {
        entries.into_iter().collect()
    }

    #[test]
    fn env_merges_profile_over_global_and_refuses_reserved_names() {
        let root = key_dir("env");
        let workspace = root.join("ws");
        let home = root.join("home");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let config = env_config(workspace.to_str().unwrap());

        fn get<'a>(map: &'a BTreeMap<String, String>, name: &str) -> Option<&'a str> {
            map.get(name).map(String::as_str)
        }
        let restricted = env_map(child_env(&config, Some("alpha"), Some(&workspace), Some(&home), false));
        assert!(!home.join("lyon-alpha").exists());
        assert!(!restricted.contains_key("TMPDIR"));
        let alpha = env_map(child_env(&config, Some("alpha"), Some(&workspace), Some(&home), true));
        assert_eq!(get(&alpha, "SHARED"), Some("profile"));
        assert_eq!(get(&alpha, "PLAIN"), Some("as-is"));
        assert_eq!(get(&alpha, "NO_COLOR"), Some("1"));
        assert_eq!(get(&alpha, "EDITOR"), Some(format!("{}/bin/ed", workspace.display()).as_str()));
        assert_eq!(get(&alpha, "TOOLS"), Some(format!("{}/tools", home.display()).as_str()));
        let alpha_tmp = home.join("lyon-alpha");
        assert!(alpha_tmp.is_dir(), "the profile tmpdir is created");
        let alpha_tmp = alpha_tmp.to_string_lossy().into_owned();
        for name in ["TMPDIR", "TMP", "TEMP"] {
            assert_eq!(get(&alpha, name), Some(alpha_tmp.as_str()));
        }
        for refused in [
            "PATH", "path", "LYON_RUST_MODEL", "ALPHA_KEY", "alpha_key", "HOME", "LYON_API_KEY",
            "AWS_ACCESS_KEY_ID", "aws_secret_access_key", "AWS_SESSION_TOKEN", "AWS_BEARER_TOKEN_BEDROCK",
            "AWS_REGION", "ANTHROPIC_API_KEY", "GEMINI_API_KEY", "GOOGLE_API_KEY",
            "AZURE_OPENAI_API_KEY", "OPENAI_API_KEY",
        ] {
            assert!(!alpha.contains_key(refused), "{refused} must not be injected");
        }

        let beta = env_map(child_env(&config, Some("beta"), Some(&workspace), Some(&home), true));
        assert_eq!(get(&beta, "SHARED"), Some("global"));
        assert_eq!(get(&beta, "EDITOR"), None);
        let global_tmp = workspace.join("lyon-global");
        assert!(global_tmp.is_dir());
        let global_tmp = global_tmp.to_string_lossy().into_owned();
        assert_eq!(get(&beta, "TMPDIR"), Some(global_tmp.as_str()));

        let global = env_map(child_env(&config, None, Some(&workspace), Some(&home), true));
        assert_eq!(get(&global, "SHARED"), Some("global"));
        assert_eq!(get(&global, "TMPDIR"), Some(global_tmp.as_str()));

        let missing_home = env_map(child_env(&config, Some("alpha"), Some(&workspace), None, true));
        assert_eq!(get(&missing_home, "TOOLS"), Some("~/tools"));
        assert!(!missing_home.contains_key("TMPDIR"));

        let roundtrip = Config::parse(&config.bytes().unwrap()).unwrap();
        assert_eq!(roundtrip.env, config.env);
        assert_eq!(roundtrip.tmpdir, config.tmpdir);
        let alpha = &roundtrip.profiles["alpha"];
        assert_eq!(alpha.env["SHARED"], "profile");
        assert_eq!(alpha.tmpdir.as_deref(), Some("~/lyon-alpha"));
        assert_eq!(roundtrip.profiles["beta"].env, BTreeMap::new());

        for value in [
            json!({"profiles": {}, "env": []}),
            json!({"profiles": {}, "env": {"bad-name": "x"}}),
            json!({"profiles": {}, "env": {"OK": 1}}),
            json!({"profiles": {}, "tmpdir": "relative/dir"}),
            json!({"profiles": {}, "tmpdir": 7}),
            json!({"profiles": {"p": {
                "base_url": "http://127.0.0.1:11434/v1", "model": "m", "env": "x"
            }}}),
            json!({"profiles": {"p": {
                "base_url": "http://127.0.0.1:11434/v1", "model": "m", "tmpdir": "./t"
            }}}),
        ] {
            assert!(parse(value.clone()).is_err(), "{value}");
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn tmpdir_placeholders_expand() {
        let workspace = Path::new("/work/space");
        let home = Path::new("/home/u");
        assert_eq!(expand_path("~", None, Some(home)), Some(home.to_path_buf()));
        assert_eq!(expand_path("~/a", None, Some(home)), Some(home.join("a")));
        assert_eq!(expand_path("{workspace}", Some(workspace), None), Some(workspace.to_path_buf()));
        assert_eq!(
            expand_path("{workspace}/x/y", Some(workspace), None),
            Some(workspace.join("x").join("y"))
        );
        assert_eq!(expand_path("/abs/p", None, None), Some(PathBuf::from("/abs/p")));
        assert_eq!(expand_path("rel/p", Some(workspace), Some(home)), None);
        assert_eq!(expand_path("~/a", Some(workspace), None), None);
        assert_eq!(expand_path("{workspace}/a", None, Some(home)), None);
        assert_eq!(expand_value("plain", Some(workspace), Some(home)), "plain");
        assert_eq!(expand_value("{workspace}/v", Some(workspace), Some(home)), "/work/space/v");
    }

    #[test]
    fn probe_status_classification() {
        for (message, expected) in [
            ("model list HTTP status 429", (ProbeStatus::Quota, Some(429))),
            ("model HTTP 402: payment required", (ProbeStatus::Quota, Some(402))),
            (
                "model HTTP 400: quota exhausted (insufficient_quota)",
                (ProbeStatus::Quota, Some(400)),
            ),
            ("model HTTP status 401", (ProbeStatus::Auth, Some(401))),
            ("model HTTP 403: forbidden", (ProbeStatus::Auth, Some(403))),
            (
                "profile credential environment variable is unavailable",
                (ProbeStatus::Auth, None),
            ),
            ("model list timeout (20s)", (ProbeStatus::Timeout, None)),
            ("probe timeout (8s)", (ProbeStatus::Timeout, None)),
            ("model HTTP 400: insufficient parameters", (ProbeStatus::Other, Some(400))),
            ("model list HTTP status 404", (ProbeStatus::Other, Some(404))),
            ("model list HTTP status 503", (ProbeStatus::Other, Some(503))),
            ("model HTTP 504: upstream timeout", (ProbeStatus::Other, Some(504))),
            ("model list request failed", (ProbeStatus::Other, None)),
        ] {
            assert_eq!(classify_error(message), expected, "{message}");
        }
        let line = ProbeResult {
            target: String::new(),
            profile: "p".into(),
            model: "m".into(),
            status: ProbeStatus::Quota,
            http: Some(429),
            detail: "model HTTP 429: rate limited".into(),
            elapsed_ms: 812,
        };
        assert_eq!(line.line(), "p\tm\t配额耗尽\tHTTP 429 · model HTTP 429: rate limited · 812ms");
        assert_eq!(
            line.to_json(),
            json!({"profile": "p", "model": "m", "status": "quota", "http": 429,
                   "detail": "model HTTP 429: rate limited", "elapsed_ms": 812})
        );
    }

    #[test]
    fn probe_cache_keeps_recent_ok_results_only() {
        let dir = key_dir("probe");
        let path = dir.join("model_probe.json");
        let mut config = parse(json!({
            "default": "alpha",
            "profiles": {
                "alpha": {"base_url": "http://127.0.0.1:11434/v1", "model": "a"},
                "beta": {"base_url": "http://127.0.0.1:11434/v1", "model": "b"},
                "gamma": {
                    "base_url": "http://127.0.0.1:11434/v1", "model": "g",
                    "key_env": "LYON_PROBE_TEST_MISSING_7f3a"
                },
                "delta": {"base_url": "http://127.0.0.1:11434/v1", "model": "d"}
            }
        }))
        .unwrap();
        let result = |profile: &str, model: &str, status| ProbeResult {
            target: config.profiles[profile].probe_id(profile),
            profile: profile.into(),
            model: model.into(),
            status,
            http: None,
            detail: String::new(),
            elapsed_ms: 1,
        };
        let now = now_secs();
        save_probe_results_at(
            &path,
            &[
                result("alpha", "a", ProbeStatus::Ok),
                result("beta", "b", ProbeStatus::Quota),
                result("gamma", "g", ProbeStatus::Ok),
                result("delta", "d", ProbeStatus::Ok),
            ],
            now,
        )
        .unwrap();
        let cache = load_probe_cache_at(&path);
        assert_eq!(cache.len(), 4);
        assert_eq!(
            fresh_probe_ok_from(&config, &cache, now + 3600, "alpha"),
            vec![("delta".to_owned(), "d".to_owned())]
        );
        assert_eq!(
            fresh_probe_ok_from(&config, &cache, now + 3600, "zzz"),
            vec![("alpha".to_owned(), "a".to_owned()), ("delta".to_owned(), "d".to_owned())]
        );
        assert!(fresh_probe_ok_from(&config, &cache, now + PROBE_TTL_SECS, "zzz").is_empty());
        config.profiles.get_mut("delta").unwrap().model = "other".into();
        assert_eq!(
            fresh_probe_ok_from(&config, &cache, now + 3600, "zzz"),
            vec![("alpha".to_owned(), "a".to_owned())]
        );

        config.profiles.get_mut("alpha").unwrap().api = Some(Api::Responses);
        assert!(fresh_probe_ok_from(&config, &cache, now, "zzz").is_empty());
        let profile = config.profiles.get_mut("alpha").unwrap();
        profile.api = Some(Api::Chat);
        profile.base_url.push_str("/another");
        assert!(fresh_probe_ok_from(&config, &cache, now, "zzz").is_empty());
        std::fs::write(&path, b"{not json").unwrap();
        assert!(load_probe_cache_at(&path).is_empty());
        std::fs::write(&path, b"{\"alpha\": {\"model\": \"a\", \"status\": \"fine\", \"probed_at\": 1}, \"beta\": {\"model\": 2}}").unwrap();
        assert!(load_probe_cache_at(&path).is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// R48 §2 (Erratum 4): the native protocols' profile fields parse into the tuning,
    /// are written back as the same fields, and refuse what a protocol would not send.
    #[test]
    fn r48_profile_fields_parse_round_trip_and_refuse_bad_values() {
        let config = parse(json!({"profiles": {
            "azure": {"base_url": "https://res.openai.azure.com", "model": "gpt-4o", "key_env": "AZURE_KEY",
                      "api": "azure", "api_version": "2024-10-21", "auth": "bearer"},
            "claude": {"base_url": "https://api.anthropic.com/v1", "model": "claude-sonnet-4-5", "key_env": "ANTHROPIC_API_KEY",
                       "api": "anthropic", "max_tokens": 12000, "prompt_cache": true},
            "local": {"base_url": "http://127.0.0.1:11434", "model": "llama3", "api": "ollama",
                      "num_ctx": 8192, "keep_alive": "10m"},
            "aws": {"base_url": "https://bedrock-runtime.us-east-1.amazonaws.com", "model": "anthropic.claude-3-5-sonnet-20240620-v1:0",
                    "api": "bedrock", "auth": "sigv4", "region": "us-east-1"},
            "plain": {"base_url": "https://example.invalid/v1", "model": "gpt-4o", "key_env": "KEY"}
        }}))
        .unwrap();
        let tuning = |name: &str| config.profiles[name].options.clone();
        let azure = tuning("azure");
        assert_eq!(
            (azure.api_version.as_deref(), azure.auth),
            (Some("2024-10-21"), Some(wire::AuthMode::Bearer))
        );
        let claude = tuning("claude");
        assert_eq!(
            (claude.max_tokens, claude.prompt_cache),
            (Some(12000), Some(true))
        );
        let local = tuning("local");
        assert_eq!(
            (local.num_ctx, local.keep_alive.as_deref()),
            (Some(8192), Some("10m"))
        );
        let aws = tuning("aws");
        assert_eq!(
            (aws.auth, aws.region.as_deref()),
            (Some(wire::AuthMode::Sigv4), Some("us-east-1"))
        );
        assert_eq!(tuning("plain"), Options::default());
        // Written back as the same fields, and nothing for an untouched one.
        let value = config.to_value();
        assert_eq!(value["profiles"]["azure"]["api_version"], "2024-10-21");
        assert_eq!(value["profiles"]["azure"]["auth"], "bearer");
        assert_eq!(value["profiles"]["claude"]["max_tokens"], 12000);
        assert_eq!(value["profiles"]["claude"]["prompt_cache"], true);
        assert_eq!(value["profiles"]["local"]["num_ctx"], 8192);
        assert_eq!(value["profiles"]["local"]["keep_alive"], "10m");
        assert_eq!(value["profiles"]["aws"]["auth"], "sigv4");
        assert_eq!(value["profiles"]["aws"]["region"], "us-east-1");
        assert_eq!(value["profiles"]["plain"].as_object().unwrap().len(), 3);
        // Every field's fixed text; the value itself is never echoed.
        for (field, text) in [
            (json!({"api": "claude"}), API_LABELS),
            (json!({"api": "auto"}), API_LABELS),
            (
                json!({"api_version": "2024-02-30"}),
                "profile api_version must be a date like 2024-10-21, optionally -preview",
            ),
            (
                json!({"auth": "auto"}),
                "profile auth must be api-key, bearer or sigv4",
            ),
            (
                json!({"auth": "oauth2"}),
                "profile auth must be api-key, bearer or sigv4",
            ),
            (
                json!({"region": "us east 1"}),
                "profile region must be an AWS region like us-east-1",
            ),
            (
                json!({"max_tokens": 0}),
                "profile max_tokens must be an integer between 1 and 1048576",
            ),
            (
                json!({"prompt_cache": "yes"}),
                "profile prompt_cache must be a boolean",
            ),
            (
                json!({"num_ctx": 0}),
                "profile num_ctx must be an integer between 1 and 2147483647",
            ),
            (
                json!({"keep_alive": "10x"}),
                "profile keep_alive must be 0, -1, or a positive number with s, m or h",
            ),
            (
                json!({"temperature": 0.7}),
                "unsupported profiles configuration field; store credentials in key_env or key_file only",
            ),
        ] {
            let mut profile = json!({"base_url": "https://example.invalid/v1", "model": "m"});
            for (key, value) in field.as_object().unwrap() {
                profile[key] = value.clone();
            }
            assert_eq!(
                parse(json!({"profiles": {"p": profile}}))
                    .err()
                    .expect("refused")
                    .to_string(),
                text,
                "{field}"
            );
        }
        // Tuning of another protocol is refused under a pin, and dropped without one.
        let error = parse(
            json!({"profiles": {"p": {"base_url": "https://example.invalid/v1", "model": "m",
            "api": "anthropic", "num_ctx": 8192}}}),
        )
        .err()
        .expect("refused under a pin")
        .to_string();
        assert_eq!(
            error,
            "profile num_ctx does not apply to the anthropic protocol; configure a separate profile"
        );
        let unpinned = parse(json!({"profiles": {"p": {"base_url": "https://example.invalid/v1", "model": "m", "num_ctx": 8192}}})).unwrap();
        assert_eq!(unpinned.profiles["p"].options.num_ctx, Some(8192));
    }

    /// R48 §2: a pinned profile speaks its pin; an unpinned one speaks what its address
    /// and model say, re-evaluated for every model.
    #[test]
    fn r48_profile_api_follows_the_pin_then_the_address_and_model() {
        let profile = |fields: Value| {
            let mut fields = fields;
            fields["base_url"] = json!("https://example.invalid/v1");
            fields["model"] = json!("gpt-4o");
            let mut config = parse(json!({"profiles": {"p": fields}})).unwrap();
            config.profiles.remove("p").unwrap()
        };
        let auto = profile(json!({}));
        assert_eq!(auto.api_for("gpt-5"), Api::Responses);
        assert_eq!(auto.api_for("claude-sonnet-4-5"), Api::Chat);
        assert_eq!(auto.api_for("gpt-4o"), Api::Chat);
        let pinned = profile(json!({"api": "anthropic"}));
        assert_eq!(pinned.api_for("gpt-5"), Api::Anthropic);
        assert_eq!(pinned.api_for("llama3"), Api::Anthropic);
        assert_eq!(
            profile(json!({"api": "chat"})).api_for("gpt-5"),
            Api::Chat,
            "a pin beats the model family"
        );
        let mut address = auto;
        address.base_url = "https://api.anthropic.com/v1".into();
        assert_eq!(address.api_for("gpt-5"), Api::Anthropic);
        address.base_url = "http://127.0.0.1:11434/api".into();
        assert_eq!(address.api_for("gpt-5"), Api::Ollama);
        address.base_url = "https://res.openai.azure.com".into();
        assert_eq!(address.api_for("gpt-5"), Api::AzureResponses);
        address.base_url = "not a url".into();
        assert_eq!(address.api_for("gpt-5"), Api::Chat);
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

#[cfg(test)]
mod w4_02_role_fallback_tests {
    use super::*;

    #[test]
    fn model04_role_fallbacks_validate_and_round_trip() {
        let raw = br#"{
            "default":"main",
            "profiles":{"main":{"base_url":"https://example.invalid/v1","model":"main","role_fallbacks":{
                "explore":["explore-small"],"core":["core-large","core-backup"],"audit":["audit-check"]
            }}}
        }"#;
        let config = Config::parse(raw).expect("valid role fallbacks");
        let saved = config.profiles.get("main").unwrap();
        assert_eq!(saved.role_fallbacks.get("audit").unwrap(), &vec!["audit-check".to_owned()]);
        assert_eq!(config.role_fallbacks("main", "audit").unwrap().iter().map(|m| m.name.clone()).collect::<Vec<_>>(), ["audit-check"]);
        assert_eq!(config.role_fallbacks("main", "explore").unwrap().iter().map(|m| m.name.clone()).collect::<Vec<_>>(), ["explore-small"]);
        assert!(config.role_fallbacks("main", "vision").unwrap().is_empty(), "vision never inherits execution/role fallbacks");
        assert!(config.fallbacks("main").unwrap().is_empty(), "audit fallback is not generic execution fallback");
        let reparsed = Config::parse(&config.bytes().unwrap()).expect("round-trip parse");
        assert_eq!(reparsed.profiles.get("main").unwrap().role_fallbacks, saved.role_fallbacks);
        for bad in [
            r#""role_fallbacks":{"vision":["x"]}"#,
            r#""role_fallbacks":{"audit":"x"}"#,
            r#""role_fallbacks":{"audit":[""]}"#,
        ] {
            let doc = format!(r#"{{"profiles":{{"main":{{"base_url":"https://example.invalid/v1","model":"m",{bad}}}}}}}"#);
            assert!(Config::parse(doc.as_bytes()).is_err(), "must reject {bad}");
        }
    }
}
