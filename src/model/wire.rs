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
use std::{borrow::Cow, fmt, time::Instant};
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
pub(crate) const UNSUPPORTED_LIST: &str =
    "model list is not supported for this protocol; enter the model ID";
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
        if self
            .max_tokens
            .is_some_and(|n| n == 0 || n > MAX_TOKENS_LIMIT)
        {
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
            return Err(
                "profile auth mode does not apply to this protocol; configure a separate profile"
                    .into(),
            );
        }
        for field in Field::ALL {
            if !Self::uses(api, field) {
                self.clear(field);
            }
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

    const ALL: [Field; 7] = [
        Field::Version,
        Field::Auth,
        Field::Region,
        Field::MaxTokens,
        Field::PromptCache,
        Field::NumCtx,
        Field::KeepAlive,
    ];
}

/// A real calendar date `YYYY-MM-DD`, optionally `-preview`; nothing else.
pub(crate) fn valid_api_version(text: &str) -> bool {
    let date = text.strip_suffix("-preview").unwrap_or(text);
    let bytes = date.as_bytes();
    if bytes.len() != 10
        || bytes.iter().enumerate().any(|(i, b)| {
            if matches!(i, 4 | 7) {
                *b != b'-'
            } else {
                !b.is_ascii_digit()
            }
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
    let first_ok = parts
        .next()
        .is_some_and(|p| (2..=20).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_lowercase()));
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
    if text == "0" || text == "-1" {
        return true;
    }
    if text.len() > KEEP_ALIVE_LIMIT || text.is_empty() {
        return false;
    }
    let unit = text.as_bytes()[text.len() - 1];
    if !matches!(unit, b's' | b'm' | b'h') {
        return false;
    }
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
        Self {
            api,
            url,
            framing,
            auth,
            version: options.api_version.clone(),
            region: options.region.clone(),
        }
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
        if !self.api.legacy_codec() {
            headers.insert(header::ACCEPT, value(self.accept(), false)?);
        }
        headers.insert(header::CONTENT_TYPE, value(JSON, false)?);
        if self.api == Api::Anthropic {
            headers.insert(
                "anthropic-version",
                value(super::anthropic::VERSION, false)?,
            );
        }
        let present = key
            .filter(|k| !k.is_empty())
            .filter(|_| self.auth != AuthMode::Sigv4);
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
        if let Some(key) = key {
            secrets.add(key);
        }
        secrets
    }

    /// Adds a secret unless it is empty or already known; the JSON-escaped and
    /// percent-encoded spellings go in with it.
    pub(crate) fn add(&mut self, secret: &str) {
        if secret.is_empty() || self.items.iter().any(|known| known == secret) {
            return;
        }
        self.items.push(secret.to_owned());
        let escaped = serde_json::to_string(secret).unwrap_or_default();
        if escaped.len() > 2 {
            let inner = escaped[1..escaped.len() - 1].to_owned();
            if !self.items.contains(&inner) {
                self.items.push(inner);
            }
        }
        let encoded = percent_encode(secret);
        if !self.items.contains(&encoded) {
            self.items.push(encoded.clone());
        }
        let lower = encoded.to_ascii_lowercase();
        if lower != encoded && !self.items.contains(&lower) {
            self.items.push(lower);
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub(crate) fn contains(&self, text: &str) -> bool {
        self.items
            .iter()
            .any(|secret| text.contains(secret.as_str()))
    }

    /// Whether `text` carries a secret, also once its control characters are dropped.
    pub(crate) fn reflected(&self, text: &str) -> bool {
        self.contains(text)
            || (text.chars().any(char::is_control)
                && self.contains(&text.chars().filter(|c| !c.is_control()).collect::<String>()))
    }

    /// The text with every secret replaced by `[redacted]`.
    pub(crate) fn redact(&self, text: &str) -> String {
        let mut out = Cow::Borrowed(text);
        for secret in &self.items {
            if out.contains(secret.as_str()) {
                out = Cow::Owned(out.replace(secret.as_str(), "[redacted]"));
            }
        }
        out.into_owned()
    }

    /// Fails when any string of `value`, keys included, carries a secret.
    pub(crate) fn reject(&self, value: &Value) -> Result<()> {
        if self.is_empty() {
            return Ok(());
        }
        match value {
            Value::String(text) if self.reflected(text) => {
                Err("model returned a credential".into())
            }
            Value::Object(fields) => {
                for (name, field) in fields {
                    if self.contains(name) {
                        return Err("model returned a credential".into());
                    }
                    self.reject(field)?;
                }
                Ok(())
            }
            Value::Array(items) => {
                for item in items {
                    self.reject(item)?;
                }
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
pub(crate) fn check_access(
    api: Api,
    root: &Url,
    options: &Options,
    key: Option<&str>,
) -> Result<()> {
    if api == Api::Ollama && key.is_none_or(|k| k.is_empty()) {
        if !is_loopback(root) {
            return Err(
                "a remote Ollama endpoint requires an API key; configure a profile credential"
                    .into(),
            );
        }
    }
    match (api, resolve_auth_with(api, options, key)) {
        // SigV4 signs with the ambient AWS credentials: a key would be refused.
        (Api::Bedrock, AuthMode::Sigv4) => {
            if key.is_some_and(|k| !k.is_empty()) {
                return Err(
                    "sigv4 does not take an API key; remove the profile credential or choose auth bearer"
                        .into(),
                );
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
            if bearer_token().is_none() {
                return Err(super::MISSING_CREDENTIAL.into());
            }
            if !runtime_host(root) && !is_loopback(root) {
                return Err(AMBIENT_ORIGIN.into());
            }
        }
        _ => (),
    }
    Ok(())
}

/// The ambient bearer token of the Bedrock runtime, `AWS_BEARER_TOKEN_BEDROCK`;
/// blank counts as absent.
pub(crate) fn bearer_token() -> Option<String> {
    super::sigv4::ambient("AWS_BEARER_TOKEN_BEDROCK")
        .map(|token| token.trim().to_owned())
        .filter(|token| !token.is_empty())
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
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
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
        matches!(
            self,
            Self::Chat | Self::Responses | Self::Azure | Self::AzureResponses
        )
    }

    /// Whether the protocol has a model listing worth asking for.
    pub(crate) fn listable(self) -> bool {
        !matches!(self, Self::Azure | Self::AzureResponses | Self::Bedrock)
    }

    /// Whether the protocol refuses to run without a credential.
    pub(crate) fn requires_key(self) -> bool {
        matches!(
            self,
            Self::Anthropic | Self::Gemini | Self::Azure | Self::AzureResponses
        )
    }

    /// The protocol an endpoint speaks when nothing pins it: compatibility paths
    /// first, then well-known hosts by their parsed DNS labels, then the OpenAI
    /// Responses model families, else Chat. A model name never selects a native
    /// protocol.
    pub(crate) fn detect(base: &Url, model: &str) -> Self {
        let host = base
            .host_str()
            .unwrap_or_default()
            .trim_end_matches('.')
            .to_ascii_lowercase();
        let labels: Vec<&str> = host.split('.').collect();
        let path = base.path().trim_end_matches('/');
        let family = || {
            if responses_family(model) {
                Self::Responses
            } else {
                Self::Chat
            }
        };
        // Explicit OpenAI-compatibility paths stay compatible.
        if path == "/v1beta/openai" || path.starts_with("/v1beta/openai/") {
            return family();
        }
        if is_loopback(base)
            && base.port() == Some(11434)
            && (path == "/v1" || path.starts_with("/v1/"))
        {
            return family();
        }
        let azure = labels.len() >= 3
            && labels[labels.len() - 2..] == ["azure", "com"]
            && matches!(
                labels[labels.len() - 3],
                "openai" | "cognitiveservices" | "ai"
            )
            && (labels[labels.len() - 3] != "ai"
                || labels.len() >= 4 && labels[labels.len() - 4] == "services");
        if azure {
            if path == "/openai/v1" || path.starts_with("/openai/v1/") {
                return family();
            }
            return if path.ends_with("/chat/completions") || path.contains("/deployments/") {
                Self::Azure
            } else if path.ends_with("/responses") || responses_family(model) {
                Self::AzureResponses
            } else {
                Self::Azure
            };
        }
        if host == "api.anthropic.com" {
            return Self::Anthropic;
        }
        if host == "generativelanguage.googleapis.com" {
            return Self::Gemini;
        }
        let tail = labels.len();
        if labels.first() == Some(&"bedrock-runtime")
            && tail >= 4
            && (labels[tail - 2..] == ["amazonaws", "com"]
                || labels[tail - 3..] == ["amazonaws", "com", "cn"])
        {
            return Self::Bedrock;
        }
        if is_loopback(base)
            && base.port() == Some(11434)
            && matches!(path, "" | "/api" | "/api/chat" | "/api/tags")
        {
            return Self::Ollama;
        }
        family()
    }
}

fn is_loopback(url: &Url) -> bool {
    url.host_str().is_some_and(|host| {
        host == "localhost"
            || host
                .trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
    })
}

/// The OpenAI model families that speak Responses by default.
pub(crate) fn responses_family(model: &str) -> bool {
    let model = model.to_ascii_lowercase();
    ["gpt-5", "gpt-6", "o3", "o4", "codex"]
        .iter()
        .any(|family| model.contains(family))
}

/// Whether a path segment names an API version (`v1`, `v1beta`, `v2alpha`).
fn versioned(segment: &str) -> bool {
    let digits = segment.strip_prefix('v').unwrap_or("");
    let digits_len = digits.chars().take_while(char::is_ascii_digit).count();
    digits_len > 0
        && digits[digits_len..]
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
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
        || url
            .path_segments()
            .is_some_and(|mut segments| segments.any(|s| matches!(s, "." | ".." | "%2e" | "%2E")))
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
        suffixes
            .iter()
            .find_map(|suffix| path.strip_suffix(suffix))
            .unwrap_or(&path)
            .trim_end_matches('/')
            .to_owned()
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
            if segments
                .last()
                .is_some_and(|last| last.contains(":generateContent"))
            {
                segments.pop();
            }
            let path = if segments.is_empty() {
                String::new()
            } else {
                format!("/{}", segments.join("/"))
            };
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
            } else {
                path.clone()
            }
        }
    };
    let path = if path.is_empty() {
        "/".to_owned()
    } else {
        path
    };
    url.set_path(&path);
    Ok(url)
}

fn append_version(path: &str, version: &str) -> String {
    let last = path.rsplit('/').next().unwrap_or("");
    if versioned(last) {
        path.to_owned()
    } else {
        format!("{path}{version}")
    }
}

/// Azure roots fold to the prefix before `/openai`; an explicit v1 root keeps its
/// `/openai/v1` so the Responses route can honour it.
fn azure_prefix(path: &str, responses: bool) -> String {
    let Some(at) = path.find("/openai") else {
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
        || trimmed
            .chars()
            .any(|c| c.is_control() || matches!(c, '%' | '?' | '#' | '\\'))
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
    if route.api != Api::Bedrock {
        return route.headers(key);
    }
    if route.auth == AuthMode::Sigv4 {
        let credentials = super::sigv4::Credentials::from_env()?;
        let region = signing_region(url, route.region.as_deref())?;
        let signed = super::sigv4::sign(
            "POST",
            url,
            body,
            &region,
            &credentials,
            std::time::SystemTime::now(),
        )?;
        for secret in credentials.secrets() {
            secrets.add(secret);
        }
        secrets.add(&signed.signature);
        let mut headers = route.headers(None)?;
        headers.extend(signed.headers);
        return Ok(headers);
    }
    let bearer = key
        .filter(|k| !k.is_empty())
        .map(str::to_owned)
        .or_else(bearer_token);
    let Some(token) = bearer.as_deref().filter(|t| !t.is_empty()) else {
        return Err(super::MISSING_CREDENTIAL.into());
    };
    secrets.add(token);
    route.headers(Some(token))
}

/// The regional Bedrock root: the partition follows the region's `cn-` prefix.
pub(crate) fn bedrock_root(region: &str) -> String {
    let partition = if region.starts_with("cn-") {
        "com.cn"
    } else {
        "com"
    };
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
pub(crate) fn route(
    api: Api,
    root: &Url,
    model: &str,
    options: &Options,
    key: Option<&str>,
) -> Result<Route> {
    options.validate()?;
    check_model_id(api, model)?;
    let auth = resolve_auth_with(api, options, key);
    Ok(match api {
        Api::Chat => Route::new(
            api,
            join(root, "chat/completions"),
            Framing::Sse,
            auth,
            options,
        ),
        Api::Responses => Route::new(api, join(root, "responses"), Framing::Sse, auth, options),
        Api::Anthropic => Route::new(api, join(root, "messages"), Framing::Sse, auth, options),
        Api::Gemini => {
            let mut url = join(
                root,
                &format!("models/{}:streamGenerateContent", model_segment(model)),
            );
            url.query_pairs_mut().append_pair("alt", "sse");
            Route::new(api, url, Framing::Sse, auth, options)
        }
        Api::Azure => {
            let prefix = root.path().trim_end_matches('/');
            let prefix = prefix.strip_suffix("/openai/v1").unwrap_or(prefix);
            let mut url = root.clone();
            url.set_path(&format!(
                "{prefix}/openai/deployments/{}/chat/completions",
                model_segment(model)
            ));
            url.query_pairs_mut()
                .append_pair("api-version", options.azure_version(api));
            Route::new(api, url, Framing::Sse, auth, options)
        }
        Api::AzureResponses => {
            let prefix = root.path().trim_end_matches('/');
            let suffix = if prefix.ends_with("/openai/v1") {
                "/responses"
            } else {
                "/openai/responses"
            };
            let mut url = root.clone();
            url.set_path(&format!("{prefix}{suffix}"));
            url.query_pairs_mut()
                .append_pair("api-version", options.azure_version(api));
            Route::new(api, url, Framing::Sse, auth, options)
        }
        Api::Ollama => Route::new(api, join(root, "api/chat"), Framing::Ndjson, auth, options),
        Api::Bedrock => Route::new(
            api,
            join(
                root,
                &format!("model/{}/converse-stream", model_segment(model)),
            ),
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
    let mut out = format!(
        "{}://{}",
        root.scheme(),
        root.host_str().unwrap_or_default()
    );
    if let Some(port) = root.port() {
        out.push_str(&format!(":{port}"));
    }
    out.push_str(root.path().trim_end_matches('/'));
    out
}

/// The credential scope of a key: a hex digest, never the key; `anonymous` without one.
pub(crate) fn credential_scope(key: Option<&str>) -> String {
    use sha2::{Digest, Sha256};
    match key.filter(|k| !k.is_empty()) {
        Some(key) => format!("{:x}", Sha256::digest(key.as_bytes())),
        None => "anonymous".to_owned(),
    }
}

/// The identity a native replay is bound to: a SHA-256 over the NUL-separated api,
/// normalized root, model, version, region, profile, auth mode and credential scope.
pub(crate) fn native_source(
    api: Api,
    root: &Url,
    model: &str,
    route: &Route,
    profile: &str,
    key: Option<&str>,
) -> String {
    use sha2::{Digest, Sha256};
    let parts = [
        api.label().to_owned(),
        normalized_root(root),
        model.to_owned(),
        route.version.clone().unwrap_or_default(),
        route.region.clone().unwrap_or_default(),
        profile.to_owned(),
        route.auth.label().to_owned(),
        credential_scope(key),
    ];
    let mut hash = Sha256::new();
    for (i, part) in parts.iter().enumerate() {
        if i > 0 {
            hash.update([0]);
        }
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
    line: Vec<u8>,
    started: bool,
    pending_cr: bool,
    event: Option<String>,
    data: Vec<String>,
    size: usize,
}

impl Sse {
    pub(super) fn push(&mut self, chunk: &[u8]) -> Result<Vec<(Option<String>, String)>> {
        let mut out = Vec::new();
        let mut rest = chunk;
        if !self.started {
            self.started = true;
            rest = rest.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(rest);
        }
        if self.pending_cr {
            self.pending_cr = false;
            if let Some(after) = rest.strip_prefix(b"\n") {
                rest = after;
            }
        }
        while let Some(at) = rest.iter().position(|&b| b == b'\n' || b == b'\r') {
            let (piece, tail) = rest.split_at(at);
            self.line.extend_from_slice(piece);
            let line = std::mem::take(&mut self.line);
            if let Some(event) = self.line(&line)? {
                out.push(event);
            }
            rest = &tail[1..];
            if tail[0] == b'\r' {
                if let Some(after) = rest.strip_prefix(b"\n") {
                    rest = after;
                } else if rest.is_empty() {
                    self.pending_cr = true;
                }
            }
        }
        self.line.extend_from_slice(rest);
        if self.line.len() > EVENT_LIMIT {
            return Err("model stream event too large".into());
        }
        Ok(out)
    }

    pub(super) fn finish(&mut self) -> Result<Option<(Option<String>, String)>> {
        if !self.line.is_empty() {
            let line = std::mem::take(&mut self.line);
            self.line(&line)?;
        }
        self.take_event()
    }

    fn line(&mut self, bytes: &[u8]) -> Result<Option<(Option<String>, String)>> {
        let text = std::str::from_utf8(bytes).map_err(|_| "invalid UTF-8 in model stream")?;
        if text.is_empty() {
            return self.take_event();
        }
        if text.starts_with(':') {
            return Ok(None);
        }
        let (field, value) = text.split_once(':').unwrap_or((text, ""));
        let value = value.strip_prefix(' ').unwrap_or(value);
        match field {
            "data" => {
                self.size = self.size.saturating_add(value.len());
                if self.size > EVENT_LIMIT {
                    return Err("model stream event too large".into());
                }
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
pub(super) struct Ndjson {
    line: Vec<u8>,
    started: bool,
    pending_cr: bool,
}

impl Ndjson {
    pub(super) fn push(&mut self, chunk: &[u8]) -> Result<Vec<Vec<u8>>> {
        let mut out = Vec::new();
        let mut rest = chunk;
        if !self.started {
            self.started = true;
            rest = rest.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(rest);
        }
        if self.pending_cr {
            self.pending_cr = false;
            if let Some(after) = rest.strip_prefix(b"\n") {
                rest = after;
            }
        }
        while let Some(at) = rest.iter().position(|&b| b == b'\n' || b == b'\r') {
            let (piece, tail) = rest.split_at(at);
            self.line.extend_from_slice(piece);
            let line = std::mem::take(&mut self.line);
            if !line.is_empty() {
                out.push(line);
            }
            rest = &tail[1..];
            if tail[0] == b'\r' {
                if let Some(after) = rest.strip_prefix(b"\n") {
                    rest = after;
                } else if rest.is_empty() {
                    self.pending_cr = true;
                }
            }
        }
        self.line.extend_from_slice(rest);
        if self.line.len() > EVENT_LIMIT {
            return Err("model stream record too large".into());
        }
        Ok(out)
    }

    pub(super) fn finish(&mut self) -> Option<Vec<u8>> {
        if self.line.is_empty() {
            return None;
        }
        Some(std::mem::take(&mut self.line))
    }
}

/// What an adapter may send while decoding: public text (held back far enough that
/// no secret can be completed by a later delta) and thinking progress, each once.
pub(super) struct Out<'a> {
    pub secrets: &'a Secrets,
    thought: Option<Thought>,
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
            thought_pending: String::new(),
            pending: String::new(),
            content: String::new(),
            emitted: false,
        }
    }

    /// Public text: kept whole on the message, released to the UI minus the tail
    /// that could be the start of a secret. The first public text ends thinking.
    pub(super) async fn text(&mut self, text: &str, tx: &Sender<Event>) -> Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        self.end_thought(tx).await?;
        self.content.push_str(text);
        self.emitted = true;
        self.pending.extend(
            text.chars()
                .filter(|c| !c.is_control() || matches!(c, '\n' | '\t')),
        );
        if self.secrets.reflected(&self.pending) {
            return Err("model returned a credential".into());
        }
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
        if part.is_empty() {
            return Ok(());
        }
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
            if self.secrets.reflected(&tail) {
                return Err("model returned a credential".into());
            }
            let key = self.secrets.items.first().map(String::as_str);
            thought.push(&tail, key, tx).await?;
            thought.finish(tx).await?;
        }
        Ok(())
    }

    /// Releases the held tail once the stream is known to be complete.
    pub(super) async fn flush(&mut self, tx: &Sender<Event>) -> Result<()> {
        if self.secrets.reflected(&self.content) {
            return Err("model returned a credential".into());
        }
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
            Err(error) => return interrupted(state.emitted(), error.is_timeout()),
        };
        total = total
            .checked_add(chunk.len())
            .ok_or("model response too large")?;
        if total > LIMIT {
            return Err("model response too large".into());
        }
        if whole_json {
            body.extend_from_slice(&chunk);
            continue;
        }
        match route.framing {
            Framing::Sse => {
                for (name, data) in sse.push(&chunk)? {
                    if let Some(reply) = state.event(name.as_deref(), &data, tx).await? {
                        return Ok(reply);
                    }
                }
            }
            Framing::Ndjson => {
                for line in ndjson.push(&chunk)? {
                    if let Some(reply) = state.record(&line, tx).await? {
                        return Ok(reply);
                    }
                }
            }
            Framing::EventStream => {
                let emitted = state.emitted();
                for frame in events.push(&chunk).map_err(|e| precommit(emitted, e))? {
                    match state.frame(frame, tx).await {
                        Ok(reply) => {
                            if let Some(reply) = reply {
                                return Ok(reply);
                            }
                        }
                        // A retryable exception before any output is a first-delta
                        // fault, so the retry loop may try the same route again.
                        Err(error) => return Err(precommit(emitted, error)),
                    }
                }
            }
        }
    }
    if whole_json {
        if body.is_empty() {
            return Err(truncated_before_output().into());
        }
        let value: Value =
            serde_json::from_slice(&body).map_err(|_| "invalid model JSON response")?;
        return state.whole(&value, tx).await;
    }
    match route.framing {
        Framing::Sse => {
            if let Some((name, data)) = sse.finish()? {
                state.event(name.as_deref(), &data, tx).await?;
            }
        }
        Framing::Ndjson => {
            if let Some(line) = ndjson.finish() {
                state.record(&line, tx).await?;
            }
        }
        Framing::EventStream => {
            events.finish().map_err(|e| precommit(state.emitted(), e))?;
        }
    }
    state.finish(tx).await
}

fn truncated_before_output() -> FirstDelta {
    FirstDelta {
        text: "truncated model stream".to_owned(),
        timeout: false,
    }
}

/// A retryable in-stream exception that arrived before any output is worth
/// another attempt, so it becomes a [`FirstDelta`]; after output, and for every
/// framing fault, the error stays final.
fn precommit(emitted: bool, error: Failure) -> Failure {
    match error.downcast_ref::<super::eventstream::Fault>() {
        Some(fault) if fault.retryable && !emitted => FirstDelta {
            text: fault.text.clone(),
            timeout: false,
        }
        .into(),
        _ => error,
    }
}

fn interrupted(emitted: bool, timeout: bool) -> crate::Result<Reply> {
    if emitted {
        return Err("model response interrupted".into());
    }
    // Never formatted: the transport error can include the request URL.
    Err(FirstDelta {
        text: if timeout {
            super::STREAM_TIMEOUT.to_owned()
        } else {
            "model response interrupted".to_owned()
        },
        timeout,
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
    fn new(
        api: Api,
        secrets: &'a Secrets,
        ids: super::history::Ids,
        progress: Option<bool>,
        requested: Instant,
    ) -> Self {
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
            Api::Bedrock => {
                Self::Bedrock(super::bedrock::State::new(secrets, progress, requested))
            }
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

    async fn event(
        &mut self,
        name: Option<&str>,
        data: &str,
        tx: &Sender<Event>,
    ) -> Result<Option<Reply>> {
        let value: Value = serde_json::from_str(data).map_err(|_| "invalid model stream JSON")?;
        match self {
            Self::Anthropic(state) => state.event(name, &value, tx).await,
            Self::Gemini(state) => state.event(&value, tx).await,
            Self::Ollama(_) | Self::Bedrock(_) => Err("invalid model stream framing".into()),
        }
    }

    async fn record(&mut self, line: &[u8], tx: &Sender<Event>) -> Result<Option<Reply>> {
        match self {
            Self::Ollama(state) => {
                let text =
                    std::str::from_utf8(line).map_err(|_| "invalid UTF-8 in model stream")?;
                let value: Value =
                    serde_json::from_str(text).map_err(|_| "invalid model stream JSON")?;
                state.record(&value, tx).await
            }
            Self::Anthropic(_) | Self::Gemini(_) | Self::Bedrock(_) => {
                Err("invalid model stream framing".into())
            }
        }
    }

    /// One verified event stream frame; the reply comes from `finish` at EOF.
    async fn frame(
        &mut self,
        frame: super::eventstream::Frame,
        tx: &Sender<Event>,
    ) -> Result<Option<Reply>> {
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
pub(crate) fn safe_list_id(id: &str) -> bool {
    super::safe_id(id)
}

/// The thinking token budget an effort level asks for, where a protocol takes one.
pub(crate) fn thinking_budget(effort: crate::Effort) -> u32 {
    match effort {
        crate::Effort::None => 0,
        crate::Effort::Low => 1024,
        crate::Effort::Medium => 4096,
        crate::Effort::High => 8192,
        crate::Effort::Max => 16384,
    }
}

/// Whether an effort level is a request for thinking at all.
pub(crate) fn thinking_on(effort: crate::Effort) -> bool {
    effort != crate::Effort::None
}

const ENVELOPE_LIMIT: usize = 8 * 1024 * 1024;

/// The replay envelope of `parts`: version 1, this protocol, this source, the
/// parts in provider order. Bounded at 8 MiB; signed data is never truncated.
pub(crate) fn envelope(api: Api, source: &str, parts: &[Value]) -> Result<Value> {
    let envelope = json!({"v": 1, "api": api.label(), "source": source, "parts": parts});
    if serde_json::to_vec(&envelope)
        .map_err(|_| "invalid native history")?
        .len()
        > ENVELOPE_LIMIT
    {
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
    let raw = pointers
        .iter()
        .find_map(|pointer| value.pointer(pointer).and_then(Value::as_str))?;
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
                && code
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
        })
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
        let Some((at, name)) = NAMES
            .iter()
            .filter_map(|name| lower.find(name).map(|at| (at, *name)))
            .min_by_key(|(at, _)| *at)
        else {
            break;
        };
        let after = at + name.len();
        out.push_str(&rest[..after]);
        let tail = &rest[after..];
        let sep = tail
            .bytes()
            .take_while(|b| matches!(b, b':' | b'=' | b' '))
            .count();
        out.push_str(&tail[..sep]);
        let value = &tail[sep..];
        let scheme = if value
            .get(..7)
            .is_some_and(|s| s.eq_ignore_ascii_case("bearer "))
        {
            7
        } else {
            0
        };
        out.push_str(&value[..scheme]);
        let value = &value[scheme..];
        let end = value.find(char::is_whitespace).unwrap_or(value.len());
        if end > 0 {
            out.push_str("[redacted]");
        }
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
}
