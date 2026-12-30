//! Wire-level pieces shared by the protocol adapters: the per-connection options a
//! profile carries, the resolved route of a request, secret redaction across several
//! credentials at once and the bounded stream splitters (SSE events, NDJSON records).
//! Nothing here owns a client or a retry loop; `Model` does, and every framing flows
//! through that one loop.
use super::{Api, FirstDelta, LIMIT, Usage};
use crate::Result;
use crate::progress::{Event, Thought};
use futures_util::StreamExt;
use reqwest::{Response, Url, header};
use serde_json::{Value, json};
use std::{fmt, time::Instant};
use tokio::sync::mpsc::Sender;

/// One decoded SSE event or NDJSON record may not exceed this.
pub(super) const EVENT_LIMIT: usize = 8 * 1024 * 1024;
/// The crate's error type, named where a decoder builds one without a `Result`.
pub(crate) type Failure = Box<dyn std::error::Error + Send + Sync>;
pub(super) const JSON: &str = "application/json";
pub(super) const SSE: &str = "text/event-stream";
pub(super) const NDJSON: &str = "application/x-ndjson";
pub(crate) const MAX_TOKENS_LIMIT: u32 = 1_048_576;
pub(crate) const NUM_CTX_LIMIT: u32 = 2_147_483_647;
const KEEP_ALIVE_LIMIT: usize = 32;
const LIST_PAGES: usize = 8;
pub(crate) const UNSUPPORTED_LIST: &str = "model list is not supported for this protocol; enter the model ID";
/// What the Bedrock Converse Stream answers with.
pub(super) const EVENT_STREAM: &str = "application/vnd.amazon.eventstream";
/// Where ambient AWS credentials (the environment's bearer token or SigV4 pair)
/// may travel: the official runtime host of a region, or a loopback mock.
const AMBIENT_ORIGIN: &str = "ambient AWS credentials go only to the official Bedrock runtime of their region; bind an API key with auth bearer, or save auth sigv4 with an explicit region, for another endpoint";

/// How a request authenticates. `Auto` is whatever the protocol does by default:
/// `x-api-key` for Anthropic, `x-goog-api-key` for Gemini, `api-key` for Azure,
/// Bearer for the OpenAI shape and Ollama, and on Bedrock the bound key or the
/// ambient bearer token as Bearer, else SigV4 over the ambient AWS credentials.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum AuthMode {
    #[default]
    Auto,
    ApiKey,
    Bearer,
    Sigv4,
}

impl AuthMode {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::ApiKey => "api-key",
            Self::Bearer => "bearer",
            Self::Sigv4 => "sigv4",
        }
    }

    pub(crate) fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "api-key" | "apikey" => Some(Self::ApiKey),
            "bearer" => Some(Self::Bearer),
            "sigv4" => Some(Self::Sigv4),
            _ => None,
        }
    }

    /// Whether an explicitly configured auth mode may speak to `api`. A profile bound
    /// to one credential family never lends it to another.
    pub(crate) fn compatible(self, api: Api) -> bool {
        match self {
            Self::Auto => true,
            Self::ApiKey => matches!(
                api,
                Api::Anthropic | Api::Gemini | Api::Azure | Api::AzureResponses
            ),
            Self::Bearer => matches!(
                api,
                Api::Chat
                    | Api::Responses
                    | Api::Azure
                    | Api::AzureResponses
                    | Api::Ollama
                    | Api::Bedrock
            ),
            Self::Sigv4 => api == Api::Bedrock,
        }
    }
}

/// The per-connection tuning a profile may carry. Every field is optional; what a
/// protocol does not use is dropped by [`Options::retain`] rather than refused, so a
/// transient protocol switch ignores unrelated saved tuning.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Options {
    pub api_version: Option<String>,
    pub auth: Option<AuthMode>,
    pub region: Option<String>,
    pub max_tokens: Option<u32>,
    pub prompt_cache: Option<bool>,
    pub num_ctx: Option<u32>,
    pub keep_alive: Option<String>,
}

impl Options {
    /// Checks every value on its own, whatever the protocol: fixed field-specific
    /// text, never the offending input.
    pub(crate) fn validate(&self) -> Result<()> {
        if let Some(version) = &self.api_version
            && !valid_api_version(version)
        {
            return Err("api_version must be a date like 2024-10-21, optionally -preview".into());
        }
        if let Some(region) = &self.region
            && !valid_region(region)
        {
            return Err("region must look like us-east-1".into());
        }
        if self.max_tokens.is_some_and(|n| n == 0 || n > MAX_TOKENS_LIMIT) {
            return Err("max_tokens must be between 1 and 1048576".into());
        }
        if self.num_ctx.is_some_and(|n| n == 0 || n > NUM_CTX_LIMIT) {
            return Err("num_ctx must be between 1 and 2147483647".into());
        }
        if let Some(keep_alive) = &self.keep_alive
            && !valid_keep_alive(keep_alive)
        {
            return Err("keep_alive must be 0, -1, or a positive number with s, m or h".into());
        }
        Ok(())
    }

    /// Whether `api` makes use of each field.
    fn uses(api: Api, field: Field) -> bool {
        match field {
            Field::Version => matches!(api, Api::Azure | Api::AzureResponses),
            Field::Auth => api != Api::Chat && api != Api::Responses,
            Field::Region => api == Api::Bedrock,
            Field::MaxTokens => matches!(api, Api::Anthropic | Api::Gemini | Api::Bedrock),
            Field::PromptCache => matches!(api, Api::Anthropic | Api::Bedrock),
            Field::NumCtx | Field::KeepAlive => api == Api::Ollama,
        }
    }

    /// The options as they apply to `api`: fields the protocol never sends are
    /// dropped; an explicit auth mode of another credential family is refused.
    pub(crate) fn retain(mut self, api: Api) -> Result<Self> {
        if let Some(auth) = self.auth
            && auth != AuthMode::Auto
            && !auth.compatible(api)
        {
            return Err("profile auth mode does not apply to this protocol; configure a separate profile".into());
        }
        for field in Field::ALL {
            if !Self::uses(api, field) { self.clear(field); }
        }
        self.validate()?;
        Ok(self)
    }

    fn clear(&mut self, field: Field) {
        match field {
            Field::Version => self.api_version = None,
            Field::Auth => self.auth = None,
            Field::Region => self.region = None,
            Field::MaxTokens => self.max_tokens = None,
            Field::PromptCache => self.prompt_cache = None,
            Field::NumCtx => self.num_ctx = None,
            Field::KeepAlive => self.keep_alive = None,
        }
    }

    /// Whether the explicit `version` may be applied: Azure takes it, every other
    /// protocol refuses it.
    pub(crate) fn override_version(mut self, api: Api, version: Option<String>) -> Result<Self> {
        match version {
            None => Ok(self),
            Some(version) if matches!(api, Api::Azure | Api::AzureResponses) => {
                self.api_version = Some(version);
                Ok(self)
            }
            Some(_) => {
                Err("--api-version applies to the azure and azure-responses protocols only".into())
            }
        }
    }

    pub(crate) fn override_region(mut self, api: Api, region: Option<String>) -> Result<Self> {
        match region {
            None => Ok(self),
            Some(region) if api == Api::Bedrock => {
                self.region = Some(region);
                Ok(self)
            }
            Some(_) => Err("--aws-region applies to the bedrock protocol only".into()),
        }
    }

    /// Whether every configured field is one `api` sends: a profile that pins its
    /// protocol may not carry another protocol's tuning.
    pub(crate) fn check_compatible(&self, api: Api) -> Result<()> {
        for field in Field::ALL {
            let set = match field {
                Field::Version => self.api_version.is_some(),
                Field::Auth => self.auth.is_some(),
                Field::Region => self.region.is_some(),
                Field::MaxTokens => self.max_tokens.is_some(),
                Field::PromptCache => self.prompt_cache.is_some(),
                Field::NumCtx => self.num_ctx.is_some(),
                Field::KeepAlive => self.keep_alive.is_some(),
            };
            if set && !Self::uses(api, field) {
                return Err(format!(
                    "profile {} does not apply to the {} protocol; configure a separate profile",
                    field.name(),
                    api.label()
                )
                .into());
            }
        }
        self.validate()
    }

    /// The resolved Azure version: the configured one, else the protocol default.
    pub(crate) fn azure_version(&self, api: Api) -> &str {
        self.api_version.as_deref().unwrap_or(match api {
            Api::AzureResponses => "2025-03-01-preview",
            _ => "2024-10-21",
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Field {
    Version,
    Auth,
    Region,
    MaxTokens,
    PromptCache,
    NumCtx,
    KeepAlive,
}

impl Field {
    fn name(self) -> &'static str {
        match self {
            Field::Version => "api_version",
            Field::Auth => "auth",
            Field::Region => "region",
            Field::MaxTokens => "max_tokens",
            Field::PromptCache => "prompt_cache",
            Field::NumCtx => "num_ctx",
            Field::KeepAlive => "keep_alive",
        }
    }

    const ALL: [Field; 7] =
        [Field::Version, Field::Auth, Field::Region, Field::MaxTokens, Field::PromptCache, Field::NumCtx, Field::KeepAlive];
}

/// A real calendar date `YYYY-MM-DD`, optionally `-preview`; nothing else.
pub(crate) fn valid_api_version(text: &str) -> bool {
    let date = text.strip_suffix("-preview").unwrap_or(text);
    let bytes = date.as_bytes();
    if bytes.len() != 10
        || bytes.iter().enumerate().any(|(i, b)| {
            if matches!(i, 4 | 7) {
                *b != b'-'
            } else { !b.is_ascii_digit() }
        })
    {
        return false;
    }
    let digits = |from: usize, to: usize| date[from..to].parse::<u32>().unwrap_or(u32::MAX);
    let (year, month, day) = (digits(0, 4), digits(5, 7), digits(8, 10));
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => 0,
    };
    (1970..=9999).contains(&year) && (1..=days).contains(&day)
}

/// An AWS region id: lowercase letters/digits joined by `-`, ending in a number.
pub(crate) fn valid_region(text: &str) -> bool {
    let mut parts = text.split('-');
    let first_ok = parts.next().is_some_and(|p| (2..=20).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_lowercase()));
    let rest: Vec<&str> = parts.collect();
    first_ok
        && !rest.is_empty()
        && rest.iter().all(|p| {
            !p.is_empty()
                && p.len() <= 20
                && p.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
        && rest[rest.len() - 1].bytes().all(|b| b.is_ascii_digit())
        && text.len() <= 64
}

/// Ollama `keep_alive`: `0`, `-1`, or a positive integer with `s`, `m` or `h`.
pub(crate) fn valid_keep_alive(text: &str) -> bool {
    if text == "0" || text == "-1" { return true; }
    if text.len() > KEEP_ALIVE_LIMIT || text.is_empty() { return false; }
    let unit = text.as_bytes()[text.len() - 1];
    if !matches!(unit, b's' | b'm' | b'h') { return false; }
    let number = &text[..text.len() - 1];
    !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Framing {
    /// Server-sent events, with a whole-JSON fallback when the server says so.
    Sse,
    /// Newline-delimited JSON records.
    Ndjson,
    /// The AWS event stream: CRC32-verified frames, no fallback of any kind.
    EventStream,
}

/// Where one inference request goes and how it speaks.
#[derive(Clone, Debug)]
pub(crate) struct Route {
    pub api: Api,
    pub url: Url,
    pub framing: Framing,
    pub auth: AuthMode,
    pub version: Option<String>,
    pub region: Option<String>,
}

impl Route {
    fn new(api: Api, url: Url, framing: Framing, auth: AuthMode, options: &Options) -> Self {
        Self { api, url, framing, auth, version: options.api_version.clone(), region: options.region.clone() }
    }

    /// The headers of one attempt. Credential values are marked sensitive so no
    /// logging layer ever prints them; a key that is not a valid header value is a
    /// configuration error, never a request. The OpenAI codecs keep the exact header
    /// set they always sent. A SigV4 Bedrock route adds no credential here: its
    /// headers are signed over the exact bytes of each attempt.
    pub(crate) fn headers(&self, key: Option<&str>) -> Result<header::HeaderMap> {
        let mut headers = header::HeaderMap::new();
        let value = |text: &str, sensitive: bool| -> Result<header::HeaderValue> {
            let mut value = header::HeaderValue::from_str(text).map_err(|_| InvalidHeader)?;
            value.set_sensitive(sensitive);
            Ok(value)
        };
        if !self.api.legacy_codec() { headers.insert(header::ACCEPT, value(self.accept(), false)?); }
        headers.insert(header::CONTENT_TYPE, value(JSON, false)?);
        if self.api == Api::Anthropic {
            headers.insert("anthropic-version", value(super::anthropic::VERSION, false)?);
        }
        let present = key.filter(|k| !k.is_empty()).filter(|_| self.auth != AuthMode::Sigv4);
        if let Some(key) = present {
            let (name, text) = match (self.api, self.auth) {
                (Api::Anthropic, AuthMode::Bearer) => ("Authorization", format!("Bearer {key}")),
                (Api::Anthropic, _) => ("x-api-key", key.to_owned()),
                (Api::Gemini, AuthMode::Bearer) => ("Authorization", format!("Bearer {key}")),
                (Api::Gemini, _) => ("x-goog-api-key", key.to_owned()),
                (Api::Azure | Api::AzureResponses, AuthMode::ApiKey) => ("api-key", key.to_owned()),
                (Api::Azure | Api::AzureResponses, _) => ("Authorization", format!("Bearer {key}")),
                _ => ("Authorization", format!("Bearer {key}")),
            };
            headers.insert(name, value(&text, true)?);
        }
        Ok(headers)
    }

    /// What the request asks the server to answer with.
    pub(crate) fn accept(&self) -> &'static str {
        match (self.api, self.framing) {
            (Api::Ollama, _) => NDJSON,
            (_, Framing::Ndjson) => NDJSON,
            (_, Framing::EventStream) => EVENT_STREAM,
            (_, Framing::Sse) => SSE,
        }
    }
}

/// Every secret a request carries: the resolved key and its encoded forms, so a
/// reflection hidden behind percent-encoding or JSON escaping is still caught.
#[derive(Clone, Debug, Default)]
pub(crate) struct Secrets {
    items: Vec<String>,
}

impl Secrets {
    pub(crate) fn new(key: Option<&str>) -> Self {
        let mut secrets = Self::default();
        if let Some(key) = key { secrets.add(key); }
        secrets
    }

    /// Adds a secret unless it is empty or already known; the JSON-escaped and
    /// percent-encoded spellings go in with it.
    pub(crate) fn add(&mut self, secret: &str) {
        if secret.is_empty() || self.items.iter().any(|known| known == secret) { return; }
        self.items.push(secret.to_owned());
        let escaped = serde_json::to_string(secret).unwrap_or_default();
        if escaped.len() > 2 {
            let inner = escaped[1..escaped.len() - 1].to_owned();
            if !self.items.contains(&inner) { self.items.push(inner); }
        }
        let encoded = percent_encode(secret);
        if !self.items.contains(&encoded) { self.items.push(encoded.clone()); }
        let lower = encoded.to_ascii_lowercase();
        if lower != encoded && !self.items.contains(&lower) { self.items.push(lower); }
    }

    pub(crate) fn is_empty(&self) -> bool { self.items.is_empty() }

    pub(crate) fn contains(&self, text: &str) -> bool {
        self.items.iter().any(|secret| text.contains(secret.as_str()))
    }

    /// Whether `text` carries a secret, also once its control characters are dropped.
    pub(crate) fn reflected(&self, text: &str) -> bool {
        self.contains(text)
            || (text.chars().any(char::is_control)
                && self.contains(&text.chars().filter(|c| !c.is_control()).collect::<String>()))
    }

    /// The text with every secret replaced by `[redacted]`.
    pub(crate) fn redact(&self, text: &str) -> String {
        // Work on the original input: replacing a short token first can
        // otherwise expose the suffix of an overlapping or longer credential.
        if !self.contains(text) { return text.to_owned(); }
        let mut out = String::with_capacity(text.len());
        let mut end = 0;
        for (at, _) in text.char_indices() {
            if let Some(size) = self.items.iter().filter(|key| text[at..].starts_with(key.as_str()))
                .map(String::len).max()
            {
                if at >= end {
                    out.push_str(&text[end..at]);
                    out.push_str("[redacted]");
                }
                end = end.max(at + size);
            }
        }
        out.push_str(&text[end..]);
        out
    }

    /// Fails when any string of `value`, keys included, carries a secret.
    pub(crate) fn reject(&self, value: &Value) -> Result<()> {
        if self.is_empty() { return Ok(()); }
        match value {
            Value::String(text) if self.reflected(text) => { Err("model returned a credential".into()) }
            Value::Object(fields) => {
                for (name, field) in fields {
                    if self.contains(name) { return Err("model returned a credential".into()); }
                    self.reject(field)?;
                }
                Ok(())
            }
            Value::Array(items) => {
                for item in items { self.reject(item)?; }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// The length of the longest prefix of `text` that cannot end in the start of a
    /// secret, so what is released now cannot complete one with the next delta.
    pub(crate) fn safe_prefix(&self, text: &str) -> usize {
        self.items.iter().fold(text.len(), |keep, secret| {
            keep.min(super::safe_prefix(text, secret))
        })
    }
}

/// The credential rules a configuration must meet before any request is built: a
/// native protocol that needs a key has one, a remote Ollama is authenticated over
/// TLS, SigV4 never travels with a bound API key, Bearer Bedrock has a key or the
/// ambient token, and ambient AWS credentials travel only to the official runtime.
pub(crate) fn check_access(api: Api, root: &Url, options: &Options, key: Option<&str>) -> Result<()> {
    if api == Api::Ollama && key.is_none_or(|k| k.is_empty())
        && !is_loopback(root) {
            return Err("a remote Ollama endpoint requires an API key; configure a profile credential".into());
        }
    match (api, resolve_auth_with(api, options, key)) {
        // SigV4 signs with the ambient AWS credentials: a key would be refused.
        (Api::Bedrock, AuthMode::Sigv4) => {
            if key.is_some_and(|k| !k.is_empty()) {
                return Err("sigv4 does not take an API key; remove the profile credential or choose auth bearer".into());
            }
            // A custom endpoint takes the ambient pair only when the profile says
            // so explicitly, with the region it signs in.
            if !runtime_host(root)
                && !is_loopback(root)
                && !(options.auth == Some(AuthMode::Sigv4) && options.region.is_some())
            {
                return Err(AMBIENT_ORIGIN.into());
            }
        }
        // Bearer Bedrock is the mode that presents a key, or the ambient token.
        (Api::Bedrock, AuthMode::Bearer) if key.is_none_or(|k| k.is_empty()) => {
            if bearer_token().is_none() { return Err(super::MISSING_CREDENTIAL.into()); }
            if !runtime_host(root) && !is_loopback(root) { return Err(AMBIENT_ORIGIN.into()); }
        }
        _ => (),
    }
    Ok(())
}

/// The ambient bearer token of the Bedrock runtime, `AWS_BEARER_TOKEN_BEDROCK`;
/// blank counts as absent.
pub(crate) fn bearer_token() -> Option<String> {
    super::sigv4::ambient("AWS_BEARER_TOKEN_BEDROCK").map(|token| token.trim().to_owned()).filter(|token| !token.is_empty())
}

/// Whether `root` is an official Bedrock runtime host, `bedrock-runtime.<region>
/// .amazonaws.com` or `.amazonaws.com.cn`.
fn runtime_host(root: &Url) -> bool {
    root.host_str()
        .unwrap_or_default()
        .to_ascii_lowercase()
        .strip_prefix("bedrock-runtime.")
        .and_then(|rest| {
            rest.strip_suffix(".amazonaws.com")
                .or_else(|| rest.strip_suffix(".amazonaws.com.cn"))
        })
        .is_some_and(valid_region)
}

/// The region a Bedrock request is signed in: the configured one, else the one the
/// official runtime host names, else `LYON_AWS_REGION`, `AWS_REGION` or
/// `AWS_DEFAULT_REGION`. A configured region the host contradicts is refused.
pub(crate) fn signing_region(url: &Url, configured: Option<&str>) -> Result<String> {
    let from_host = url
        .host_str()
        .unwrap_or_default()
        .to_ascii_lowercase()
        .strip_prefix("bedrock-runtime.")
        .and_then(|rest| {
            rest.strip_suffix(".amazonaws.com")
                .or_else(|| rest.strip_suffix(".amazonaws.com.cn"))
        })
        .filter(|region| valid_region(region))
        .map(str::to_owned);
    match (configured.map(str::to_owned), from_host) {
        (Some(configured), Some(from_host)) if configured != from_host => Err(
            "the endpoint host names another region than the configured one; fix the region or the base"
                .into(),
        ),
        (Some(configured), _) => Ok(configured),
        (None, Some(from_host)) => Ok(from_host),
        (None, None) => ["LYON_AWS_REGION", "AWS_REGION", "AWS_DEFAULT_REGION"]
            .into_iter()
            .find_map(super::sigv4::ambient)
            .map(|region| region.trim().to_owned())
            .filter(|region| valid_region(region))
            .ok_or_else(|| "an AWS region like us-east-1 is required to sign".into()),
    }
}

/// Percent-encodes everything but the RFC 3986 unreserved characters, uppercase hex.
pub(crate) fn percent_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else { out.push_str(&format!("%{byte:02X}")); }
    }
    out
}

impl Api {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Responses => "responses",
            Self::Anthropic => "anthropic",
            Self::Gemini => "gemini",
            Self::Azure => "azure",
            Self::AzureResponses => "azure-responses",
            Self::Ollama => "ollama",
            Self::Bedrock => "bedrock",
        }
    }

    /// A configured selector: trimmed, ASCII case-insensitive; `auto` is not one.
    pub(crate) fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "chat" => Some(Self::Chat),
            "responses" => Some(Self::Responses),
            "anthropic" => Some(Self::Anthropic),
            "gemini" => Some(Self::Gemini),
            "azure" => Some(Self::Azure),
            "azure-responses" => Some(Self::AzureResponses),
            "ollama" => Some(Self::Ollama),
            "bedrock" => Some(Self::Bedrock),
            _ => None,
        }
    }

    /// The OpenAI codec whose decoder reads this protocol's stream; Azure has none
    /// of its own, and the native protocols are read by their adapters.
    pub(crate) fn codec(self) -> Self {
        match self {
            Self::Azure => Self::Chat,
            Self::AzureResponses => Self::Responses,
            other => other,
        }
    }

    /// Whether the legacy Chat/Responses reader handles this protocol's stream.
    pub(crate) fn legacy_codec(self) -> bool {
        matches!(self, Self::Chat | Self::Responses | Self::Azure | Self::AzureResponses)
    }

    /// Whether the protocol has a model listing worth asking for.
    pub(crate) fn listable(self) -> bool {
        !matches!(self, Self::Azure | Self::AzureResponses | Self::Bedrock)
    }

    /// Whether the protocol refuses to run without a credential.
    pub(crate) fn requires_key(self) -> bool {
        matches!(self, Self::Anthropic | Self::Gemini | Self::Azure | Self::AzureResponses)
    }

    /// The protocol an endpoint speaks when nothing pins it: compatibility paths
    /// first, then well-known hosts by their parsed DNS labels, then the OpenAI
    /// Responses model families, else Chat. A model name never selects a native
    /// protocol.
    pub(crate) fn detect(base: &Url, model: &str) -> Self {
        let host = base.host_str().unwrap_or_default().trim_end_matches('.').to_ascii_lowercase();
        let labels: Vec<&str> = host.split('.').collect();
        let path = base.path().trim_end_matches('/');
        let family = || {
            if responses_family(model) { Self::Responses } else { Self::Chat }
        };
        // Explicit OpenAI-compatibility paths stay compatible.
        if path == "/v1beta/openai" || path.starts_with("/v1beta/openai/") { return family(); }
        if is_loopback(base) && base.port() == Some(11434) && (path == "/v1" || path.starts_with("/v1/")) {
            return family();
        }
        let azure = labels.len() >= 3
            && labels[labels.len() - 2..] == ["azure", "com"]
            && matches!(labels[labels.len() - 3], "openai" | "cognitiveservices" | "ai")
            && (labels[labels.len() - 3] != "ai" || labels.len() >= 4 && labels[labels.len() - 4] == "services");
        if azure {
            if path == "/openai/v1" || path.starts_with("/openai/v1/") { return family(); }
            return if path.ends_with("/chat/completions") || path.contains("/deployments/") {
                Self::Azure
            } else if path.ends_with("/responses") || responses_family(model) {
                Self::AzureResponses
            } else {
                Self::Azure
            };
        }
        if host == "api.anthropic.com" { return Self::Anthropic; }
        if host == "generativelanguage.googleapis.com" { return Self::Gemini; }
        let tail = labels.len();
        if labels.first() == Some(&"bedrock-runtime")
            && tail >= 4
            && (labels[tail - 2..] == ["amazonaws", "com"] || labels[tail - 3..] == ["amazonaws", "com", "cn"])
        {
            return Self::Bedrock;
        }
        if is_loopback(base) && base.port() == Some(11434) && matches!(path, "" | "/api" | "/api/chat" | "/api/tags") {
            return Self::Ollama;
        }
        family()
    }
}

fn is_loopback(url: &Url) -> bool {
    url.host_str().is_some_and(|host| {
        host == "localhost" || host.trim_matches(['[', ']']).parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
    })
}

/// The OpenAI model families that speak Responses by default.
pub(crate) fn responses_family(model: &str) -> bool {
    super::detect_capabilities(Api::Chat, model).prefer_responses
}

/// Whether a path segment names an API version (`v1`, `v1beta`, `v2alpha`).
fn versioned(segment: &str) -> bool {
    let digits = segment.strip_prefix('v').unwrap_or("");
    let digits_len = digits.chars().take_while(char::is_ascii_digit).count();
    digits_len > 0 && digits[digits_len..].bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

/// Parses `input` once, before any suffix is removed, and refuses everything but a
/// plain http(s) URL with a host: no userinfo, query, fragment, controls, backslashes
/// or traversal segments.
fn parse_base(input: &str) -> Result<Url> {
    let input = input.trim().trim_end_matches('/');
    if input.chars().any(char::is_control) || input.contains('\\') {
        return Err("invalid model base URL".into());
    }
    let url = Url::parse(input).map_err(|_| "invalid model base URL")?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path_segments().is_some_and(|mut segments| segments.any(|s| matches!(s, "." | ".." | "%2e" | "%2E")))
    {
        return Err("invalid model configuration".into());
    }
    Ok(url)
}

fn join(url: &Url, suffix: &str) -> Url {
    let mut url = url.clone();
    url.set_path(&format!("{}/{}", url.path().trim_end_matches('/'), suffix));
    url
}

/// The normalized root of `base` for `api`: the parsed URL with only the terminal
/// suffixes that protocol recognizes stripped, and the version segment appended
/// when a native root came without one. Reverse-proxy prefixes stay.
pub(crate) fn root(api: Api, base: &str) -> Result<Url> {
    let mut url = parse_base(base)?;
    let path = url.path().trim_end_matches('/').to_owned();
    let strip = |suffixes: &[&str]| -> String {
        suffixes.iter().find_map(|suffix| path.strip_suffix(suffix)).unwrap_or(&path).trim_end_matches('/').to_owned()
    };
    let path = match api {
        Api::Chat | Api::Responses => strip(&["/chat/completions", "/responses", "/models"]),
        Api::Anthropic => {
            let path = strip(&["/messages", "/models"]);
            append_version(&path, "/v1")
        }
        Api::Gemini => {
            // `/models`, and the copied `/models/{id}:streamGenerateContent` routes.
            let mut segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
            let method_route = segments.len() >= 2
                && segments[segments.len() - 2] == "models"
                && segments.last().is_some_and(|last| {
                    last.strip_suffix(":generateContent")
                        .or_else(|| last.strip_suffix(":streamGenerateContent"))
                        .is_some_and(|id| !id.is_empty())
                });
            if method_route { segments.pop(); }
            let path = if segments.is_empty() { String::new() } else { format!("/{}", segments.join("/")) };
            let path = path.strip_suffix("/models").unwrap_or(&path).to_owned();
            append_version(&path, "/v1beta")
        }
        Api::Azure | Api::AzureResponses => azure_prefix(&path, api == Api::AzureResponses),
        Api::Ollama => strip(&["/api/chat", "/api/tags", "/api", "/v1"]),
        Api::Bedrock => {
            let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
            let n = segments.len();
            if n >= 3 && segments[n - 3] == "model" && segments[n - 1] == "converse-stream" {
                segments[..n - 3].join("/")
            } else { path.clone() }
        }
    };
    let path = if path.is_empty() { "/".to_owned() } else { path };
    url.set_path(&path);
    Ok(url)
}

fn append_version(path: &str, version: &str) -> String {
    let last = path.rsplit('/').next().unwrap_or("");
    if versioned(last) { path.to_owned() } else { format!("{path}{version}") }
}

/// Azure roots fold to the prefix before the `/openai` path segment (so a
/// reverse-proxy segment such as `/openai-proxy` stays); an explicit v1 root keeps
/// its `/openai/v1` so the Responses route can honour it.
fn azure_prefix(path: &str, responses: bool) -> String {
    let Some(at) = path
        .match_indices("/openai")
        .map(|(at, _)| at)
        .find(|&at| path.as_bytes().get(at + "/openai".len()).is_none_or(|&b| b == b'/'))
    else {
        return path.to_owned();
    };
    let prefix = &path[..at];
    let rest = &path[at..];
    if responses && (rest == "/openai/v1" || rest == "/openai/v1/responses") {
        return format!("{prefix}/openai/v1");
    }
    prefix.to_owned()
}

/// Checks a model id before it is placed in a path: nonempty, no controls, no
/// pre-escaped or path/query syntax; Gemini allows one leading `models/`, Azure and
/// Gemini refuse a slash, Bedrock takes a raw ARN slash (encoded later).
pub(crate) fn check_model_id(api: Api, model: &str) -> Result<()> {
    let trimmed = model.strip_prefix("models/").unwrap_or(model);
    let trimmed = trimmed.strip_prefix("models/").unwrap_or(trimmed);
    if model.trim().is_empty()
        || matches!(trimmed, "." | "..")
        || trimmed.chars().any(|c| c.is_control() || matches!(c, '%' | '?' | '#' | '\\'))
        || (matches!(api, Api::Gemini | Api::Azure | Api::AzureResponses) && trimmed.contains('/'))
        || (api == Api::Gemini && model.starts_with("models/models/"))
        || trimmed.len() > 1024
    {
        return Err("invalid model ID for this protocol".into());
    }
    Ok(())
}

/// A configured value that is not an HTTP header value: never sent, never named.
#[derive(Debug)]
pub(crate) struct InvalidHeader;

impl fmt::Display for InvalidHeader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid model configuration")
    }
}

impl std::error::Error for InvalidHeader {}

/// Percent-encodes a raw model id for one path segment; a Bedrock ARN keeps its
/// slash, encoded once.
fn model_segment(model: &str) -> String {
    let model = model.strip_prefix("models/").unwrap_or(model);
    percent_encode(model)
}

/// The headers of one attempt over `url` with exactly `body` bytes. Every protocol
/// but Bedrock is [`Route::headers`]; Bedrock resolves its credential now, per
/// attempt: Bearer with the bound key or the ambient token, or a SigV4 signature
/// over these bytes at this instant. Every secret the attempt carries joins
/// `secrets`, so nothing of it can come back through a reply.
pub(crate) fn attempt_headers(
    route: &Route,
    url: &Url,
    body: &[u8],
    key: Option<&str>,
    secrets: &mut Secrets,
) -> Result<header::HeaderMap> {
    if route.api != Api::Bedrock { return route.headers(key); }
    if route.auth == AuthMode::Sigv4 {
        let credentials = super::sigv4::Credentials::from_env()?;
        let region = signing_region(url, route.region.as_deref())?;
        let signed = super::sigv4::sign("POST", url, body, &region, &credentials, std::time::SystemTime::now())?;
        for secret in credentials.secrets() { secrets.add(secret); }
        secrets.add(&signed.signature);
        let mut headers = route.headers(None)?;
        headers.extend(signed.headers);
        return Ok(headers);
    }
    let bearer = key.filter(|k| !k.is_empty()).map(str::to_owned).or_else(bearer_token);
    let Some(token) = bearer.as_deref().filter(|t| !t.is_empty()) else {
        return Err(super::MISSING_CREDENTIAL.into());
    };
    secrets.add(token);
    route.headers(Some(token))
}

/// The regional Bedrock root: the partition follows the region's `cn-` prefix.
pub(crate) fn bedrock_root(region: &str) -> String {
    let partition = if region.starts_with("cn-") { "com.cn" } else { "com" };
    format!("https://bedrock-runtime.{region}.amazonaws.{partition}")
}

/// The resolved auth mode of a route knowing its bound key: the configured one,
/// else the protocol default. On Bedrock, `auto` is Bearer with a bound key or the
/// ambient bearer token, else SigV4.
pub(crate) fn resolve_auth_with(api: Api, options: &Options, key: Option<&str>) -> AuthMode {
    options.auth.unwrap_or(match api {
        Api::Anthropic | Api::Gemini | Api::Azure | Api::AzureResponses => AuthMode::ApiKey,
        Api::Bedrock if key.is_some_and(|k| !k.is_empty()) || bearer_token().is_some() => {
            AuthMode::Bearer
        }
        Api::Bedrock => AuthMode::Sigv4,
        _ => AuthMode::Bearer,
    })
}

/// [`resolve_auth_with`] of a route whose key is not at hand.
pub(crate) fn resolve_auth(api: Api, options: &Options) -> AuthMode {
    resolve_auth_with(api, options, None)
}

/// Where an inference request for `api` goes at `root`, speaking to `model`.
pub(crate) fn route(api: Api, root: &Url, model: &str, options: &Options, key: Option<&str>) -> Result<Route> {
    options.validate()?;
    check_model_id(api, model)?;
    let auth = resolve_auth_with(api, options, key);
    Ok(match api {
        Api::Chat => Route::new(api, join(root, "chat/completions"), Framing::Sse, auth, options),
        Api::Responses => Route::new(api, join(root, "responses"), Framing::Sse, auth, options),
        Api::Anthropic => Route::new(api, join(root, "messages"), Framing::Sse, auth, options),
        Api::Gemini => {
            let mut url = join(root, &format!("models/{}:streamGenerateContent", model_segment(model)));
            url.query_pairs_mut().append_pair("alt", "sse");
            Route::new(api, url, Framing::Sse, auth, options)
        }
        Api::Azure => {
            let prefix = root.path().trim_end_matches('/');
            let prefix = prefix.strip_suffix("/openai/v1").unwrap_or(prefix);
            let mut url = root.clone();
            url.set_path(&format!("{prefix}/openai/deployments/{}/chat/completions", model_segment(model)));
            url.query_pairs_mut().append_pair("api-version", options.azure_version(api));
            Route::new(api, url, Framing::Sse, auth, options)
        }
        Api::AzureResponses => {
            let prefix = root.path().trim_end_matches('/');
            let suffix = if prefix.ends_with("/openai/v1") { "/responses" } else { "/openai/responses" };
            let mut url = root.clone();
            url.set_path(&format!("{prefix}{suffix}"));
            url.query_pairs_mut().append_pair("api-version", options.azure_version(api));
            Route::new(api, url, Framing::Sse, auth, options)
        }
        Api::Ollama => Route::new(api, join(root, "api/chat"), Framing::Ndjson, auth, options),
        Api::Bedrock => Route::new(
            api,
            join(root, &format!("model/{}/converse-stream", model_segment(model))),
            Framing::EventStream,
            auth,
            options,
        ),
    })
}

/// The models listing URL of a root; `None` where the protocol has no listing.
pub(crate) fn models_route(api: Api, root: &Url) -> Option<Url> {
    match api {
        Api::Chat | Api::Responses | Api::Anthropic | Api::Gemini => Some(join(root, "models")),
        Api::Ollama => Some(join(root, "api/tags")),
        Api::Azure | Api::AzureResponses | Api::Bedrock => None,
    }
}

/// The root as the replay source sees it: lowercase scheme and host, the effective
/// port, and the case-sensitive path.
pub(crate) fn normalized_root(root: &Url) -> String {
    let mut out = format!("{}://{}", root.scheme(), root.host_str().unwrap_or_default());
    if let Some(port) = root.port() { out.push_str(&format!(":{port}")); }
    out.push_str(root.path().trim_end_matches('/'));
    out
}

/// The credential scope of one resolved account: a SHA-256 digest over the actual
/// secret material (explicit key, ambient Bedrock bearer token, or the AWS SigV4
/// triple), never plaintext and never collapsing distinct credentials to one
/// `anonymous` bucket. Missing material gets a fixed auth-specific tag.
pub(crate) fn credential_scope_resolved(api: Api, auth: AuthMode, key: Option<&str>) -> String {
    use sha2::{Digest, Sha256};
    let digest = |tag: &str, parts: &[&str]| -> String {
        let mut hash = Sha256::new();
        hash.update(tag.as_bytes());
        for part in parts {
            hash.update([0]);
            hash.update(part.as_bytes());
        }
        format!("{}:{:x}", tag, hash.finalize())
    };
    match auth {
        AuthMode::Sigv4 => match super::sigv4::Credentials::from_env() {
            Ok(credentials) => {
                let parts: Vec<&str> = credentials.secrets().collect();
                digest("sigv4", &parts)
            }
            Err(_) => "sigv4-missing".to_owned(),
        },
        AuthMode::Bearer => {
            let explicit = key.filter(|k| !k.is_empty());
            let ambient = if explicit.is_none() && api == Api::Bedrock { bearer_token() } else { None };
            match explicit.map(str::to_owned).or(ambient) {
                Some(token) => digest("bearer", &[token.as_str()]),
                None => "unauth:bearer".to_owned(),
            }
        }
        _ => match key.filter(|k| !k.is_empty()) {
            Some(key) => digest("key", &[key]),
            None => "unauth:key".to_owned(),
        },
    }
}

/// The identity a native replay is bound to: a SHA-256 over the NUL-separated api,
/// normalized root, model, version, region, profile, auth mode and credential scope.
pub(crate) fn native_source(api: Api, root: &Url, model: &str, route: &Route, profile: &str, key: Option<&str>) -> String {
    use sha2::{Digest, Sha256};
    let parts = [
        api.label().to_owned(),
        normalized_root(root),
        model.to_owned(),
        route.version.clone().unwrap_or_default(),
        route.region.clone().unwrap_or_default(),
        profile.to_owned(),
        route.auth.label().to_owned(),
        credential_scope_resolved(api, route.auth, key),
    ];
    let mut hash = Sha256::new();
    for (i, part) in parts.iter().enumerate() {
        if i > 0 { hash.update([0]); }
        hash.update(part.as_bytes());
    }
    format!("{:x}", hash.finalize())
}

/// The model-cache key of a native listing: the same identity minus model and profile.
pub(crate) fn list_scope(api: Api, root: &Url, options: &Options, key: Option<&str>) -> String {
    let route = Route {
        api,
        url: root.clone(),
        framing: Framing::Sse,
        auth: resolve_auth_with(api, options, key),
        version: options.api_version.clone(),
        region: options.region.clone(),
    };
    native_source(api, root, "", &route, "", key)
}
include!("wire/streaming.rs");
#[cfg(test)]
#[path = "wire/tests/mod.rs"]
mod tests;
