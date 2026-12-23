use crate::{
    Result,
    progress::{Event, Thought},
};
use futures_util::StreamExt;
use reqwest::{Client, Response, Url, redirect::Policy};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fmt,
    time::{Duration, SystemTime},
};
use tokio::sync::mpsc::Sender;

mod anthropic;
mod azure;
mod bedrock;
mod eventstream;
mod gemini;
mod history;
mod ollama;
#[cfg(test)]
mod protocol_tests;
mod responses;
mod sigv4;
pub(crate) mod wire;

/// The protocol a model endpoint speaks. The OpenAI codecs come first; each native
/// protocol has its adapter under `model/`; `Bedrock` signs with SigV4 and decodes
/// the AWS event stream.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Api {
    #[default]
    Chat,
    Responses,
    Anthropic,
    Gemini,
    Azure,
    AzureResponses,
    Ollama,
    Bedrock,
}

pub(crate) use wire::Options;

const LIMIT: usize = 32 * 1024 * 1024;
const LIST_LIMIT: usize = 2 * 1024 * 1024;
#[cfg(not(test))]
const LIST_TIMEOUT: Duration = Duration::from_secs(20);
#[cfg(test)]
const LIST_TIMEOUT: Duration = Duration::from_secs(10);
const LIST_ID_LIMIT: usize = 256;
const ERROR_LIMIT: usize = 8 * 1024; // bytes of an error body we read
const ERROR_TEXT: usize = 200; // chars of message kept
const ERROR_CODE: usize = 64;
const RETRY_LIMIT: usize = 6; // retries after the first attempt
#[cfg(not(test))]
const RETRY_BACKOFF: [Duration; RETRY_LIMIT] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
    Duration::from_secs(12),
    Duration::from_secs(15),
];
#[cfg(test)]
const RETRY_BACKOFF: [Duration; RETRY_LIMIT] = [
    Duration::from_millis(50),
    Duration::from_millis(50),
    Duration::from_millis(50),
    Duration::from_millis(50),
    Duration::from_millis(50),
    Duration::from_millis(50),
];

/// Token counts a provider reports for one completion; missing fields read as zero.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub prompt: u64,
    pub completion: u64,
    pub total: u64,
    pub cached: u64,
    pub reasoning: u64,
}

impl Usage {
    /// Reads an OpenAI-style `usage` object; anything else is not a usage report.
    pub(crate) fn from_value(value: &Value) -> Option<Self> {
        value.as_object()?;
        let cached = value["prompt_tokens_details"]["cached_tokens"]
            .as_u64()
            .or_else(|| value["input_tokens_details"]["cached_tokens"].as_u64())
            .or_else(|| value["cache_read_input_tokens"].as_u64())
            .or_else(|| value["cached_input_tokens"].as_u64())
            .or_else(|| value["prompt_cache_hit_tokens"].as_u64())
            .unwrap_or(0);
        let reasoning = value["completion_tokens_details"]["reasoning_tokens"]
            .as_u64()
            .or_else(|| value["output_tokens_details"]["reasoning_tokens"].as_u64())
            .unwrap_or(0);
        Some(Self {
            prompt: value["prompt_tokens"]
                .as_u64()
                .or_else(|| value["input_tokens"].as_u64())
                .unwrap_or(0),
            completion: value["completion_tokens"]
                .as_u64()
                .or_else(|| value["output_tokens"].as_u64())
                .unwrap_or(0),
            total: value["total_tokens"].as_u64().unwrap_or(0),
            cached,
            reasoning,
        })
    }

    /// The reported total, or the sum of the parts when the provider omitted it.
    pub fn total(&self) -> u64 {
        if self.total != 0 {
            self.total
        } else {
            self.prompt.saturating_add(self.completion)
        }
    }

    pub fn is_zero(&self) -> bool {
        self.prompt == 0 && self.completion == 0 && self.total == 0
    }

    pub fn to_json(self) -> Value {
        let uncached = self.prompt.saturating_sub(self.cached);
        let hit_pct = if self.prompt > 0 {
            ((self.cached as f64) * 1000.0 / (self.prompt as f64)).round() / 10.0
        } else {
            0.0
        };
        json!({
            "prompt_tokens": self.prompt,
            "cached_tokens": self.cached,
            "uncached_prompt_tokens": uncached,
            "cache_hit_pct": hit_pct,
            "completion_tokens": self.completion,
            "reasoning_tokens": self.reasoning,
            "total_tokens": self.total(),
        })
    }

    /// Sums two reports; a total either side omitted is taken from its parts.
    pub(crate) fn saturating_add(&self, other: &Self) -> Self {
        Self {
            prompt: self.prompt.saturating_add(other.prompt),
            completion: self.completion.saturating_add(other.completion),
            total: self.total().saturating_add(other.total()),
            cached: self.cached.saturating_add(other.cached),
            reasoning: self.reasoning.saturating_add(other.reasoning),
        }
    }
}

/// A non-2xx chat response, reduced to what may safely be shown.
pub(crate) struct HttpError {
    status: u16,
    message: Option<String>,
    code: Option<String>,
    retryable: Option<bool>,
}

impl HttpError {
    /// Accepts `{"error":{"message":..,"code":..,"retryable":..}}` and the legacy
    /// `{"error":"text"}`; an AWS document `{"message":..}` whose type is its `__type`
    /// (after the last `#`) or the `x-amzn-errortype` header, also when the body is
    /// not JSON; anything else yields neither message nor code.
    fn parse(status: u16, error_type: Option<&str>, body: &[u8]) -> Self {
        let mut error = Self {
            status,
            message: None,
            code: None,
            retryable: None,
        };
        let header = error_type.map(aws_code).filter(|code| !code.is_empty());
        let Ok(value) = serde_json::from_slice::<Value>(body) else {
            error.code = header;
            return error;
        };
        match value.get("error") {
            Some(Value::String(text)) => error.message = Some(text.clone()),
            Some(Value::Object(fields)) => {
                error.message = fields
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                error.code = match fields.get("code") {
                    Some(Value::String(code)) => Some(code.clone()),
                    Some(Value::Number(code)) => Some(code.to_string()),
                    _ => None,
                };
                // Anthropic reports `type`, Gemini `status`, Azure `innererror.code`.
                if error.code.is_none() {
                    error.code = fields
                        .get("type")
                        .or_else(|| fields.get("status"))
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .or_else(|| azure::inner_code(&value));
                }
                error.retryable = fields.get("retryable").and_then(Value::as_bool);
            }
            _ => {
                // The AWS shape: a top-level message, the type wherever it is named.
                error.code = value
                    .get("__type")
                    .and_then(Value::as_str)
                    .map(aws_code)
                    .or(header);
                error.message = value.get("message").and_then(Value::as_str).map(str::to_owned);
            }
        }
        error
    }

    /// One line: every known secret and the credential redacted before and after
    /// whitespace is collapsed, control characters dropped, the message cut to
    /// `ERROR_TEXT` chars and the code kept only when it is a plain token. A message or
    /// code that still looks like a credential (key, vendor token, URL with userinfo)
    /// is dropped rather than shown.
    fn text(&self, key: Option<&str>, secrets: &wire::Secrets) -> String {
        let key = key.filter(|key| !key.is_empty());
        let folded = key.map(|key| key.split_whitespace().collect::<Vec<_>>().join(" "));
        let message = self
            .message
            .as_deref()
            .map(|message| {
                // The raw key goes first: control characters and whitespace inside it would
                // otherwise be dropped or collapsed before it is looked for; then every
                // other secret of the attempt, the SigV4 ones included.
                let raw = secrets.redact(&crate::progress::redact(message, key));
                let mut clean: String = raw.chars().filter(|c| !c.is_control()).collect();
                clean = clean.split_whitespace().collect::<Vec<_>>().join(" ");
                if let Some(folded) = folded.as_deref() {
                    clean = clean.replace(folded, "[redacted]");
                }
                clean
            })
            // Judged on the whole text, before it is shortened: a credential that would be
            // cut at the limit is still a credential. The key is already gone; anything
            // else secret-shaped hides the whole message.
            .filter(|clean| !clean.is_empty() && !crate::progress::credential_bearing(clean, None))
            .map(|clean| {
                let mut cut: String = clean.chars().take(ERROR_TEXT).collect();
                if let Some(folded) = folded.as_deref() {
                    // A key cut in half at the limit is still not shown.
                    cut.truncate(safe_prefix(&cut, folded));
                }
                cut
            });
        let code = self.code.as_deref().filter(|code| {
            !code.is_empty()
                && code.len() <= ERROR_CODE
                && code
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
                && !crate::progress::credential_bearing(code, key)
        });
        let text = match (message, code) {
            (Some(message), Some(code)) => {
                format!("model HTTP {}: {message} ({code})", self.status)
            }
            (Some(message), None) => format!("model HTTP {}: {message}", self.status),
            (None, Some(code)) => format!("model HTTP {}: {code}", self.status),
            (None, None) => format!("model HTTP status {}", self.status),
        };
        if self.quota_restricted() {
            // A `-p` run has no prompt to type `/models` at, so it is told the flags instead.
            let hint = if print_mode() {
                "{}；上游配额或账号受限，请用 lyon --list-models 查看可用模型，并以 -m <模型> 或 --fallback-model a,b 重试"
            } else {
                "{}；上游配额或账号受限，请用 /models 切换备用模型"
            };
            crate::i18n::render(hint, &[&text], &[])
        } else {
            text
        }
    }

    /// A non-transient quota or account refusal from the upstream: the same key is
    /// final even when it arrives with 429 or 503, so retrying only delays the reply.
    fn quota_restricted(&self) -> bool {
        self.code.as_deref().is_some_and(quota_signal)
            || self.message.as_deref().is_some_and(quota_signal)
    }

    /// Whether another attempt of the same request can succeed: the rate-limiting and
    /// overload statuses, with Anthropic's 529, whose body did not say the account or
    /// the key is out of quota; and the AWS exceptions that name a passing condition,
    /// whatever the status they arrived under.
    fn transient(&self) -> bool {
        let rate_limited = matches!(
            self.code.as_deref(),
            Some(
                "upstream_rate_limit_exceeded"
                    | "rate_limit_exceeded"
                    | "too_many_requests"
                    | "overloaded"
                    | "overloaded_error"
                    | "UNAVAILABLE"
                    | "RESOURCE_EXHAUSTED"
            )
        );
        let aws = self
            .code
            .as_deref()
            .is_some_and(eventstream::retryable);
        let by_status = matches!(self.status, 429 | 502 | 503 | 504 | 529)
            && (self.retryable != Some(false) || rate_limited);
        (aws || by_status) && !self.quota_restricted()
    }
}

/// Text that says the key, the account or the model has no quota left, in the words the
/// common gateways use: `quota_exhausted`, ai-union's `quota_pool_exhausted`, OpenAI's
/// `insufficient_quota`, DeepSeek's 余额不足, `upstream_account_restricted`.
/// An AWS exception type as an error code: the name after its Coral namespace's `#`.
fn aws_code(text: &str) -> String {
    let text = text.trim();
    text.rsplit('#').next().unwrap_or(text).to_owned()
}

fn quota_signal(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    [
        "quota",
        "insufficient_balance",
        "insufficient balance",
        "insufficient_credits",
        "insufficient credits",
        "insufficient_funds",
        "insufficient funds",
        "account_restricted",
        "account restricted",
        "hard_limit_reached",
        "余额",
        "额度",
        "配额",
    ]
    .iter()
    .any(|signal| text.contains(signal))
}

/// Set for a `-p` run: its quota errors cannot point at `/models`, which has no prompt
/// to be typed at, so they name the command-line way to another model.
static PRINT_MODE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(crate) fn set_print_mode(print: bool) {
    PRINT_MODE.store(print, std::sync::atomic::Ordering::Relaxed);
}

fn print_mode() -> bool {
    PRINT_MODE.load(std::sync::atomic::Ordering::Relaxed)
}

/// Why a failed turn may move on to the next fallback model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Switch {
    /// The key or the model has no quota left.
    Quota,
    /// The endpoint could not be reached, or kept rate-limiting or overloaded through
    /// every retry, Anthropic's `overloaded` being the familiar one.
    Unavailable,
}

const REQUEST_FAILED: &str = "model request failed";
const CONNECT_FAILED: &str = "model request failed: connection failed (check network, proxy or TLS)";
const CONNECT_TIMEOUT: &str = "model request failed: connection timed out";
const HEADER_TIMEOUT: &str = "model request failed: timeout waiting for response headers";
const STREAM_TIMEOUT: &str = "model request failed: timeout waiting for the first model delta";
/// What a request may answer before its reply counts against the token cap; with a third
/// of the request body it is what an admitted request reserves while in flight.
const OUTPUT_RESERVE: u64 = 8192;

fn send_error(error: reqwest::Error, idle: Duration) -> String {
    // Never format the transport error: it can include the request URL.
    match (error.is_connect(), error.is_timeout()) {
        (true, true) => CONNECT_TIMEOUT.to_owned(),
        (true, false) => CONNECT_FAILED.to_owned(),
        (false, true) => format!(
            "{HEADER_TIMEOUT} ({}s; try increasing LYON_MODEL_IDLE_SECS)",
            idle.as_secs()
        ),
        (false, false) => REQUEST_FAILED.to_owned(),
    }
}

/// Whether a turn that ended with the final error `text` should be tried on the next
/// fallback model. A quota refusal and an endpoint that is down or overloaded are worth
/// another model; a 4xx about the request itself (a 400 schema error, a 401) would only
/// fail the same way again.
pub(crate) fn switchable(text: &str) -> Option<Switch> {
    if matches!(text, REQUEST_FAILED | CONNECT_FAILED | CONNECT_TIMEOUT)
        || text.starts_with(HEADER_TIMEOUT)
        || text.starts_with(STREAM_TIMEOUT)
    {
        return Some(Switch::Unavailable);
    }
    let rest = text.strip_prefix("model HTTP ")?;
    let status = rest.strip_prefix("status ").unwrap_or(rest);
    let status: u16 = status.split([' ', ':']).next()?.parse().ok()?;
    let quota = status == 402 || quota_signal(rest);
    match status {
        429 | 500.. => Some(if quota { Switch::Quota } else { Switch::Unavailable }),
        400..=499 if quota => Some(Switch::Quota),
        _ => None,
    }
}

/// Reads at most `ERROR_LIMIT + 1` bytes of an error body; a read failure keeps what arrived.
async fn error_body(response: Response) -> Vec<u8> {
    let mut body = Vec::new();
    let mut stream = response.bytes_stream();
    while body.len() <= ERROR_LIMIT {
        match stream.next().await {
            Some(Ok(chunk)) => {
                let room = ERROR_LIMIT + 1 - body.len();
                body.extend_from_slice(&chunk[..chunk.len().min(room)]);
            }
            _ => break,
        }
    }
    body
}

/// A models endpoint answer that is not 2xx: the status alone, never the body, so the
/// caller can tell a missing endpoint (404) from one that refused the request.
#[derive(Debug)]
struct Status(u16);

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "model list HTTP status {}", self.0)
    }
}

impl std::error::Error for Status {}

/// The response ended before the model produced anything, so another attempt can still
/// succeed without repeating output. `text` is what the turn ends with if every attempt
/// ends this way; a timeout adds the idle setting to it.
#[derive(Clone, Debug)]
pub(crate) struct FirstDelta {
    pub(crate) text: String,
    pub(crate) timeout: bool,
}

impl fmt::Display for FirstDelta {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

impl std::error::Error for FirstDelta {}

/// A body that ended with nothing decoded: worth another attempt, and reported as a
/// truncated stream if they all end this way.
fn truncated_before_output() -> FirstDelta {
    FirstDelta {
        text: "truncated model stream".to_owned(),
        timeout: false,
    }
}

#[derive(Clone)]
pub struct Model {
    pub(crate) admission: Option<std::sync::Arc<crate::scheduler::Gate>>,
    pub(crate) provider: Option<std::sync::Arc<crate::scheduler::Gate>>,
    pub(crate) budget: Option<crate::scheduler::Budget>,
    pub(crate) api: Api,
    /// Set once a `/responses` endpoint answers 404/405 so subsequent steps skip the doomed RTT.
    api_fallback: std::sync::Arc<std::sync::atomic::AtomicBool>,
    pub profile: Option<String>,
    pub(crate) project: String,
    pub(crate) cache_key: Option<String>,
    client: Client,
    idle_read_timeout: Duration,
    /// The normalized root every route of this model is built from.
    base: Url,
    /// The base as it was given, before the protocol normalized it: what an `auto`
    /// selection is re-detected from after a model or protocol switch.
    given: String,
    /// The full inference URL of [`Model::api`]: path and, for the routes that take
    /// one, the query the builder added.
    url: Url,
    options: Options,
    no_proxy: bool,
    pub(crate) key: Option<String>,
    pub(crate) name: String,
    pub(crate) effort: crate::Effort,
    pub(crate) progress: Option<bool>,
    pub(crate) plan: bool,
}

/// Estimates the real context window (in tokens) of a model from its identifier
/// so UI gauges reflect actual window capacity instead of byte heuristics.
pub(crate) fn model_context_window(name: &str) -> u64 {
    let n = name.trim().to_ascii_lowercase();
    if n.contains("gemini-3")
        || n.contains("gemini-2.5")
        || n.contains("gemini-2.0")
        || n.contains("gemini-1.5")
        || n.contains("gpt-4.1")
        || n.contains("qwen3-coder")
    {
        1_000_000
    } else if n.contains("gpt-6")
        || n.contains("astra")
        || n.contains("gpt-5")
    {
        400_000
    } else if n.contains("claude-")
        || n.contains("o3")
        || n.contains("o4-")
        || n.contains("o1")
        || n.contains("glm-5")
        || n.contains("kimi-k2")
    {
        200_000
    } else if n.contains("deepseek")
        || n.contains("gpt-4o")
        || n.contains("gpt-4-turbo")
        || n.contains("glm-4")
        || n.contains("qwen")
        || n.contains("llama-3")
        || n.contains("mistral")
    {
        128_000
    } else if n.contains("gpt-4") {
        128_000
    } else {
        128_000
    }
}

/// A native protocol that refuses to run without a credential was configured without one.
const MISSING_CREDENTIAL: &str = "this model protocol requires an API key";

impl Model {
    pub(crate) fn diagnostic_name(&self) -> String {
        diagnostic_id(&self.name, self.key.as_deref())
    }

    pub(crate) fn diagnostic_profile(&self) -> String {
        diagnostic_id(self.profile.as_deref().unwrap_or_default(), self.key.as_deref())
    }

    /// The protocol the next request speaks: Chat once a `/responses` endpoint
    /// answered 404/405. Only Responses has that fallback; a native protocol or an
    /// Azure route never changes codec behind the user's back.
    pub(crate) fn effective_api(&self) -> Api {
        if self.api == Api::Responses
            && self.api_fallback.load(std::sync::atomic::Ordering::Relaxed)
        {
            Api::Chat
        } else {
            self.api
        }
    }

    /// Whether switching reasoning effort on this model preserves the provider's
    /// server-side prompt cache (Responses / Azure Responses send a stable
    /// `prompt_cache_key` and adjust reasoning effort without rewriting the prefix).
    pub(crate) fn supports_cache_safe_effort(&self) -> bool {
        matches!(self.effective_api(), Api::Responses | Api::AzureResponses)
    }

    /// Real context window capacity (in tokens) for this model, preferring any
    /// profile-configured `num_ctx` before matching known model capacities.
    pub(crate) fn context_window(&self) -> u64 {
        if let Some(n) = self.options.num_ctx {
            return u64::from(n);
        }
        model_context_window(&self.name)
    }

    pub(crate) fn same_endpoint(&self, other: &Self) -> bool {
        self.url == other.url && self.api == other.api && self.effective_api() == other.effective_api()
    }

    pub(crate) fn origin(&self) -> String {
        self.url.origin().ascii_serialization()
    }

    /// The version the route asks for (Azure), as configured or defaulted.
    pub(crate) fn api_version(&self) -> Option<String> {
        self.options.api_version.clone()
    }

    /// The region the route is bound to (Bedrock).
    pub(crate) fn region(&self) -> Option<String> {
        self.options.region.clone()
    }

    pub(crate) fn options(&self) -> &Options {
        &self.options
    }

    /// The protocol the given base and model speak when nothing pins one.
    pub(crate) fn auto_api(&self) -> Api {
        reqwest::Url::parse(&self.given)
            .map(|url| Api::detect(&url, &self.name))
            .unwrap_or(Api::Chat)
    }

    /// How the route authenticates, as the runtime reports it.
    pub(crate) fn auth_mode(&self) -> &'static str {
        self.route(self.api)
            .map(|route| route.auth.label())
            .unwrap_or("auto")
    }

    pub(crate) fn override_base(&self, base: &str) -> Result<Self> {
        if self.key.is_some() && wire::root(self.api, base)?.origin() != self.url.origin() {
            return Err("cannot send a profile credential to a different origin; configure a separate profile".into());
        }
        let mut replacement = Self::configure_with(
            base,
            self.key.clone(),
            &self.name,
            false,
            self.api,
            self.options.clone(),
        )?;
        replacement.effort = self.effort;
        replacement.profile = self.profile.clone();
        Ok(replacement)
    }

    pub(crate) fn vision_id(&self) -> String {
        probe_id(self.profile.as_deref().unwrap_or(""), &self.name, self.url.as_str(), self.api)
    }

    /// Moves the model to another protocol over the same root and credential. Fields
    /// the protocol does not use are dropped; a route that cannot be built is an error
    /// and leaves the model unchanged.
    pub(crate) fn set_api(&mut self, api: Api) -> Result<()> {
        if self.api == api {
            return Ok(());
        }
        let replacement = self.reconfigure(api, self.options.clone())?;
        *self = replacement;
        Ok(())
    }

    /// The same model, profile and credential speaking `api` with `options`: what a
    /// protocol switch or a re-resolved profile is built from.
    pub(crate) fn reconfigure(&self, api: Api, options: Options) -> Result<Self> {
        let mut model = Self::configure_with(
            self.base.as_str(),
            self.key.clone(),
            &self.name,
            self.no_proxy,
            api,
            options,
        )?;
        model.profile = self.profile.clone();
        model.project = self.project.clone();
        model.cache_key = self.cache_key.clone();
        model.effort = self.effort;
        model.progress = self.progress;
        model.plan = self.plan;
        model.given = self.given.clone();
        Ok(model)
    }

    pub fn new(base: &str, key: Option<String>, name: &str) -> Result<Self> {
        Self::configure(base, key, name, false, Api::Chat)
    }

    #[cfg(test)]
    pub fn without_proxy(base: &str, key: Option<String>, name: &str) -> Result<Self> {
        Self::configure(base, key, name, true, Api::Chat)
    }

    pub(crate) fn configure(
        base: &str,
        key: Option<String>,
        name: &str,
        no_proxy: bool,
        api: Api,
    ) -> Result<Self> {
        Self::configure_with(base, key, name, no_proxy, api, Options::default())
    }

    /// Builds a model for `api` over `base`: the root normalized for that protocol,
    /// the inference route checked and built once, the options kept to what the
    /// protocol sends.
    pub(crate) fn configure_with(
        base: &str,
        key: Option<String>,
        name: &str,
        no_proxy: bool,
        api: Api,
        options: Options,
    ) -> Result<Self> {
        if name.trim().is_empty() {
            return Err("invalid model configuration".into());
        }
        let options = options.retain(api)?;
        let root = wire::root(api, base)?;
        // Bedrock always carries a credential: a bound key, the ambient bearer
        // token or a SigV4 signature.
        require_tls(&root, key.is_some() || api == Api::Bedrock)?;
        wire::check_access(api, &root, &options, key.as_deref())?;
        let url = wire::route(api, &root, name, &options, key.as_deref())?.url;
        let idle_read_timeout =
            parse_idle_timeout(std::env::var("LYON_MODEL_IDLE_SECS").ok().as_deref());
        let client = build_streaming_client(&url, key.is_some(), no_proxy, idle_read_timeout)?;
        Ok(Self {
            api,
            admission: None,
            provider: None,
            budget: None,
            api_fallback: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            profile: None,
            project: String::new(),
            cache_key: None,
            client,
            idle_read_timeout,
            base: root,
            given: crate::model::normalize_base(base),
            url,
            options,
            no_proxy,
            key,
            name: name.to_owned(),
            effort: crate::Effort::None,
            progress: None,
            plan: false,
        })
    }

    /// The route of the next request for `api`: the checked URL, framing and auth.
    fn route(&self, api: Api) -> Result<wire::Route> {
        wire::route(api, &self.base, &self.name, &self.options, self.key.as_deref())
    }

    /// The identity a native replay of the next request is bound to.
    fn native_source(&self, route: &wire::Route) -> String {
        wire::native_source(
            self.api,
            &self.base,
            &self.name,
            route,
            self.profile.as_deref().unwrap_or(""),
            self.key.as_deref(),
        )
    }

    pub async fn list_models(base: &str, key: Option<&str>, no_proxy: bool) -> Result<Vec<String>> {
        Self::discover_models(base, key, no_proxy)
            .await
            .map(|(models, _)| models)
    }

    /// The models of the endpoint and the base they belong to. A base without a path
    /// (`https://host`) whose `/models` answers 404 is asked again at `/v1/models`, and
    /// `<base>/v1` is then the base returned; every other base is returned as given. When
    /// the second request fails as well, the error is the first answer's.
    pub async fn discover_models(
        base: &str,
        key: Option<&str>,
        no_proxy: bool,
    ) -> Result<(Vec<String>, String)> {
        Self::discover_with(Api::Chat, base, key, no_proxy, &Options::default()).await
    }

    /// `discover_models` for one protocol: the OpenAI codecs keep their bare-host
    /// `/v1` retry; a native protocol pages its own listing with its own headers, and
    /// a protocol without a listing says so instead of guessing.
    pub(crate) async fn discover_with(
        api: Api,
        base: &str,
        key: Option<&str>,
        no_proxy: bool,
        options: &Options,
    ) -> Result<(Vec<String>, String)> {
        // A protocol without a listing says so before anything is checked or sent:
        // Azure and Bedrock models are entered by hand.
        if !api.listable() {
            return Err(wire::UNSUPPORTED_LIST.into());
        }
        if !api.legacy_codec() {
            return Self::discover_native(api, base, key, no_proxy, options).await;
        }
        let _ = options;
        let base = normalize_base(base);
        let url = endpoint(&base)?;
        require_tls(&url, key.is_some())?;
        let client = build_client(&url, key.is_some(), no_proxy, LIST_TIMEOUT)?;
        let first = match Self::get_models(&client, models_url(&url), key).await {
            Ok(models) => return Ok((models, base)),
            Err(first) => first,
        };
        let bare = url.path() == "/" && matches!(first.downcast_ref::<Status>(), Some(Status(404)));
        if !bare {
            return Err(first);
        }
        let mut v1 = url.clone();
        v1.set_path("/v1");
        Self::get_models(&client, models_url(&v1), key)
            .await
            .map(|models| (models, format!("{base}/v1")))
            .or(Err(first))
    }

    /// Walks a native listing page by page: the protocol's headers on every request,
    /// the body bounded per page and in total, at most [`wire::LIST_PAGE_LIMIT`] pages
    /// and 512 ids, the page token placed by the builder and never from the user.
    async fn discover_native(
        api: Api,
        base: &str,
        key: Option<&str>,
        no_proxy: bool,
        options: &Options,
    ) -> Result<(Vec<String>, String)> {
        let options = options.clone().retain(api)?;
        let root = wire::root(api, base)?;
        require_tls(&root, key.is_some() || api == Api::Bedrock)?;
        if api.requires_key() && key.is_none() {
            return Err(MISSING_CREDENTIAL.into());
        }
        let mut url =
            wire::models_route(api, &root).ok_or_else(|| wire::UNSUPPORTED_LIST.to_owned())?;
        let route = wire::route(api, &root, "models", &options, key.as_deref())?;
        let client = build_client(&url, key.is_some(), no_proxy, LIST_TIMEOUT)?;
        let mut ids: Vec<String> = Vec::new();
        let mut total = 0usize;
        for _ in 0..wire::LIST_PAGE_LIMIT {
            let body = Self::get_page(&client, url.clone(), &route, key, &mut total).await?;
            let (page, next) = match api {
                Api::Anthropic => anthropic::list_ids(&body)?,
                Api::Gemini => gemini::list_ids(&body)?,
                Api::Ollama => ollama::list_ids(&body)?,
                _ => return Err(wire::UNSUPPORTED_LIST.into()),
            };
            for id in page {
                if ids.len() >= 512 {
                    break;
                }
                if key.is_none_or(|secret| !id.contains(secret)) && !ids.contains(&id) {
                    ids.push(id);
                }
            }
            match (api, next) {
                (Api::Anthropic, Some(last)) => {
                    url.query_pairs_mut().clear().append_pair("after_id", &last);
                }
                (Api::Gemini, Some(token)) => {
                    url.query_pairs_mut()
                        .clear()
                        .append_pair("pageToken", &token);
                }
                (_, _) => break,
            }
            if ids.len() >= 512 {
                break;
            }
        }
        ids.sort();
        Ok((ids, wire::normalized_root(&root)))
    }

    /// `GET url` of a native listing page: the route's headers, the body bounded,
    /// an answer that is not 2xx is [`Status`].
    async fn get_page(
        client: &Client,
        url: Url,
        route: &wire::Route,
        key: Option<&str>,
        total: &mut usize,
    ) -> Result<Vec<u8>> {
        // A listing is a JSON document whatever the inference route streams.
        let mut headers = route.headers(key)?;
        headers.insert(
            reqwest::header::ACCEPT,
            reqwest::header::HeaderValue::from_static(wire::JSON),
        );
        let response = client
            .get(url)
            .headers(headers)
            .send()
            .await
            .map_err(|error| {
                if error.is_timeout() {
                    format!("model list timeout ({}s)", LIST_TIMEOUT.as_secs())
                } else {
                    "model list request failed".to_owned()
                }
            })?;
        if !response.status().is_success() {
            return Err(Status(response.status().as_u16()).into());
        }
        let mut stream = response.bytes_stream();
        let mut body = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|error| {
                if error.is_timeout() {
                    format!("model list timeout ({}s)", LIST_TIMEOUT.as_secs())
                } else {
                    "model list interrupted".to_owned()
                }
            })?;
            if total.saturating_add(chunk.len()) > LIST_LIMIT {
                return Err("model list too large".into());
            }
            *total += chunk.len();
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }

    /// `GET url` for the ids a models endpoint lists: the bearer token when `key` is
    /// given, the body bounded by `LIST_LIMIT` and every id cleared of the key; an answer
    /// that is not 2xx is [`Status`].
    async fn get_models(client: &Client, url: Url, key: Option<&str>) -> Result<Vec<String>> {
        let mut request = client.get(url);
        if let Some(key) = key {
            request = request.bearer_auth(key);
        }
        let response = request.send().await.map_err(|error| {
            if error.is_timeout() {
                format!("model list timeout ({}s)", LIST_TIMEOUT.as_secs())
            } else {
                "model list request failed".to_owned()
            }
        })?;
        if !response.status().is_success() {
            return Err(Status(response.status().as_u16()).into());
        }
        let mut stream = response.bytes_stream();
        let mut body = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|error| {
                if error.is_timeout() {
                    format!("model list timeout ({}s)", LIST_TIMEOUT.as_secs())
                } else {
                    "model list interrupted".to_owned()
                }
            })?;
            if chunk.len() > LIST_LIMIT.saturating_sub(body.len()) {
                return Err("model list too large".into());
            }
            body.extend_from_slice(&chunk);
        }
        let value: Value =
            serde_json::from_slice(&body).map_err(|_| "invalid model list response")?;
        if let Some(err_val) = value.get("error").filter(|v| !v.is_null()) {
            let msg = err_val
                .get("message")
                .and_then(Value::as_str)
                .or_else(|| err_val.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            return match msg {
                Some(m) => {
                    let safe = sanitize_stream_error(m, key);
                    Err(format!("model returned an error: {safe}").into())
                }
                None => Err("model returned an error".into()),
            };
        }
        let data = value["data"]
            .as_array()
            .ok_or("invalid model list response")?;
        let mut ids: Vec<String> = data
            .iter()
            .filter_map(|item| item["id"].as_str())
            .filter(|id| safe_id(id) && key.is_none_or(|secret| !id.contains(secret)))
            .map(str::to_owned)
            .collect();
        ids.sort();
        ids.dedup();
        Ok(ids)
    }

    pub async fn complete(
        &self,
        messages: &[Value],
        tools: &[Value],
        tx: &Sender<Event>,
    ) -> Result<Value> {
        self.complete_with_usage(messages, tools, tx)
            .await
            .map(|(message, _)| message)
    }

    /// `complete`, also reporting the token usage the provider returned (zero when none).
    pub async fn complete_with_usage(
        &self,
        messages: &[Value],
        tools: &[Value],
        tx: &Sender<Event>,
    ) -> Result<(Value, Usage)> {
        self.complete_with_hint(messages, tools, tx, None).await
    }

    /// Shared transport for normal turns and the isolated image probe.
    pub(crate) async fn complete_with_hint(
        &self,
        messages: &[Value],
        tools: &[Value],
        tx: &Sender<Event>,
        hint: Option<String>,
    ) -> Result<(Value, Usage)> {
        let mut slots = Vec::with_capacity(2);
        let result = self.stream_attempts(messages, tools, tx, hint, &mut slots).await;
        if result.is_ok() {
            if let Some(gate) = &self.admission { gate.success(); }
            if let Some(gate) = &self.provider { gate.success(); }
        }
        result
    }

    async fn stream_attempts(&self, messages: &[Value], tools: &[Value], tx: &Sender<Event>, hint: Option<String>, slots: &mut Vec<crate::scheduler::Slot>) -> Result<(Value, Usage)> {
        let mut base_body = json!({"model": self.name, "messages": messages, "stream": true});
        let history = base_body["messages"].as_array_mut().unwrap();
        // The private replay envelope is read by a native projection, which replays it
        // only for the source it was signed for; an OpenAI-compatible server never
        // sees it, nor does a native protocol after a switch away from its codec.
        let legacy = self.api.legacy_codec();
        for msg in history.iter_mut() {
            if let Some(obj) = msg.as_object_mut() {
                obj.remove("lyon_failed");
                obj.remove("lyon_elapsed_ms");
                obj.remove("lyon_interruption");
                obj.remove("lyon_thinking");
                obj.remove("lyon_thinking_ms");
                if legacy {
                    obj.remove("lyon_native");
                }
            }
        }
        if let Some(content) = hint {
            history.push(json!({"role":"user", "content":content}));
        }
        if !self.project.is_empty() {
            history.insert(0, json!({"role":"system", "content":self.project}));
        }
        if self.plan {
            history.insert(0,json!({"role":"system", "content":"Plan first. Inspect only with read-only tools. Propose steps, risks and verification. Do not modify files or execute commands."}));
        }
        let key = self.key.as_deref();
        if self.api.requires_key() && key.is_none() {
            return Err(MISSING_CREDENTIAL.into());
        }
        // Every secret the attempts carry: the key, plus the Bearer token or the
        // SigV4 credentials of each attempt as they are resolved.
        let mut secrets = wire::Secrets::new(key);
        // The route of the configured protocol: its URL is the first attempt's, and it
        // stays the reference for headers, framing and the replay source.
        let route = self.route(self.api)?;
        let source = self.native_source(&route);
        // Protocol and URL of the first attempt. A `/responses` endpoint that already
        // answered 404/405 is not asked again: the Chat URL goes first.
        let (mut api, mut url) = if legacy
            && self.api == Api::Responses
            && self.effective_api() == Api::Chat
            && let Some(prefix) = route.url.path().strip_suffix("/responses")
        {
            let mut chat_url = route.url.clone();
            chat_url.set_path(&format!("{prefix}/chat/completions"));
            (Api::Chat, chat_url)
        } else {
            (self.api, route.url.clone())
        };
        // A background refresh can discover /v1 after this live client was built.
        if legacy
            && self.profile.is_some()
            && matches!(url.path(), "/responses" | "/chat/completions")
            && crate::profiles::discovered_v1(&url.origin().ascii_serialization(), key)
        {
            url.set_path(&format!("/v1{}", url.path()));
        }
        let build_body = |api: Api, mut body: Value| -> Result<Value> {
            match api {
                Api::Chat | Api::Azure => {
                    if self.effort != crate::Effort::None {
                        body["reasoning_effort"] = json!(crate::label(self.effort));
                    }
                    if !tools.is_empty() {
                        body["tools"] = json!(tools);
                    }
                    Ok(azure::body(api, &body))
                }
                Api::Responses | Api::AzureResponses => {
                    responses::convert(&mut body, tools, self.effort, self.cache_key.as_deref())?;
                    Ok(azure::body(api, &body))
                }
                _ => unreachable!("native protocols build their body from the canonical history"),
            }
        };
        // A native protocol projects the augmented history once; the projection is
        // rebuilt from that same history for every attempt and after any switch.
        let native_body = |api: Api, body: &Value| -> Result<Value> {
            let groups =
                history::canonical(body["messages"].as_array().ok_or("invalid model input")?)?;
            let probe_tokens = body
                .get("max_tokens")
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok());
            match api {
                Api::Anthropic => anthropic::encode(
                    &self.name,
                    &groups,
                    tools,
                    self.effort,
                    &self.options,
                    &source,
                ),
                Api::Gemini => gemini::encode(
                    &self.name,
                    &groups,
                    tools,
                    self.effort,
                    &self.options,
                    &source,
                ),
                Api::Ollama => ollama::encode(
                    &self.name,
                    &groups,
                    tools,
                    self.effort,
                    &self.options,
                    probe_tokens,
                ),
                Api::Bedrock => bedrock::encode(
                    &self.name,
                    &groups,
                    tools,
                    self.effort,
                    &self.options,
                    &source,
                ),
                _ => unreachable!("native body on an OpenAI codec"),
            }
        };
        let ids = history::Ids::new(api, history);
        let mut fallback_base = (api == Api::Responses).then(|| base_body.clone());
        let mut body = if legacy {
            build_body(api, base_body)?
        } else {
            native_body(api, &base_body)?
        };
        let retry_limit = parse_max_retries(std::env::var("LYON_MAX_RETRIES").ok().as_deref());
        let mut requested;
        let mut attempt = 0;
        let mut fell_back = false;
        loop {
            if let Some(gate) = &self.provider { slots.push(gate.acquire().await); }
            if let Some(gate) = &self.admission { slots.push(gate.acquire().await); }
            // The reservation lives until this attempt is answered: a failure gives the
            // estimate back, a reply replaces it with the usage the provider reported.
            let bytes = serde_json::to_vec(&body)?;
            let estimate = bytes.len() as u64 / 3 + OUTPUT_RESERVE;
            let reservation = self
                .budget
                .as_ref()
                .map(|budget| budget.request(estimate))
                .transpose()?;
            requested = std::time::Instant::now();
            // A key that is not a header value never leaves: the request fails as
            // unsent, the way the legacy codecs always did. A credential fault of
            // its own (a missing AWS pair, a region) is reported as what it is.
            let headers = wire::attempt_headers(&route, &url, &bytes, key, &mut secrets)
                .map_err(|error| {
                    if error.is::<wire::InvalidHeader>() {
                        REQUEST_FAILED.to_owned()
                    } else {
                        error.to_string()
                    }
                })?;
            let request = self.client.post(url.clone()).headers(headers).body(bytes);
            let response = match request.send().await {
                Ok(response) => response,
                Err(error) => {
                    let retryable = error.is_timeout() || error.is_connect() || error.is_request();
                    let text = send_error(error, self.idle_read_timeout);
                    if retryable && attempt < retry_limit {
                        slots.clear();
                        tx.send(Event::Retry {
                            attempt: attempt + 1,
                            max: retry_limit,
                            reason: text,
                        })
                        .await
                        .map_err(|_| "model output receiver closed")?;
                        tokio::time::sleep(RETRY_BACKOFF[attempt]).await;
                        attempt += 1;
                        continue;
                    }
                    return Err(text.into());
                }
            };
            let status = response.status();
            if status.is_success() {
                if fell_back {
                    self.api_fallback
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                }
                // The body is read here, inside the retry loop: a 200 whose stream fails or
                // ends before the model produced anything is worth another attempt, exactly
                // like a request that never got its headers.
                let result = if legacy {
                    self.read_response(response, api.codec(), key, requested, tx)
                        .await
                } else {
                    async {
                        let reply = wire::read_native(
                            response,
                            &route,
                            &secrets,
                            ids.clone(),
                            self.progress,
                            requested,
                            tx,
                        )
                        .await?;
                        let mut message = reply.message;
                        if !reply.parts.is_empty() {
                            message["lyon_native"] = wire::envelope(api, &source, &reply.parts)?;
                        }
                        Ok((message, reply.usage))
                    }
                    .await
                };
                let first = result
                    .as_ref()
                    .err()
                    .and_then(|error| error.downcast_ref::<FirstDelta>())
                    .cloned();
                let Some(first) = first else {
                    let (message, usage) = result?;
                    if let Some(reservation) = reservation {
                        reservation.settle(usage.total());
                    }
                    return Ok((message, usage));
                };
                let text = if first.timeout {
                    format!(
                        "{STREAM_TIMEOUT} ({}s; try increasing LYON_MODEL_IDLE_SECS)",
                        self.idle_read_timeout.as_secs()
                    )
                } else {
                    first.text.to_owned()
                };
                slots.clear();
                if attempt < retry_limit {
                    tx.send(Event::Retry {
                        attempt: attempt + 1,
                        max: retry_limit,
                        reason: text,
                    })
                    .await
                    .map_err(|_| "model output receiver closed")?;
                    tokio::time::sleep(RETRY_BACKOFF[attempt]).await;
                    attempt += 1;
                    continue;
                }
                return Err(text.into());
            }
            slots.clear();
            if status.as_u16() == 429
                && let Some(gate) = self.provider.as_ref().or(self.admission.as_ref())
            {
                gate.throttled();
            }
            // Only the OpenAI Responses route has a Chat fallback: never Azure, never a
            // native endpoint, never on 401 or a stream error.
            if api == Api::Responses
                && matches!(status.as_u16(), 404 | 405)
                && let Some(prefix) = url.path().strip_suffix("/responses")
                && let Some(chat_base) = fallback_base.take()
            {
                fell_back = true;
                let chat_path = format!("{prefix}/chat/completions");
                url.set_path(&chat_path);
                api = Api::Chat;
                body = build_body(Api::Chat, chat_base)?;
                continue;
            }
            let retry_after = response.headers().get(reqwest::header::RETRY_AFTER).cloned();
            let error_type = response
                .headers()
                .get("x-amzn-errortype")
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            let error = HttpError::parse(
                status.as_u16(),
                error_type.as_deref(),
                &error_body(response).await,
            );
            let text = error.text(key, &secrets);
            if error.transient() && attempt < retry_limit {
                tx.send(Event::Retry {
                    attempt: attempt + 1,
                    max: retry_limit,
                    reason: text.clone(),
                })
                .await
                .map_err(|_| "model output receiver closed")?;
                let wait = retry_delay(
                    retry_after.as_ref().and_then(|v| v.to_str().ok()),
                    SystemTime::now(),
                    RETRY_BACKOFF[attempt],
                );
                tokio::time::sleep(wait).await;
                attempt += 1;
                continue;
            }
            return Err(text.into());
        }
    }

    /// Reads a successful response to the end. A body that fails or ends before the
    /// model produced anything is a [`FirstDelta`] error the caller may try again; every
    /// other failure is final.
    async fn read_response(
        &self,
        response: Response,
        api: Api,
        key: Option<&str>,
        requested: std::time::Instant,
        tx: &Sender<Event>,
    ) -> Result<(Value, Usage)> {
        let is_json = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| {
                v.split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .eq_ignore_ascii_case("application/json")
            });
        let mut stream = response.bytes_stream();
        let mut buffer = Vec::new();
        let mut pending_cr = false;
        let mut total = 0usize;
        let mut decoder = Decoder {
            api,
            credential: key,
            thought: self
                .progress
                .map(|visible| Thought::new(visible, requested)),
            ..Decoder::default()
        };
        while let Some(chunk) = stream.next().await {
            let chunk = match chunk {
                Ok(chunk) => chunk,
                Err(error) => {
                    if decoder.emitted {
                        return Err("model response interrupted".into());
                    }
                    // Never formatted: the transport error can include the request URL.
                    let timeout = error.is_timeout();
                    return Err(FirstDelta {
                        text: if timeout {
                            STREAM_TIMEOUT.to_owned()
                        } else {
                            "model response interrupted".to_owned()
                        },
                        timeout,
                    }
                    .into());
                }
            };
            total = total
                .checked_add(chunk.len())
                .ok_or("model response too large")?;
            if total > LIMIT {
                return Err("model response too large".into());
            }
            if is_json {
                buffer.extend_from_slice(&chunk);
                continue;
            }
            let mut rest = chunk.as_ref();
            if pending_cr {
                pending_cr = false;
                if let Some(after_lf) = rest.strip_prefix(b"\n") {
                    rest = after_lf;
                }
            }
            while !rest.is_empty() {
                match rest.iter().position(|&byte| byte == b'\n' || byte == b'\r') {
                    Some(pos) => {
                        let sep = rest[pos];
                        let piece = &rest[..pos];
                        if buffer.is_empty() {
                            decoder.line(piece, tx).await?;
                        } else {
                            buffer.extend_from_slice(piece);
                            decoder.line(&buffer, tx).await?;
                            buffer.clear();
                        }
                        rest = &rest[pos + 1..];
                        if sep == b'\r' {
                            if let Some(after_lf) = rest.strip_prefix(b"\n") {
                                rest = after_lf;
                            } else if rest.is_empty() {
                                pending_cr = true;
                            }
                        }
                    }
                    None => {
                        buffer.extend_from_slice(rest);
                        break;
                    }
                }
            }
            if decoder.done {
                if decoder.truncated() && !decoder.emitted {
                    return Err(truncated_before_output().into());
                }
                let usage = decoder.usage.unwrap_or_default();
                return decoder.finish().map(|message| (message, usage));
            }
        }
        if is_json {
            if buffer.is_empty() {
                // A 200 that closed without a body: nothing arrived to accept or reject.
                return Err(truncated_before_output().into());
            }
            let value: Value =
                serde_json::from_slice(&buffer).map_err(|_| "invalid model JSON response")?;
            if api == Api::Responses {
                decoder.completed(&value, tx).await?;
                let usage = decoder.usage.unwrap_or_default();
                return decoder.finish().map(|message| (message, usage));
            }
            if value.get("error").is_some_and(|v| !v.is_null()) {
                return Err("model returned an error".into());
            }
            let usage = Usage::from_value(&value["usage"]).unwrap_or_default();
            let choice = value
                .get("choices")
                .and_then(Value::as_array)
                .and_then(|c| c.first())
                .ok_or("missing model choice")?;
            valid_finish(choice.get("finish_reason"))?;
            let mut message = choice
                .get("message")
                .ok_or("missing assistant message")?
                .clone();
            validate_message(&message, key)?;
            decoder.progress(&message, true, tx).await?;
            if let Some(obj) = message.as_object_mut() {
                obj.remove("reasoning_content");
                obj.remove("reasoning");
                obj.remove("thinking");
                obj.remove("lyon_failed");
                obj.remove("lyon_elapsed_ms");
                obj.remove("lyon_interruption");
                obj.remove("lyon_thinking");
                obj.remove("lyon_thinking_ms");
            }
            if let Some(text) = message["content"].as_str() {
                send_text(tx, text).await?;
            }
            Ok((message, usage))
        } else {
            if !buffer.is_empty() {
                decoder.line(&buffer, tx).await?;
            }
            decoder.event(tx).await?;
            if decoder.truncated() && !decoder.emitted {
                return Err(truncated_before_output().into());
            }
            let usage = decoder.usage.unwrap_or_default();
            decoder.finish().map(|message| (message, usage))
        }
    }
}

/// The base URL as the program keeps it: trimmed, without trailing `/`, and without an
/// endpoint path copied after it (`/chat/completions`, `/responses`, `/models`); `/v1`
/// and every other path stay.
pub fn normalize_base(input: &str) -> String {
    let base = input.trim().trim_end_matches('/');
    base.strip_suffix("/chat/completions")
        .or_else(|| base.strip_suffix("/responses"))
        .or_else(|| base.strip_suffix("/models"))
        .unwrap_or(base)
        .trim_end_matches('/')
        .to_owned()
}

/// `<base>/models`, the one path a models listing is asked from.
fn models_url(base: &Url) -> Url {
    let mut url = base.clone();
    url.set_path(&format!("{}/models", url.path().trim_end_matches('/')));
    url
}

fn endpoint(base: &str) -> Result<Url> {
    let base = normalize_base(base);
    if base.chars().any(char::is_control) {
        return Err("invalid model base URL".into());
    }
    let url = Url::parse(&base).map_err(|_| "invalid model base URL")?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("invalid model configuration".into());
    }
    Ok(url)
}

fn require_tls(url: &Url, authenticated: bool) -> Result<()> {
    if authenticated
        && url.scheme() != "https"
        && !url.host_str().is_some_and(|host| {
            host == "localhost"
                || host
                    .trim_matches(['[', ']'])
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
        })
    {
        return Err("authenticated remote model endpoints require HTTPS".into());
    }
    Ok(())
}

fn parse_max_retries(value: Option<&str>) -> usize {
    value
        .and_then(|s| s.trim().parse::<usize>().ok())
        .filter(|&n| n <= RETRY_LIMIT)
        .unwrap_or(RETRY_LIMIT)
}

fn retry_delay(value: Option<&str>, now: SystemTime, backoff: Duration) -> Duration {
    let hint = value.map(str::trim).and_then(|s| {
        if let Ok(secs) = s.parse::<u64>() {
            return Some(Duration::from_secs(secs));
        }
        httpdate::parse_http_date(s).ok()?.duration_since(now).ok()
    });
    backoff.max(hint.unwrap_or_default().min(Duration::from_secs(30)))
}

fn parse_idle_timeout(value: Option<&str>) -> Duration {
    let secs = value
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|n| (1..=3600).contains(n))
        .unwrap_or(300);
    Duration::from_secs(secs)
}

fn build_streaming_client(
    url: &Url,
    authenticated: bool,
    no_proxy: bool,
    idle_read_timeout: Duration,
) -> Result<Client> {
    let mut builder = Client::builder()
        .redirect(Policy::none())
        .tcp_nodelay(true)
        .tcp_keepalive(Duration::from_secs(30))
        .pool_idle_timeout(Duration::from_secs(90))
        .pool_max_idle_per_host(8)
        .connect_timeout(Duration::from_secs(12))
        .read_timeout(idle_read_timeout);
    if no_proxy || (authenticated && url.scheme() == "http") {
        builder = builder.no_proxy();
    }
    builder
        .build()
        .map_err(|_| "could not initialize model client".into())
}

fn build_client(
    url: &Url,
    authenticated: bool,
    no_proxy: bool,
    timeout: Duration,
) -> Result<Client> {
    let mut builder = Client::builder()
        .redirect(Policy::none())
        .tcp_nodelay(true)
        .tcp_keepalive(Duration::from_secs(30))
        .pool_idle_timeout(Duration::from_secs(90))
        .pool_max_idle_per_host(8)
        .connect_timeout(Duration::from_secs(20))
        .timeout(timeout);
    if no_proxy || (authenticated && url.scheme() == "http") {
        builder = builder.no_proxy();
    }
    builder
        .build()
        .map_err(|_| "could not initialize model client".into())
}

/// Bind probe evidence to the request target without writing URLs or keys to disk.
pub(crate) fn probe_id(profile: &str, model: &str, endpoint: &str, api: Api) -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    for part in [profile, model, endpoint, api.label()] {
        hash.update(part.as_bytes());
        hash.update([0]);
    }
    format!("{:x}", hash.finalize())
}

pub(crate) fn diagnostic_id(id: &str, key: Option<&str>) -> String {
    if safe_id(id)
        && !id.contains(['@', '?', '#', '=', '\\'])
        && !id.contains("://")
        && !id.starts_with(['/', '.'])
        && !id.to_ascii_lowercase().starts_with("sk-")
        && crate::progress::safe_line(id, key) == id
    {
        id.to_owned()
    } else {
        "[redacted]".to_owned()
    }
}

fn safe_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= LIST_ID_LIMIT
        && id.trim() == id
        && !id.chars().any(|c| {
            c.is_control()
                || matches!(
                    c,
                    '\u{061c}'
                        | '\u{200b}'..='\u{200f}'
                        | '\u{202a}'..='\u{202e}'
                        | '\u{2060}'..='\u{2064}'
                        | '\u{2066}'..='\u{2069}'
                        | '\u{feff}'
                )
        })
}

fn reasoning(message: &Value) -> Option<&str> {
    ["reasoning_content", "reasoning", "thinking"]
        .into_iter()
        .find_map(|key| message[key].as_str().filter(|s| !s.is_empty()))
}

pub(crate) fn safe_prefix(text: &str, key: &str) -> usize {
    let start = text.ceil_char_boundary(text.len().saturating_sub(key.len().saturating_sub(1)));
    text[start..]
        .char_indices()
        .find_map(|(i, _)| key.starts_with(&text[start + i..]).then_some(start + i))
        .unwrap_or(text.len())
}

async fn send_text(tx: &Sender<Event>, text: &str) -> Result<()> {
    let safe: String = text
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect();
    if !safe.is_empty() {
        tx.send(Event::Delta(safe))
            .await
            .map_err(|_| "model output receiver closed")?;
    }
    Ok(())
}

fn valid_finish(reason: Option<&Value>) -> Result<()> {
    match reason.and_then(Value::as_str) {
        Some("stop" | "tool_calls") => Ok(()),
        _ => Err("model response incomplete or rejected".into()),
    }
}

fn validate_message(message: &Value, credential: Option<&str>) -> Result<()> {
    reject_echo(message, credential)?;
    if message["role"] != "assistant" {
        return Err("invalid assistant role".into());
    }
    if !message["content"].is_null() && !message["content"].is_string() {
        return Err("invalid assistant content".into());
    }
    if let Some(calls) = message.get("tool_calls") {
        let calls = calls.as_array().ok_or("invalid tool calls")?;
        for call in calls {
            if call["id"].as_str().is_none_or(str::is_empty)
                || call["type"] != "function"
                || call["function"]["name"].as_str().is_none_or(str::is_empty)
            {
                return Err("invalid tool call".into());
            }
            let arguments = call["function"]["arguments"]
                .as_str()
                .and_then(|args| serde_json::from_str::<Value>(args).ok())
                .filter(Value::is_object)
                .ok_or("invalid tool call")?;
            reject_echo(&arguments, credential)?;
        }
    }
    Ok(())
}

fn sanitize_stream_error(msg: &str, credential: Option<&str>) -> String {
    let mut clean = msg.trim().to_owned();
    if let Some(secret) = credential.filter(|s| !s.is_empty()) {
        clean = clean.replace(secret, "[REDACTED]");
    }
    if clean.len() > 240 {
        let mut end = 240;
        while !clean.is_char_boundary(end) {
            end -= 1;
        }
        clean.truncate(end);
        clean.push_str("...");
    }
    clean
}

fn reject_echo(value: &Value, credential: Option<&str>) -> Result<()> {
    let Some(key) = credential.filter(|s| !s.is_empty()) else {
        return Ok(());
    };
    match value {
        Value::String(text)
            if text.contains(key)
                || (text.chars().any(char::is_control)
                    && text
                        .chars()
                        .filter(|c| !c.is_control())
                        .collect::<String>()
                        .contains(key)) =>
        {
            return Err("model returned a credential".into());
        }
        Value::Object(fields) => {
            for (name, field) in fields {
                if name.contains(key) {
                    return Err("model returned a credential".into());
                }
                reject_echo(field, credential)?;
            }
        }
        Value::Array(items) => {
            for item in items {
                reject_echo(item, credential)?;
            }
        }
        _ => (),
    }
    Ok(())
}

#[derive(Default)]
struct Decoder<'a> {
    api: Api,
    event_name: String,
    text_parts: BTreeMap<(usize, usize), std::ops::Range<usize>>,
    credential: Option<&'a str>,
    pending_text: String,
    thought: Option<Thought>,
    data: String,
    content: String,
    calls: BTreeMap<usize, Value>,
    usage: Option<Usage>,
    finished: bool,
    done: bool,
    started: bool,
    /// Whether any output went out for this response; until then a failure can be
    /// retried without repeating what the user already saw.
    emitted: bool,
}

impl Decoder<'_> {
    /// The stream ended without a `[DONE]` or a finish reason.
    fn truncated(&self) -> bool {
        !self.done || !self.finished
    }

    async fn progress(&mut self, delta: &Value, end: bool, tx: &Sender<Event>) -> Result<()> {
        if let Some(thought) = &mut self.thought
            && let Some(part) = reasoning(delta)
        {
            self.emitted = true;
            thought.push(part, self.credential, tx).await?;
        }
        if end && let Some(thought) = self.thought.take() {
            thought.finish(tx).await?;
        }
        Ok(())
    }

    async fn line(&mut self, bytes: &[u8], tx: &Sender<Event>) -> Result<()> {
        let bytes = if !self.started {
            self.started = true;
            bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes)
        } else {
            bytes
        };
        let line = std::str::from_utf8(bytes)
            .map_err(|_| "invalid UTF-8 in model stream")?
            .trim_end_matches('\r');
        if line.is_empty() {
            return self.event(tx).await;
        }
        if let Some(data) = line.strip_prefix("data:") {
            if !self.data.is_empty() {
                self.data.push('\n');
            }
            self.data.push_str(data.strip_prefix(' ').unwrap_or(data));
        } else if let Some(name) = line.strip_prefix("event:") {
            let name = name.trim();
            if self.api == Api::Responses
                || name == "error"
                || matches!(name, "response.failed" | "response.incomplete")
            {
                self.event_name = name.to_owned();
            }
        }
        Ok(())
    }

    async fn event(&mut self, tx: &Sender<Event>) -> Result<()> {
        let name = std::mem::take(&mut self.event_name);
        if matches!(name.as_str(), "error" | "response.failed" | "response.incomplete") {
            let raw = std::mem::take(&mut self.data);
            let detail = serde_json::from_str::<Value>(&raw).ok().and_then(|v| {
                v.pointer("/error/message")
                    .or_else(|| v.pointer("/response/error/message"))
                    .or_else(|| v.pointer("/response/incomplete_details/reason"))
                    .or_else(|| v.get("message"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
            });
            return match detail {
                Some(msg) => {
                    let safe = sanitize_stream_error(&msg, self.credential);
                    Err(format!("model stream error ({name}): {safe}").into())
                }
                None => Err("model stream error".into()),
            };
        }
        if self.data.is_empty() {
            return Ok(());
        }
        let data = std::mem::take(&mut self.data);
        if self.api == Api::Responses && data == "[DONE]" && self.finished {
            return Ok(());
        }
        if self.done {
            return Err("data after model stream end".into());
        }
        if data == "[DONE]" {
            self.done = true;
            return Ok(());
        }
        let value: Value = serde_json::from_str(&data).map_err(|_| "invalid model stream JSON")?;
        if self.api == Api::Responses {
            return self.response_event(&name, &value, tx).await;
        }
        if let Some(usage) = Usage::from_value(&value["usage"]) {
            self.usage = Some(usage); // the final numbers arrive in the last chunk
        }
        if value.get("error").is_some_and(|v| !v.is_null()) {
            return Err("model returned an error".into());
        }
        let choices = value["choices"].as_array().ok_or("missing model choices")?;
        for choice in choices {
            if choice["index"].as_u64() != Some(0) {
                return Err("unexpected model choice index".into());
            }
            if self.finished {
                return Err("model data after finish reason".into());
            }
            let delta = choice.get("delta").ok_or("missing model delta")?;
            reject_echo(delta, self.credential)?;
            let end = delta["content"].as_str().is_some_and(|s| {
                s.chars()
                    .any(|c| !c.is_control() || matches!(c, '\n' | '\t'))
            }) || delta["tool_calls"]
                .as_array()
                .is_some_and(|calls| !calls.is_empty())
                || !choice["finish_reason"].is_null();
            self.progress(delta, end, tx).await?;
            if let Some(role) = delta.get("role")
                && role != "assistant"
            {
                return Err("invalid streamed role".into());
            }
            if let Some(text) = delta.get("content").filter(|v| !v.is_null()) {
                let text = text.as_str().ok_or("invalid streamed content")?;
                self.text(text, tx).await?;
            }
            if let Some(calls) = delta.get("tool_calls") {
                let calls = calls.as_array().ok_or("invalid streamed tool calls")?;
                if !calls.is_empty() {
                    self.emitted = true;
                }
                for part in calls {
                    let index = part["index"]
                        .as_u64()
                        .filter(|i| *i < 128)
                        .ok_or("invalid tool index")? as usize;
                    let call = self.calls.entry(index).or_insert_with(|| json!({"id":"", "type":"function", "function":{"name":"", "arguments":""}}));
                    if let Some(kind) = part.get("type")
                        && kind != "function"
                    {
                        return Err("invalid tool type".into());
                    }
                    append(&mut call["id"], part.get("id"))?;
                    if let Some(function) = part.get("function") {
                        if !function.is_object() {
                            return Err("invalid tool function".into());
                        }
                        append(&mut call["function"]["name"], function.get("name"))?;
                        append(
                            &mut call["function"]["arguments"],
                            function.get("arguments"),
                        )?;
                    }
                }
            }
            if let Some(reason) = choice.get("finish_reason").filter(|v| !v.is_null()) {
                valid_finish(Some(reason))?;
                send_text(tx, &self.pending_text).await?;
                self.pending_text.clear();
                self.finished = true;
            }
        }
        Ok(())
    }

    async fn text(&mut self, text: &str, tx: &Sender<Event>) -> Result<()> {
        self.content.push_str(text);
        self.emitted = true;
        if let Some(key) = self.credential.filter(|s| !s.is_empty()) {
            self.pending_text.extend(
                text.chars()
                    .filter(|c| !c.is_control() || matches!(c, '\n' | '\t')),
            );
            let pending = &mut self.pending_text;
            if pending.contains(key) {
                return Err("model returned a credential".into());
            }
            let keep = safe_prefix(pending, key);
            send_text(tx, &pending[..keep]).await?;
            pending.drain(..keep);
        } else {
            send_text(tx, text).await?;
        }
        Ok(())
    }

    fn finish(self) -> Result<Value> {
        if self.truncated() {
            return Err("truncated model stream".into());
        }
        let mut message = json!({"role":"assistant", "content":self.content});
        if !self.calls.is_empty() {
            if self.api == Api::Chat && self.calls.keys().copied().ne(0..self.calls.len()) {
                return Err("missing streamed tool call".into());
            }
            message["tool_calls"] = Value::Array(self.calls.into_values().collect());
        }
        validate_message(&message, self.credential)?;
        Ok(message)
    }
}

fn append(target: &mut Value, fragment: Option<&Value>) -> Result<()> {
    if let Some(fragment) = fragment {
        let fragment = fragment.as_str().ok_or("invalid tool fragment")?;
        if let Value::String(text) = target {
            text.push_str(fragment);
        } else {
            *target = Value::String(fragment.to_owned());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authenticated_http_is_local_only() {
        assert!(Model::new("http://example.org/v1", Some("fake".into()), "test").is_err());
        assert!(Model::new("http://[::1]/v1", Some("fake".into()), "test").is_ok());
        assert!(
            Model::without_proxy("http://example.org/v1", Some("fake".into()), "test").is_err()
        );
        assert!(Model::without_proxy("http://[::1]/v1", Some("fake".into()), "test").is_ok());
    }

    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;

    #[test]
    fn max_retries_can_only_reduce_the_default_budget() {
        for (value, expected) in [
            (None, 6),
            (Some(""), 6),
            (Some("invalid"), 6),
            (Some("-1"), 6),
            (Some("0"), 0),
            (Some(" 3 "), 3),
            (Some("6"), 6),
            (Some("7"), 6),
            (Some("18446744073709551616"), 6),
        ] {
            assert_eq!(parse_max_retries(value), expected, "{value:?}");
        }
    }

    #[test]
    fn retry_after_seconds_respect_backoff_and_cap() {
        let backoff = Duration::from_secs(4);
        for (value, secs) in [
            (None, 4),
            (Some(""), 4),
            (Some("invalid"), 4),
            (Some("-1"), 4),
            (Some("0"), 4),
            (Some("3"), 4),
            (Some(" 21 "), 21),
            (Some("30"), 30),
            (Some("31"), 30),
            (Some("18446744073709551615"), 30),
        ] {
            let wait = retry_delay(value, SystemTime::UNIX_EPOCH, backoff);
            assert_eq!(wait, Duration::from_secs(secs), "{value:?}");
        }
    }

    #[test]
    fn retry_after_dates_are_relative_to_now_with_the_same_bounds() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(10);
        for (date, secs) in [
            ("Thu, 01 Jan 1970 00:00:09 GMT", 4),
            ("Thu, 01 Jan 1970 00:00:10 GMT", 4),
            ("Thu, 01 Jan 1970 00:00:12 GMT", 4),
            ("Thu, 01 Jan 1970 00:00:35 GMT", 25),
            ("Thu, 01 Jan 1970 00:00:41 GMT", 30),
        ] {
            let wait = retry_delay(Some(date), now, Duration::from_secs(4));
            assert_eq!(wait, Duration::from_secs(secs), "{date}");
        }
    }

    #[test]
    fn streaming_idle_timeout_accepts_only_seconds_in_range() {
        for (value, secs) in [
            (None, 300),
            (Some(""), 300),
            (Some("invalid"), 300),
            (Some("-1"), 300),
            (Some("0"), 300),
            (Some("1"), 1),
            (Some(" 123 "), 123),
            (Some("3600"), 3600),
            (Some("3601"), 300),
            (Some("18446744073709551616"), 300),
        ] {
            assert_eq!(parse_idle_timeout(value), Duration::from_secs(secs), "{value:?}");
        }
    }

    #[tokio::test]
    async fn header_timeout_exhausts_retries_and_is_safe_and_switchable() {
        // TCP connects, but the listener never sends response headers.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/private-path", listener.local_addr().unwrap());
        let mut model = Model::without_proxy(&base, Some("secret-key".into()), "test").unwrap();
        model.idle_read_timeout = Duration::from_secs(1);
        model.client = build_streaming_client(&model.url, true, true, model.idle_read_timeout).unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(RETRY_LIMIT + 1);
        let error = tokio::time::timeout(Duration::from_secs(12), model.complete(&[], &[], &tx))
            .await
            .unwrap()
            .unwrap_err()
            .to_string();
        assert_eq!(
            error,
            "model request failed: timeout waiting for response headers (1s; try increasing LYON_MODEL_IDLE_SECS)"
        );
        for attempt in 1..=RETRY_LIMIT {
            assert_eq!(rx.try_recv().unwrap(), Event::Retry {
                attempt, max: RETRY_LIMIT, reason: error.clone(),
            });
        }
        assert_eq!(switchable(&error), Some(Switch::Unavailable));
    }

    #[tokio::test]
    async fn send_connection_and_other_failures_are_safe_and_switchable() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/private-path", listener.local_addr().unwrap());
        drop(listener);
        let (tx, _rx) = tokio::sync::mpsc::channel(RETRY_LIMIT + 1);
        for (key, expected) in [("secret-key", CONNECT_FAILED), ("invalid\nkey", REQUEST_FAILED)] {
            let model = Model::without_proxy(&base, Some(key.into()), "test").unwrap();
            let error = model.complete(&[], &[], &tx).await.unwrap_err().to_string();
            assert_eq!(error, expected);
            assert_eq!(switchable(&error), Some(Switch::Unavailable));
        }
        assert_eq!(switchable(CONNECT_TIMEOUT), Some(Switch::Unavailable));
        assert_eq!(switchable("model response interrupted"), None);
    }

    fn server(
        status: &str,
        content_type: &str,
        body: &[u8],
        fragmented: bool,
    ) -> (String, mpsc::Receiver<String>, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let headers = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let body = body.to_vec();
        let (tx, rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = Vec::new();
            let mut byte = [0u8];
            while !request.ends_with(b"\r\n\r\n") {
                socket.read_exact(&mut byte).unwrap();
                request.push(byte[0]);
            }
            let headers_in = String::from_utf8(request.clone()).unwrap();
            let length: usize = headers_in
                .lines()
                .find_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    key.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse().unwrap())
                })
                .unwrap_or(0);
            let mut data = vec![0; length];
            socket.read_exact(&mut data).unwrap();
            request.extend_from_slice(&data);
            tx.send(String::from_utf8(request).unwrap()).unwrap();
            if socket.write_all(headers.as_bytes()).is_err() {
                return;
            }
            if fragmented {
                for byte in body {
                    if socket.write_all(&[byte]).is_err() {
                        break;
                    }
                    std::thread::sleep(Duration::from_micros(100));
                }
            } else {
                let _ = socket.write_all(&body);
            }
        });
        (base, rx, handle)
    }

    fn event(delta: Value, finish: Value) -> String {
        format!(
            "data: {}\r\n\r\n",
            json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]})
        )
    }

    #[tokio::test]
    async fn responses_stream_and_json_agree_without_duplicate_text_or_calls() {
        let call = json!({"type":"function_call","name":"lookup","arguments":"{}","call_id":"c"});
        let response = json!({"status":"completed","error":null,"usage":{"input_tokens":3,"output_tokens":2,"total_tokens":6},"output":[
            {"type":"message","role":"assistant","content":[{"type":"output_text","text":"你好"}]},call
        ]});
        let stream = [
            json!({"type":"response.created"}),
            json!({"type":"response.output_text.delta","delta":"你"}),
            json!({"type":"response.output_text.delta","delta":"好"}),
            json!({"type":"response.output_text.done","text":"你好"}),
            json!({"type":"response.output_item.done","output_index":1,"item":call}),
            json!({"type":"response.completed","response":response}),
        ]
        .into_iter()
        .map(|v| format!("data: {v}\r\n\r\n"))
        .collect::<String>();
        for (mime, body) in [
            ("text/event-stream", stream),
            ("application/json", response.to_string()),
        ] {
            let (base, _request, handle) = server("200 OK", mime, body.as_bytes(), true);
            let model = Model::configure(&base, None, "test", true, Api::Responses).unwrap();
            let (tx, mut rx) = tokio::sync::mpsc::channel(8);
            let (message, usage) = model.complete_with_usage(&[], &[], &tx).await.unwrap();
            assert_eq!(
                usage,
                Usage {
                    prompt: 3,
                    completion: 2,
                    total: 6, ..Default::default() }
            );
            assert_eq!(
                message,
                json!({"role":"assistant","content":"你好","tool_calls":[{"type":"function","id":"c","function":{"name":"lookup","arguments":"{}"}}]})
            );
            if mime == "text/event-stream" {
                assert_eq!(rx.try_recv().unwrap(), Event::Delta("你".into()));
                assert_eq!(rx.try_recv().unwrap(), Event::Delta("好".into()));
            } else {
                assert_eq!(rx.try_recv().unwrap(), Event::Delta("你好".into()));
            }
            assert!(rx.try_recv().is_err());
            handle.join().unwrap();
        }
    }

    #[tokio::test]
    async fn responses_reject_failures_truncation_and_reflected_credentials() {
        for body in [
            "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"call_id\":\"c\",\"name\":\"x\",\"arguments\":\"{}\"}}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"output\":[]}}\n\n",
            "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"message\":\"fixture-secret\"}}}\n\n",
            "data: {\"type\":\"response.incomplete\"}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"function_call\",\"status\":\"incomplete\",\"call_id\":\"c\",\"name\":\"x\",\"arguments\":\"{}\"}]}}\n\n",
            "data: {\"type\":\"error\",\"message\":\"fixture-secret\"}\n\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\ndata: [DONE]\n\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"fixture-\"}\n\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"secret\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{}}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"function_call\",\"call_id\":\"c\",\"name\":\"fixture-secret\",\"arguments\":\"{}\"}]}}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"function_call\",\"call_id\":\"c\",\"name\":\"x\",\"arguments\":\"[]\"}]}}\n\n",
        ] {
            let (base, _request, handle) =
                server("200 OK", "text/event-stream", body.as_bytes(), false);
            let model = Model::configure(
                &base,
                Some("fixture-secret".into()),
                "test",
                false,
                Api::Responses,
            )
            .unwrap();
            let (tx, mut rx) = tokio::sync::mpsc::channel(8);
            let error = model.complete(&[], &[], &tx).await.unwrap_err().to_string();
            assert!(!error.contains("fixture"));
            while let Ok(event) = rx.try_recv() {
                assert_eq!(event, Event::Delta("partial".into()));
            }
            handle.join().unwrap();
        }
    }

    #[tokio::test]
    async fn reasoning_stream_preserves_fragments_and_stops_at_first_output() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let mut decoder = Decoder {
            thought: Some(Thought::new(true, std::time::Instant::now())),
            ..Decoder::default()
        };
        for field in [
            "reasoning_content",
            "reasoning_content",
            "reasoning",
            "thinking",
        ] {
            let part = format!("{field} {} {}", "A".repeat(120), "中".repeat(111));
            decoder.data = json!({"choices":[{"index":0,"delta":{field:part}}]}).to_string();
            decoder.event(&tx).await.unwrap();
            assert_eq!(rx.try_recv().unwrap(), Event::Thinking(part));
        }
        decoder.data =
            json!({"choices":[{"index":0,"delta":{"content":"正文"},"finish_reason":"stop"}]})
                .to_string();
        decoder.event(&tx).await.unwrap();
        assert!(matches!(rx.try_recv(), Ok(Event::Thought(_))));
        assert_eq!(rx.try_recv().unwrap(), Event::Delta("正文".into()));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn silent_wait_ignores_empty_tool_arrays_and_role() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let mut decoder = Decoder {
            thought: Some(Thought::new(
                false,
                std::time::Instant::now() - Duration::from_millis(301),
            )),
            ..Decoder::default()
        };
        decoder.data=json!({"choices":[{"index":0,"delta":{"role":"assistant","content":"","tool_calls":[]}}]}).to_string();
        decoder.event(&tx).await.unwrap();
        assert!(rx.try_recv().is_err());
        decoder.data=json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"read","type":"function","function":{"name":"read_file","arguments":"{}"}}]}}]}).to_string();
        decoder.event(&tx).await.unwrap();
        assert!(matches!(rx.try_recv(), Ok(Event::Thought(t)) if t>=Duration::from_millis(300)));
    }

    #[tokio::test]
    async fn reasoning_is_progress_only_and_effort_reaches_server() {
        for (field, visible) in [("reasoning_content", true), ("reasoning", false)] {
            let body = format!(
                "{}{}data: [DONE]\n\n",
                event(json!({field:"probe"}), Value::Null),
                event(json!({"content":"answer"}), json!("stop"))
            );
            let (base, request, handle) =
                server("200 OK", "text/event-stream", body.as_bytes(), true);
            let mut model = Model::new(&base, None, "test").unwrap();
            let (tx, mut output) = tokio::sync::mpsc::channel(4);
            model.progress = Some(visible);
            model.effort = crate::Effort::High;
            let message = model.complete(&[], &[], &tx).await.unwrap();
            assert_eq!(message, json!({"role":"assistant","content":"answer"}));
            if visible {
                assert_eq!(output.try_recv().unwrap(), Event::Thinking("probe".into()));
            }
            assert!(matches!(output.try_recv().unwrap(), Event::Thought(_)));
            assert_eq!(output.try_recv().unwrap(), Event::Delta("answer".into()));
            assert!(
                request
                    .recv()
                    .unwrap()
                    .contains("\"reasoning_effort\":\"high\"")
            );
            handle.join().unwrap();
        }
    }

    #[tokio::test]
    async fn fragmented_utf8_and_interleaved_tool_calls() {
        let body = format!(
            ": heartbeat\r\n\r\n{}{}{}data: [DONE]\r\n\r\n",
            event(
                json!({"role":"assistant","content":"你\u{1b}[31m\u{009b}","tool_calls":[
                    {"index":1,"id":"second","type":"function","function":{"name":"read_","arguments":"{"}},
                    {"index":0,"id":"first","type":"function","function":{"name":"list_dir","arguments":"{}"}}
                ]}),
                Value::Null
            ),
            event(
                json!({"content":"好","tool_calls":[{"index":1,"function":{"name":"file","arguments":"\"path\":\"x\"}"}}]}),
                Value::Null
            ),
            event(json!({}), json!("tool_calls"))
        );
        let (base, request, handle) = server("200 OK", "text/event-stream", body.as_bytes(), true);
        let model = Model::new(&base, Some("secret-test-key".into()), "test-model").unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let message = model
            .complete(
                &[json!({"role":"user","content":"hi"})],
                &[json!({"type":"function"})],
                &tx,
            )
            .await
            .unwrap();
        assert_eq!(
            message,
            json!({"role":"assistant","content":"你\u{1b}[31m\u{009b}好","tool_calls":[
                {"id":"first","type":"function","function":{"name":"list_dir","arguments":"{}"}},
                {"id":"second","type":"function","function":{"name":"read_file","arguments":"{\"path\":\"x\"}"}}
            ]})
        );
        assert_eq!(rx.try_recv().unwrap(), Event::Delta("你[31m".into()));
        assert_eq!(rx.try_recv().unwrap(), Event::Delta("好".into()));
        let request = request.recv().unwrap();
        assert!(request.starts_with("POST /v1/chat/completions HTTP/1.1"));
        let sent: Value = serde_json::from_str(request.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(sent["stream"], true);
        assert_eq!(sent["model"], "test-model");
        assert_eq!(sent["messages"][0]["content"], "hi");
        assert_eq!(sent["tools"][0]["type"], "function");
        handle.join().unwrap();
    }

    #[tokio::test]
    async fn json_fallback() {
        let body = json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"hello\u{1b}\n","reasoning_content":"","reasoning":"probe","thinking":"private"}}]}).to_string();
        let (base, request, handle) = server(
            "200 OK",
            "application/json; charset=utf-8",
            body.as_bytes(),
            true,
        );
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let mut model = Model::new(&base, None, "test").unwrap();
        model.progress = Some(true);
        let message = model.complete(&[], &[], &tx).await.unwrap();
        assert_eq!(rx.try_recv().unwrap(), Event::Thinking("probe".into()));
        assert!(matches!(rx.try_recv().unwrap(), Event::Thought(_)));
        assert!(message.get("reasoning").is_none() && message.get("reasoning_content").is_none());
        assert!(message.get("thinking").is_none());
        assert_eq!(message["content"], "hello\u{1b}\n");
        assert_eq!(rx.try_recv().unwrap(), Event::Delta("hello\n".into()));
        let request = request.recv().unwrap();
        let sent: Value = serde_json::from_str(request.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert!(sent.get("tools").is_none());
        handle.join().unwrap();
    }

    #[tokio::test]
    async fn rejects_stream_errors_truncation_and_bad_data() {
        let content = event(json!({"content":"partial"}), Value::Null);
        let finished = event(json!({}), json!("stop"));
        let bodies = vec![
            content.clone(),
            format!("{content}{finished}"),
            format!("{content}data: [DONE]\n\n"),
            "data: {\"error\":{\"message\":\"secret-test-key\"}}\n\n".into(),
            "event: error\ndata: {}\n\n".into(),
            "data: not-json\n\n".into(),
            format!("{}data: [DONE]\n\n", event(json!({}), json!("length"))),
            format!(
                "{}data: [DONE]\n\n",
                event(
                    json!({"tool_calls":[{"index":0,"function":{"name":"x"}}]}),
                    json!("tool_calls")
                )
            ),
            format!(
                "{}data: [DONE]\n\n",
                event(
                    json!({"tool_calls":[{"index":0,"id":"x","function":{"name":"x","arguments":"{truncated"}}]}),
                    json!("tool_calls")
                )
            ),
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":42}}]}\n\n".into(),
        ];
        for body in bodies {
            let (base, request, handle) =
                server("200 OK", "text/event-stream", body.as_bytes(), false);
            let (tx, _rx) = tokio::sync::mpsc::channel(8);
            let error = Model::new(&base, Some("secret-test-key".into()), "test")
                .unwrap()
                .complete(&[], &[], &tx)
                .await
                .unwrap_err();
            assert!(!error.to_string().contains("secret-test-key"));
            request.recv().unwrap();
            handle.join().unwrap();
        }
        let (base, request, handle) =
            server("200 OK", "text/event-stream", b"data: \xff\n\n", true);
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        assert!(
            Model::new(&base, None, "test")
                .unwrap()
                .complete(&[], &[], &tx)
                .await
                .is_err()
        );
        request.recv().unwrap();
        handle.join().unwrap();
    }

    #[tokio::test]
    async fn rejects_invalid_json_responses_and_http_errors() {
        for (status, body) in [
            ("401 Unauthorized", "secret-test-key"),
            ("302 Found", "secret-test-key"),
            ("200 OK", "{\"error\":\"secret-test-key\"}"),
            ("200 OK", "{}"),
            (
                "200 OK",
                "{\"choices\":[{\"finish_reason\":\"length\",\"message\":{\"role\":\"assistant\",\"content\":\"partial\"}}]}",
            ),
        ] {
            let (base, request, handle) =
                server(status, "application/json", body.as_bytes(), false);
            let (tx, _rx) = tokio::sync::mpsc::channel(8);
            let error = Model::new(&base, Some("secret-test-key".into()), "test")
                .unwrap()
                .complete(&[], &[], &tx)
                .await
                .unwrap_err();
            assert!(!error.to_string().contains("secret-test-key"));
            request.recv().unwrap();
            handle.join().unwrap();
        }
    }

    #[tokio::test]
    async fn reflected_credentials_stay_out_of_reasoning_and_tool_approvals() {
        let mut decoder = Decoder {
            credential: Some("echo-credential"),
            thought: Some(Thought::new(true, std::time::Instant::now())),
            ..Decoder::default()
        };
        let (tx, mut notices) = tokio::sync::mpsc::channel(4);
        for fragment in ["thinking echo-", "credential"] {
            decoder.data =
                json!({"choices":[{"index":0,"delta":{"reasoning":fragment}}]}).to_string();
            decoder.event(&tx).await.unwrap();
        }
        assert_eq!(
            notices.try_recv().unwrap(),
            Event::Thinking("thinking ".into())
        );
        assert_eq!(
            notices.try_recv().unwrap(),
            Event::Thinking("[redacted]".into())
        );
        assert!(notices.try_recv().is_err());
        for args in [
            r#"{"command":"echo-\u0063redential"}"#,
            r#"{"echo-\u0063redential":1}"#,
        ] {
            let message = json!({"role":"assistant","tool_calls":[{"id":"a","type":"function","function":{"name":"shell","arguments":args}}]});
            assert_eq!(
                validate_message(&message, Some("echo-credential"))
                    .unwrap_err()
                    .to_string(),
                "model returned a credential"
            );
        }
    }

    #[tokio::test]
    async fn rejects_credentials_reflected_by_chat_responses() {
        for (kind, body) in [
            (
                "application/json",
                r#"{"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"echo-\u001bcredential"}}]}"#,
            ),
            (
                "application/json",
                r#"{"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"echo-credential"}}]}"#,
            ),
            (
                "text/event-stream",
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"echo-\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"credential\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
            ),
        ] {
            let (base, _request, handle) = server("200 OK", kind, body.as_bytes(), false);
            let model = Model::new(&base, Some("echo-credential".into()), "fixture").unwrap();
            let (tx, mut rx) = tokio::sync::mpsc::channel(8);
            let error = model.complete(&[], &[], &tx).await.unwrap_err();
            assert!(!error.to_string().contains("echo-credential"));
            drop(tx);
            let mut output = String::new();
            while let Some(Event::Delta(text)) = rx.recv().await {
                output.push_str(&text);
            }
            assert!(output.is_empty());
            handle.join().unwrap();
        }
    }

    #[tokio::test]
    async fn list_models_sends_bearer_and_returns_sorted_unique_safe_ids() {
        let body = json!({"object":"list","data":[
            {"id":"b-model","object":"model"},
            {"id":"echo-list-fixture-key"},
            {"id":"a-model"},
            {"id":"a-model"},
            {"id":"bad\u{1b}[31mid"},
            {"id":"\u{202e}spoof"},
            {"id":" padded "},
            {"id":""},
            {"id":"x".repeat(257)},
            {"name":"no-id"},
            {"id":42}
        ]})
        .to_string();
        let (base, request, handle) = server("200 OK", "application/json", body.as_bytes(), false);
        let models = Model::list_models(&base, Some("list-fixture-key"), false)
            .await
            .unwrap();
        assert_eq!(models, ["a-model", "b-model"]);
        let request = request.recv().unwrap();
        assert!(request.starts_with("GET /v1/models HTTP/1.1"));
        assert!(
            request
                .to_ascii_lowercase()
                .contains("authorization: bearer list-fixture-key\r\n")
        );
        assert_eq!(request.split("\r\n\r\n").nth(1), Some(""));
        handle.join().unwrap();

        let (base, request, handle) = server(
            "200 OK",
            "application/json",
            b"{\"data\":[{\"id\":\"m\"}]}",
            false,
        );
        assert_eq!(Model::list_models(&base, None, false).await.unwrap(), ["m"]);
        let request = request.recv().unwrap();
        assert!(!request.to_ascii_lowercase().contains("authorization"));
        handle.join().unwrap();
    }

    #[tokio::test]
    async fn list_models_rejects_errors_without_echoing_remote_bodies() {
        for (status, content_type, body) in [
            (
                "401 Unauthorized",
                "application/json",
                "{\"error\":\"secret-test-key\"}",
            ),
            ("302 Found", "application/json", "secret-test-key"),
            (
                "200 OK",
                "application/json",
                "{\"error\":{\"message\":\"secret-test-key\"}}",
            ),
            ("200 OK", "application/json", "{}"),
            (
                "200 OK",
                "application/json",
                "{\"data\":{\"id\":\"secret-test-key\"}}",
            ),
            ("200 OK", "text/plain", "not json secret-test-key"),
            ("200 OK", "application/json", "{\"data\":[{\"id\":\"only\"}"),
        ] {
            let (base, request, handle) = server(status, content_type, body.as_bytes(), false);
            let error = Model::list_models(&base, Some("secret-test-key"), false)
                .await
                .err()
                .unwrap()
                .to_string();
            assert!(!error.contains("secret-test-key"), "{status}: {error}");
            request.recv().unwrap();
            handle.join().unwrap();
        }
        let padding = "x".repeat(2 * 1024 * 1024 + 1);
        let (base, request, handle) =
            server("200 OK", "application/json", padding.as_bytes(), false);
        let error = Model::list_models(&base, Some("secret-test-key"), false)
            .await
            .err()
            .unwrap()
            .to_string();
        assert_eq!(error, "model list too large");
        request.recv().unwrap();
        handle.join().unwrap();
    }

    #[tokio::test]
    async fn discovery_times_out_while_waiting_for_the_body() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/v1", server.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let (mut socket, _) = server.accept().unwrap();
            // Well past the client's own timeout: a loaded machine can schedule the
            // client's close seconds late, and this thread must still be reading then.
            socket
                .set_read_timeout(Some(Duration::from_secs(30)))
                .unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                let mut byte = [0];
                socket.read_exact(&mut byte).unwrap();
                head.push(byte[0]);
            }
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n{")
                .unwrap();
            assert_eq!(
                socket.read_exact(&mut [0]).unwrap_err().kind(),
                std::io::ErrorKind::UnexpectedEof
            );
        });
        let start = std::time::Instant::now();
        let error = Model::list_models(&base, None, true).await.unwrap_err();
        assert_eq!(error.to_string(), "model list timeout (10s)");
        // At least the client's timeout, and under the server's: the error above already
        // pins the wait to the client's own 10 s, this only bounds the scheduling slack.
        assert!((9..30).contains(&start.elapsed().as_secs()));
        tokio::task::spawn_blocking(move || handle.join().unwrap())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn list_models_never_follows_redirects() {
        let target = TcpListener::bind("127.0.0.1:0").unwrap();
        let target_addr = target.local_addr().unwrap();
        let redirect = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/v1", redirect.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let (mut socket, _) = redirect.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = Vec::new();
            let mut byte = [0];
            while !request.ends_with(b"\r\n\r\n") {
                socket.read_exact(&mut byte).unwrap();
                request.push(byte[0]);
            }
            write!(
                socket,
                "HTTP/1.1 302 Found\r\nLocation: http://{target_addr}/v1/models\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            String::from_utf8(request).unwrap()
        });
        let error = Model::list_models(&base, Some("secret-test-key"), false)
            .await
            .err()
            .unwrap()
            .to_string();
        assert_eq!(error, "model list HTTP status 302");
        let request = handle.join().unwrap();
        assert!(request.starts_with("GET /v1/models HTTP/1.1"));
        assert!(
            request
                .to_ascii_lowercase()
                .contains("authorization: bearer secret-test-key\r\n")
        );
        target.set_nonblocking(true).unwrap();
        assert!(matches!(
            target.accept(),
            Err(ref error) if error.kind() == std::io::ErrorKind::WouldBlock
        ));
    }

    #[tokio::test]
    async fn list_models_requires_tls_for_authenticated_remote_endpoints() {
        let error = Model::list_models("http://example.org/v1", Some("secret-test-key"), false)
            .await
            .err()
            .unwrap()
            .to_string();
        assert_eq!(error, "authenticated remote model endpoints require HTTPS");
        for base in [
            "file:///secret-test-key",
            "https://secret-test-key@localhost/v1",
            "https://localhost/v1?key=secret-test-key",
            "not a url secret-test-key",
        ] {
            let error = Model::list_models(base, None, false)
                .await
                .err()
                .unwrap()
                .to_string();
            assert!(!error.contains("secret-test-key"));
        }
        assert_eq!(
            Model::new("http://127.0.0.1/v1", None, "test")
                .unwrap()
                .profile,
            None
        );
    }

    /// Serves one connection per `(status, body)` reply, each a JSON body, and records
    /// the requests; `base` is the bare origin. A reply nobody asks for is abandoned
    /// after two seconds, so a thread with a spare reply ends on its own.
    fn discovery_server(
        replies: Vec<(&'static str, String)>,
    ) -> (String, mpsc::Receiver<String>, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = mpsc::channel();
        listener.set_nonblocking(true).unwrap();
        let handle = std::thread::spawn(move || {
            for (status, body) in replies {
                let deadline = std::time::Instant::now() + Duration::from_secs(2);
                let mut socket = loop {
                    match listener.accept() {
                        Ok((socket, _)) => break socket,
                        Err(error)
                            if error.kind() == std::io::ErrorKind::WouldBlock
                                && std::time::Instant::now() < deadline =>
                        {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => return,
                    }
                };
                socket.set_nonblocking(false).unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut request = Vec::new();
                let mut byte = [0];
                while !request.ends_with(b"\r\n\r\n") {
                    if socket.read_exact(&mut byte).is_err() {
                        return;
                    }
                    request.push(byte[0]);
                }
                let _ = tx.send(String::from_utf8(request).unwrap());
                let _ = write!(
                    socket,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(body.as_bytes());
            }
        });
        (base, rx, handle)
    }

    #[tokio::test]
    async fn discovery_falls_back_to_v1_for_a_bare_host_that_answers_404() {
        let (origin, requests, handle) = discovery_server(vec![
            ("404 Not Found", "{\"error\":\"no such route\"}".to_owned()),
            (
                "200 OK",
                json!({"object":"list","data":[{"id":"b-model"},{"id":"a-model"}]}).to_string(),
            ),
        ]);
        let (models, base) = Model::discover_models(&origin, Some("list-fixture-key"), false)
            .await
            .unwrap();
        assert_eq!(models, ["a-model", "b-model"]);
        assert_eq!(base, format!("{origin}/v1"));
        let first = requests.recv().unwrap();
        assert!(first.starts_with("GET /models HTTP/1.1"), "{first}");
        let second = requests.recv().unwrap();
        assert!(second.starts_with("GET /v1/models HTTP/1.1"), "{second}");
        assert!(
            second
                .to_ascii_lowercase()
                .contains("authorization: bearer list-fixture-key\r\n")
        );
        handle.join().unwrap();
    }

    #[tokio::test]
    async fn discovery_keeps_a_base_with_a_path_and_one_that_answers() {
        let body = json!({"object":"list","data":[{"id":"a-model"}]}).to_string();
        let (origin, requests, _spare) = discovery_server(vec![
            ("404 Not Found", String::new()),
            ("200 OK", body.clone()),
        ]);
        let error = Model::discover_models(&format!("{origin}/api"), None, false)
            .await
            .err()
            .unwrap()
            .to_string();
        assert_eq!(error, "model list HTTP status 404");
        let only = requests.recv().unwrap();
        assert!(only.starts_with("GET /api/models HTTP/1.1"), "{only}");
        assert!(
            matches!(
                requests.recv_timeout(Duration::from_millis(300)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ),
            "a base with a path is never tried under /v1"
        );

        let (origin, requests, handle) = discovery_server(vec![("200 OK", body)]);
        let (models, base) = Model::discover_models(&origin, None, false).await.unwrap();
        assert_eq!(models, ["a-model"]);
        assert_eq!(base, origin, "a base that answers is kept as it is");
        assert!(requests.recv().unwrap().starts_with("GET /models HTTP/1.1"));
        handle.join().unwrap();
    }

    #[tokio::test]
    async fn dropped_future_cancels_pending_response() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let handle = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut byte = [0u8];
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                socket.read_exact(&mut byte).unwrap();
                request.push(byte[0]);
            }
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n").unwrap();
            started_tx.send(()).unwrap();
            loop {
                match socket.read(&mut byte) {
                    Ok(0) => break,
                    Ok(_) => continue,
                    Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => break,
                    Err(e) => panic!("request not cancelled: {e}"),
                }
            }
        });
        let model = Model::new(&base, None, "test").unwrap();
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let task = tokio::spawn(async move { model.complete(&[], &[], &tx).await });
        started_rx.await.unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        tokio::task::spawn_blocking(move || handle.join().unwrap())
            .await
            .unwrap();
    }

    #[test]
    fn rejects_unsafe_configuration_without_echoing_it() {
        for base in [
            "file:///secret-test-key",
            "https://secret-test-key@localhost/v1",
            "https://localhost/v1?key=secret-test-key",
            "not a url secret-test-key",
        ] {
            let error = Model::new(base, None, "test").err().unwrap();
            assert!(!error.to_string().contains("secret-test-key"));
        }
    }

    #[test]
    fn base_urls_lose_a_copied_endpoint_path() {
        for (given, kept) in [
            (
                "https://host.example/v1/chat/completions/",
                "https://host.example/v1",
            ),
            ("https://host.example/models", "https://host.example"),
            ("https://host.example/responses", "https://host.example"),
            ("https://host.example/v1", "https://host.example/v1"),
            ("https://host.example", "https://host.example"),
            (
                "https://host.example/api/v3/",
                "https://host.example/api/v3",
            ),
            (" https://host.example/v1/ ", "https://host.example/v1"),
            ("https://host.example//models//", "https://host.example"),
            ("", ""),
        ] {
            assert_eq!(normalize_base(given), kept, "{given}");
        }
        let model = Model::new("https://host.example/v1/chat/completions", None, "test").unwrap();
        assert_eq!(model.url.path(), "/v1/chat/completions");
    }

    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Serves one connection per reply, in order, and counts the requests it received.
    fn server_sequence(
        replies: Vec<(&'static str, Vec<u8>)>,
    ) -> (
        String,
        mpsc::Receiver<String>,
        Arc<AtomicUsize>,
        std::thread::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let (tx, rx) = mpsc::channel();
        let count = Arc::new(AtomicUsize::new(0));
        let seen = count.clone();
        let handle = std::thread::spawn(move || {
            for (status, body) in replies {
                let Ok((mut socket, _)) = listener.accept() else {
                    return;
                };
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut request = Vec::new();
                let mut byte = [0u8];
                while !request.ends_with(b"\r\n\r\n") {
                    if socket.read_exact(&mut byte).is_err() {
                        return;
                    }
                    request.push(byte[0]);
                }
                let headers_in = String::from_utf8_lossy(&request).into_owned();
                let length: usize = headers_in
                    .lines()
                    .find_map(|line| {
                        let (key, value) = line.split_once(':')?;
                        key.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse().unwrap())
                    })
                    .unwrap_or(0);
                let mut data = vec![0; length];
                if socket.read_exact(&mut data).is_err() {
                    return;
                }
                request.extend_from_slice(&data);
                seen.fetch_add(1, Ordering::SeqCst);
                let _ = tx.send(String::from_utf8(request).unwrap());
                match status {
                    "stall" => {
                        let _ = socket.read(&mut byte); // Wait for the client to time out and close.
                        continue;
                    }
                    // Headers accepted, then not one body byte arrives before the client gives up.
                    "headers-stall" => {
                        let _ = write!(
                            socket,
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
                        );
                        let _ = socket.read(&mut byte);
                        continue;
                    }
                    // Headers accepted, then the connection closes short of the promised body.
                    "cut" => {
                        let _ = write!(
                            socket,
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len() + 100
                        );
                        let _ = socket.write_all(&body);
                        continue;
                    }
                    _ => {}
                }
                let _ = write!(
                    socket,
                    "HTTP/1.1 {status}\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(&body);
            }
        });
        (base, rx, count, handle)
    }

    #[tokio::test]
    async fn http_errors_are_parsed_redacted_and_bounded() {
        for (status, body, expected) in [
            (
                "400 Bad Request",
                r#"{"error":{"message":"bad key secret-test-key","code":"invalid_api_key"}}"#,
                "model HTTP 400: bad key [redacted] (invalid_api_key)",
            ),
            (
                "401 Unauthorized",
                "secret-test-key",
                "model HTTP status 401",
            ),
            (
                "400 Bad Request",
                r#"{"error":"plain"}"#,
                "model HTTP 400: plain",
            ),
            (
                "400 Bad Request",
                r#"{"error":{"code":11200}}"#,
                "model HTTP 400: 11200",
            ),
            (
                "400 Bad Request",
                r#"{"error":{"message":"secret-test-key"}}"#,
                "model HTTP 400: [redacted]",
            ),
            // Another vendor's key, or a URL with userinfo: the message is dropped, not shown.
            (
                "400 Bad Request",
                r#"{"error":{"message":"denied for sk-abcdefghij0123456789 by policy"}}"#,
                "model HTTP status 400",
            ),
            (
                "400 Bad Request",
                r#"{"error":{"message":"see https://user:pw@example.com/x for details"}}"#,
                "model HTTP status 400",
            ),
            // A credential-shaped code is dropped as well.
            (
                "400 Bad Request",
                r#"{"error":{"message":"x","code":"sk-abcdefghij0123456789"}}"#,
                "model HTTP 400: x",
            ),
        ] {
            let (base, request, handle) =
                server(status, "application/json", body.as_bytes(), false);
            let (tx, _rx) = tokio::sync::mpsc::channel(8);
            let error = Model::new(&base, Some("secret-test-key".into()), "test")
                .unwrap()
                .complete(&[], &[], &tx)
                .await
                .unwrap_err()
                .to_string();
            assert_eq!(error, expected);
            request.recv().unwrap();
            handle.join().unwrap();
        }
        let messy = format!(
            "slow\u{1b}[31m\n\n {}{} \t down",
            "x".repeat(250),
            "y".repeat(250)
        );
        let body = json!({"error":{"message":messy,"retryable":false}}).to_string();
        let (base, request, handle) = server(
            "503 Service Unavailable",
            "application/json",
            body.as_bytes(),
            false,
        );
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let error = Model::new(&base, Some("secret-test-key".into()), "test")
            .unwrap()
            .complete(&[], &[], &tx)
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(
            error,
            format!("model HTTP 503: slow[31m {}", "x".repeat(191))
        );
        assert!(!error.chars().any(char::is_control));
        request.recv().unwrap();
        handle.join().unwrap();

        // A key with inner whitespace (tabs and runs of spaces are legal header bytes) is
        // redacted in its raw shape and in its whitespace-collapsed shape.
        for (key, message, expected) in [
            (
                "secret\ttest-key",
                "bad secret\ttest-key end".to_owned(),
                "model HTTP 400: bad [redacted] end".to_owned(),
            ),
            (
                "secret  test-key",
                "bad secret  test-key end".to_owned(),
                "model HTTP 400: bad [redacted] end".to_owned(),
            ),
            (
                "secret  test-key",
                "bad secret test-key end".to_owned(),
                "model HTTP 400: bad [redacted] end".to_owned(),
            ),
            (
                "secret\ttest-key",
                "bad secret\ttest-key".to_owned(),
                "model HTTP 400: bad [redacted]".to_owned(),
            ),
            // Judged before shortening: the configured key cut in half exactly at the limit
            // (its longest proper prefix) and a vendor key that would be cut there are both
            // kept off the screen, as is an authorization header with a short credential.
            (
                "secret-test-key",
                format!("{}secret-test-ke", "x".repeat(186)),
                format!("model HTTP 400: {}", "x".repeat(186)),
            ),
            (
                "secret-test-key",
                format!(
                    "{} sk-abcdefghij0123456789 {}",
                    "p".repeat(190),
                    "q".repeat(100)
                ),
                "model HTTP status 400".to_owned(),
            ),
            (
                "secret-test-key",
                "Authorization: Bearer abc123 rejected".to_owned(),
                "model HTTP status 400".to_owned(),
            ),
            // Plain wording about tokens is not a credential.
            (
                "secret-test-key",
                "max tokens exceeded".to_owned(),
                "model HTTP 400: max tokens exceeded".to_owned(),
            ),
        ] {
            let body = json!({"error":{"message":message}}).to_string();
            let (base, request, handle) = server(
                "400 Bad Request",
                "application/json",
                body.as_bytes(),
                false,
            );
            let (tx, _rx) = tokio::sync::mpsc::channel(8);
            let error = Model::new(&base, Some(key.into()), "test")
                .unwrap()
                .complete(&[], &[], &tx)
                .await
                .unwrap_err()
                .to_string();
            assert_eq!(error, expected, "{key:?}");
            assert!(!error.contains("test-key"), "{key:?}");
            request.recv().unwrap();
            handle.join().unwrap();
        }
    }

    #[tokio::test]
    async fn header_timeout_retries_then_recovers() {
        let ok = format!("{}data: [DONE]\n\n", event(json!({"content":"ok"}), json!("stop")));
        let (base, _, count, handle) = server_sequence(vec![
            ("stall", vec![]),
            ("200 OK", ok.into_bytes()),
        ]);
        let mut model = Model::without_proxy(&base, None, "test").unwrap();
        model.idle_read_timeout = Duration::from_secs(1);
        model.client = build_streaming_client(&model.url, false, true, model.idle_read_timeout).unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let message = model.complete(&[], &[], &tx).await.unwrap();
        assert_eq!(message["content"], "ok");
        assert!(matches!(rx.try_recv(), Ok(Event::Retry { attempt: 1, max: RETRY_LIMIT, reason })
            if reason.starts_with(HEADER_TIMEOUT)));
        handle.join().unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_response_that_ends_before_the_first_delta_is_retried() {
        let ok = format!(
            "{}data: [DONE]\n\n",
            event(json!({"content":"recovered"}), json!("stop"))
        );
        let (base, _, count, handle) = server_sequence(vec![
            ("cut", vec![]),
            ("200 OK", vec![]),
            ("200 OK", ok.into_bytes()),
        ]);
        let mut model = Model::without_proxy(&base, None, "test").unwrap();
        model.idle_read_timeout = Duration::from_secs(1);
        model.client = build_streaming_client(&model.url, false, true, model.idle_read_timeout).unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let message = model.complete(&[], &[], &tx).await.unwrap();
        assert_eq!(message, json!({"role":"assistant","content":"recovered"}));
        handle.join().unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 3);
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        assert_eq!(
            events,
            [
                Event::Retry {
                    attempt: 1,
                    max: RETRY_LIMIT,
                    reason: "model response interrupted".into(),
                },
                Event::Retry {
                    attempt: 2,
                    max: RETRY_LIMIT,
                    reason: "truncated model stream".into(),
                },
                Event::Delta("recovered".into()),
            ]
        );
    }

    #[tokio::test]
    async fn a_first_delta_failure_exhausts_retries_with_the_plain_error() {
        let (base, _, count, handle) =
            server_sequence((0..=RETRY_LIMIT).map(|_| ("cut", vec![])).collect());
        let mut model = Model::without_proxy(&base, None, "test").unwrap();
        model.idle_read_timeout = Duration::from_secs(1);
        model.client = build_streaming_client(&model.url, false, true, model.idle_read_timeout).unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(RETRY_LIMIT + 1);
        let error = model.complete(&[], &[], &tx).await.unwrap_err().to_string();
        assert_eq!(error, "model response interrupted");
        handle.join().unwrap();
        assert_eq!(count.load(Ordering::SeqCst), RETRY_LIMIT + 1);
        for attempt in 1..=RETRY_LIMIT {
            assert_eq!(
                rx.try_recv().unwrap(),
                Event::Retry {
                    attempt,
                    max: RETRY_LIMIT,
                    reason: "model response interrupted".into(),
                }
            );
        }
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_first_delta_timeout_is_retried_and_switchable() {
        let ok = format!(
            "{}data: [DONE]\n\n",
            event(json!({"content":"recovered"}), json!("stop"))
        );
        // Headers arrive at once, then no delta: a read timeout before any output.
        let (base, _, count, handle) = server_sequence(vec![
            ("headers-stall", vec![]),
            ("200 OK", ok.into_bytes()),
        ]);
        let mut model = Model::without_proxy(&base, None, "test").unwrap();
        model.idle_read_timeout = Duration::from_secs(1);
        model.client = build_streaming_client(&model.url, false, true, model.idle_read_timeout).unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let message = model.complete(&[], &[], &tx).await.unwrap();
        assert_eq!(message["content"], "recovered");
        let timeout = format!("{STREAM_TIMEOUT} (1s; try increasing LYON_MODEL_IDLE_SECS)");
        assert_eq!(
            rx.try_recv().unwrap(),
            Event::Retry {
                attempt: 1,
                max: RETRY_LIMIT,
                reason: timeout.clone(),
            }
        );
        assert_eq!(rx.try_recv().unwrap(), Event::Delta("recovered".into()));
        assert!(rx.try_recv().is_err());
        handle.join().unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 2);
        assert_eq!(switchable(&timeout), Some(Switch::Unavailable));
        // A stream that fails without a timeout stays the final word, as before.
        assert_eq!(switchable("model response interrupted"), None);
        assert_eq!(switchable("truncated model stream"), None);
    }

    #[tokio::test]
    async fn transient_errors_retry_with_backoff_and_events() {
        let ok = format!(
            "{}data: [DONE]\n\n",
            event(json!({"content":"recovered"}), json!("stop"))
        );
        let (base, requests, count, handle) = server_sequence(vec![
            (
                "503 Service Unavailable",
                br#"{"error":{"message":"overloaded"}}"#.to_vec(),
            ),
            ("200 OK", ok.into_bytes()),
        ]);
        let model = Model::new(&base, None, "test").unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let started = std::time::Instant::now();
        let message = model.complete(&[], &[], &tx).await.unwrap();
        assert_eq!(message, json!({"role":"assistant","content":"recovered"}));
        assert!(started.elapsed() >= Duration::from_millis(45));
        assert_eq!(count.load(Ordering::SeqCst), 2);
        for _ in 0..2 {
            assert!(
                requests
                    .recv()
                    .unwrap()
                    .starts_with("POST /v1/chat/completions")
            );
        }
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        assert_eq!(
            events,
            [
                Event::Retry {
                    attempt: 1,
                    max: RETRY_LIMIT,
                    reason: "model HTTP 503: overloaded".into(),
                },
                Event::Delta("recovered".into()),
            ]
        );
        handle.join().unwrap();
    }

    #[tokio::test]
    async fn quota_exhausted_and_non_transient_errors_are_not_retried() {
        for (status, body, expected) in [
            (
                "429 Too Many Requests",
                r#"{"error":{"retryable":false}}"#,
                "model HTTP status 429",
            ),
            ("401 Unauthorized", "denied", "model HTTP status 401"),
            (
                "500 Internal Server Error",
                r#"{"error":"boom"}"#,
                "model HTTP 500: boom",
            ),
        ] {
            let (base, requests, count, handle) =
                server_sequence(vec![(status, body.as_bytes().to_vec())]);
            let model = Model::new(&base, None, "test").unwrap();
            let (tx, mut rx) = tokio::sync::mpsc::channel(16);
            let error = model.complete(&[], &[], &tx).await.unwrap_err().to_string();
            assert_eq!(error, expected);
            // One request and no retry event: the count and the empty channel are the proof,
            // not the clock.
            assert_eq!(count.load(Ordering::SeqCst), 1, "{status}");
            assert!(
                requests
                    .recv()
                    .unwrap()
                    .starts_with("POST /v1/chat/completions")
            );
            assert!(rx.try_recv().is_err(), "no retry events for {status}");
            handle.join().unwrap();
        }
    }

    /// One request, no retry event, and the error text reduced to exactly `expected`.
    async fn one_request(status: &'static str, body: &str, expected: &str) {
        let (base, requests, count, handle) =
            server_sequence(vec![(status, body.as_bytes().to_vec())]);
        let model = Model::new(&base, None, "test").unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let error = model.complete(&[], &[], &tx).await.unwrap_err().to_string();
        assert_eq!(error, expected);
        assert_eq!(count.load(Ordering::SeqCst), 1, "{status}");
        assert!(
            requests
                .recv()
                .unwrap()
                .starts_with("POST /v1/chat/completions")
        );
        assert!(rx.try_recv().is_err(), "no retry events for {status}");
        handle.join().unwrap();
    }

    #[test]
    fn switchable_moves_the_main_model_on_quota_errors_only() {
        for (text, expected) in [
            // ai-union's pool is used up: a quota refusal even on a 503.
            (
                "model HTTP 503: The quota pool for this model is used up (quota_pool_exhausted)；上游配额或账号受限，请用 /models 切换备用模型",
                Some(Switch::Quota),
            ),
            // OpenAI
            (
                "model HTTP 429: You exceeded your current quota, please check your plan and billing details. (insufficient_quota)；上游配额或账号受限，请用 /models 切换备用模型",
                Some(Switch::Quota),
            ),
            // DeepSeek and the Chinese relays
            (
                "model HTTP 402: 余额不足，请充值后重试 (insufficient_balance)；上游配额或账号受限，请用 /models 切换备用模型",
                Some(Switch::Quota),
            ),
            (
                "model HTTP 429: 当前模型额度已用尽；上游配额或账号受限，请用 /models 切换备用模型",
                Some(Switch::Quota),
            ),
            // Anthropic's overloaded is transient: retried first, then worth another model.
            ("model HTTP 503: overloaded", Some(Switch::Unavailable)),
            ("model HTTP 529: overloaded_error", Some(Switch::Unavailable)),
            ("model HTTP status 503", Some(Switch::Unavailable)),
            (
                "model HTTP 429: Rate limit exceeded: free-models-per-day.",
                Some(Switch::Unavailable),
            ),
            ("model request failed", Some(Switch::Unavailable)),
            // The request itself is wrong: every model would refuse it the same way.
            (
                "model HTTP 400: Invalid schema for function 'lookup': function must be an object (invalid_request_error)",
                None,
            ),
            ("model HTTP 400: insufficient parameters (invalid_request_error)", None),
            ("model HTTP 400: insufficient_parameters", None),
            ("model HTTP 400: insufficient_balance", Some(Switch::Quota)),
            ("model HTTP 400: insufficient quota", Some(Switch::Quota)),
            ("model HTTP 404: The model `x` does not exist", None),
            ("model HTTP status 401", None),
            ("model HTTP 403: forbidden", None),
            ("已取消", None),
            ("输入不能为空", None),
        ] {
            assert_eq!(switchable(text), expected, "{text}");
        }
    }

    #[tokio::test]
    async fn quota_errors_hint_at_the_switch_each_mode_has_without_retrying() {
        // One function sets the process-wide mode, so the other mode is never asserted
        // while this runs.
        set_print_mode(false);
        let interactive = "；上游配额或账号受限，请用 /models 切换备用模型";
        for (status, body, expected) in [
            (
                "503 Service Unavailable",
                r#"{"error":{"message":"individual weekly quota exhausted","code":"quota_exhausted"}}"#,
                format!("model HTTP 503: individual weekly quota exhausted (quota_exhausted){interactive}"),
            ),
            (
                "503 Service Unavailable",
                r#"{"error":{"message":"The quota pool for this model is used up","code":"quota_pool_exhausted"}}"#,
                format!("model HTTP 503: The quota pool for this model is used up (quota_pool_exhausted){interactive}"),
            ),
            (
                "402 Payment Required",
                r#"{"error":{"message":"余额不足，请充值后重试"}}"#,
                format!("model HTTP 402: 余额不足，请充值后重试{interactive}"),
            ),
        ] {
            one_request(status, body, &expected).await;
        }
        set_print_mode(true);
        one_request(
            "429 Too Many Requests",
            r#"{"error":{"message":"You exceeded your current quota, please check your plan and billing details.","code":"insufficient_quota"}}"#,
            "model HTTP 429: You exceeded your current quota, please check your plan and billing details. (insufficient_quota)；上游配额或账号受限，请用 lyon --list-models 查看可用模型，并以 -m <模型> 或 --fallback-model a,b 重试",
        )
        .await;
        set_print_mode(false);
    }

    #[tokio::test]
    async fn retries_are_bounded() {
        let total = RETRY_LIMIT + 1;
        let (base, requests, count, handle) = server_sequence(vec![
            (
                "503 Service Unavailable",
                br#"{"error":{"message":"overloaded"}}"#.to_vec(),
            );
            total
        ]);
        let model = Model::new(&base, None, "test").unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let started = std::time::Instant::now();
        let error = model.complete(&[], &[], &tx).await.unwrap_err().to_string();
        assert_eq!(error, "model HTTP 503: overloaded");
        assert!(started.elapsed() >= Duration::from_millis(250));
        assert_eq!(count.load(Ordering::SeqCst), total);
        for _ in 0..total {
            assert!(
                requests
                    .recv()
                    .unwrap()
                    .starts_with("POST /v1/chat/completions")
            );
        }
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        let expected: Vec<Event> = (1..=RETRY_LIMIT)
            .map(|attempt| Event::Retry {
                attempt,
                max: RETRY_LIMIT,
                reason: "model HTTP 503: overloaded".into(),
            })
            .collect();
        assert_eq!(events, expected);
        handle.join().unwrap();
    }

    #[test]
    fn cache_counters_use_one_provider_shape_without_double_counting() {
        for field in ["cached_input_tokens", "prompt_cache_hit_tokens"] {
            let mut data = json!({ "prompt_tokens": 256 });
            data[field] = json!(128);
            assert_eq!(Usage::from_value(&data).unwrap().cached, 128);
            data["prompt_tokens_details"] = json!({"cached_tokens":64});
            assert_eq!(Usage::from_value(&data).unwrap().cached, 64);
        }
    }

    #[tokio::test]
    async fn usage_is_parsed_passively_from_streams_and_json() {
        let usage = json!({"prompt_tokens":12,"completion_tokens":7,"total_tokens":19});
        let expected = Usage {
            prompt: 12,
            completion: 7,
            total: 19, ..Default::default() };
        let plain = event(json!({"content":"ok"}), json!("stop"));
        let streams = [
            format!("{plain}data: [DONE]\n\n"),
            format!(
                "data: {}\n\ndata: [DONE]\n\n",
                json!({"choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":"stop"}],"usage":usage})
            ),
            format!(
                "{plain}data: {}\n\ndata: [DONE]\n\n",
                json!({"choices":[],"usage":usage})
            ),
        ];
        for (index, body) in streams.into_iter().enumerate() {
            let (base, request, handle) =
                server("200 OK", "text/event-stream", body.as_bytes(), false);
            let (tx, _rx) = tokio::sync::mpsc::channel(8);
            let (message, parsed) = Model::new(&base, None, "test")
                .unwrap()
                .complete_with_usage(&[], &[], &tx)
                .await
                .unwrap();
            assert_eq!(message["content"], "ok");
            assert_eq!(
                parsed,
                if index == 0 {
                    Usage::default()
                } else {
                    expected
                }
            );
            assert!(!request.recv().unwrap().contains("stream_options"));
            handle.join().unwrap();
        }
        let with_usage = json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"hello"}}],"usage":usage});
        for body in [
            with_usage.to_string(),
            json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"hello"}}]}).to_string(),
        ] {
            let (base, request, handle) = server(
                "200 OK",
                "application/json",
                body.as_bytes(),
                false,
            );
            let (tx, _rx) = tokio::sync::mpsc::channel(8);
            let (message, parsed) = Model::new(&base, None, "test")
                .unwrap()
                .complete_with_usage(&[], &[], &tx)
                .await
                .unwrap();
            assert_eq!(message["content"], "hello");
            assert_eq!(
                parsed,
                if body.contains("usage") { expected } else { Usage::default() }
            );
            assert!(!request.recv().unwrap().contains("stream_options"));
            handle.join().unwrap();
        }
        assert_eq!(expected.total(), 19);
        assert_eq!(
            Usage {
                prompt: 3,
                completion: 4,
                total: 0, ..Default::default() }
            .total(),
            7
        );
        assert!(Usage::default().is_zero());
        assert!(!expected.is_zero());
        assert_eq!(
            expected.saturating_add(&Usage::default().saturating_add(&expected)),
            Usage {
                prompt: 24,
                completion: 14,
                total: 38, ..Default::default() }
        );
    }

    #[tokio::test]
    async fn responses_404_fallback_decodes_non_streaming_chat_json() {
        let chat_body = json!({
            "choices": [{
                "finish_reason": "stop",
                "message": {"role": "assistant", "content": "fallback ok"}
            }],
            "usage": {"prompt_tokens": 5, "completion_tokens": 3, "total_tokens": 8}
        })
        .to_string();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (req_tx, requests) = mpsc::channel();
        let replies = vec![
            (
                "404 Not Found",
                "{\"error\":\"no responses route\"}".to_owned(),
            ),
            ("200 OK", chat_body),
        ];
        let handle = std::thread::spawn(move || {
            for (status, body) in replies {
                let (mut socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut head = Vec::new();
                let mut byte = [0];
                while !head.ends_with(b"\r\n\r\n") {
                    socket.read_exact(&mut byte).unwrap();
                    head.push(byte[0]);
                }
                let head_text = String::from_utf8(head).unwrap();
                let content_len = head_text
                    .lines()
                    .find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())?
                    })
                    .unwrap_or(0);
                let mut req_body = vec![0u8; content_len];
                if content_len > 0 {
                    socket.read_exact(&mut req_body).unwrap();
                }
                let _ = req_tx.send(head_text);
                let _ = write!(
                    socket,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        let model = Model::configure(
            &format!("{base}/v1"),
            None,
            "test-model",
            true,
            Api::Responses,
        )
        .unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let (message, usage) = model
            .complete_with_usage(&[json!({"role":"user","content":"hi"})], &[], &tx)
            .await
            .unwrap();
        assert_eq!(message["content"], "fallback ok");
        assert_eq!(usage.total(), 8);
        let mut streamed = String::new();
        while let Ok(ev) = rx.try_recv() {
            if let Event::Delta(t) = ev {
                streamed.push_str(&t);
            }
        }
        assert_eq!(streamed, "fallback ok");
        let first = requests.recv().unwrap();
        let second = requests.recv().unwrap();
        assert!(first.starts_with("POST /v1/responses "), "{first}");
        assert!(second.starts_with("POST /v1/chat/completions "), "{second}");
        handle.join().unwrap();
    }

    #[tokio::test]
    async fn sse_supports_cr_line_endings_and_leading_utf8_bom() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        for (label, chunks) in [
            (
                "cr-only",
                vec![
                    b"data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"CR\"},\"finish_reason\":null}]}\r\r"
                        .to_vec(),
                    b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"_OK\"},\"finish_reason\":\"stop\"}]}\r\rdata: [DONE]\r\r"
                        .to_vec(),
                ],
            ),
            (
                "bom-split-and-crlf-split",
                vec![
                    vec![0xEF],
                    b"\xBB\xBFdata: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"BOM\"},\"finish_reason\":null}]}\r"
                        .to_vec(),
                    b"\n\r\ndata: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"_OK\"},\"finish_reason\":\"stop\"}]}\r\n\r\ndata: [DONE]\r\n\r\n"
                        .to_vec(),
                ],
            ),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let handle = std::thread::spawn(move || {
                let (mut socket, _) = listener.accept().unwrap();
                let mut req = [0u8; 4096];
                let _ = socket.read(&mut req);
                let header = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
                socket.write_all(header.as_bytes()).unwrap();
                for chunk in chunks {
                    write!(socket, "{:x}\r\n", chunk.len()).unwrap();
                    socket.write_all(&chunk).unwrap();
                    socket.write_all(b"\r\n").unwrap();
                    socket.flush().unwrap();
                }
                socket.write_all(b"0\r\n\r\n").unwrap();
            });
            let model = Model::without_proxy(&format!("{base}/v1"), None, "test").unwrap();
            let (tx, _rx) = tokio::sync::mpsc::channel(16);
            let msg = model
                .complete(&[json!({"role":"user","content":"hi"})], &[], &tx)
                .await
                .unwrap_or_else(|e| panic!("{label}: {e}"));
            let expected = if label == "cr-only" { "CR_OK" } else { "BOM_OK" };
            assert_eq!(msg["content"], expected, "{label}");
            handle.join().unwrap();
        }
    }

    #[tokio::test]
    async fn null_error_field_is_not_treated_as_failure() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let responses = [
                (
                    "application/json",
                    r#"{"error":null,"data":[{"id":"gpt-ok"}]}"#.to_owned(),
                ),
                (
                    "application/json",
                    r#"{"error":null,"choices":[{"index":0,"message":{"role":"assistant","content":"json ok"},"finish_reason":"stop"}]}"#
                        .to_owned(),
                ),
                (
                    "text/event-stream",
                    "data: {\"error\":null,\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"sse ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
                        .to_owned(),
                ),
            ];
            for (ctype, body) in responses {
                let (mut socket, _) = listener.accept().unwrap();
                let mut req = [0u8; 4096];
                let _ = socket.read(&mut req);
                write!(
                    socket,
                    "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });

        let (listed, _) = Model::discover_models(&format!("{base}/v1"), None, true)
            .await
            .unwrap();
        assert_eq!(listed, vec!["gpt-ok"]);

        let model = Model::without_proxy(&format!("{base}/v1"), None, "gpt-ok").unwrap();
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        let json_msg = model
            .complete(&[json!({"role":"user","content":"hi"})], &[], &tx)
            .await
            .unwrap();
        assert_eq!(json_msg["content"], "json ok");

        let sse_msg = model
            .complete(&[json!({"role":"user","content":"hi"})], &[], &tx)
            .await
            .unwrap();
        assert_eq!(sse_msg["content"], "sse ok");
        handle.join().unwrap();
    }

    #[test]
    fn append_concatenates_tool_argument_fragments_in_place() {
        let mut target = Value::String(String::new());
        for i in 0..2000 {
            let frag = Value::String(format!("{i},"));
            append(&mut target, Some(&frag)).unwrap();
        }
        let result = target.as_str().unwrap();
        assert!(result.starts_with("0,1,2,"));
        assert!(result.ends_with(",1998,1999,"));
    }

    #[tokio::test]
    async fn responses_404_fallback_is_cached_across_subsequent_calls() {
        use std::io::{Read, Write};
        use std::sync::{Arc, Mutex};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let paths = Arc::new(Mutex::new(Vec::<String>::new()));
        let paths_bg = Arc::clone(&paths);
        let handle = std::thread::spawn(move || {
            for _ in 0..3 {
                let (mut socket, _) = listener.accept().unwrap();
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                let mut header_end = None;
                let mut content_len = 0usize;
                loop {
                    let n = socket.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if header_end.is_none()
                        && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let headers = String::from_utf8_lossy(&raw[..pos]);
                        for line in headers.lines() {
                            if let Some((k, v)) = line.split_once(':')
                                && k.eq_ignore_ascii_case("content-length")
                            {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    if let Some(end) = header_end
                        && raw.len() >= end + content_len
                    {
                        break;
                    }
                }
                let first_line = String::from_utf8_lossy(&raw)
                    .lines()
                    .next()
                    .unwrap_or("")
                    .to_owned();
                let path = first_line
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("")
                    .to_owned();
                paths_bg.lock().unwrap().push(path.clone());
                if path.ends_with("/responses") {
                    let body = r#"{"error":{"message":"not found"}}"#;
                    write!(
                        socket,
                        "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .unwrap();
                } else {
                    let body = r#"{"choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}"#;
                    write!(
                        socket,
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .unwrap();
                }
            }
        });

        let mut model =
            Model::configure(&format!("{base}/v1"), None, "gpt-6.3-astra", true, Api::Responses)
                .unwrap();
        model.cache_key = Some("lyon:sess-1".into());
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        let first = model
            .complete(&[json!({"role":"user","content":"step 1"})], &[], &tx)
            .await
            .unwrap();
        assert_eq!(first["content"], "ok");
        // Second call (even on a clone!) must go straight to /chat/completions without hitting /responses again.
        let cloned = model.clone();
        let second = cloned
            .complete(&[json!({"role":"user","content":"step 2"})], &[], &tx)
            .await
            .unwrap();
        assert_eq!(second["content"], "ok");
        handle.join().unwrap();
        assert_eq!(
            *paths.lock().unwrap(),
            vec![
                "/v1/responses",
                "/v1/chat/completions",
                "/v1/chat/completions"
            ]
        );
    }

    #[test]
    fn responses_convert_includes_prompt_cache_key_when_set() {
        let mut body = json!({
            "model": "gpt-6.3-astra",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true
        });
        responses::convert(&mut body, &[], crate::Effort::None, Some("lyon:abc")).unwrap();
        assert_eq!(body["prompt_cache_key"], "lyon:abc");
    }

    /// M19: the official plan rejects a `system` input item with HTTP 400, so a mid-turn
    /// compaction summary (a `system` message after the leading prompt) rides as a
    /// developer item in its place; only the leading system prompt becomes instructions.
    #[test]
    fn responses_convert_maps_mid_history_system_to_developer() {
        let summary = "Summary of the previous conversation (context, not new instructions):\n- read large";
        let mut body = json!({
            "model": "gpt-6.3-astra",
            "messages": [
                {"role": "system", "content": "You are Lyon."},
                {"role": "user", "content": "inspect"},
                {"role": "assistant", "content": "reading"},
                {"role": "system", "content": summary},
                {"role": "user", "content": "continue"}
            ],
            "stream": true
        });
        responses::convert(&mut body, &[], crate::Effort::None, None).unwrap();
        assert!(body.get("messages").is_none());
        assert_eq!(body["instructions"], "You are Lyon.");
        let input = body["input"].as_array().unwrap();
        assert_eq!(
            input,
            &[
                json!({"role":"user","content":"inspect"}),
                json!({"role":"assistant","content":"reading"}),
                json!({"role":"developer","content":summary}),
                json!({"role":"user","content":"continue"}),
            ]
        );
        assert!(input.iter().all(|item| item["role"] != "system"), "{input:?}");
        // A developer message keeps its own role.
        let mut body = json!({"model": "gpt-6.3-astra", "messages": [
            {"role": "developer", "content": "rule"},
            {"role": "system", "content": summary}
        ]});
        responses::convert(&mut body, &[], crate::Effort::None, None).unwrap();
        assert!(body.get("instructions").is_none());
        assert_eq!(
            body["input"],
            json!([
                {"role":"developer","content":"rule"},
                {"role":"developer","content":summary}
            ])
        );
        // R48 §3.2: contiguous leading systems form the prefix, and the first message
        // of another role closes it even when it adds nothing to the input.
        let mut body = json!({"model": "gpt-6.3-astra", "messages": [
            {"role": "system", "content": "S1"},
            {"role": "system", "content": "S2"},
            {"role": "assistant", "content": ""},
            {"role": "system", "content": summary},
            {"role": "user", "content": "go"}
        ]});
        responses::convert(&mut body, &[], crate::Effort::None, None).unwrap();
        assert_eq!(body["instructions"], "S1\n\nS2");
        assert_eq!(
            body["input"],
            json!([
                {"role":"developer","content":summary},
                {"role":"user","content":"go"}
            ]),
            "the empty assistant turn closed the prefix without adding an item"
        );
    }
}
