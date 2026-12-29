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
    if api == Api::Ollama && key.is_none_or(|k| k.is_empty()) {
        if !is_loopback(root) {
            return Err("a remote Ollama endpoint requires an API key; configure a profile credential".into());
        }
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

/// Bounded SSE splitter: CR, LF and CRLF line ends (a split CR waits for the next
/// chunk), one leading BOM, comments, `event:` and several `data:` lines joined by LF
/// per blank-delimited event, and the final buffered event at EOF.
#[derive(Default)]
pub(super) struct Sse {
    lines: StreamLines,
    event: Option<String>,
    data: Vec<String>,
    size: usize,
}

impl Sse {
    pub(super) fn push(&mut self, chunk: &[u8]) -> Result<Vec<(Option<String>, String)>> {
        let mut out = Vec::new();
        let mut lines = std::mem::take(&mut self.lines);
        let result = lines.feed(chunk, "model stream event too large", |line| {
            if let Some(event) = self.line(&line)? { out.push(event); }
            Ok(())
        });
        self.lines = lines;
        result?;
        Ok(out)
    }

    pub(super) fn finish(&mut self) -> Result<Option<(Option<String>, String)>> {
        if let Some(line) = self.lines.finish() { self.line(&line)?; }
        self.take_event()
    }

    fn line(&mut self, bytes: &[u8]) -> Result<Option<(Option<String>, String)>> {
        let text = stream_text(bytes)?;
        if text.is_empty() { return self.take_event(); }
        if text.starts_with(':') { return Ok(None); }
        let (field, value) = text.split_once(':').unwrap_or((text, ""));
        let value = value.strip_prefix(' ').unwrap_or(value);
        match field {
            "data" => {
                self.size = self.size.saturating_add(value.len());
                if self.size > EVENT_LIMIT { return Err("model stream event too large".into()); }
                self.data.push(value.to_owned());
            }
            "event" => self.event = Some(value.to_owned()),
            _ => (),
        }
        Ok(None)
    }

    fn take_event(&mut self) -> Result<Option<(Option<String>, String)>> {
        self.size = 0;
        if self.data.is_empty() {
            self.event = None;
            return Ok(None);
        }
        let data = std::mem::take(&mut self.data).join("\n");
        Ok(Some((self.event.take(), data)))
    }
}

/// Newline-delimited JSON splitter: blank lines skipped, CRLF allowed, and the final
/// unterminated line returned at EOF.
#[derive(Default)]
pub(super) struct Ndjson(StreamLines);

impl Ndjson {
    pub(super) fn push(&mut self, chunk: &[u8]) -> Result<Vec<Vec<u8>>> {
        let mut out = Vec::new();
        self.0.feed(chunk, "model stream record too large", |line| {
            if !line.is_empty() { out.push(line); }
            Ok(())
        })?;
        Ok(out)
    }

    pub(super) fn finish(&mut self) -> Option<Vec<u8>> { self.0.finish() }
}

const BOM: [u8; 3] = [0xEF, 0xBB, 0xBF];

#[derive(Default)]
struct StreamLines {
    line: Vec<u8>,
    /// Leading BOM bytes matched so far; 3 once the stream start is settled.
    bom: u8,
    pending_cr: bool,
}

impl StreamLines {
    fn feed(&mut self, chunk: &[u8], overflow: &'static str, mut emit: impl FnMut(Vec<u8>) -> Result<()>) -> Result<()> {
        let mut rest = chunk;
        while self.bom < 3 && !rest.is_empty() {
            if rest[0] == BOM[usize::from(self.bom)] {
                self.bom += 1;
                rest = &rest[1..];
            } else {
                self.line.extend_from_slice(&BOM[..usize::from(self.bom)]);
                self.bom = 3;
            }
        }
        if self.pending_cr && !rest.is_empty() {
            self.pending_cr = false;
            if let Some(after) = rest.strip_prefix(b"\n") { rest = after; }
        }
        while let Some(at) = rest.iter().position(|&b| b == b'\n' || b == b'\r') {
            let (piece, tail) = rest.split_at(at);
            self.line.extend_from_slice(piece);
            let line = std::mem::take(&mut self.line);
            emit(line)?;
            rest = &tail[1..];
            if tail[0] == b'\r' {
                if let Some(after) = rest.strip_prefix(b"\n") {
                    rest = after;
                } else if rest.is_empty() { self.pending_cr = true; }
            }
        }
        self.line.extend_from_slice(rest);
        if self.line.len() > EVENT_LIMIT { return Err(overflow.into()); }
        Ok(())
    }

    pub(super) fn finish(&mut self) -> Option<Vec<u8>> {
        if self.bom < 3 {
            self.line.extend_from_slice(&BOM[..usize::from(self.bom)]);
            self.bom = 3;
        }
        if self.line.is_empty() { return None; }
        Some(std::mem::take(&mut self.line))
    }
}

/// Partial usage reports replace only the counters they actually carry.
pub(super) struct Counters<const N: usize>([u64; N]);

impl<const N: usize> Default for Counters<N> { fn default() -> Self { Self([0; N]) } }

impl<const N: usize> Counters<N> {
    pub(super) fn merge(&mut self, usage: &Value, fields: [&str; N]) {
        for (slot, field) in self.0.iter_mut().zip(fields) {
            if let Some(n) = usage.get(field).and_then(Value::as_u64) { *slot = n; }
        }
    }

    pub(super) fn values(&self) -> [u64; N] { self.0 }
}

pub(super) fn block_index(value: &Value, limit: usize) -> Result<usize> {
    value.as_u64().and_then(|n| usize::try_from(n).ok()).filter(|n| *n < limit)
        .ok_or_else(|| "invalid model stream index".into())
}

pub(super) fn require_started(started: bool) -> Result<()> {
    if !started { return Err("model stream data before message start".into()); }
    Ok(())
}

/// What an adapter may send while decoding: public text (held back far enough that
/// no secret can be completed by a later delta) and thinking progress, each once.
pub(super) struct Out<'a> {
    pub secrets: &'a Secrets,
    thought: Option<Thought>,
    display: crate::render::Escape,
    thought_pending: String,
    pending: String,
    pub content: String,
    pub emitted: bool,
}

impl<'a> Out<'a> {
    pub(super) fn new(secrets: &'a Secrets, visible: Option<bool>, requested: Instant) -> Self {
        Self {
            secrets,
            thought: visible.map(|visible| Thought::new(visible, requested)),
            display: Default::default(),
            thought_pending: String::new(),
            pending: String::new(),
            content: String::new(),
            emitted: false,
        }
    }

    /// Public text: kept whole on the message, released to the UI minus the tail
    /// that could be the start of a secret. The first public text ends thinking.
    pub(super) async fn text(&mut self, text: &str, tx: &Sender<Event>) -> Result<()> {
        if text.is_empty() { return Ok(()); }
        self.end_thought(tx).await?;
        self.content.push_str(text);
        self.emitted = true;
        self.pending.push_str(&self.display.filter(text));
        if self.secrets.reflected(&self.pending) { return Err("model returned a credential".into()); }
        let keep = self.secrets.safe_prefix(&self.pending);
        let (head, tail) = self.pending.split_at(keep);
        super::send_text(tx, head).await?;
        let tail = tail.to_owned();
        self.pending = tail;
        Ok(())
    }

    /// Thinking progress: display only, held to the literal check and to the same
    /// tail hold-back as public text, so no secret completes across two parts.
    pub(super) async fn thinking(&mut self, part: &str, tx: &Sender<Event>) -> Result<()> {
        if part.is_empty() { return Ok(()); }
        // Hidden thinking is still checked: a credential in it fails the reply.
        self.thought_pending.push_str(part);
        if self.secrets.reflected(&self.thought_pending) {
            return Err("model returned a credential".into());
        }
        let keep = self.secrets.safe_prefix(&self.thought_pending);
        let (head, tail) = self.thought_pending.split_at(keep);
        let head = head.to_owned();
        self.thought_pending = tail.to_owned();
        if let Some(thought) = &mut self.thought {
            self.emitted = true;
            let key = self.secrets.items.first().map(String::as_str);
            thought.push(&head, key, tx).await?;
        }
        Ok(())
    }

    /// Ends the thinking phase at the first public text or call; the held tail
    /// goes out only when the whole thought is known to carry no secret.
    pub(super) async fn end_thought(&mut self, tx: &Sender<Event>) -> Result<()> {
        if let Some(mut thought) = self.thought.take() {
            let tail = std::mem::take(&mut self.thought_pending);
            if self.secrets.reflected(&tail) { return Err("model returned a credential".into()); }
            let key = self.secrets.items.first().map(String::as_str);
            thought.push(&tail, key, tx).await?;
            thought.finish(tx).await?;
        }
        Ok(())
    }

    /// Releases the held tail once the stream is known to be complete.
    /// Messages and Converse share stop reasons and assistant history shape.
    pub(super) async fn finish_blocks(
        &mut self, tx: &Sender<Event>, stop: Option<&str>, (text, calls, parts): (String, Vec<Value>, Vec<Value>), usage: Usage,
    ) -> Result<Reply> {
        let cut = stop == Some("max_tokens") && !text.trim().is_empty();
        // A call still being streamed when the limit hit has cut arguments: dropped
        // with the rest of the unfinished turn, the text is what stays.
        let calls = if cut { Vec::new() } else { calls };
        match (stop, calls.is_empty()) {
            (Some("end_turn" | "stop_sequence"), true) | (Some("tool_use"), false) => (),
            _ if cut => (),
            _ => return Err("model response incomplete or rejected".into()),
        }
        if text.is_empty() && calls.is_empty() { return Err("empty model response".into()); }
        self.end_thought(tx).await?;
        self.flush(tx).await?;
        let mut message = json!({"role":"assistant", "content":text});
        if cut { message["lyon_truncated"] = Value::Bool(true); }
        if !calls.is_empty() { message["tool_calls"] = Value::Array(calls); }
        self.secrets.reject(&message)?;
        self.emitted = true;
        Ok(Reply { message, usage, parts })
    }

    pub(super) async fn flush(&mut self, tx: &Sender<Event>) -> Result<()> {
        if self.secrets.reflected(&self.content) { return Err("model returned a credential".into()); }
        let pending = std::mem::take(&mut self.pending);
        super::send_text(tx, &pending).await
    }
}

/// What a native decode produced: the OpenAI-shaped assistant message, the usage
/// the provider reported and the replay parts in provider order.
#[derive(Debug)]
pub(super) struct Reply {
    pub message: Value,
    pub usage: Usage,
    pub parts: Vec<Value>,
}

/// Reads a native stream to the end through the one retry loop's limits: 32 MiB of
/// decoded body, bounded events, a failure before any output reported as
/// [`FirstDelta`] so the caller may try again. An adapter that has seen its terminal
/// event returns the reply; the others read to a clean EOF.
pub(super) async fn read_native(
    response: Response,
    route: &Route,
    secrets: &Secrets,
    ids: super::history::Ids,
    progress: Option<bool>,
    requested: Instant,
    tx: &Sender<Event>,
) -> Result<Reply> {
    let media = media_type(&response);
    let mut state = Native::new(route.api, secrets, ids, progress, requested);
    // Anthropic and Gemini fall back to one JSON document only when they say so;
    // Ollama servers answer NDJSON under several types or none at all; Bedrock's
    // event stream has no fallback.
    let whole_json = !matches!(route.api, Api::Ollama | Api::Bedrock) && media == JSON;
    let mut stream = response.bytes_stream();
    let mut body = Vec::new();
    let mut sse = Sse::default();
    let mut ndjson = Ndjson::default();
    let mut events = super::eventstream::EventStream::default();
    let mut total = 0usize;
    while let Some(chunk) = stream.next().await {
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(error) => return interrupted(state.emitted(), state.usage(), error.is_timeout()),
        };
        total = total.checked_add(chunk.len()).ok_or("model response too large")?;
        if total > LIMIT { return Err("model response too large".into()); }
        if whole_json {
            body.extend_from_slice(&chunk);
            continue;
        }
        match route.framing {
            Framing::Sse => {
                let parsed = sse.push(&chunk).map_err(|e| precommit(state.emitted(), state.usage(), e))?;
                for (name, data) in parsed {
                    match state.event(name.as_deref(), &data, tx).await {
                        Ok(Some(reply)) => return Ok(reply),
                        Ok(None) => (),
                        Err(error) => return Err(precommit(state.emitted(), state.usage(), error)),
                    }
                }
            }
            Framing::Ndjson => {
                let lines = ndjson.push(&chunk).map_err(|e| precommit(state.emitted(), state.usage(), e))?;
                for line in lines {
                    match state.record(&line, tx).await {
                        Ok(Some(reply)) => return Ok(reply),
                        Ok(None) => (),
                        Err(error) => return Err(precommit(state.emitted(), state.usage(), error)),
                    }
                }
            }
            Framing::EventStream => {
                for frame in events.push(&chunk).map_err(|e| precommit(state.emitted(), state.usage(), e))? {
                    match state.frame(frame, tx).await {
                        Ok(reply) => {
                            if let Some(reply) = reply { return Ok(reply); }
                        }
                        // A retryable exception before any output is a first-delta
                        // fault, so the retry loop may try the same route again;
                        // output from an earlier frame in this chunk forbids that.
                        Err(error) => return Err(precommit(state.emitted(), state.usage(), error)),
                    }
                }
            }
        }
    }
    if whole_json {
        if body.is_empty() { return Err(truncated_before_output(Usage::default()).into()); }
        let value: Value = serde_json::from_slice(&body).map_err(|_| "invalid model JSON response")?;
        return state.whole(&value, tx).await;
    }
    match route.framing {
        Framing::Sse => match sse.finish() {
            Ok(Some((name, data))) => match state.event(name.as_deref(), &data, tx).await {
                Ok(Some(reply)) => return Ok(reply),
                Ok(None) => (),
                Err(error) => return Err(precommit(state.emitted(), state.usage(), error)),
            },
            Ok(None) => (),
            Err(error) => return Err(precommit(state.emitted(), state.usage(), error)),
        },
        Framing::Ndjson => {
            if let Some(line) = ndjson.finish() {
                match state.record(&line, tx).await {
                    Ok(Some(reply)) => return Ok(reply),
                    Ok(None) => (),
                    Err(error) => return Err(precommit(state.emitted(), state.usage(), error)),
                }
            }
        }
        Framing::EventStream => { events.finish().map_err(|e| precommit(state.emitted(), state.usage(), e))?; }
    }
    let emitted = state.emitted();
    let usage = state.usage();
    state.finish(tx).await.map_err(|error| precommit(emitted, usage, error))
}

fn truncated_before_output(usage: Usage) -> FirstDelta {
    FirstDelta { text: "truncated model stream".to_owned(), timeout: false, usage }
}

/// A native SSE event or NDJSON record that did not parse; `truncated` records
/// whether the JSON value itself ended mid-value at clean EOF.
#[derive(Debug)]
struct InvalidStreamJson {
    truncated: bool,
}

impl fmt::Display for InvalidStreamJson {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid model stream JSON")
    }
}

impl std::error::Error for InvalidStreamJson {}

fn parse_stream_json(text: &str) -> Result<Value> {
    serde_json::from_str(text)
        .map_err(|error| InvalidStreamJson { truncated: error.is_eof() }.into())
}

/// A native SSE line or NDJSON record that was not UTF-8; `truncated` records
/// whether a valid prefix ended in an incomplete codepoint at clean EOF.
#[derive(Debug)]
struct InvalidStreamUtf8 {
    truncated: bool,
}

impl fmt::Display for InvalidStreamUtf8 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid UTF-8 in model stream")
    }
}

impl std::error::Error for InvalidStreamUtf8 {}

fn stream_text(bytes: &[u8]) -> Result<&str> {
    std::str::from_utf8(bytes)
        .map_err(|error| InvalidStreamUtf8 { truncated: error.error_len().is_none() }.into())
}

/// A retryable in-stream exception or a truncated stream that arrived before any
/// output is worth another attempt, so it becomes a [`FirstDelta`]; after output,
/// and for every malformed framing fault, the error stays final.
fn precommit(emitted: bool, usage: Usage, error: Failure) -> Failure {
    if emitted { return final_error(usage, error); }
    if let Some(fault) = error.downcast_ref::<super::eventstream::Fault>() {
        if fault.retryable || fault.text == "truncated model stream" {
            return FirstDelta { text: fault.text.clone(), timeout: false, usage }.into();
        }
        return final_error(usage, error);
    }
    let truncated = error.downcast_ref::<InvalidStreamJson>().is_some_and(|error| error.truncated)
        || error.downcast_ref::<InvalidStreamUtf8>().is_some_and(|error| error.truncated)
        || error.to_string() == "truncated model stream";
    if truncated {
        truncated_before_output(usage).into()
    } else {
        final_error(usage, error)
    }
}

/// A fault that cannot be retried - before output, such as an error event after a
/// `message_start` that already reported usage, as well as after it - stays final and
/// carries the usage the provider already reported so those tokens are settled, not
/// refunded. Only local faults (a closed receiver, the final failure marker) are left
/// unwrapped.
fn final_error(usage: Usage, error: Failure) -> Failure {
    if error.downcast_ref::<super::StreamFailure>().is_some()
        || error.downcast_ref::<super::FinalFailure>().is_some()
        || error.to_string() == "model output receiver closed"
    {
        return error;
    }
    super::StreamFailure { text: error.to_string(), usage, remote: true }.into()
}

fn interrupted(emitted: bool, usage: Usage, timeout: bool) -> crate::Result<Reply> {
    if emitted {
        return Err(super::StreamFailure {
            text: "model response interrupted".to_owned(),
            usage,
            remote: true,
        }
        .into());
    }
    // Never formatted: the transport error can include the request URL.
    Err(FirstDelta {
        text: if timeout { super::STREAM_TIMEOUT.to_owned() } else { "model response interrupted".to_owned() },
        timeout,
        usage,
    }
    .into())
}

/// One native decoder per protocol; an exhaustive match, no trait objects. `Some`
/// from an event means the terminal event arrived and the reply is complete.
enum Native<'a> {
    Anthropic(super::anthropic::State<'a>),
    Gemini(super::gemini::State<'a>),
    Ollama(super::ollama::State<'a>),
    Bedrock(super::bedrock::State<'a>),
}

impl<'a> Native<'a> {
    fn new(api: Api, secrets: &'a Secrets, ids: super::history::Ids, progress: Option<bool>, requested: Instant) -> Self {
        match api {
            Api::Anthropic => {
                Self::Anthropic(super::anthropic::State::new(secrets, progress, requested))
            }
            Api::Gemini => {
                Self::Gemini(super::gemini::State::new(secrets, ids, progress, requested))
            }
            Api::Ollama => {
                Self::Ollama(super::ollama::State::new(secrets, ids, progress, requested))
            }
            Api::Bedrock => { Self::Bedrock(super::bedrock::State::new(secrets, progress, requested)) }
            // The OpenAI codecs never reach this reader.
            Api::Chat | Api::Responses | Api::Azure | Api::AzureResponses => {
                unreachable!("native reader on an OpenAI codec")
            }
        }
    }

    fn emitted(&self) -> bool {
        match self {
            Self::Anthropic(state) => state.out.emitted,
            Self::Gemini(state) => state.out.emitted,
            Self::Ollama(state) => state.out.emitted,
            Self::Bedrock(state) => state.out.emitted,
        }
    }

    fn usage(&self) -> Usage {
        match self {
            Self::Anthropic(state) => state.usage(),
            Self::Gemini(state) => state.usage(),
            Self::Ollama(state) => state.usage(),
            Self::Bedrock(state) => state.usage(),
        }
    }

    async fn event(&mut self, name: Option<&str>, data: &str, tx: &Sender<Event>) -> Result<Option<Reply>> {
        let value: Value = parse_stream_json(data)?;
        match self {
            Self::Anthropic(state) => state.event(name, &value, tx).await,
            Self::Gemini(state) => state.event(&value, tx).await,
            Self::Ollama(_) | Self::Bedrock(_) => Err("invalid model stream framing".into()),
        }
    }

    async fn record(&mut self, line: &[u8], tx: &Sender<Event>) -> Result<Option<Reply>> {
        match self {
            Self::Ollama(state) => {
                let text = stream_text(line)?;
                let value: Value = parse_stream_json(text)?;
                state.record(&value, tx).await
            }
            Self::Anthropic(_) | Self::Gemini(_) | Self::Bedrock(_) => {
                Err("invalid model stream framing".into())
            }
        }
    }

    /// One verified event stream frame; the reply comes from `finish` at EOF.
    async fn frame(&mut self, frame: super::eventstream::Frame, tx: &Sender<Event>) -> Result<Option<Reply>> {
        match self {
            Self::Bedrock(state) => state.event(frame, tx).await,
            Self::Anthropic(_) | Self::Gemini(_) | Self::Ollama(_) => {
                Err("invalid model stream framing".into())
            }
        }
    }

    async fn whole(&mut self, value: &Value, tx: &Sender<Event>) -> Result<Reply> {
        match self {
            Self::Anthropic(state) => state.whole(value, tx).await,
            Self::Gemini(state) => state.whole(value, tx).await,
            Self::Ollama(state) => state
                .record(value, tx)
                .await?
                .ok_or_else(|| "model stream ended without a terminal record".into()),
            Self::Bedrock(_) => Err("invalid model stream framing".into()),
        }
    }

    async fn finish(mut self, tx: &Sender<Event>) -> Result<Reply> {
        match &mut self {
            Self::Anthropic(state) => state.finish(tx).await,
            Self::Gemini(state) => state.finish(tx).await,
            Self::Ollama(state) => state.finish(tx).await,
            Self::Bedrock(state) => state.finish(tx).await,
        }
    }
}

/// The media type of a response, parameters ignored, lowercase.
pub(super) fn media_type(response: &Response) -> String {
    response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

/// Pages a native listing may walk at most.
pub(crate) const LIST_PAGE_LIMIT: usize = LIST_PAGES;

/// A listing id: printable, bounded, and cleared of control and bidi characters.
pub(crate) fn safe_list_id(id: &str) -> bool { super::safe_id(id) }

/// The thinking token budget an effort level asks for, where a protocol takes one.
pub(crate) fn thinking_budget(effort: crate::Effort) -> u32 {
    match effort {
        crate::Effort::None => 0,
        crate::Effort::Minimal => 1024,
        crate::Effort::Low => 1024,
        crate::Effort::Medium => 4096,
        crate::Effort::High => 8192,
        crate::Effort::XHigh | crate::Effort::Max => 16384,
    }
}

/// Whether an effort level is a request for thinking at all.
pub(crate) fn thinking_on(effort: crate::Effort) -> bool { effort != crate::Effort::None }

const ENVELOPE_LIMIT: usize = 8 * 1024 * 1024;

/// The replay envelope of `parts`: version 1, this protocol, this source, the
/// parts in provider order. Bounded at 8 MiB; signed data is never truncated.
pub(crate) fn envelope(api: Api, source: &str, parts: &[Value]) -> Result<Value> {
    let envelope = json!({"v": 1, "api": api.label(), "source": source, "parts": parts});
    if serde_json::to_vec(&envelope).map_err(|_| "invalid native history")?.len() > ENVELOPE_LIMIT {
        return Err("native replay envelope too large".into());
    }
    Ok(envelope)
}

const ERROR_TEXT: usize = 200;
const ERROR_CODE: usize = 64;

/// A provider error's message: the first string the `pointers` find, redacted,
/// control-free, at most 200 characters, and dropped when it still looks like a
/// credential or a URL with userinfo. Never the raw body.
pub(super) fn error_message(secrets: &Secrets, value: &Value, pointers: &[&str]) -> Option<String> {
    let raw = pointers.iter().find_map(|pointer| value.pointer(pointer).and_then(Value::as_str))?;
    let clean = secrets.redact(raw);
    let mut clean: String = clean.chars().filter(|c| !c.is_control()).collect();
    clean = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    clean = redact_fields(&clean);
    // Native vendor keys (`AIza…`, `AKIA…`) have shapes the generic check does not know.
    if clean.is_empty()
        || credential_shape(&clean)
        || crate::progress::credential_bearing(&clean, None)
        || secrets.reflected(&clean)
    {
        return None;
    }
    let mut cut: String = clean.chars().take(ERROR_TEXT).collect();
    cut.truncate(secrets.safe_prefix(&cut));
    (!cut.trim().is_empty()).then_some(cut)
}

/// A provider error's code: an allowlisted `[A-Za-z0-9_.-]{1,64}` token, nothing else.
pub(super) fn error_code(value: &Value, pointers: &[&str]) -> Option<String> {
    pointers
        .iter()
        .find_map(|pointer| match value.pointer(pointer) {
            Some(Value::String(code)) => Some(code.clone()),
            Some(Value::Number(code)) => Some(code.to_string()),
            _ => None,
        })
        .filter(|code| {
            !code.is_empty()
                && code.len() <= ERROR_CODE
                && code.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
        })
}

pub(super) fn stream_error(message: Option<String>, code: Option<String>) -> Failure {
    match (message, code) {
        (Some(message), Some(code)) => format!("model stream error ({code}): {message}"),
        (Some(message), None) => format!("model stream error: {message}"),
        (None, Some(code)) => format!("model stream error ({code})"),
        (None, None) => "model stream error".to_owned(),
    }.into()
}

/// The text with the value after a credential-carrying header or parameter name
/// replaced: `x-api-key: …`, `Authorization: Bearer …`, `Credential=…`, `Signature=…`.
pub(crate) fn redact_fields(text: &str) -> String {
    const NAMES: [&str; 8] = [
        "authorization",
        "x-api-key",
        "api-key",
        "x-goog-api-key",
        "x-amz-security-token",
        "credential=",
        "signature=",
        "bearer ",
    ];
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        let lower = rest.to_ascii_lowercase();
        let Some((at, name)) =
            NAMES.iter().filter_map(|name| lower.find(name).map(|at| (at, *name))).min_by_key(|(at, _)| *at)
        else {
            break;
        };
        let after = at + name.len();
        out.push_str(&rest[..after]);
        let tail = &rest[after..];
        let sep = tail.bytes().take_while(|b| matches!(b, b':' | b'=' | b' ')).count();
        out.push_str(&tail[..sep]);
        let value = &tail[sep..];
        let scheme = if value.get(..7).is_some_and(|s| s.eq_ignore_ascii_case("bearer ")) { 7 } else { 0 };
        out.push_str(&value[..scheme]);
        let value = &value[scheme..];
        let end = value.find(char::is_whitespace).unwrap_or(value.len());
        if end > 0 { out.push_str("[redacted]"); }
        rest = &value[end..];
    }
    out.push_str(rest);
    out
}

/// Whether text carries a credential by shape specific to the native protocols: a
/// vendor key prefix with its full length, or a SigV4 authorization value.
pub(crate) fn credential_shape(text: &str) -> bool {
    const PREFIXES: [(&str, usize); 5] = [
        ("sk-ant-", 20),
        ("AIza", 30),
        ("AKIA", 16),
        ("ASIA", 16),
        ("ABSK", 20),
    ];
    let token = |t: &str| {
        t.len() >= 10
            && t.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'+'))
    };
    text.split(|c: char| c.is_whitespace() || matches!(c, ',' | '"' | '\'' | ':' | ';'))
        .any(|word| {
            PREFIXES.iter().any(|(prefix, least)| {
                word.len() >= *least && word.starts_with(prefix) && token(&word[prefix.len()..])
            })
        })
        || text.contains("AWS4-HMAC-SHA256 ")
        || text.to_ascii_lowercase().contains("x-amz-security-token")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Model;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use std::time::Duration;

    /// R48 §7: a provider diagnostic naming a native vendor key, a SigV4 value or a
    /// session token is dropped whatever its wording; an ordinary message survives.
    #[test]
    fn r48_provider_text_with_a_native_key_shape_is_dropped() {
        let secrets = Secrets::new(Some("sk-fixture-key"));
        let shaped = [
            "invalid key AIzaSyA1234567890abcdefghijklmnopqrstuv",
            "access denied for AKIAIOSFODNN7EXAMPLE",
            "token ABSKabc123def456ghi7890jkl",
            "AWS4-HMAC-SHA256 Credential=AKIA/20260101/us-east-1/bedrock/aws4_request",
            "session x-amz-security-token: IQoJb3JpZ2lu",
        ];
        for text in shaped {
            assert!(credential_shape(text), "{text}");
            assert_eq!(
                error_message(
                    &secrets,
                    &serde_json::json!({"error": {"message": text}}),
                    &["/error/message"]
                ),
                None,
                "{text}"
            );
        }
        let plain = "max_tokens must be at least 1; the model akia-small is unknown";
        assert!(!credential_shape(plain));
        assert_eq!(
            error_message(
                &secrets,
                &serde_json::json!({"error": {"message": plain}}),
                &["/error/message"]
            )
            .as_deref(),
            Some(plain)
        );
        assert!(secrets.reject(&serde_json::json!({"a": ["b"]})).is_ok());
        assert!(Secrets::default().is_empty() && !secrets.is_empty());
    }

    /// R48 §2: an Azure version is a real calendar date, optionally `-preview`;
    /// a region is an AWS region id.
    #[test]
    fn r48_azure_versions_are_real_dates_and_regions_are_ids() {
        for good in [
            "2024-10-21",
            "2025-03-01-preview",
            "2024-02-29",
            "2000-02-29",
            "1999-12-31",
        ] {
            assert!(valid_api_version(good), "{good}");
        }
        for bad in [
            "2024-13-01",
            "2024-00-10",
            "2024-02-30",
            "2023-02-29",
            "1900-02-29",
            "2024-04-31",
            "2024-10-00",
            "2024-10-21-preview-preview",
            "2024-10-21-preview ",
            "20241021",
            "preview",
            "2024/10/21",
            "1969-12-31",
        ] {
            assert!(!valid_api_version(bad), "{bad:?}");
        }
        for good in [
            "us-east-1",
            "eu-west-2",
            "ap-south-1",
            "cn-north-1",
            "us-gov-west-1",
            "il-central-1",
        ] {
            assert!(valid_region(good), "{good}");
        }
        for bad in [
            "us-east",
            "us_east_1",
            "US-EAST-1",
            "useast1",
            "us-east-1-",
            "u-east-1",
            "x",
        ] {
            assert!(!valid_region(bad), "{bad:?}");
        }
    }

    /// tri28: a leading BOM split across chunks is stripped exactly like a whole
    /// chunk's, and a BOM lookalike is kept byte-for-byte.
    #[test]
    fn tri28_split_bom_sse_matches_whole_chunk() {
        let mut whole = b"\xEF\xBB\xBF".to_vec();
        whole.extend_from_slice("data: {\"text\":\"中文\"}\r\n\r\n".as_bytes());
        let text = "{\"text\":\"中文\"}";
        let expected = vec![(None, text.to_owned())];
        let mut whole_sse = Sse::default();
        assert_eq!(whole_sse.push(&whole).unwrap(), vec![(None, text.to_owned())]);
        assert_eq!(whole_sse.finish().unwrap(), None);
        for split in 0..=whole.len() {
            let mut sse = Sse::default();
            let mut got = sse.push(&whole[..split]).unwrap();
            got.extend(sse.push(&whole[split..]).unwrap());
            got.extend(sse.finish().unwrap());
            assert_eq!(got, expected, "split at {split}");
        }
        for third in 2..=whole.len() {
            let mut sse = Sse::default();
            let mut got = sse.push(&whole[..2]).unwrap();
            got.extend(sse.push(&whole[2..third]).unwrap());
            got.extend(sse.push(&whole[third..]).unwrap());
            got.extend(sse.finish().unwrap());
            assert_eq!(got, expected, "EF BB | BF split at {third}");
        }
        let mut lookalike = Sse::default();
        assert_eq!(lookalike.push(b"\xEFx").unwrap(), vec![]);
        assert_eq!(
            lookalike.finish().unwrap_err().to_string(),
            "invalid UTF-8 in model stream"
        );
        let mut partial = Sse::default();
        assert_eq!(partial.push(b"\xEF\xBB").unwrap(), vec![]);
        assert_eq!(
            partial.finish().unwrap_err().to_string(),
            "invalid UTF-8 in model stream"
        );
        let mut plain = Ndjson::default();
        assert_eq!(plain.push(b"\"data\"\n").unwrap(), vec![b"\"data\"".to_vec()]);
        assert_eq!(plain.finish(), None);
    }

    /// tri23: a reverse-proxy segment like `/openai-proxy` is not the `/openai`
    /// Azure segment; the proxy prefix and an explicit `v1` survive `root` →
    /// `route`, with exactly one `api-version`.
    #[test]
    fn tri23_azure_proxy_prefix_survives_root_and_route() {
        fn resolved(api: Api, base: &str, model: &str, options: &Options) -> (String, Vec<String>) {
            let root = root(api, base).unwrap();
            let route = route(api, &root, model, options, None).unwrap();
            let versions = route
                .url
                .query_pairs()
                .filter(|(key, _)| key == "api-version")
                .map(|(_, value)| value.into_owned())
                .collect();
            (route.url.path().to_owned(), versions)
        }
        let cases = [
            (Api::AzureResponses, "/openai-proxy/openai/v1", "gpt-5", "/openai-proxy/openai/v1/responses"),
            (Api::AzureResponses, "/openai-proxy/openai/v1/responses", "gpt-5", "/openai-proxy/openai/v1/responses"),
            (Api::AzureResponses, "/openai-proxy", "gpt-5", "/openai-proxy/openai/responses"),
            (
                Api::Azure,
                "/openai-proxy/openai/deployments/old/chat/completions",
                "gpt-4o",
                "/openai-proxy/openai/deployments/gpt-4o/chat/completions",
            ),
        ];
        for (api, base_path, model, expected) in cases {
            let base = format!("https://proxy.example.com{base_path}");
            let default = if api == Api::AzureResponses { "2025-03-01-preview" } else { "2024-10-21" };
            let custom = Options::default().override_version(api, Some("2025-04-01-preview".to_owned())).unwrap();
            for (options, version) in [(Options::default(), default), (custom, "2025-04-01-preview")] {
                let (path, versions) = resolved(api, &base, model, &options);
                assert_eq!(path, expected, "{base_path} {version}");
                assert_eq!(versions, [version], "{base_path}");
            }
        }
        for api in [Api::Azure, Api::AzureResponses] {
            assert!(root(api, "https://proxy.example.com/openai-proxy/openai/v1?api-version=2024-01-01").is_err());
        }
    }

    /// tri28: an empty chunk between `\r` and `\n` must not split one CRLF into two
    /// line breaks, whichever way the rest of the stream is cut.
    #[test]
    fn tri28_empty_chunk_keeps_crlf_across_pieces() {
        let whole = "data: 中\r\ndata: 文\r\n\r\n".as_bytes();
        let expected = vec![(None, "中\n文".to_owned())];
        let mut whole_sse = Sse::default();
        assert_eq!(whole_sse.push(whole).unwrap(), expected);
        assert_eq!(whole_sse.finish().unwrap(), None);
        for cut in 0..=whole.len() {
            let mut sse = Sse::default();
            let mut got = sse.push(&whole[..cut]).unwrap();
            got.extend(sse.push(b"").unwrap());
            got.extend(sse.push(&whole[cut..]).unwrap());
            got.extend(sse.finish().unwrap());
            assert_eq!(got, expected, "cut at {cut}");
        }
        for cut in 0..=whole.len() {
            for rest in cut..=whole.len() {
                let mut sse = Sse::default();
                let mut got = sse.push(&whole[..cut]).unwrap();
                got.extend(sse.push(b"").unwrap());
                got.extend(sse.push(&whole[cut..rest]).unwrap());
                got.extend(sse.push(&whole[rest..]).unwrap());
                got.extend(sse.finish().unwrap());
                assert_eq!(got, expected, "empty chunk at {cut}, split at {rest}");
            }
        }
    }

    /// FS-P1-032: a copied Gemini endpoint with either generate method strips the
    /// whole `/models/{id}:method` tail so the request route does not 404.
    #[test]
    fn gemini_root_strips_generate_and_stream_generate_content_routes() {
        let cases = [
            (
                "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-pro:streamGenerateContent",
                "https://generativelanguage.googleapis.com/v1beta",
            ),
            (
                "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-pro:generateContent",
                "https://generativelanguage.googleapis.com/v1beta",
            ),
            (
                "https://generativelanguage.googleapis.com/models/gemini-2.5-pro:streamGenerateContent",
                "https://generativelanguage.googleapis.com/v1beta",
            ),
            (
                "https://proxy.example.org/google/v1beta/models/gemini-2.5-pro:streamGenerateContent",
                "https://proxy.example.org/google/v1beta",
            ),
            (
                "https://proxy.example.org/gateway:streamGenerateContent",
                "https://proxy.example.org/gateway:streamGenerateContent/v1beta",
            ),
        ];
        for (base, expected) in cases {
            let actual = root(Api::Gemini, base).unwrap();
            assert_eq!(actual.as_str().trim_end_matches('/'), expected, "{base}");
        }
    }

    struct TestServer {
        base: String,
        hits: Arc<AtomicUsize>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl TestServer {
        fn new(replies: Vec<(&'static str, Vec<u8>)>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let hits = Arc::new(AtomicUsize::new(0));
            let count = hits.clone();
            let thread = std::thread::spawn(move || {
                for (content_type, body) in replies {
                    let Ok((mut socket, _)) = listener.accept() else { return };
                    socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                    let mut request = Vec::new();
                    let mut byte = [0];
                    while !request.ends_with(b"\r\n\r\n") {
                        if socket.read_exact(&mut byte).is_err() { return; }
                        request.push(byte[0]);
                    }
                    let head = String::from_utf8_lossy(&request);
                    let length: usize = head
                        .lines()
                        .find_map(|line| {
                            let (key, value) = line.split_once(':')?;
                            key.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    let mut data = vec![0; length];
                    if socket.read_exact(&mut data).is_err() { return; }
                    count.fetch_add(1, Ordering::SeqCst);
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    if socket.write_all(head.as_bytes()).is_ok() {
                        let _ = socket.write_all(&body);
                    }
                }
            });
            Self { base, hits, thread: Some(thread) }
        }

        fn hits_after_join(mut self) -> usize {
            if let Some(thread) = self.thread.take() { let _ = thread.join(); }
            self.hits.load(Ordering::SeqCst)
        }
    }

    fn test_content_type(api: Api) -> &'static str {
        match api {
            Api::Anthropic | Api::Gemini => SSE,
            Api::Ollama => NDJSON,
            Api::Bedrock => EVENT_STREAM,
            _ => unreachable!(),
        }
    }

    fn test_model(base: &str, api: Api) -> Model {
        match api {
            Api::Anthropic => Model::configure_with(
                &format!("{base}/v1"),
                Some("sk-ant-fixture".into()),
                "claude-sonnet-4-5",
                true,
                api,
                Options::default(),
            )
            .unwrap(),
            Api::Gemini => Model::configure_with(
                &format!("{base}/v1beta"),
                Some("AIza-fixture-0123456789".into()),
                "gemini-2.5-pro",
                true,
                api,
                Options::default(),
            )
            .unwrap(),
            Api::Ollama => {
                Model::configure_with(base, None, "llama3", true, api, Options::default()).unwrap()
            }
            Api::Bedrock => Model::configure_with(
                base,
                None,
                "anthropic.claude-3-5-sonnet-20240620-v1:0",
                true,
                api,
                Options {
                    region: Some("us-east-1".into()),
                    auth: Some(AuthMode::Sigv4),
                    ..Default::default()
                },
            )
            .unwrap(),
            _ => unreachable!(),
        }
    }

    async fn test_turn(model: &Model) -> (Result<(Value, Usage)>, String, Vec<(usize, String)>) {
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        let result =
            model.complete_with_usage(&[json!({"role": "user", "content": "hi"})], &[], &tx).await;
        let mut text = String::new();
        let mut retries = Vec::new();
        while let Ok(event) = rx.try_recv() {
            match event {
                Event::Delta(part) => text.push_str(&part),
                Event::Retry { attempt, reason, .. } => retries.push((attempt, reason)),
                _ => (),
            }
        }
        (result, text, retries)
    }

    fn test_anthropic_stream(text: &str) -> String {
        let event = |name: &str, value: Value| format!("event: {name}\ndata: {value}\n\n");
        [
            event(
                "message_start",
                json!({"type":"message_start","message":{"role":"assistant","usage":{"input_tokens":1,"output_tokens":1}}}),
            ),
            event(
                "content_block_start",
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            ),
            event(
                "content_block_delta",
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}),
            ),
            event("content_block_stop", json!({"type":"content_block_stop","index":0})),
            event(
                "message_delta",
                json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}),
            ),
            event("message_stop", json!({"type":"message_stop"})),
        ]
        .concat()
    }

    fn test_gemini_stream(text: &str) -> String {
        [
            json!({"candidates":[{"content":{"role":"model","parts":[{"text":text}]},"index":0}]}),
            json!({"candidates":[{"content":{"parts":[]},"finishReason":"STOP","index":0}]}),
        ]
        .iter()
        .map(|chunk| format!("data: {chunk}\n\n"))
        .collect()
    }

    fn test_ollama_stream(text: &str) -> String {
        [
            json!({"message":{"role":"assistant","content":text},"done":false}),
            json!({"done":true,"done_reason":"stop","prompt_eval_count":1,"eval_count":1}),
        ]
        .iter()
        .map(|record| format!("{record}\n"))
        .collect()
    }

    fn test_crc32(bytes: &[u8]) -> u32 {
        let mut crc = flate2::Crc::new();
        crc.update(bytes);
        crc.sum()
    }

    fn test_aws_header(name: &str, value: &str) -> Vec<u8> {
        let mut out = vec![name.len() as u8];
        out.extend_from_slice(name.as_bytes());
        out.push(7);
        out.extend_from_slice(&(value.len() as u16).to_be_bytes());
        out.extend_from_slice(value.as_bytes());
        out
    }

    fn test_aws_frame(headers: &[(&str, &str)], payload: &[u8]) -> Vec<u8> {
        let headers: Vec<u8> =
            headers.iter().flat_map(|(name, value)| test_aws_header(name, value)).collect();
        let mut out = Vec::with_capacity(16 + headers.len() + payload.len());
        out.extend_from_slice(&((16 + headers.len() + payload.len()) as u32).to_be_bytes());
        out.extend_from_slice(&(headers.len() as u32).to_be_bytes());
        out.extend_from_slice(&test_crc32(&out).to_be_bytes());
        out.extend_from_slice(&headers);
        out.extend_from_slice(payload);
        out.extend_from_slice(&test_crc32(&out).to_be_bytes());
        out
    }

    fn test_aws_event(event: &str, payload: &Value) -> Vec<u8> {
        test_aws_frame(
            &[
                (":message-type", "event"),
                (":event-type", event),
                (":content-type", "application/json"),
            ],
            payload.to_string().as_bytes(),
        )
    }

    fn test_aws_exception(kind: &str, message: &str) -> Vec<u8> {
        test_aws_frame(
            &[
                (":message-type", "exception"),
                (":exception-type", kind),
                (":content-type", "application/json"),
            ],
            json!({"message": message}).to_string().as_bytes(),
        )
    }

    fn test_bedrock_stream(text: &str) -> Vec<u8> {
        let mut out = test_aws_event("messageStart", &json!({"message":{"role":"assistant"}}));
        out.extend(test_aws_event(
            "contentBlockStart",
            &json!({"contentBlockIndex":0,"start":{"type":"text","text":""}}),
        ));
        out.extend(test_aws_event(
            "contentBlockDelta",
            &json!({"contentBlockIndex":0,"delta":{"text":text}}),
        ));
        out.extend(test_aws_event("contentBlockStop", &json!({"contentBlockIndex":0})));
        out.extend(test_aws_event("messageStop", &json!({"stopReason":"end_turn"})));
        out.extend(test_aws_event(
            "metadata",
            &json!({"usage":{"inputTokens":1,"outputTokens":1,"totalTokens":2}}),
        ));
        out
    }

    /// FS-P1-031: a native protocol whose first response ends cleanly before any
    /// output retries and delivers the second attempt without duplicating anything.
    #[tokio::test]
    async fn fs_p1_031_native_zero_output_eof_retries_then_recovers() {
        for api in [Api::Anthropic, Api::Gemini, Api::Ollama, Api::Bedrock] {
            let _ambient = (api == Api::Bedrock).then(|| {
                super::super::sigv4::set_ambient(|name| match name {
                    "AWS_ACCESS_KEY_ID" => Some("AKIAFIXTURE".to_owned()),
                    "AWS_SECRET_ACCESS_KEY" => Some("fixture-secret/never-shown".to_owned()),
                    _ => None,
                })
            });
            let body = match api {
                Api::Anthropic => test_anthropic_stream("recovered").into_bytes(),
                Api::Gemini => test_gemini_stream("recovered").into_bytes(),
                Api::Ollama => test_ollama_stream("recovered").into_bytes(),
                Api::Bedrock => test_bedrock_stream("recovered"),
                _ => unreachable!(),
            };
            let mock = TestServer::new(vec![
                (test_content_type(api), Vec::new()),
                (test_content_type(api), body),
            ]);
            let model = test_model(&mock.base, api);
            let (result, text, retries) = test_turn(&model).await;
            let (message, _) = match result {
                Ok(reply) => reply,
                Err(error) => panic!("{api:?}: {error}"),
            };
            assert_eq!(message["content"], "recovered", "{api:?}");
            assert_eq!(text, "recovered", "{api:?}: output must appear once");
            assert_eq!(
                retries,
                vec![(1, "truncated model stream".to_owned())],
                "{api:?}: one retry for the empty attempt"
            );
            assert_eq!(mock.hits_after_join(), 2, "{api:?}");
        }
    }

    /// FS-P1-031: the final terminal event arriving without a trailing newline is
    /// finished once and emits its text exactly once.
    #[tokio::test]
    async fn fs_p1_031_eof_without_trailing_newline_finishes_once_without_double_output() {
        let cases = [
            (
                Api::Anthropic,
                test_anthropic_stream("once").trim_end_matches('\n').as_bytes().to_vec(),
            ),
            (
                Api::Ollama,
                test_ollama_stream("once").trim_end_matches('\n').as_bytes().to_vec(),
            ),
        ];
        for (api, body) in cases {
            let mock = TestServer::new(vec![(test_content_type(api), body)]);
            let model = test_model(&mock.base, api);
            let (result, text, retries) = test_turn(&model).await;
            let (message, _) = match result {
                Ok(reply) => reply,
                Err(error) => panic!("{api:?}: {error}"),
            };
            assert_eq!(message["content"], "once", "{api:?}");
            assert_eq!(text, "once", "{api:?}: no duplicate output");
            assert!(retries.is_empty(), "{api:?}: {retries:?}");
            assert_eq!(mock.hits_after_join(), 1, "{api:?}");
        }
    }

    /// FS-P1-031 RETURN: a JSON value cut mid-value by a clean EOF on the tail
    /// SSE event or NDJSON record retries when nothing was emitted yet.
    #[tokio::test]
    async fn fs_p1_031_return_truncated_json_at_clean_eof_retries_before_output() {
        let cases = [
            (
                Api::Anthropic,
                br#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"cut"#.to_vec(),
                test_anthropic_stream("recovered").into_bytes(),
            ),
            (
                Api::Gemini,
                br#"data: {"candidates":[{"content":{"parts":[{"text":"cut"#.to_vec(),
                test_gemini_stream("recovered").into_bytes(),
            ),
            (
                Api::Ollama,
                br#"{"message":{"role":"assistant","content":"cut"#.to_vec(),
                test_ollama_stream("recovered").into_bytes(),
            ),
        ];
        for (api, truncated, recovered) in cases {
            let mock = TestServer::new(vec![
                (test_content_type(api), truncated),
                (test_content_type(api), recovered),
            ]);
            let model = test_model(&mock.base, api);
            let (result, text, retries) = test_turn(&model).await;
            let (message, _) = match result {
                Ok(reply) => reply,
                Err(error) => panic!("{api:?}: {error}"),
            };
            assert_eq!(message["content"], "recovered", "{api:?}");
            assert_eq!(text, "recovered", "{api:?}");
            assert_eq!(
                retries,
                vec![(1, "truncated model stream".to_owned())],
                "{api:?}: {retries:?}"
            );
            assert_eq!(mock.hits_after_join(), 2, "{api:?}");
        }
    }

    /// FS-P1-031 RETURN: malformed JSON at the tail never retries.
    #[tokio::test]
    async fn fs_p1_031_return_malformed_json_never_retries() {
        let cases = [
            (Api::Anthropic, br#"data: {"type": nope}"#.to_vec()),
            (Api::Ollama, br#"{"message": nope}"#.to_vec()),
        ];
        for (api, malformed) in cases {
            let mock = TestServer::new(vec![(test_content_type(api), malformed)]);
            let model = test_model(&mock.base, api);
            let (result, text, retries) = test_turn(&model).await;
            let error = result.unwrap_err().to_string();
            assert_eq!(error, "invalid model stream JSON", "{api:?}");
            assert!(text.is_empty(), "{api:?}");
            assert!(retries.is_empty(), "{api:?}: {retries:?}");
            assert_eq!(mock.hits_after_join(), 1, "{api:?}");
        }
    }

    /// FS-P1-031 RETURN: a truncated JSON tail after output was already emitted
    /// stays final and is never retried.
    #[tokio::test]
    async fn fs_p1_031_return_post_output_truncated_json_never_retries() {
        let anthropic = format!(
            "event: message_start\ndata: {}\n\nevent: content_block_start\ndata: {}\n\nevent: content_block_delta\ndata: {}\n\nevent: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"text_delta\",\"text\":\"cut",
            json!({"type":"message_start","message":{"role":"assistant","usage":{"input_tokens":1,"output_tokens":1}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"shown"}}),
        );
        let ollama = format!(
            "{}\n{}",
            json!({"message":{"role":"assistant","content":"shown"},"done":false}),
            "{\"message\":{\"content\":\"cut",
        );
        let cases = [(Api::Anthropic, anthropic.into_bytes()), (Api::Ollama, ollama.into_bytes())];
        for (api, body) in cases {
            let mock = TestServer::new(vec![(test_content_type(api), body)]);
            let model = test_model(&mock.base, api);
            let (result, text, retries) = test_turn(&model).await;
            let error = result.unwrap_err().to_string();
            assert_eq!(error, "invalid model stream JSON", "{api:?}");
            assert_eq!(text, "shown", "{api:?}");
            assert!(retries.is_empty(), "{api:?}: {retries:?}");
            assert_eq!(mock.hits_after_join(), 1, "{api:?}");
        }
    }

    /// FS-P1-031 RETURN: Bedrock frames sharing a chunk update the emitted state
    /// after each frame, so a later retryable fault never repeats shown output.
    #[tokio::test]
    async fn fs_p1_031_return_bedrock_later_frame_in_chunk_respects_prior_output() {
        let _ambient = super::super::sigv4::set_ambient(|name| match name {
            "AWS_ACCESS_KEY_ID" => Some("AKIAFIXTURE".to_owned()),
            "AWS_SECRET_ACCESS_KEY" => Some("fixture-secret/never-shown".to_owned()),
            _ => None,
        });
        let mut body = test_aws_event("messageStart", &json!({"message":{"role":"assistant"}}));
        body.extend(test_aws_event(
            "contentBlockStart",
            &json!({"contentBlockIndex":0,"start":{"type":"text","text":""}}),
        ));
        body.extend(test_aws_event(
            "contentBlockDelta",
            &json!({"contentBlockIndex":0,"delta":{"text":"shown"}}),
        ));
        body.extend(test_aws_exception("throttlingException", "slow down"));
        let mock = TestServer::new(vec![(EVENT_STREAM, body)]);
        let model = test_model(&mock.base, Api::Bedrock);
        let (result, text, retries) = test_turn(&model).await;
        let error = result.unwrap_err().to_string();
        assert_eq!(error, "model stream error (throttlingException): slow down");
        assert_eq!(text, "shown");
        assert!(retries.is_empty(), "{retries:?}");
        assert_eq!(mock.hits_after_join(), 1);
    }

    /// FS-P1-031 RETURN: a clean EOF cutting a UTF-8 codepoint in the tail SSE
    /// event or NDJSON record retries when nothing was emitted yet.
    #[tokio::test]
    async fn fs_p1_031_return_truncated_utf8_at_clean_eof_retries_before_output() {
        let mut anthropic = b"data: {\"type\":\"content_block_delta\",\"text\":\"".to_vec();
        anthropic.extend_from_slice(&[0xE4, 0xB8]);
        let mut gemini = b"data: {\"candidates\":[{\"text\":\"".to_vec();
        gemini.extend_from_slice(&[0xF0, 0x9F, 0x98]);
        let mut ollama = b"{\"message\":{\"role\":\"assistant\",\"content\":\"".to_vec();
        ollama.push(0xC3);
        let cases = [
            (
                Api::Anthropic,
                anthropic,
                test_anthropic_stream("recovered").into_bytes(),
            ),
            (Api::Gemini, gemini, test_gemini_stream("recovered").into_bytes()),
            (Api::Ollama, ollama, test_ollama_stream("recovered").into_bytes()),
        ];
        for (api, truncated, recovered) in cases {
            let mock = TestServer::new(vec![
                (test_content_type(api), truncated),
                (test_content_type(api), recovered),
            ]);
            let model = test_model(&mock.base, api);
            let (result, text, retries) = test_turn(&model).await;
            let (message, _) = match result {
                Ok(reply) => reply,
                Err(error) => panic!("{api:?}: {error}"),
            };
            assert_eq!(message["content"], "recovered", "{api:?}");
            assert_eq!(text, "recovered", "{api:?}");
            assert_eq!(
                retries,
                vec![(1, "truncated model stream".to_owned())],
                "{api:?}: {retries:?}"
            );
            assert_eq!(mock.hits_after_join(), 2, "{api:?}");
        }
    }

    /// FS-P1-031 RETURN: invalid UTF-8 bytes are not an incomplete suffix and
    /// never retry.
    #[tokio::test]
    async fn fs_p1_031_return_invalid_utf8_never_retries() {
        let mut anthropic = b"data: {\"type\":\"x\",\"bad\":\"".to_vec();
        anthropic.extend_from_slice(&[0xE4, 0x41]);
        let mut gemini = b"data: {\"candidates\":[{\"text\":\"".to_vec();
        gemini.push(0x80);
        let mut ollama = b"{\"message\":{\"role\":\"assistant\",\"content\":\"".to_vec();
        ollama.push(0xFF);
        let cases = [
            (Api::Anthropic, anthropic),
            (Api::Gemini, gemini),
            (Api::Ollama, ollama),
        ];
        for (api, invalid) in cases {
            let mock = TestServer::new(vec![(test_content_type(api), invalid)]);
            let model = test_model(&mock.base, api);
            let (result, text, retries) = test_turn(&model).await;
            let error = result.unwrap_err().to_string();
            assert_eq!(error, "invalid UTF-8 in model stream", "{api:?}");
            assert!(text.is_empty(), "{api:?}");
            assert!(retries.is_empty(), "{api:?}: {retries:?}");
            assert_eq!(mock.hits_after_join(), 1, "{api:?}");
        }
    }

    /// FS-P1-031 RETURN: an incomplete UTF-8 suffix at clean EOF after output
    /// was already emitted stays final and is never retried.
    #[tokio::test]
    async fn fs_p1_031_return_post_output_truncated_utf8_never_retries() {
        let mut anthropic = format!(
            "event: message_start\ndata: {}\n\nevent: content_block_start\ndata: {}\n\nevent: content_block_delta\ndata: {}\n\ndata: {{\"type\":\"content_block_delta\",\"text\":\"",
            json!({"type":"message_start","message":{"role":"assistant","usage":{"input_tokens":1,"output_tokens":1}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"shown"}}),
        )
        .into_bytes();
        anthropic.extend_from_slice(&[0xE4, 0xB8]);
        let mut ollama = format!(
            "{}\n",
            json!({"message":{"role":"assistant","content":"shown"},"done":false})
        )
        .into_bytes();
        ollama.extend_from_slice(b"{\"message\":{\"content\":\"");
        ollama.extend_from_slice(&[0xE4, 0xB8]);
        let cases = [(Api::Anthropic, anthropic), (Api::Ollama, ollama)];
        for (api, body) in cases {
            let mock = TestServer::new(vec![(test_content_type(api), body)]);
            let model = test_model(&mock.base, api);
            let (result, text, retries) = test_turn(&model).await;
            let error = result.unwrap_err().to_string();
            assert_eq!(error, "invalid UTF-8 in model stream", "{api:?}");
            assert_eq!(text, "shown", "{api:?}");
            assert!(retries.is_empty(), "{api:?}: {retries:?}");
            assert_eq!(mock.hits_after_join(), 1, "{api:?}");
        }
    }
}
