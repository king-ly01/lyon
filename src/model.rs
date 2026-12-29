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
    time::{Duration, Instant, SystemTime},
};
use tokio::sync::mpsc::Sender;

mod anthropic;
mod azure;
mod bedrock;
mod capabilities;
pub(crate) use capabilities::{EffortMode, ModelCapabilities, detect_capabilities, detect_effort_spec};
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
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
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
            prompt: value["prompt_tokens"].as_u64().or_else(|| value["input_tokens"].as_u64()).unwrap_or(0),
            completion: value["completion_tokens"].as_u64().or_else(|| value["output_tokens"].as_u64()).unwrap_or(0),
            total: value["total_tokens"].as_u64().unwrap_or(0),
            cached,
            reasoning,
        })
    }

    /// The reported total, or the sum of the parts when the provider omitted it.
    pub fn total(&self) -> u64 {
        if self.total != 0 { self.total } else { self.prompt.saturating_add(self.completion) }
    }

    pub fn is_zero(&self) -> bool { self.prompt == 0 && self.completion == 0 && self.total == 0 }

    pub fn to_json(self) -> Value {
        let uncached = self.prompt.saturating_sub(self.cached);
        let hit_pct =
            if self.prompt > 0 { ((self.cached as f64) * 1000.0 / (self.prompt as f64)).round() / 10.0 } else { 0.0 };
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
        let mut error = Self { status, message: None, code: None, retryable: None };
        let header = error_type.map(aws_code).filter(|code| !code.is_empty());
        let Ok(value) = serde_json::from_slice::<Value>(body) else {
            error.code = header;
            return error;
        };
        match value.get("error") {
            Some(Value::String(text)) => error.message = Some(text.clone()),
            Some(Value::Object(fields)) => {
                error.message = fields.get("message").and_then(Value::as_str).map(str::to_owned);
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
                error.code = value.get("__type").and_then(Value::as_str).map(aws_code).or(header);
                error.message = value.get("message").and_then(Value::as_str).map(str::to_owned);
            }
        }
        if value.get("retryable").and_then(Value::as_bool) == Some(false) {
            error.retryable = Some(false);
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
                if let Some(folded) = folded.as_deref() { clean = clean.replace(folded, "[redacted]"); }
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
                && code.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
                && !crate::progress::credential_bearing(code, key)
        });
        let text = match (message, code) {
            (Some(message), Some(code)) => { format!("model HTTP {}: {message} ({code})", self.status) }
            (Some(message), None) => format!("model HTTP {}: {message}", self.status),
            (None, Some(code)) => format!("model HTTP {}: {code}", self.status),
            (None, None) => format!("model HTTP status {}", self.status),
        };
        // Redaction or truncation can remove the words that explain a misleading
        // account code. Never reclassify a sanitized message as a billing error.
        let quota = self.quota_restricted();
        let text = if quota && self.status != 402 && !quota_signal(&text) {
            format!("model HTTP {}: account_restricted", self.status)
        } else if !quota && quota_signal(&text) {
            format!("model HTTP status {}", self.status)
        } else { text };
        if quota {
            // A `-p` run has no prompt to type `/models` at, so it is told the flags instead.
            let hint = if print_mode() {
                "{}；上游配额或账号受限，请用 lyon --list-models 查看可用模型，并以 -m <模型> 或 --fallback-model a,b 重试"
            } else {
                "{}；上游配额或账号受限，请用 /models 切换备用模型"
            };
            crate::i18n::render(hint, &[&text], &[])
        } else { text }
    }

    /// A non-transient quota or account refusal from the upstream: the same key is
    /// final even when it arrives with 429 or 503, so retrying only delays the reply.
    fn quota_restricted(&self) -> bool {
        !matches!(self.status, 401 | 403) && (self.status == 402 || quota_signal(&format!("{} {}",
            self.code.as_deref().unwrap_or_default(), self.message.as_deref().unwrap_or_default())))
    }

    /// Whether another attempt of the same request can succeed: the rate-limiting and
    /// overload statuses, with Anthropic's 529, whose body did not say the account or
    /// the key is out of quota; and the AWS exceptions that name a passing condition,
    /// whatever the status they arrived under.
    fn transient(&self) -> bool {
        if self.retryable == Some(false) { return false; }
        let aws = self.code.as_deref().is_some_and(eventstream::retryable);
        let by_status =
            matches!(self.status, 429 | 502 | 503 | 504 | 529);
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
    let hard = [
        "quota_exhausted", "quota_pool_exhausted", "insufficient_quota", "insufficient_balance",
        "insufficient balance", "insufficient_credits", "insufficient credits", "insufficient_funds",
        "insufficient funds", "hard_limit_reached",
        "credit balance is too low", "余额不足", "账户已被冻结", "欠费",
    ];
    if hard.iter().any(|s| text.contains(s)) { return true; }
    if !text.contains("verified quota window") && (text.contains("account_restricted") || text.contains("account restricted")) {
        return true;
    }
    if ["per minute", "per-minute", "per second", "/min", "concurren", "每分钟", "每秒", "并发", "限流"]
        .iter().any(|s| text.contains(s)) { return false; }
    ["insufficient quota", "exceeded your current quota", "quota exhausted", "quota is exhausted", "quota pool for this model is used up",
        "额度已用尽", "额度不足", "配额不足", "配额已用尽", "配额耗尽", "额度耗尽"]
        .iter().any(|s| text.contains(s))
}

/// Set for a `-p` run: its quota errors cannot point at `/models`, which has no prompt
/// to be typed at, so they name the command-line way to another model.
static PRINT_MODE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(crate) fn set_print_mode(print: bool) {
    PRINT_MODE.store(print, std::sync::atomic::Ordering::Relaxed);
}

fn print_mode() -> bool { PRINT_MODE.load(std::sync::atomic::Ordering::Relaxed) }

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
        (false, true) => format!("{HEADER_TIMEOUT} ({}s; try increasing LYON_MODEL_IDLE_SECS)", idle.as_secs()),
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
    if matches!(status, 401 | 403) { return None; }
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
    pub(crate) usage: Usage,
}

impl fmt::Display for FirstDelta {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str(&self.text) }
}

impl std::error::Error for FirstDelta {}

/// A final upstream request failure retaining its typed retryability so fallback and
/// A stream failure after a successful HTTP response. `remote` failures feed provider
/// feedback, and any usage the provider already reported still counts toward budget.
#[derive(Clone, Debug)]
pub(crate) struct StreamFailure {
    pub(crate) text: String,
    pub(crate) usage: Usage,
    pub(crate) remote: bool,
}

impl fmt::Display for StreamFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

impl std::error::Error for StreamFailure {}

pub(crate) const API_FALLBACK_TTL: Duration = Duration::from_secs(300);

/// downgrade layers cannot reinterpret a non-retryable answer from its text.
#[derive(Clone, Debug)]
pub(crate) struct FinalFailure {
    pub(crate) text: String,
    pub(crate) retryable: bool,
}

impl fmt::Display for FinalFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str(&self.text) }
}
impl std::error::Error for FinalFailure {}

pub(crate) fn switchable_error(error: &(dyn std::error::Error + Send + Sync + 'static)) -> Option<Switch> {
    if let Some(failure) = error.downcast_ref::<FinalFailure>()
        && !failure.retryable { return None; }
    switchable(&error.to_string())
}

static JITTER_SEED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0x9e3779b97f4a7c15);
/// Spreads retries/cooldowns without changing their lower bound (`Retry-After` stays
/// respected). The sample is injectable for deterministic tests.
pub(crate) fn jittered(base: Duration, sample: u64, cap: Duration) -> Duration {
    let bound = (base / 4).min(cap).as_millis() as u64;
    if bound == 0 { return base; }
    let mixed = sample.wrapping_mul(6364136223846793005).rotate_left(17) ^ 0x2545f4914f6cdd1d;
    base + Duration::from_millis(mixed % (bound + 1))
}
fn retry_jitter(base: Duration) -> Duration {
    let sample = JITTER_SEED.fetch_add(0x9e3779b97f4a7c15, std::sync::atomic::Ordering::Relaxed);
    jittered(base, sample, Duration::from_millis(100))
}

/// A body that ended with nothing decoded: worth another attempt, and reported as a
/// truncated stream if they all end this way.
fn truncated_before_output(usage: Usage) -> FirstDelta {
    FirstDelta { text: "truncated model stream".to_owned(), timeout: false, usage }
}

#[derive(Clone)]
pub struct Model {
    pub(crate) admission: Option<std::sync::Arc<crate::scheduler::Gate>>,
    pub(crate) provider: Option<std::sync::Arc<crate::scheduler::Gate>>,
    pub(crate) budget: Option<crate::scheduler::Budget>,
    pub(crate) api: Api,
    /// Set once a `/responses` endpoint answers 404/405 so subsequent steps skip the doomed RTT.
    api_fallback: std::sync::Arc<std::sync::Mutex<Option<Instant>>>,
    pub profile: Option<String>,
    pub(crate) project: String,
    pub(crate) cache_key: Option<String>,
    client: Client,
    idle_read_timeout: Duration,
    /// The normalized root every route of this model is built from.
    pub(crate) base: Url,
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
    /// `None` is also the unset default; only an explicit off disables binary Ollama thinking.
    pub(crate) explicit_off: bool,
    pub(crate) progress: Option<bool>,
    pub(crate) plan: bool,
}

/// A native protocol that refuses to run without a credential was configured without one.
const MISSING_CREDENTIAL: &str = "this model protocol requires an API key";

impl Model {
    pub(crate) fn configure_client(&self, builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
        if self.no_proxy || (endpoint_authenticated(self.api, self.key.is_some()) && self.base.scheme() == "http") {
            builder.no_proxy()
        } else {
            crate::platform::with_system_proxy(builder)
        }
    }

    pub(crate) fn credential_kind(&self) -> Option<&'static str> {
        if self.key.is_some() { return Some("API key"); }
        if self.api != Api::Bedrock { return None; }
        if wire::bearer_token().is_some() { return Some("Bedrock bearer"); }
        sigv4::Credentials::from_env().ok().map(|_| "AWS SigV4")
    }

    pub(crate) fn diagnostic_name(&self) -> String { diagnostic_id(&self.name, self.key.as_deref()) }

    pub(crate) fn diagnostic_profile(&self) -> String {
        diagnostic_id(self.profile.as_deref().unwrap_or_default(), self.key.as_deref())
    }

    /// The protocol the next request speaks: Chat once a `/responses` endpoint
    /// answered 404/405. Only Responses has that fallback; a native protocol or an
    /// Azure route never changes codec behind the user's back.
    fn remember_api_fallback(&self) {
        if let Ok(mut at) = self.api_fallback.lock() {
            *at = Some(Instant::now());
        }
    }

    pub(crate) fn effective_api(&self) -> Api {
        if self.api == Api::Responses
            && let Ok(mut at) = self.api_fallback.lock()
        {
            match *at {
                Some(when) if when.elapsed() < API_FALLBACK_TTL => return Api::Chat,
                Some(_) => *at = None,
                None => {}
            }
        }
        self.api
    }

    /// Whether switching reasoning effort on this model preserves the provider's
    /// server-side prompt cache (Responses / Azure Responses send a stable
    /// `prompt_cache_key` and adjust reasoning effort without rewriting the prefix).
    pub(crate) fn supports_cache_safe_effort(&self) -> bool {
        matches!(self.effective_api(), Api::Responses | Api::AzureResponses)
    }

    pub(crate) fn capabilities(&self) -> ModelCapabilities {
        let mut caps = detect_capabilities(self.api, &self.name);
        if let Some(n) = self.options.num_ctx { caps.context_window = u64::from(n); }
        caps
    }

    pub(crate) fn context_window(&self) -> u64 { self.capabilities().context_window }

    pub(crate) fn origin(&self) -> String { self.url.origin().ascii_serialization() }

    /// Cache/capability identity: normalized scheme/host/port with case-sensitive tenant path.
    pub(crate) fn endpoint_scope(&self) -> String { wire::normalized_root(&self.base) }

    /// Provider admission scope: normalized root plus resolved account identity and auth
    /// route, hashed. Model id is excluded so one account shares limits across models.
    pub(crate) fn account_scope(&self) -> String {
        wire::list_scope(self.api, &self.base, &self.options, self.key.as_deref())
    }

    /// The version the route asks for (Azure), as configured or defaulted.
    pub(crate) fn api_version(&self) -> Option<String> { self.options.api_version.clone() }

    /// The region the route is bound to (Bedrock).
    pub(crate) fn region(&self) -> Option<String> { self.options.region.clone() }

    pub(crate) fn options(&self) -> &Options { &self.options }

    pub(crate) fn apply_effort(&mut self, setting: Option<crate::Effort>) {
        if let Some(effort) = setting {
            self.effort = effort;
            self.explicit_off = effort == crate::Effort::None;
        }
    }

    /// The protocol the given base and model speak when nothing pins one.
    pub(crate) fn auto_api(&self) -> Api {
        reqwest::Url::parse(&self.given).map(|url| Api::detect(&url, &self.name)).unwrap_or(Api::Chat)
    }

    /// How the route authenticates, as the runtime reports it.
    pub(crate) fn auth_mode(&self) -> &'static str {
        self.route(self.api).map(|route| route.auth.label()).unwrap_or("auto")
    }

    pub(crate) fn override_base(&self, base: &str) -> Result<Self> {
        if self.key.is_some() && wire::root(self.api, base)?.origin() != self.url.origin() {
            return Err("cannot send a profile credential to a different origin; configure a separate profile".into());
        }
        let mut replacement =
            Self::configure_with(base, self.key.clone(), &self.name, false, self.api, self.options.clone())?;
        replacement.effort = self.effort;
        replacement.explicit_off = self.explicit_off;
        replacement.profile = self.profile.clone();
        Ok(replacement)
    }

    pub(crate) fn vision_id(&self) -> String {
        let account = self.account_scope();
        probe_id(self.profile.as_deref().unwrap_or(""), &self.name, self.url.as_str(), self.api, &account)
    }

    /// Moves the model to another protocol over the same root and credential. Fields
    /// the protocol does not use are dropped; a route that cannot be built is an error
    /// and leaves the model unchanged.
    pub(crate) fn set_api(&mut self, api: Api) -> Result<()> {
        if self.api == api { return Ok(()); }
        let replacement = self.reconfigure(api, self.options.clone())?;
        *self = replacement;
        Ok(())
    }

    /// The same model, profile and credential speaking `api` with `options`: what a
    /// protocol switch or a re-resolved profile is built from.
    pub(crate) fn reconfigure(&self, api: Api, options: Options) -> Result<Self> {
        let mut model = Self::configure_with(self.base.as_str(), self.key.clone(), &self.name, self.no_proxy, api, options)?;
        model.profile = self.profile.clone();
        model.project = self.project.clone();
        model.cache_key = self.cache_key.clone();
        model.effort = self.effort;
        model.explicit_off = self.explicit_off;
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

    pub(crate) fn configure(base: &str, key: Option<String>, name: &str, no_proxy: bool, api: Api) -> Result<Self> {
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
        if name.trim().is_empty() { return Err("invalid model configuration".into()); }
        let options = options.retain(api)?;
        let root = wire::root(api, base)?;
        // Bedrock always carries a credential: a bound key, the ambient bearer
        // token or a SigV4 signature.
        require_tls(&root, endpoint_authenticated(api, key.is_some()))?;
        wire::check_access(api, &root, &options, key.as_deref())?;
        let url = wire::route(api, &root, name, &options, key.as_deref())?.url;
        let idle_read_timeout = parse_idle_timeout(std::env::var("LYON_MODEL_IDLE_SECS").ok().as_deref());
        let client = build_streaming_client(
            &url,
            endpoint_authenticated(api, key.is_some()),
            no_proxy,
            idle_read_timeout,
        )?;
        Ok(Self {
            api,
            admission: None,
            provider: None,
            budget: None,
            api_fallback: std::sync::Arc::new(std::sync::Mutex::new(None)),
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
            explicit_off: false,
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
        Self::discover_models(base, key, no_proxy).await.map(|(models, _)| models)
    }

    /// The models of the endpoint and the base they belong to. A base without a path
    /// (`https://host`) whose `/models` answers 404 is asked again at `/v1/models`, and
    /// `<base>/v1` is then the base returned; every other base is returned as given. When
    /// the second request fails as well, the error is the first answer's.
    pub async fn discover_models(base: &str, key: Option<&str>, no_proxy: bool) -> Result<(Vec<String>, String)> {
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
        if !api.listable() { return Err(wire::UNSUPPORTED_LIST.into()); }
        if !api.legacy_codec() {
            return Self::discover_native(api, base, key, no_proxy, options).await;
        }
        let _ = options;
        let base = normalize_base(base);
        let url = endpoint(&base)?;
        require_tls(&url, endpoint_authenticated(api, key.is_some()))?;
        let client = build_client(&url, endpoint_authenticated(api, key.is_some()), no_proxy, LIST_TIMEOUT)?;
        let first = match Self::get_models(&client, models_url(&url), key).await {
            Ok(models) => return Ok((models, base)),
            Err(first) => first,
        };
        let bare = url.path() == "/" && matches!(first.downcast_ref::<Status>(), Some(Status(404)));
        if !bare { return Err(first); }
        let mut v1 = url.clone();
        v1.set_path("/v1");
        Self::get_models(&client, models_url(&v1), key).await.map(|models| (models, format!("{base}/v1"))).or(Err(first))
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
        require_tls(&root, endpoint_authenticated(api, key.is_some()))?;
        if api.requires_key() && key.is_none() { return Err(MISSING_CREDENTIAL.into()); }
        let mut url = wire::models_route(api, &root).ok_or_else(|| wire::UNSUPPORTED_LIST.to_owned())?;
        let route = wire::route(api, &root, "models", &options, key)?;
        let client = build_client(&url, endpoint_authenticated(api, key.is_some()), no_proxy, LIST_TIMEOUT)?;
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
                if ids.len() >= 512 { break; }
                if key.is_none_or(|secret| !id.contains(secret)) && !ids.contains(&id) { ids.push(id); }
            }
            match (api, next) {
                (Api::Anthropic, Some(last)) => {
                    url.query_pairs_mut().clear().append_pair("after_id", &last);
                }
                (Api::Gemini, Some(token)) => {
                    url.query_pairs_mut().clear().append_pair("pageToken", &token);
                }
                (_, _) => break,
            }
            if ids.len() >= 512 { break; }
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
        headers.insert(reqwest::header::ACCEPT, reqwest::header::HeaderValue::from_static(wire::JSON));
        let response = client.get(url).headers(headers).send().await.map_err(|error| {
            if error.is_timeout() {
                format!("model list timeout ({}s)", LIST_TIMEOUT.as_secs())
            } else {
                "model list request failed".to_owned()
            }
        })?;
        if !response.status().is_success() { return Err(Status(response.status().as_u16()).into()); }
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
        if let Some(key) = key { request = request.bearer_auth(key); }
        let response = request.send().await.map_err(|error| {
            if error.is_timeout() {
                format!("model list timeout ({}s)", LIST_TIMEOUT.as_secs())
            } else {
                "model list request failed".to_owned()
            }
        })?;
        if !response.status().is_success() { return Err(Status(response.status().as_u16()).into()); }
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
        let value: Value = serde_json::from_slice(&body).map_err(|_| "invalid model list response")?;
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
        let data = value["data"].as_array().ok_or("invalid model list response")?;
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

    pub async fn complete(&self, messages: &[Value], tools: &[Value], tx: &Sender<Event>) -> Result<Value> {
        self.complete_with_usage(messages, tools, tx).await.map(|(message, _)| message)
    }

    /// `complete`, also reporting the token usage the provider returned (zero when none).
    pub async fn complete_with_usage(
        &self,
        messages: &[Value],
        tools: &[Value],
        tx: &Sender<Event>,
    ) -> Result<(Value, Usage)> { self.complete_with_hint(messages, tools, tx, None).await }

    /// Shared transport for normal turns and the isolated image probe.
    pub(crate) async fn complete_with_hint(
        &self,
        messages: &[Value],
        tools: &[Value],
        tx: &Sender<Event>,
        hint: Option<String>,
    ) -> Result<(Value, Usage)> { self.complete_with_transcript(messages, &[], tools, tx, hint).await }

    /// [`Self::complete_with_hint`] for a turn whose request `messages` is a compacted
    /// window of `transcript`. The window alone is sent; the transcript, borrowed for
    /// this request only, just tells the native id allocator which call ids the stored
    /// history still holds, so an upstream id reused after its exchange was summarized
    /// resolves to a synthetic id instead of a duplicate (see [`history::Ids::reserving`]).
    pub(crate) async fn complete_with_transcript(
        &self,
        messages: &[Value],
        transcript: &[Value],
        tools: &[Value],
        tx: &Sender<Event>,
        hint: Option<String>,
    ) -> Result<(Value, Usage)> {
        let mut slots = Vec::with_capacity(2);
        let result = self.stream_attempts(messages, transcript, tools, tx, hint, &mut slots).await;
        if result.is_ok() {
            if let Some(gate) = &self.admission { gate.success(); }
            if let Some(gate) = &self.provider { gate.success(); }
        }
        result
    }

    async fn stream_attempts(&self, messages: &[Value], transcript: &[Value], tools: &[Value], tx: &Sender<Event>, hint: Option<String>, slots: &mut Vec<crate::scheduler::Slot>) -> Result<(Value, Usage)> {
        let legacy = self.api.legacy_codec();
        // Rebuild only on codec or effort changes. Ordinary retries reuse the wire body.
        let make_base = || {
            let mut base_body = json!({"model": self.name, "messages": messages, "stream": true});
            let history = base_body["messages"].as_array_mut().unwrap();
            // The private replay envelope is read by a native projection, which replays it
            // only for the source it was signed for; an OpenAI-compatible server never
            // sees it, nor does a native protocol after a switch away from its codec.
            for msg in history.iter_mut() {
                if let Some(obj) = msg.as_object_mut() {
                    obj.remove("lyon_failed");
                    obj.remove("lyon_user_turn");
                    obj.remove("lyon_elapsed_ms");
                    obj.remove("lyon_interruption");
                    obj.remove("lyon_thinking");
                    obj.remove("lyon_thinking_ms");
                    obj.remove("lyon_steering");
                    if legacy { obj.remove("lyon_native"); }
                }
            }
            if let Some(content) = &hint { history.push(json!({"role":"user", "content":content})); }
            if !self.project.is_empty() {
                history.insert(0, json!({"role":"system", "content":self.project}));
            }
            if self.plan {
                history.insert(0,json!({"role":"system", "content":"Plan first. Inspect only with read-only tools. Propose steps, risks and verification. Do not modify files or execute commands."}));
            }
            base_body
        };
        let base_body = make_base();
        let key = self.key.as_deref();
        if self.api.requires_key() && key.is_none() { return Err(MISSING_CREDENTIAL.into()); }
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
        let origin = self.endpoint_scope();
        let build_body = |api: Api, mut body: Value, effort: crate::Effort| -> Result<Value> {
            let spec = capabilities::detect_effort_spec(api, &self.name, Some(&origin), &self.account_scope());
            let wire_effort = spec.openai_wire(effort);
            match api {
                Api::Chat | Api::Azure => {
                    if let Some(level) = wire_effort {
                        body["reasoning_effort"] = json!(level);
                    }
                    if !tools.is_empty() { body["tools"] = json!(tools); }
                    Ok(azure::body(api, body))
                }
                Api::Responses | Api::AzureResponses => {
                    responses::convert_with_wire(&mut body, tools, wire_effort, self.cache_key.as_deref())?;
                    Ok(azure::body(api, body))
                }
                _ => unreachable!("native protocols build their body from the canonical history"),
            }
        };
        // A native protocol projects the augmented history once; the projection is
        // rebuilt from that same history for every attempt and after any switch.
        let native_body = |api: Api, body: Value, effort: crate::Effort| -> Result<Value> {
            let groups = history::canonical(body["messages"].as_array().ok_or("invalid model input")?)?;
            let probe_tokens = body.get("max_tokens").and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok());
            match api {
                Api::Anthropic => anthropic::encode(&self.name, &groups, tools, effort, &self.options, &source),
                Api::Gemini => gemini::encode(&self.name, &groups, tools, effort, &self.options, &source),
                Api::Ollama => ollama::encode(&self.name, &groups, tools,
                    (effort != crate::Effort::None || self.explicit_off).then_some(effort), &self.options, probe_tokens),
                Api::Bedrock => bedrock::encode(&self.name, &groups, tools, effort, &self.options, &source),
                _ => unreachable!("native body on an OpenAI codec"),
            }
        };
        // The request seeds the allocator with what the model sees; the transcript adds
        // the ids of completed exchanges a mid-turn compaction summarized away.
        let ids = history::Ids::new(api, base_body["messages"].as_array().unwrap()).reserving(transcript);
        let mut active_effort = self.effort;
        let mut body = if legacy { build_body(api, base_body, active_effort)? } else { native_body(api, base_body, active_effort)? };
        let retry_limit = parse_max_retries(std::env::var("LYON_MAX_RETRIES").ok().as_deref());
        let mut requested;
        let mut attempt = 0;
        let mut fell_back = false;
        let mut effort_adapted = false;
        let mut learned_effort: Option<capabilities::EffortSpec> = None;
        let mut request_usage = true;
        loop {
            if matches!(api, Api::Chat | Api::Azure) && request_usage {
                body["stream_options"] = json!({"include_usage": true});
            }
            if let Some(gate) = &self.provider { slots.push(gate.acquire_paced().await); }
            if let Some(gate) = &self.admission { slots.push(gate.acquire().await); }
            let bytes = serde_json::to_vec(&body)?;
            let estimate = bytes.len() as u64 / 3 + OUTPUT_RESERVE;
            requested = std::time::Instant::now();
            // A key that is not a header value never leaves: the request fails as
            // unsent, the way the legacy codecs always did. A credential fault of
            // its own (a missing AWS pair, a region) is reported as what it is.
            let headers = wire::attempt_headers(&route, &url, &bytes, key, &mut secrets).map_err(|error| {
                if error.is::<wire::InvalidHeader>() { REQUEST_FAILED.to_owned() } else { error.to_string() }
            })?;
            let request = self.client.post(url.clone()).headers(headers).body(bytes);
            // The reservation lives until this attempt is answered: a failure gives the
            // estimate back, a reply replaces it with the usage the provider reported.
            let reservation = match self.budget.as_ref() {
                Some(budget) => Some(budget.admit(estimate).await?),
                None => None,
            };
            let deadline = reservation
                .as_ref()
                .and_then(crate::scheduler::Reservation::deadline)
                .map(tokio::time::Instant::from_std);
            let sent = match deadline {
                Some(at) => match tokio::time::timeout_at(at, request.send()).await {
                    Ok(sent) => sent,
                    Err(_) => {
                        if let Some(budget) = &self.budget {
                            budget.mark_deadline();
                        }
                        return Err("deadline".into());
                    }
                },
                None => request.send().await,
            };
            let response = match sent {
                Ok(response) => response,
                Err(error) => {
                    let connect = error.is_connect();
                    let retryable = error.is_timeout() || connect || error.is_request();
                    let text = send_error(error, self.idle_read_timeout);
                    if let Some(gate) = self.provider.as_ref().or(self.admission.as_ref()) {
                        let wait = RETRY_BACKOFF[attempt.min(RETRY_BACKOFF.len() - 1)];
                        gate.throttled_for(if retryable { wait } else { Duration::from_secs(5) });
                    }
                    if let Some(reservation) = reservation {
                        if connect { reservation.unsent()?; } else { reservation.release()?; }
                    }
                    if retryable && attempt < retry_limit {
                        slots.clear();
                        tx.send(Event::Retry { attempt: attempt + 1, max: retry_limit, reason: text })
                            .await
                            .map_err(|_| "model output receiver closed")?;
                        tokio::time::sleep(retry_jitter(RETRY_BACKOFF[attempt])).await;
                        attempt += 1;
                        continue;
                    }
                    return Err(text.into());
                }
            };
            let status = response.status();
            if status.is_success() {
                // The body is read here, inside the retry loop: a 200 whose stream fails or
                // ends before the model produced anything is worth another attempt, exactly
                // like a request that never got its headers.
                let result = if legacy {
                    let read = self.read_response(response, api.codec(), key, requested, tx, !tools.is_empty());
                    match deadline {
                        Some(at) => match tokio::time::timeout_at(at, read).await {
                            Ok(result) => result,
                            Err(_) => {
                                if let Some(budget) = &self.budget { budget.mark_deadline(); }
                                return Err("deadline".into());
                            }
                        },
                        None => read.await,
                    }
                } else {
                    let read = async {
                        let reply =
                            wire::read_native(response, &route, &secrets, ids.clone(), self.progress, requested, tx).await?;
                        if api == Api::Gemini
                            && let Err(error) = gemini::validate_calls(&body, &reply.parts)
                        {
                            return Err(StreamFailure {
                                text: error.to_string(),
                                usage: reply.usage,
                                remote: true,
                            }
                            .into());
                        }
                        let mut message = reply.message;
                        if !reply.parts.is_empty() {
                            let envelope = match wire::envelope(api, &source, &reply.parts) {
                                Ok(envelope) => envelope,
                                Err(error) => {
                                    return Err(StreamFailure {
                                        text: error.to_string(),
                                        usage: reply.usage,
                                        remote: true,
                                    }
                                    .into());
                                }
                            };
                            message["lyon_native"] = envelope;
                        }
                        Ok((message, reply.usage))
                    };
                    match deadline {
                        Some(at) => match tokio::time::timeout_at(at, read).await {
                            Ok(result) => result,
                            Err(_) => {
                                if let Some(budget) = &self.budget { budget.mark_deadline(); }
                                return Err("deadline".into());
                            }
                        },
                        None => read.await,
                    }
                };
                let first = result.as_ref().err().and_then(|error| error.downcast_ref::<FirstDelta>()).cloned();
                let Some(first) = first else {
                    let (message, usage) = match result {
                        Ok((message, usage)) => (message, usage),
                        Err(error) => {
                            let (usage, remote) = match error.downcast_ref::<StreamFailure>() {
                                Some(failure) => (Some(failure.usage), failure.remote),
                                None if error.downcast_ref::<FinalFailure>().is_some()
                                    || error.to_string() == "model output receiver closed" => (None, false),
                                None => (None, true),
                            };
                            if remote {
                                if let Some(gate) = self.provider.as_ref().or(self.admission.as_ref()) {
                                    gate.throttled_for(Duration::from_secs(2));
                                }
                                slots.clear();
                            }
                            if let Some(reservation) = reservation {
                                if let Some(usage) = usage {
                                    reservation.settle(usage.total())?;
                                } else {
                                    reservation.release()?;
                                }
                            }
                            return Err(if remote && error.downcast_ref::<StreamFailure>().is_none() {
                                StreamFailure { text: error.to_string(), usage: usage.unwrap_or_default(), remote: true }.into()
                            } else {
                                error
                            });
                        }
                    };
                    if let Some(reservation) = reservation { reservation.settle_usage(usage.prompt, usage.completion, usage.total())?; }
                    if fell_back { self.remember_api_fallback(); }
                    if let Some(spec) = learned_effort.take() {
                        capabilities::record_learned_effort(api, &origin, &self.name, &self.account_scope(), spec);
                    }
                    return Ok((message, usage));
                };
                let text = if first.timeout {
                    format!("{STREAM_TIMEOUT} ({}s; try increasing LYON_MODEL_IDLE_SECS)", self.idle_read_timeout.as_secs())
                } else {
                    first.text.to_owned()
                };
                if let Some(gate) = self.provider.as_ref().or(self.admission.as_ref()) {
                    gate.throttled_for(if first.timeout { Duration::from_secs(5) } else { RETRY_BACKOFF[attempt.min(RETRY_BACKOFF.len() - 1)] });
                }
                slots.clear();
                if let Some(reservation) = reservation {
                    if first.usage.is_zero() {
                        reservation.release()?;
                    } else {
                        reservation.settle(first.usage.total())?;
                    }
                }
                if attempt < retry_limit {
                    tx.send(Event::Retry { attempt: attempt + 1, max: retry_limit, reason: text })
                        .await
                        .map_err(|_| "model output receiver closed")?;
                    tokio::time::sleep(retry_jitter(RETRY_BACKOFF[attempt])).await;
                    attempt += 1;
                    continue;
                }
                return Err(text.into());
            }
            let retry_after = response.headers().get(reqwest::header::RETRY_AFTER).cloned();
            let error_type =
                response.headers().get("x-amzn-errortype").and_then(|value| value.to_str().ok()).map(str::to_owned);
            let raw_err = tokio::time::timeout(self.idle_read_timeout, error_body(response)).await.unwrap_or_default();
            let error = HttpError::parse(status.as_u16(), error_type.as_deref(), &raw_err);
            // Every remote failure class feeds the account gate, retryable or refused.
            if let Some(gate) = self.provider.as_ref().or(self.admission.as_ref()) {
                let retry_after = retry_after.as_ref().and_then(|value| value.to_str().ok());
                let default = if error.transient() { RETRY_BACKOFF[attempt.min(RETRY_BACKOFF.len() - 1)] } else { Duration::from_secs(2) };
                let wait = retry_delay(retry_after, SystemTime::now(), default);
                gate.throttled_for(if error.quota_restricted() || matches!(status.as_u16(), 401 | 403) {
                    wait.max(Duration::from_secs(30))
                } else {
                    wait
                });
            }
            if let Some(reservation) = reservation { reservation.release()?; }
            if api == Api::Responses
                && matches!(status.as_u16(), 404 | 405)
                && error.retryable != Some(false)
                && let Some(prefix) = url.path().strip_suffix("/responses")
            {
                slots.clear();
                fell_back = true;
                let chat_path = format!("{prefix}/chat/completions");
                url.set_path(&chat_path);
                api = Api::Chat;
                active_effort = self.effort;
                effort_adapted = false;
                body = build_body(Api::Chat, make_base(), active_effort)?;
                continue;
            }
            // Some compatible gateways reject this optional Chat field. Retry only
            // an explicit field rejection, once, before any output was delivered.
            if matches!(api, Api::Chat | Api::Azure) && request_usage && status.as_u16() == 400
                && error.retryable != Some(false)
            {
                let reason = error.message.as_deref().unwrap_or_default().to_ascii_lowercase();
                if (reason.contains("stream_options") || reason.contains("include_usage"))
                    && ["unsupported", "not supported", "unknown parameter", "unrecognized"].iter().any(|s| reason.contains(s))
                {
                    request_usage = false;
                    body.as_object_mut().expect("chat body").remove("stream_options");
                    slots.clear();
                    continue;
                }
            }
            // Layer 3 adaptive reasoning effort: if upstream rejects the effort value with
            // HTTP 400, learn the real supported enum (or downgrade xhigh/max -> high -> none)
            // and seamlessly retry once without failing the user's turn.
            let sent_effort = !legacy || body.get("reasoning_effort").is_some() || body.pointer("/reasoning/effort").is_some();
            if status.as_u16() == 400 && sent_effort && !effort_adapted && active_effort != crate::Effort::None {
                let plain = String::from_utf8_lossy(&raw_err);
                let message = error.message.as_deref().unwrap_or_else(|| {
                    if plain.trim_start().starts_with(['{', '[']) { "" } else { &plain }
                });
                let learned = capabilities::learn_effort_from_400(api, &origin, &self.name, message);
                let next_effort = if let Some(spec) = &learned {
                    Some(spec.clamp(active_effort))
                } else {
                    let lower = message.to_ascii_lowercase();
                    if (lower.contains("reasoning_effort") || lower.contains("reasoning.effort") || lower.contains("thinking"))
                        && matches!(active_effort, crate::Effort::XHigh | crate::Effort::Max)
                    {
                        Some(crate::Effort::High)
                    } else if lower.contains("reasoning_effort") || lower.contains("reasoning.effort") {
                        Some(crate::Effort::None)
                    } else {
                        None
                    }
                };
                if error.retryable == Some(false) { /* typed refusal: no adaptation bypass */ }
                else if let Some(downgraded) = next_effort.filter(|&e| e != active_effort) {
                    learned_effort = learned;
                    slots.clear();
                    effort_adapted = true;
                    active_effort = downgraded;
                    body = if legacy {
                        build_body(api, make_base(), active_effort)?
                    } else {
                        native_body(api, make_base(), active_effort)?
                    };
                    continue;
                }
            }
            // Publish backpressure before a released slot can wake another sender.
            slots.clear();
            let text = error.text(key, &secrets);
            let fallback_ok = error.retryable != Some(false);
            if error.transient() && attempt < retry_limit {
                tx.send(Event::Retry { attempt: attempt + 1, max: retry_limit, reason: text.clone() })
                    .await
                    .map_err(|_| "model output receiver closed")?;
                let wait = retry_delay(
                    retry_after.as_ref().and_then(|v| v.to_str().ok()),
                    SystemTime::now(),
                    RETRY_BACKOFF[attempt],
                );
                tokio::time::sleep(retry_jitter(wait)).await;
                attempt += 1;
                continue;
            }
            return Err(FinalFailure { text, retryable: fallback_ok }.into());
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
        tools_advertised: bool,
    ) -> Result<(Value, Usage)> {
        let mut observed = Usage::default();
        let mut result = self
            .read_response_inner(response, api, key, requested, tx, tools_advertised, &mut observed)
            .await;
        if let Err(error) = &mut result
            && let Some(first) = error.downcast_mut::<FirstDelta>()
        {
            first.usage = observed;
        }
        match result {
            Err(error)
                if error.downcast_ref::<FirstDelta>().is_none()
                    && error.downcast_ref::<FinalFailure>().is_none()
                    && error.downcast_ref::<StreamFailure>().is_none()
                    && error.to_string() != "model output receiver closed" =>
            {
                Err(StreamFailure { text: error.to_string(), usage: observed, remote: true }.into())
            }
            result => result,
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn read_response_inner(
        &self,
        response: Response,
        api: Api,
        key: Option<&str>,
        requested: std::time::Instant,
        tx: &Sender<Event>,
        tools_advertised: bool,
        observed: &mut Usage,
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
            tools_advertised,
            credential: key,
            thought: self.progress.map(|visible| Thought::new(visible, requested)),
            ..Decoder::default()
        };
        while let Some(chunk) = stream.next().await {
            let chunk = match chunk {
                Ok(chunk) => chunk,
                Err(error) => {
                    *observed = decoder.usage.unwrap_or_default();
                    if decoder.attempt_committed() { return Err("model response interrupted".into()); }
                    // Never formatted: the transport error can include the request URL.
                    let timeout = error.is_timeout();
                    return Err(FirstDelta {
                        text: if timeout { STREAM_TIMEOUT.to_owned() } else { "model response interrupted".to_owned() },
                        timeout,
                        usage: decoder.usage.unwrap_or_default(),
                    }
                    .into());
                }
            };
            total = total.checked_add(chunk.len()).ok_or("model response too large")?;
            if total > LIMIT { return Err("model response too large".into()); }
            if is_json {
                buffer.extend_from_slice(&chunk);
                continue;
            }
            let mut rest = chunk.as_ref();
            if pending_cr {
                pending_cr = false;
                if let Some(after_lf) = rest.strip_prefix(b"\n") { rest = after_lf; }
            }
            while !rest.is_empty() {
                match rest.iter().position(|&byte| byte == b'\n' || byte == b'\r') {
                    Some(pos) => {
                        let sep = rest[pos];
                        let piece = &rest[..pos];
                        if buffer.is_empty() {
                            let parsed = decoder.line(piece, tx).await;
                            *observed = decoder.usage.unwrap_or_default();
                            parsed?;
                        } else {
                            buffer.extend_from_slice(piece);
                            let parsed = decoder.line(&buffer, tx).await;
                            *observed = decoder.usage.unwrap_or_default();
                            parsed?;
                            buffer.clear();
                        }
                        rest = &rest[pos + 1..];
                        if sep == b'\r' {
                            if let Some(after_lf) = rest.strip_prefix(b"\n") {
                                rest = after_lf;
                            } else if rest.is_empty() { pending_cr = true; }
                        }
                    }
                    None => {
                        buffer.extend_from_slice(rest);
                        break;
                    }
                }
            }
            if decoder.done {
                if decoder.truncated() && !decoder.attempt_committed() {
                    return Err(truncated_before_output(decoder.usage.unwrap_or_default()).into());
                }
                let usage = decoder.usage.unwrap_or_default();
                return decoder.finish().map(|message| (message, usage));
            }
        }
        if is_json {
            if buffer.is_empty() {
                // A 200 that closed without a body: nothing arrived to accept or reject.
                return Err(truncated_before_output(Usage::default()).into());
            }
            let value: Value = serde_json::from_slice(&buffer).map_err(|_| "invalid model JSON response")?;
            if api == Api::Responses {
                decoder.cut = value["status"] == "incomplete"
                    && value["incomplete_details"]["reason"] == "max_output_tokens";
                let completed = decoder.completed(&value, tx).await;
                *observed = decoder.usage.unwrap_or_default();
                completed?;
                let usage = decoder.usage.unwrap_or_default();
                let cut = decoder.cut;
                return decoder.finish().map(|mut message| {
                    if cut { truncate_reply(&mut message); }
                    (message, usage)
                });
            }
            let usage = Usage::from_value(&value["usage"]).unwrap_or_default();
            *observed = usage;
            if value.get("error").is_some_and(|v| !v.is_null()) {
                return Err("model returned an error".into());
            }
            let choice =
                value.get("choices").and_then(Value::as_array).and_then(|c| c.first()).ok_or("missing model choice")?;
            let reason = choice.get("finish_reason").filter(|v| !v.is_null());
            let mut message = choice.get("message").ok_or("missing assistant message")?.clone();
            let cut = cut_finish(reason) && message["content"].as_str().is_some_and(|t| !t.trim().is_empty());
            if !cut { valid_finish(reason)?; }
            // The call arguments were cut off with the text: never executed.
            if cut { truncate_reply(&mut message); }
            if api == Api::Chat && tools_advertised {
                validate_chat_reply(&mut message, key)?;
            } else {
                validate_message(&message, key)?;
            }
            let progress = decoder.progress(&message, true, tx).await;
            *observed = decoder.usage.unwrap_or_default();
            progress?;
            decoder.cut = cut;
            if let Some(obj) = message.as_object_mut() {
                obj.remove("reasoning_content");
                obj.remove("reasoning");
                obj.remove("thinking");
                obj.remove("lyon_failed");
                obj.remove("lyon_elapsed_ms");
                obj.remove("lyon_interruption");
                obj.remove("lyon_thinking");
                obj.remove("lyon_thinking_ms");
                obj.remove("lyon_steering");
            }
            if let Some(text) = message["content"].as_str() { send_text(tx, &crate::render::Escape::default().filter(text)).await?; }
            Ok((message, usage))
        } else {
            if !buffer.is_empty() {
                let parsed = decoder.line(&buffer, tx).await;
                *observed = decoder.usage.unwrap_or_default();
                parsed?;
            }
            let event = decoder.event(tx).await;
            *observed = decoder.usage.unwrap_or_default();
            event?;
            if decoder.truncated() && !decoder.attempt_committed() {
                return Err(truncated_before_output(decoder.usage.unwrap_or_default()).into());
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
    if base.chars().any(char::is_control) { return Err("invalid model base URL".into()); }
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

fn endpoint_authenticated(api: Api, key_present: bool) -> bool {
    key_present || api == Api::Bedrock
}

fn require_tls(url: &Url, authenticated: bool) -> Result<()> {
    if authenticated
        && url.scheme() != "https"
        && !url.host_str().is_some_and(|host| {
            host == "localhost" || host.trim_matches(['[', ']']).parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
        })
    {
        return Err("authenticated remote model endpoints require HTTPS".into());
    }
    Ok(())
}

fn parse_max_retries(value: Option<&str>) -> usize {
    value.and_then(|s| s.trim().parse::<usize>().ok()).filter(|&n| n <= RETRY_LIMIT).unwrap_or(RETRY_LIMIT)
}

fn retry_delay(value: Option<&str>, now: SystemTime, backoff: Duration) -> Duration {
    let hint = value.map(str::trim).and_then(|s| {
        if let Ok(secs) = s.parse::<u64>() { return Some(Duration::from_secs(secs)); }
        httpdate::parse_http_date(s).ok()?.duration_since(now).ok()
    });
    backoff.max(hint.unwrap_or_default().min(Duration::from_secs(30)))
}

fn parse_idle_timeout(value: Option<&str>) -> Duration {
    let secs = value.and_then(|s| s.trim().parse::<u64>().ok()).filter(|n| (1..=3600).contains(n)).unwrap_or(300);
    Duration::from_secs(secs)
}

fn build_streaming_client(url: &Url, authenticated: bool, no_proxy: bool, idle_read_timeout: Duration) -> Result<Client> {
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
    } else {
        builder = crate::platform::with_system_proxy(builder);
    }
    builder.build().map_err(|_| "could not initialize model client".into())
}

fn build_client(url: &Url, authenticated: bool, no_proxy: bool, timeout: Duration) -> Result<Client> {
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
    } else {
        builder = crate::platform::with_system_proxy(builder);
    }
    builder.build().map_err(|_| "could not initialize model client".into())
}

/// Bind probe evidence to the request target without writing URLs or keys to disk.
pub(crate) fn probe_id(profile: &str, model: &str, endpoint: &str, api: Api, account: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    for part in [profile, model, endpoint, api.label(), account] {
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
    let safe: String = text.chars().filter(|c| !c.is_control() || matches!(c, '\n' | '\t')).collect();
    if !safe.is_empty() {
        tx.send(Event::Delta(safe)).await.map_err(|_| "model output receiver closed")?;
    }
    Ok(())
}

fn valid_finish(reason: Option<&Value>) -> Result<()> {
    match reason.and_then(Value::as_str) {
        Some("stop" | "tool_calls") => Ok(()),
        _ => Err("model response incomplete or rejected".into()),
    }
}

/// Finish reasons that mean the output limit, not a refusal: the text already
/// streamed is complete up to the cut and must not be thrown away.
fn cut_finish(reason: Option<&Value>) -> bool {
    matches!(reason.and_then(Value::as_str), Some("length" | "max_tokens" | "incomplete"))
}

/// A reply cut at the output limit keeps the text the user already saw and nothing
/// else of the turn: a tool call whose arguments were cut off mid-stream is corrupt
/// even when it parses, so it is dropped rather than executed, and the message
/// says it was cut.
fn truncate_reply(message: &mut Value) {
    if let Some(obj) = message.as_object_mut() {
        obj.remove("tool_calls");
        obj.insert("lyon_truncated".into(), Value::Bool(true));
    }
}

// Only Chat can round-trip a repaired call without invalidating a signed
// provider envelope. Invalid arguments must never become an executable `{}`.
fn validate_chat_reply(message: &mut Value, credential: Option<&str>) -> Result<()> {
    if let Some(calls) = message.get_mut("tool_calls").and_then(Value::as_array_mut) {
        for (index, call) in calls.iter_mut().enumerate() {
            if call["type"] != "function" { return Err("invalid tool type".into()); }
            let missing = call["id"].as_str().is_none_or(|s| s.trim().is_empty());
            let args = call["function"]["arguments"].as_str()
                .and_then(|text| serde_json::from_str::<Value>(text).ok());
            if !missing && args.as_ref().is_some_and(Value::is_object) { continue; }
            reject_echo(call, credential)?;
            if let Some(args) = args { reject_echo(&args, credential)?; }
            if missing { call["id"] = json!(format!("lyon_rejected_{index}")); }
            let name = if missing { "lyon_missing_tool_id" } else { "lyon_invalid_arguments" };
            call["function"] = json!({"name":name,"arguments":"{}"});
        }
    }
    validate_message(message, credential)
}

fn validate_message(message: &Value, credential: Option<&str>) -> Result<()> {
    reject_echo(message, credential)?;
    if message["role"] != "assistant" { return Err("invalid assistant role".into()); }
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
        while !clean.is_char_boundary(end) { end -= 1; }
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
                    && text.chars().filter(|c| !c.is_control()).collect::<String>().contains(key)) =>
        {
            return Err("model returned a credential".into());
        }
        Value::Object(fields) => {
            for (name, field) in fields {
                if name.contains(key) { return Err("model returned a credential".into()); }
                reject_echo(field, credential)?;
            }
        }
        Value::Array(items) => {
            for item in items { reject_echo(item, credential)?; }
        }
        _ => (),
    }
    Ok(())
}

#[derive(Default)]
struct Decoder<'a> {
    api: Api,
    tools_advertised: bool,
    event_name: String,
    text_parts: BTreeMap<(usize, usize), std::ops::Range<usize>>,
    response_sequences: BTreeMap<u64, [u8; 32]>,
    response_tool_items: BTreeMap<usize, String>,
    credential: Option<&'a str>,
    pending_text: String,
    display: crate::render::Escape,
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
    /// The model stopped at its output limit; what it streamed is kept and reported.
    cut: bool,
}

impl Decoder<'_> {
    // Both SSE protocols can finish a tool before text. Check only on failure,
    // not on each argument delta, so fragmented arguments stay cheap to append.
    fn attempt_committed(&self) -> bool {
        self.emitted || self.calls.values().any(|call| {
            let function = &call["function"];
            call["id"].as_str().is_some_and(|id| !id.trim().is_empty())
                && function["name"].as_str().is_some_and(|name| !name.trim().is_empty())
                && function["arguments"].as_str().is_some_and(|args| {
                    serde_json::from_str::<Value>(args).is_ok_and(|v| v.is_object())
                })
        })
    }

    /// The stream ended without a `[DONE]` or a finish reason.
    fn truncated(&self) -> bool { !self.done || !self.finished }

    async fn progress(&mut self, delta: &Value, end: bool, tx: &Sender<Event>) -> Result<()> {
        if let Some(thought) = &mut self.thought
            && let Some(part) = reasoning(delta)
        {
            self.emitted = true;
            thought.push(part, self.credential, tx).await?;
        }
        if end && let Some(thought) = self.thought.take() { thought.finish(tx).await?; }
        Ok(())
    }

    async fn line(&mut self, bytes: &[u8], tx: &Sender<Event>) -> Result<()> {
        let bytes = if !self.started {
            self.started = true;
            bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes)
        } else {
            bytes
        };
        let line = std::str::from_utf8(bytes).map_err(|_| "invalid UTF-8 in model stream")?.trim_end_matches('\r');
        if line.is_empty() { return self.event(tx).await; }
        if let Some(data) = line.strip_prefix("data:") {
            if !self.data.is_empty() { self.data.push('\n'); }
            self.data.push_str(data.strip_prefix(' ').unwrap_or(data));
        } else if let Some(name) = line.strip_prefix("event:") {
            let name = name.trim();
            if self.api == Api::Responses || name == "error" || matches!(name, "response.failed" | "response.incomplete") {
                self.event_name = name.to_owned();
            }
        }
        Ok(())
    }

    async fn event(&mut self, tx: &Sender<Event>) -> Result<()> {
        let name = std::mem::take(&mut self.event_name);
        if matches!(name.as_str(), "error" | "response.failed" | "response.incomplete") {
            let raw = std::mem::take(&mut self.data);
            let parsed = serde_json::from_str::<Value>(&raw).ok();
            if let Some(value) = &parsed
                && let Some(usage) = Usage::from_value(&value["response"]["usage"])
                    .or_else(|| Usage::from_value(&value["usage"]))
            {
                self.usage = Some(usage);
            }
            let detail = parsed.as_ref().and_then(|v| {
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
        if self.data.is_empty() { return Ok(()); }
        let data = std::mem::take(&mut self.data);
        if self.api == Api::Responses && data == "[DONE]" && self.finished { return Ok(()); }
        if self.done { return Err("data after model stream end".into()); }
        if data == "[DONE]" {
            self.done = true;
            return Ok(());
        }
        let value: Value = serde_json::from_str(&data).map_err(|_| "invalid model stream JSON")?;
        if self.api == Api::Responses { return self.response_event(&name, &value, tx).await; }
        let parsed_usage = Usage::from_value(&value["usage"]).or_else(|| {
            value["choices"].as_array().and_then(|choices| {
                choices.iter().find_map(|choice| Usage::from_value(&choice["usage"]))
            })
        });
        if let Some(usage) = parsed_usage {
            self.usage = Some(usage); // the final numbers arrive in the last chunk
        }
        if value.get("error").is_some_and(|v| !v.is_null()) {
            return Err("model returned an error".into());
        }
        let choices: &[Value] = match value.get("choices") {
            Some(choices) if !choices.is_null() => {
                choices.as_array().ok_or("missing model choices")?.as_slice()
            }
            _ if parsed_usage.is_some() => &[],
            _ => return Err("missing model choices".into()),
        };
        for choice in choices {
            if choice["index"].as_u64() != Some(0) {
                return Err("unexpected model choice index".into());
            }
            let delta = choice.get("delta").filter(|v| !v.is_null());
            if self.finished {
                let trailing_usage = parsed_usage.is_some()
                    && empty_delta(delta)
                    && choice.get("finish_reason").filter(|v| !v.is_null()).is_none();
                if trailing_usage { continue; }
                return Err("model data after finish reason".into());
            }
            let delta = delta.ok_or("missing model delta")?;
            reject_echo(delta, self.credential)?;
            let end = delta["content"].as_str().is_some_and(|s| {
                s.chars()
                    .any(|c| !c.is_control() || matches!(c, '\n' | '\t'))
            }) || delta["tool_calls"]
                .as_array()
                .is_some_and(|calls| !calls.is_empty())
                || !choice["finish_reason"].is_null();
            self.progress(delta, end, tx).await?;
            if let Some(role) = delta.get("role").filter(|v| !v.is_null())
                && role != "assistant"
            {
                return Err("invalid streamed role".into());
            }
            if let Some(text) = delta.get("content").filter(|v| !v.is_null()) {
                let text = text.as_str().ok_or("invalid streamed content")?;
                self.text(text, tx).await?;
            }
            if let Some(calls) = delta.get("tool_calls").filter(|v| !v.is_null()) {
                let calls = calls.as_array().ok_or("invalid streamed tool calls")?;
                for part in calls {
                    let index = part["index"]
                        .as_u64()
                        .filter(|i| *i <= crate::engine::MAX_TOOL_CALLS as u64)
                        .ok_or("invalid tool index")? as usize;
                    let call = self.calls.entry(index).or_insert_with(|| json!({"id":"", "type":"function", "function":{"name":"", "arguments":""}}));
                    if let Some(kind) = part.get("type").filter(|v| !v.is_null())
                        && kind != "function"
                    {
                        return Err("invalid tool type".into());
                    }
                    append_identity(&mut call["id"], part.get("id"))?;
                    if let Some(function) = part.get("function").filter(|v| !v.is_null()) {
                        if !function.is_object() { return Err("invalid tool function".into()); }
                        append_identity(&mut call["function"]["name"], function.get("name"))?;
                        append(&mut call["function"]["arguments"], function.get("arguments"))?;
                    }
                }
            }
            if let Some(reason) = choice.get("finish_reason").filter(|v| !v.is_null()) {
                self.finish_reason(reason, tx).await?;
            }
        }
        Ok(())
    }

    /// A finish at the output limit keeps the streamed text; anything else that is
    /// not a clean stop is still refused. The text is all that is kept: a call whose
    /// arguments were still streaming when the limit hit is dropped, never executed.
    async fn finish_reason(&mut self, reason: &Value, tx: &Sender<Event>) -> Result<()> {
        if valid_finish(Some(reason)).is_err() {
            if !cut_finish(Some(reason)) || self.content.trim().is_empty() {
                return valid_finish(Some(reason));
            }
            self.cut = true;
            self.calls.clear();
        }
        send_text(tx, &self.pending_text).await?;
        self.pending_text.clear();
        self.finished = true;
        Ok(())
    }

    async fn text(&mut self, text: &str, tx: &Sender<Event>) -> Result<()> {
        if text.is_empty() { return Ok(()); }
        self.content.push_str(text);
        self.emitted = true;
        if let Some(key) = self.credential.filter(|s| !s.is_empty()) {
            self.pending_text.push_str(&self.display.filter(text));
            let pending = &mut self.pending_text;
            if pending.contains(key) { return Err("model returned a credential".into()); }
            let keep = safe_prefix(pending, key);
            send_text(tx, &pending[..keep]).await?;
            pending.drain(..keep);
        } else { send_text(tx, &self.display.filter(text)).await?; }
        Ok(())
    }

    fn finish(self) -> Result<Value> {
        if self.truncated() { return Err("truncated model stream".into()); }
        let mut message = json!({"role":"assistant", "content":self.content});
        if self.cut { truncate_reply(&mut message); }
        if !self.calls.is_empty() {
            if self.api == Api::Chat && self.calls.keys().copied().ne(0..self.calls.len()) {
                return Err("missing streamed tool call".into());
            }
            message["tool_calls"] = Value::Array(self.calls.into_values().collect());
        }
        if self.api == Api::Chat && self.tools_advertised {
            validate_chat_reply(&mut message, self.credential)?;
        } else {
            validate_message(&message, self.credential)?;
        }
        Ok(message)
    }
}

fn append(target: &mut Value, fragment: Option<&Value>) -> Result<()> {
    let Some(fragment) = fragment.filter(|v| !v.is_null()) else { return Ok(()) };
    let fragment = fragment.as_str().ok_or("invalid tool fragment")?;
    if let Value::String(text) = target {
        text.push_str(fragment);
    } else { *target = Value::String(fragment.to_owned()); }
    Ok(())
}

/// Tool ids and names are sent whole, though some gateways repeat them on every
/// chunk and a few still split a name across chunks. Ignore only an exact repeat;
/// every other fragment concatenates, so `mcp__` followed by `mcp__echo` stays intact.
fn append_identity(target: &mut Value, fragment: Option<&Value>) -> Result<()> {
    let Some(fragment) = fragment.filter(|v| !v.is_null()) else { return Ok(()) };
    let fragment = fragment.as_str().ok_or("invalid tool fragment")?;
    let Value::String(text) = target else {
        *target = Value::String(fragment.to_owned());
        return Ok(());
    };
    if fragment.is_empty() || text == fragment { return Ok(()); }
    text.push_str(fragment);
    Ok(())
}

/// Whether a delta after the finish reason carries no output at all.
fn empty_delta(delta: Option<&Value>) -> bool {
    let Some(delta) = delta.filter(|v| !v.is_null()) else { return true; };
    let Some(fields) = delta.as_object() else { return false; };
    fields.iter().all(|(key, value)| match key.as_str() {
        "role" => value.is_null() || value == "assistant",
        "content" => value.is_null() || value.as_str().is_some_and(str::is_empty),
        "tool_calls" => value.is_null() || value.as_array().is_some_and(Vec::is_empty),
        _ => value.is_null(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn responses_retry_boundary_checks_all_calls() {
        let mut decoder = Decoder { api: Api::Responses, ..Default::default() };
        for (i, (id, name, args)) in [(" ", "read", "{}"), ("b", "", "{}"),
            ("c", "read", "[]"), ("d", "read", "{")].into_iter().enumerate() {
            decoder.calls.insert(i, json!({"id":id,"function":{"name":name,"arguments":args}}));
            assert!(!decoder.attempt_committed());
        }
        decoder.calls.get_mut(&3).unwrap()["function"]["arguments"] = json!("{}");
        assert!(decoder.attempt_committed());
        decoder.calls.clear();
        decoder.emitted = true;
        assert!(decoder.attempt_committed());
    }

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

    pub(super) fn server(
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
            socket.set_nodelay(true).unwrap();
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

    pub(super) fn event(delta: Value, finish: Value) -> String {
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
        assert!(
            matches!(rx.try_recv(), Ok(Event::Thought(thought)) if thought.elapsed>=Duration::from_millis(300))
        );
    }

    #[tokio::test]
    async fn hidden_reasoning_stream_reports_token_estimate_without_text() {
        let body = format!(
            "{}{}data: [DONE]\r\n\r\n",
            event(json!({"reasoning_content":"look into it"}), Value::Null),
            event(json!({"content":"answer"}), json!("stop"))
        );
        let (base, _request, handle) =
            server("200 OK", "text/event-stream", body.as_bytes(), true);
        let mut model = Model::new(&base, None, "test").unwrap();
        model.progress = Some(false);
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let message = model.complete(&[], &[], &tx).await.unwrap();
        assert_eq!(message, json!({"role":"assistant","content":"answer"}));
        let mut estimate = None;
        while let Ok(event) = rx.try_recv() {
            match event {
                Event::Thinking(text) => panic!("hidden thought text leaked: {text:?}"),
                Event::Thought(thought) => estimate = Some(thought),
                Event::Delta(text) => assert_eq!(text, "answer"),
                other => panic!("unexpected progress event: {other:?}"),
            }
        }
        assert_eq!(estimate.expect("hidden thought event").tokens, 3);
        handle.join().unwrap();
    }

    #[tokio::test]
    async fn chat_stream_ignores_null_optional_fields() {
        let body = [
            event(
                json!({"role":"assistant","content":null,"tool_calls":null}),
                Value::Null,
            ),
            event(
                json!({"role":null,"content":null,"tool_calls":null}),
                Value::Null,
            ),
            event(
                json!({"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"shell","arguments":""}}]}),
                Value::Null,
            ),
            event(
                json!({"tool_calls":[{"index":0,"id":null,"type":null,"function":{"name":null,"arguments":"{\"command\":\"echo ok\"}"}}]}),
                Value::Null,
            ),
            event(json!({}), json!("tool_calls")),
            "data: [DONE]\n\n".to_owned(),
        ]
        .concat();
        let (base, _request, handle) =
            server("200 OK", "text/event-stream", body.as_bytes(), false);
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let message = Model::new(&base, None, "test")
            .unwrap()
            .complete(&[], &[], &tx)
            .await
            .unwrap();
        assert_eq!(
            message,
            json!({"role":"assistant","content":"","tool_calls":[
                {"id":"call_1","type":"function","function":{"name":"shell","arguments":"{\"command\":\"echo ok\"}"}}
            ]})
        );
        handle.join().unwrap();
    }

    #[tokio::test]
    async fn chat_stream_ignores_repeated_tool_identity() {
        let body = [
            event(
                json!({"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"shell","arguments":""}}]}),
                Value::Null,
            ),
            event(
                json!({"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"shell","arguments":"{\"command\":"}}]}),
                Value::Null,
            ),
            event(
                json!({"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"shell","arguments":"\"echo ok\"}"}}]}),
                Value::Null,
            ),
            event(json!({}), json!("tool_calls")),
            "data: [DONE]\n\n".to_owned(),
        ]
        .concat();
        let (base, _request, handle) =
            server("200 OK", "text/event-stream", body.as_bytes(), false);
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let message = Model::new(&base, None, "test")
            .unwrap()
            .complete(&[], &[], &tx)
            .await
            .unwrap();
        assert_eq!(
            message,
            json!({"role":"assistant","content":"","tool_calls":[
                {"id":"call_1","type":"function","function":{"name":"shell","arguments":"{\"command\":\"echo ok\"}"}}
            ]})
        );
        handle.join().unwrap();
    }

    #[tokio::test]
    async fn chat_stream_concatenates_prefix_tool_identity() {
        let body = [
            event(
                json!({"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"mcp__","arguments":""}}]}),
                Value::Null,
            ),
            event(
                json!({"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"mcp__echo","arguments":"{\"command\":"}}]}),
                Value::Null,
            ),
            event(
                json!({"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"mcp__mcp__echo","arguments":"\"echo ok\"}"}}]}),
                Value::Null,
            ),
            event(json!({}), json!("tool_calls")),
            "data: [DONE]\n\n".to_owned(),
        ]
        .concat();
        let (base, _request, handle) =
            server("200 OK", "text/event-stream", body.as_bytes(), false);
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let message = Model::new(&base, None, "test")
            .unwrap()
            .complete(&[], &[], &tx)
            .await
            .unwrap();
        assert_eq!(
            message,
            json!({"role":"assistant","content":"","tool_calls":[
                {"id":"call_1","type":"function","function":{"name":"mcp__mcp__echo","arguments":"{\"command\":\"echo ok\"}"}}
            ]})
        );
        handle.join().unwrap();
    }

    #[tokio::test]
    async fn chat_stream_rejects_real_output_after_finish_usage() {
        for late in [
            json!({"content":"late"}),
            json!({"tool_calls":[{"index":0,"id":"call_late","type":"function","function":{"name":"shell","arguments":"{}"}}]}),
        ] {
            let body = [
                event(json!({"content":"ok"}), json!("stop")),
                format!(
                    "data: {}\r\n\r\n",
                    json!({"choices":[{"index":0,"delta":late,"finish_reason":null}],
                           "usage":{"prompt_tokens":4,"completion_tokens":1,"total_tokens":5}})
                ),
                "data: [DONE]\n\n".to_owned(),
            ]
            .concat();
            let (base, _request, handle) =
                server("200 OK", "text/event-stream", body.as_bytes(), false);
            let (tx, _rx) = tokio::sync::mpsc::channel(8);
            let error = Model::new(&base, None, "test")
                .unwrap()
                .complete(&[], &[], &tx)
                .await
                .unwrap_err();
            assert_eq!(error.to_string(), "model data after finish reason");
            handle.join().unwrap();
        }
    }

    #[tokio::test]
    async fn chat_stream_accepts_trailing_usage_after_finish() {
        let body = [
            event(json!({"content":"ok"}), Value::Null),
            event(json!({}), json!("stop")),
            format!(
                "data: {}\r\n\r\n",
                json!({"usage":{"prompt_tokens":10,"completion_tokens":3,"total_tokens":13}})
            ),
            format!(
                "data: {}\r\n\r\n",
                json!({"choices":[{"index":0,"delta":{},"finish_reason":null}],
                       "usage":{"prompt_tokens":11,"completion_tokens":4,"total_tokens":15}})
            ),
            format!(
                "data: {}\r\n\r\n",
                json!({"choices":[{"index":0,"delta":{"role":null,"content":null,"tool_calls":null},"finish_reason":null}],
                       "usage":{"prompt_tokens":12,"completion_tokens":5,"total_tokens":17}})
            ),
            "data: [DONE]\n\n".to_owned(),
        ]
        .concat();
        let (base, _request, handle) =
            server("200 OK", "text/event-stream", body.as_bytes(), false);
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let (message, usage) = Model::new(&base, None, "test")
            .unwrap()
            .complete_with_usage(&[], &[], &tx)
            .await
            .unwrap();
        assert_eq!(message, json!({"role":"assistant","content":"ok"}));
        assert_eq!(
            usage,
            Usage {
                prompt: 12,
                completion: 5,
                total: 17,
                ..Default::default()
            }
        );
        handle.join().unwrap();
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
        assert_eq!(rx.try_recv().unwrap(), Event::Delta("你".into()));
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
                "{\"choices\":[{\"finish_reason\":\"content_filter\",\"message\":{\"role\":\"assistant\",\"content\":\"partial\"}}]}",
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
    pub(super) fn server_sequence(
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

    #[test]
    fn credential_source51() {
        let mut model = Model::without_proxy("https://example.invalid", None, "fixture").unwrap();
        let _ambient = super::sigv4::set_ambient(|name| match name {
            "AWS_ACCESS_KEY_ID" => Some("fixture-id".into()),
            "AWS_SECRET_ACCESS_KEY" => Some("fixture-secret".into()),
            _ => None,
        });
        assert_eq!(model.credential_kind(), None);
        model.api = Api::Bedrock;
        assert_eq!(model.credential_kind(), Some("AWS SigV4"));
        model.key = Some("fixture-key".into());
        assert_eq!(model.credential_kind(), Some("API key"));
    }

    #[tokio::test]
    async fn contract51_usage_rejection_is_scoped_and_bounded() {
        for (message, count, success) in [("unsupported parameter: stream_options", 2, true),
            ("unknown parameter: stream_options", 2, false), ("invalid model", 1, false)] {
            let (base, requests, stop, handle) = lyon_effort_phrase_gateway(move |body| {
                if success && body.get("stream_options").is_none() {
                    ("200 OK", lyon_effort_phrase_chat_ok())
                } else {
                    ("400 Bad Request", json!({"error":{"message":message}}).to_string())
                }
            });
            let model = Model::configure(&base, None, "usage-fixture", true, Api::Chat).unwrap();
            let (tx, _rx) = tokio::sync::mpsc::channel(8);
            let result = model.complete_with_usage(&[json!({"role":"user","content":"test"})], &[], &tx).await;
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
            handle.join().unwrap();
            let mut seen: Vec<Value> = requests.try_iter().collect();
            assert_eq!(seen.len(), count);
            assert_eq!(seen[0].as_object_mut().unwrap().remove("stream_options"), Some(json!({"include_usage":true})));
            if count == 2 { assert_eq!(seen[0], seen[1]); }
            assert_eq!(result.is_ok(), success);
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
            let raw = request.recv().unwrap();
            let sent: Value = serde_json::from_str(raw.split_once("\r\n\r\n").unwrap().1).unwrap();
            assert_eq!(sent["stream_options"], json!({"include_usage":true}));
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
            let raw = request.recv().unwrap();
            let sent: Value = serde_json::from_str(raw.split_once("\r\n\r\n").unwrap().1).unwrap();
            assert_eq!(sent["stream_options"], json!({"include_usage":true}));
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
    async fn effort_downgrade_and_responses_404_fallback_decode_non_streaming_chat_json() {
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
            ("400 Bad Request", json!({"error":{"message":"Invalid value 'xhigh' for reasoning.effort."}}).to_string()),
            (
                "404 Not Found",
                "{\"error\":\"no responses route\"}".to_owned(),
            ),
            ("400 Bad Request", json!({"error":{"message":"reasoning_effort 'xhigh' is not supported. Allowed values: 'low', 'medium'."}}).to_string()),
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
                req_tx.send((head_text, serde_json::from_slice::<Value>(&req_body).unwrap())).unwrap();
                let _ = write!(
                    socket,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        let mut model = Model::configure(
            &format!("{base}/v1"),
            None,
            "test-model",
            true,
            Api::Responses,
        )
        .unwrap();
        model.effort = crate::Effort::XHigh;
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
        for (path, pointer, level) in [
            ("responses", "/reasoning/effort", "xhigh"),
            ("responses", "/reasoning/effort", "high"),
            ("chat/completions", "/reasoning_effort", "xhigh"),
            ("chat/completions", "/reasoning_effort", "medium"),
        ] {
            let (head, body) = requests.recv().unwrap();
            assert!(head.starts_with(&format!("POST /v1/{path} ")), "{head}");
            assert_eq!(body.pointer(pointer), Some(&json!(level)));
        }
        let endpoint = format!("{base}/v1");
        assert_eq!(detect_effort_spec(Api::Responses, "test-model", Some(&endpoint), &model.account_scope()).source, "fallback");
        assert_eq!(detect_effort_spec(Api::Chat, "test-model", Some(&endpoint), &model.account_scope()).source, "learned");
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

    #[tokio::test]
    async fn fs_p2_g3_c03_3_retry_counts_against_shared_request_budget() {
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
        let mut model = Model::without_proxy(&base, None, "test").unwrap();
        let budget = crate::scheduler::Budget::new(
            crate::scheduler::Policy { requests: 2, ..crate::scheduler::Policy::default() },
        );
        model.budget = Some(budget.clone());
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let message = model.complete(&[], &[], &tx).await.unwrap();
        assert_eq!(message, json!({"role":"assistant","content":"recovered"}));
        assert_eq!(count.load(Ordering::SeqCst), 2, "a 503 retry is a second HTTP send");
        for _ in 0..2 {
            assert!(
                requests
                    .recv()
                    .unwrap()
                    .starts_with("POST /v1/chat/completions")
            );
        }
        let spend = budget.1.lock().unwrap();
        assert_eq!(
            spend.requests, 2,
            "REFERENCE.md:217 counts HTTP attempts including retries"
        );
        assert_eq!(spend.in_flight, 0, "a settled attempt leaves no in-flight hold");
        drop(spend);
        assert!(matches!(rx.try_recv(), Ok(Event::Retry { attempt: 1, .. })));
        assert!(matches!(rx.try_recv(), Ok(Event::Delta(_))));
        handle.join().unwrap();
    }

    #[tokio::test]
    async fn fs_p2_g3_c03_3_request_limit_blocks_the_retry_before_send() {
        let (base, requests, count, handle) = server_sequence(vec![(
            "503 Service Unavailable",
            br#"{"error":{"message":"overloaded"}}"#.to_vec(),
        )]);
        let mut model = Model::without_proxy(&base, None, "test").unwrap();
        let budget = crate::scheduler::Budget::new(
            crate::scheduler::Policy { requests: 1, ..crate::scheduler::Policy::default() },
        );
        model.budget = Some(budget.clone());
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        let error = model.complete(&[], &[], &tx).await.unwrap_err().to_string();
        assert!(error.contains("request_limit"), "{error}");
        assert_eq!(count.load(Ordering::SeqCst), 1, "no second HTTP send past requests=1");
        assert!(
            requests
                .recv()
                .unwrap()
                .starts_with("POST /v1/chat/completions")
        );
        let spend = budget.1.lock().unwrap();
        assert_eq!(spend.requests, 1);
        assert_eq!(spend.in_flight, 0);
        drop(spend);
        handle.join().unwrap();
    }

    #[tokio::test]
    async fn lyon_presend_budget_25_invalid_header_does_not_spend_request_budget() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let mut model = Model::without_proxy(
            &base,
            Some("synthetic\ninvalid-key".into()),
            "test",
        )
        .unwrap();
        let budget = crate::scheduler::Budget::new(
            crate::scheduler::Policy { requests: 1, ..crate::scheduler::Policy::default() },
        );
        model.budget = Some(budget.clone());
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        let error = model.complete(&[], &[], &tx).await.unwrap_err().to_string();
        assert_eq!(error, REQUEST_FAILED);
        assert!(
            listener.accept().is_err(),
            "invalid header must fail before any TCP connection"
        );
        let spend = budget.1.lock().unwrap();
        assert_eq!(
            spend.requests, 0,
            "header preparation before send must not spend a request"
        );
        assert_eq!(spend.in_flight, 0);
    }

    fn lyon_effort_phrase_gateway(
        reply: impl Fn(&Value) -> (&'static str, String) + Send + 'static,
    ) -> (
        String,
        mpsc::Receiver<Value>,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
        std::thread::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let (tx, rx) = mpsc::channel();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_thread = stop.clone();
        let handle = std::thread::spawn(move || {
            while !stop_thread.load(std::sync::atomic::Ordering::SeqCst) {
                let (mut socket, _) = match listener.accept() {
                    Ok(accepted) => accepted,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                    Err(error) => panic!("accept failed: {error}"),
                };
                socket.set_nonblocking(false).unwrap();
                socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    socket.read_exact(&mut byte).unwrap();
                    head.push(byte[0]);
                }
                let head_text = String::from_utf8(head).unwrap();
                let content_len = head_text
                    .lines()
                    .find_map(|line| {
                        let (key, value) = line.split_once(':')?;
                        key.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())?
                    })
                    .unwrap_or(0);
                let mut body = vec![0u8; content_len];
                socket.read_exact(&mut body).unwrap();
                let value: Value = serde_json::from_slice(&body).unwrap();
                let (status, response) = reply(&value);
                tx.send(value).unwrap();
                write!(
                    socket,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
                    response.len()
                )
                .unwrap();
                let _ = socket.flush();
            }
        });
        (base, rx, stop, handle)
    }

    fn lyon_effort_phrase_chat_ok() -> String {
        json!({
            "choices": [{
                "finish_reason": "stop",
                "message": {"role": "assistant", "content": "effort recovered"}
            }],
            "usage": {"prompt_tokens": 5, "completion_tokens": 3, "total_tokens": 8}
        })
        .to_string()
    }

    #[test]
    fn lyon_effort_phrase_not_supported_parameter_is_learned_for_chat_only() {
        let origin = "http://lyon-effort-phrase-unit.invalid";
        let model = "lyon-custom-phrase-model";
        let learned = capabilities::learn_effort_from_400(
            Api::Chat,
            origin,
            model,
            "reasoning_effort is a not-supported parameter",
        )
        .expect("a rejected effort parameter must be learned");
        assert_eq!(learned.mode, EffortMode::Unsupported);
        assert_eq!(learned.source, "learned");
        assert_eq!(detect_effort_spec(Api::Chat, model, Some(origin), "").source, "fallback");
        capabilities::record_learned_effort(Api::Chat, origin, model, "", learned);
        let chat = detect_effort_spec(Api::Chat, model, Some(origin), "");
        assert_eq!(chat.mode, EffortMode::Unsupported);
        assert_eq!(chat.source, "learned");
        assert_ne!(
            detect_effort_spec(Api::Responses, model, Some(origin), "").source,
            "learned",
            "learning stays scoped to the protocol that rejected it"
        );
        let case_origin = "http://lyon-effort-phrase-case.invalid";
        let case_learned = capabilities::learn_effort_from_400(
            Api::Chat,
            case_origin,
            model,
            "Reasoning_Effort is a Not-Supported Parameter.",
        )
        .expect("the phrase is matched case-insensitively");
        assert_eq!(case_learned.mode, EffortMode::Unsupported);
    }

    #[tokio::test]
    async fn lyon_effort_phrase_xhigh_and_max_retry_once_without_effort_field() {
        for (requested, wire) in [
            (crate::Effort::XHigh, "xhigh"),
            (crate::Effort::Max, "max"),
        ] {
            let ok = lyon_effort_phrase_chat_ok();
            let (base, requests, stop, handle) = lyon_effort_phrase_gateway(move |body| {
                if body.get("reasoning_effort").is_some() {
                    (
                        "400 Bad Request",
                        json!({"error": {"message": "reasoning_effort is a not-supported parameter"}})
                            .to_string(),
                    )
                } else {
                    ("200 OK", ok.clone())
                }
            });
            let mut model = Model::configure(
                &base,
                None,
                "lyon-custom-phrase-model",
                true,
                Api::Chat,
            )
            .unwrap();
            model.effort = requested;
            let (tx, _rx) = tokio::sync::mpsc::channel(8);
            let result = model
                .complete_with_usage(
                    &[json!({"role": "user", "content": "hi"})],
                    &[],
                    &tx,
                )
                .await;
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
            handle.join().unwrap();
            let seen: Vec<Value> = requests.try_iter().collect();
            assert_eq!(seen.len(), 2, "{wire}: expected exactly one retry, saw {seen:?}");
            assert_eq!(seen[0].get("reasoning_effort"), Some(&json!(wire)), "{wire}");
            assert!(
                seen[1].get("reasoning_effort").is_none(),
                "{wire}: retry still carried an effort field: {}",
                seen[1]
            );
            let (message, _) = result.unwrap_or_else(|error| panic!("{wire}: {error}"));
            assert_eq!(message["content"], "effort recovered", "{wire}");
        }
    }

    #[test]
    fn lyon_effort_phrase_rejected_value_does_not_learn_or_poison_cache() {
        let origin = "http://lyon-effort-phrase-negative.invalid";
        let model = "lyon-custom-negative-model";
        for text in [
            "reasoning_effort 'xhigh' is a not-supported parameter",
            "value 'xhigh' for reasoning_effort is a not-supported value",
        ] {
            assert!(
                capabilities::learn_effort_from_400(Api::Chat, origin, model, text).is_none(),
                "{text}"
            );
            let spec = detect_effort_spec(Api::Chat, model, Some(origin), "");
            assert_ne!(spec.source, "learned", "{text}");
            assert_ne!(spec.mode, EffortMode::Unsupported, "{text}");
            assert_eq!(spec.openai_wire(crate::Effort::High), Some("high"), "{text}");
        }
    }

    #[tokio::test]
    async fn lyon_effort_phrase_rejected_value_keeps_later_turns_sending_effort() {
        let ok = lyon_effort_phrase_chat_ok();
        let (base, requests, stop, handle) = lyon_effort_phrase_gateway(move |body| {
            if body.get("reasoning_effort") == Some(&json!("xhigh")) {
                (
                    "400 Bad Request",
                    json!({"error": {"message": "value 'xhigh' for reasoning_effort is a not-supported value"}})
                        .to_string(),
                )
            } else {
                ("200 OK", ok.clone())
            }
        });
        let model_name = "lyon-custom-negative-loop-model";
        let mut model = Model::configure(&base, None, model_name, true, Api::Chat).unwrap();
        model.effort = crate::Effort::XHigh;
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let first = model
            .complete_with_usage(
                &[json!({"role": "user", "content": "first"})],
                &[],
                &tx,
            )
            .await;
        model.effort = crate::Effort::High;
        let second = model
            .complete_with_usage(
                &[json!({"role": "user", "content": "second"})],
                &[],
                &tx,
            )
            .await;
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        handle.join().unwrap();
        let seen: Vec<Value> = requests.try_iter().collect();
        assert_eq!(seen.len(), 3, "expected xhigh, high, high; saw {seen:?}");
        assert_eq!(seen[0].get("reasoning_effort"), Some(&json!("xhigh")));
        assert_eq!(seen[1].get("reasoning_effort"), Some(&json!("high")));
        assert_eq!(
            seen[2].get("reasoning_effort"),
            Some(&json!("high")),
            "a rejected value must not disable effort on later turns"
        );
        let origin = base.strip_suffix("/v1").unwrap();
        assert_ne!(
            detect_effort_spec(Api::Chat, model_name, Some(origin), &model.account_scope()).source,
            "learned"
        );
        assert_eq!(first.unwrap().0["content"], "effort recovered");
        assert_eq!(second.unwrap().0["content"], "effort recovered");
    }

    #[tokio::test]
    async fn lyon_effort_phrase_low_medium_high_control_still_succeeds() {
        for (requested, wire) in [
            (crate::Effort::Low, "low"),
            (crate::Effort::Medium, "medium"),
            (crate::Effort::High, "high"),
        ] {
            let ok = lyon_effort_phrase_chat_ok();
            let (base, requests, stop, handle) = lyon_effort_phrase_gateway(move |body| {
                if body.get("reasoning_effort").is_some() {
                    (
                        "400 Bad Request",
                        json!({"error": {"message": "reasoning_effort is a not-supported parameter"}})
                            .to_string(),
                    )
                } else {
                    ("200 OK", ok.clone())
                }
            });
            let mut model = Model::configure(
                &base,
                None,
                "lyon-custom-phrase-model",
                true,
                Api::Chat,
            )
            .unwrap();
            model.effort = requested;
            let (tx, _rx) = tokio::sync::mpsc::channel(8);
            let result = model
                .complete_with_usage(
                    &[json!({"role": "user", "content": "hi"})],
                    &[],
                    &tx,
                )
                .await;
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
            handle.join().unwrap();
            let seen: Vec<Value> = requests.try_iter().collect();
            assert_eq!(seen.len(), 2, "{wire}: expected exactly one retry, saw {seen:?}");
            assert_eq!(seen[0].get("reasoning_effort"), Some(&json!(wire)), "{wire}");
            assert!(
                seen[1].get("reasoning_effort").is_none(),
                "{wire}: retry still carried an effort field: {}",
                seen[1]
            );
            let (message, _) = result.unwrap_or_else(|error| panic!("{wire}: {error}"));
            assert_eq!(message["content"], "effort recovered", "{wire}");
        }
    }

    #[test]
    fn lyon_effort_phrase_25_exact_value_message_is_not_learned_or_cached() {
        let origin = "http://lyon-effort-phrase-25-value.invalid";
        let model = "lyon-custom-phrase-25-model";
        let text = "value 'xhigh' for reasoning_effort is a not-supported parameter value";
        assert!(
            capabilities::learn_effort_from_400(Api::Chat, origin, model, text).is_none(),
            "an exact value rejection must not be learned as a rejected parameter"
        );
        let spec = detect_effort_spec(Api::Chat, model, Some(origin), "");
        assert_ne!(spec.source, "learned", "{text}");
        assert_ne!(spec.mode, EffortMode::Unsupported, "{text}");
        assert_eq!(spec.openai_wire(crate::Effort::High), Some("high"), "{text}");
    }

    #[tokio::test]
    async fn lyon_effort_phrase_25_exact_value_rejection_keeps_next_turn_high() {
        let ok = lyon_effort_phrase_chat_ok();
        let (base, requests, stop, handle) = lyon_effort_phrase_gateway(move |body| {
            if body.get("reasoning_effort") == Some(&json!("xhigh")) {
                (
                    "400 Bad Request",
                    json!({"error": {"message": "value 'xhigh' for reasoning_effort is a not-supported parameter value"}})
                        .to_string(),
                )
            } else {
                ("200 OK", ok.clone())
            }
        });
        let model_name = "lyon-custom-phrase-25-loop-model";
        let mut model = Model::configure(&base, None, model_name, true, Api::Chat).unwrap();
        model.effort = crate::Effort::XHigh;
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let first = model
            .complete_with_usage(
                &[json!({"role": "user", "content": "first"})],
                &[],
                &tx,
            )
            .await;
        model.effort = crate::Effort::High;
        let second = model
            .complete_with_usage(
                &[json!({"role": "user", "content": "second"})],
                &[],
                &tx,
            )
            .await;
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        handle.join().unwrap();
        let seen: Vec<Value> = requests.try_iter().collect();
        assert_eq!(seen.len(), 3, "expected xhigh, high, high; saw {seen:?}");
        assert_eq!(seen[0].get("reasoning_effort"), Some(&json!("xhigh")));
        assert_eq!(seen[1].get("reasoning_effort"), Some(&json!("high")));
        assert_eq!(
            seen[2].get("reasoning_effort"),
            Some(&json!("high")),
            "an exact value rejection must not disable effort on later turns"
        );
        let origin = base.strip_suffix("/v1").unwrap();
        let spec = detect_effort_spec(Api::Chat, model_name, Some(origin), &model.account_scope());
        assert_ne!(spec.source, "learned");
        assert_ne!(spec.mode, EffortMode::Unsupported);
        assert_eq!(first.unwrap().0["content"], "effort recovered");
        assert_eq!(second.unwrap().0["content"], "effort recovered");
    }

    #[tokio::test]
    async fn lyon_effort_phrase_25_real_field_rejection_retries_once_without_field() {
        for (requested, wire) in [
            (crate::Effort::XHigh, "xhigh"),
            (crate::Effort::Max, "max"),
        ] {
            let ok = lyon_effort_phrase_chat_ok();
            let (base, requests, stop, handle) = lyon_effort_phrase_gateway(move |body| {
                if body.get("reasoning_effort").is_some() {
                    (
                        "400 Bad Request",
                        json!({"error": {"message": "reasoning_effort is a not-supported parameter"}})
                            .to_string(),
                    )
                } else {
                    ("200 OK", ok.clone())
                }
            });
            let model_name = format!("lyon-custom-phrase-25-field-{wire}-model");
            let mut model =
                Model::configure(&base, None, &model_name, true, Api::Chat).unwrap();
            model.effort = requested;
            let (tx, _rx) = tokio::sync::mpsc::channel(8);
            let result = model
                .complete_with_usage(
                    &[json!({"role": "user", "content": "hi"})],
                    &[],
                    &tx,
                )
                .await;
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
            handle.join().unwrap();
            let seen: Vec<Value> = requests.try_iter().collect();
            assert_eq!(seen.len(), 2, "{wire}: expected exactly one retry, saw {seen:?}");
            assert_eq!(seen[0].get("reasoning_effort"), Some(&json!(wire)), "{wire}");
            assert!(
                seen[1].get("reasoning_effort").is_none(),
                "{wire}: retry still carried an effort field: {}",
                seen[1]
            );
            let (message, _) = result.unwrap_or_else(|error| panic!("{wire}: {error}"));
            assert_eq!(message["content"], "effort recovered", "{wire}");
        }
    }
}

#[cfg(test)]
mod quota_cases {
    use super::*;

    #[test]
    fn verified_window_survives_redaction_and_truncation() {
        for status in [429, 503] {
            for (message, hard) in [
                ("The upstream account rejected requests for the verified quota window", false),
                ("Your quota is exhausted for the verified quota window", true),
                ("subscription disabled", true),
            ] {
                for prefix in [String::new(), "x ".repeat(240)] {
                    let body = json!({"error":{"message":format!("{prefix}{message}"),"code":"upstream_account_restricted"}});
                    let err = HttpError::parse(status, None, body.to_string().as_bytes());
                    assert_eq!(err.quota_restricted(), hard);
                    assert_eq!(err.transient(), !hard);
                    for key in [None, Some("verified")] {
                        let text = err.text(key, &wire::Secrets::new(key));
                        if let Some(key) = key { assert!(!text.contains(key)); }
                        assert_eq!(switchable(&text), Some(if hard { Switch::Quota } else { Switch::Unavailable }), "{text}");
                        if !hard { assert!(!text.contains("/models")); }
                    }
                }
            }
            let raw = br#"{"retryable":false,"error":{"retryable":true}}"#;
            assert!(!HttpError::parse(status, None, raw).transient());
        }
    }

    #[test]
    fn temporary_capacity_and_billing_have_distinct_fallback_reasons() {
        for status in [429, 503] {
            for message in ["per minute quota exhausted", "quota remaining: 0 per second", "并发配额已用尽", "每分钟额度不足", "too many requests"] {
                let raw = json!({"error":{"message":message}}).to_string();
                let err = HttpError::parse(status, None, raw.as_bytes());
                assert!(err.transient(), "{message}");
                assert_eq!(switchable(&format!("model HTTP {status}: {message}")), Some(Switch::Unavailable));
            }
            for message in ["insufficient_quota", "quota_pool_exhausted", "余额不足", "本周配额已用尽"] {
                let raw = json!({"error":{"message":message}}).to_string();
                assert!(!HttpError::parse(status, None, raw.as_bytes()).transient());
                assert_eq!(switchable(&format!("model HTTP {status}: {message}")), Some(Switch::Quota));
            }
            let raw = br#"{"error":{"code":"rate_limit_exceeded","retryable":false}}"#;
            assert!(!HttpError::parse(status, None, raw).transient());
        }
        assert_eq!(switchable("model HTTP 401: insufficient_quota"), None);
    }
}

#[test]
fn chat_refusal54() {
    let example = |id: &str, args: &str| json!({"role":"assistant","tool_calls":[
        {"id":id,"type":"function","function":{"name":"write_file","arguments":args}}
    ]});
    for (id, args, expected) in [("", "{}", "lyon_missing_tool_id"), ("x", "{broken", "lyon_invalid_arguments"), ("x", "[]", "lyon_invalid_arguments")] {
        let mut m = example(id, args);
        validate_chat_reply(&mut m, None).unwrap();
        assert_eq!(m["tool_calls"][0]["function"]["name"], expected);
        assert!(!m.to_string().contains("write_file"));
    }
    for args in ["{secret54", r#"{"k":"secret\u0035\u0034"}"#] {
        assert!(validate_chat_reply(&mut example("", args), Some("secret54")).is_err());
    }
}

#[cfg(test)]
mod w4_02_failure_tests {
    use super::*;
    use super::tests::{event, server, server_sequence};
    use std::sync::atomic::Ordering;
    use std::sync::Arc;

    #[test]
    fn model03_retry_jitter_is_injectable_bounded_and_never_shortens_wait() {
        let base = Duration::from_millis(800);
        let cap = Duration::from_millis(100);
        let mut saw_spread = false;
        for sample in 0..64u64 {
            let wait = jittered(base, sample, cap);
            assert!(wait >= base && wait <= base + cap, "{wait:?}");
            saw_spread |= wait > base;
        }
        assert!(saw_spread && jittered(Duration::ZERO, 9, cap) == Duration::ZERO);
    }

    #[test]
    fn model10_account_scope_probe_and_vision_ids_isolate_credentials() {
        let base = "http://127.0.0.1:12345/v1";
        let a = Model::without_proxy(base, Some("secret-alpha".into()), "same-model").unwrap();
        let b = Model::without_proxy(base, Some("secret-beta".into()), "same-model").unwrap();
        let anon = Model::without_proxy(base, None, "same-model").unwrap();
        assert_ne!(a.account_scope(), b.account_scope());
        assert_ne!(a.account_scope(), anon.account_scope());
        let probe_a = probe_id("", &a.name, a.url.as_str(), a.api, &a.account_scope());
        let probe_b = probe_id("", &b.name, b.url.as_str(), b.api, &b.account_scope());
        for id in [a.account_scope(), a.vision_id(), probe_a.clone(), a.diagnostic_name(), a.diagnostic_profile()] {
            assert!(!id.contains("secret-alpha") && !id.contains("secret-beta"), "credential leaked in diagnostic: {id}");
        }
        assert_ne!(a.vision_id(), b.vision_id());
        assert_ne!(probe_a, probe_b);
        let switched = a.reconfigure(Api::Responses, a.options.clone()).unwrap();
        assert_ne!(switched.vision_id(), a.vision_id(), "protocol switch must not inherit another capability bucket");
        let restored = switched.reconfigure(a.api, a.options.clone()).unwrap();
        assert_eq!(restored.vision_id(), a.vision_id(), "restoring the same configuration restores its isolated bucket");
    }

    #[test]
    fn model06_non_retryable_failure_cannot_switch_from_text_alone() {
        let failure: Box<dyn std::error::Error + Send + Sync> =
            FinalFailure { text: "model HTTP 503: try another".into(), retryable: false }.into();
        assert!(switchable_error(&*failure).is_none(), "typed refusal suppresses fallback");
        let quota: Box<dyn std::error::Error + Send + Sync> =
            FinalFailure { text: "model HTTP 429: quota exhausted".into(), retryable: true }.into();
        assert!(switchable_error(&*quota).is_some());
        for text in ["model HTTP 400: unsupported reasoning_effort", "model HTTP 422: unknown stream_options"] {
            let refusal: Box<dyn std::error::Error + Send + Sync> =
                FinalFailure { text: text.into(), retryable: false }.into();
            assert!(switchable_error(&*refusal).is_none(), "{text} must not fall back");
        }
    }

    #[tokio::test]
    async fn model06_typed_refusal_blocks_protocol_downgrade_and_usage_adaptation() {
        let refused = br#"{"error":{"message":"refused","retryable":false}}"#.to_vec();
        let (base, requests, count, handle) = server_sequence(vec![("404 Not Found", refused)]);
        let responses = Model::configure(&base, None, "protocol", true, Api::Responses).unwrap();
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        let error = responses.complete(&[], &[], &tx).await.unwrap_err().to_string();
        handle.join().unwrap();
        assert!(error.contains("refused"), "original refusal survives: {error}");
        assert_eq!(count.load(Ordering::SeqCst), 1, "404 refusal must not downgrade protocol");
        assert!(requests.try_recv().unwrap().starts_with("POST /v1/responses"));

        let (base, requests, count, handle) = server_sequence(vec![
            ("400 Bad Request", br#"{"error":{"message":"unknown parameter stream_options","retryable":false}}"#.to_vec()),
        ]);
        let chat = Model::new(&base, None, "usage").unwrap();
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        let error = chat.complete(&[], &[], &tx).await.unwrap_err().to_string();
        handle.join().unwrap();
        assert!(error.contains("unknown parameter"), "original refusal survives: {error}");
        assert_eq!(count.load(Ordering::SeqCst), 1, "usage-option adaptation must not bypass retryable:false");
        assert!(requests.try_recv().unwrap().starts_with("POST /v1/chat/completions"));
    }

    #[tokio::test]
    async fn model06_typed_refusal_is_non_retryable_and_feeds_account_gate() {
        for (status, body) in [
            ("404 Not Found", r#"{"error":{"message":"missing","retryable":false}}"#),
            ("400 Bad Request", r#"{"error":{"message":"unsupported stream_options","retryable":false}}"#),
            ("401 Unauthorized", r#"{"error":{"message":"bad key","retryable":false}}"#),
            ("429 Too Many Requests", r#"{"error":{"message":"quota","type":"insufficient_quota","retryable":false}}"#),
            ("503 Service Unavailable", r#"{"error":{"message":"down","retryable":false}}"#),
        ] {
            let (base, _requests, _count, handle) = server_sequence(vec![(status, body.as_bytes().to_vec())]);
            let mut model = Model::new(&base, None, "refused").unwrap();
            let gate = crate::scheduler::Gate::new(crate::scheduler::Policy::default());
            model.provider = Some(gate.clone());
            let (tx, _rx) = tokio::sync::mpsc::channel(16);
            let error = model.complete(&[], &[], &tx).await.unwrap_err();
            handle.join().unwrap();
            assert_eq!(switchable_error(&*error), None, "{status} refusal must not fall back");
            let failure = error.downcast_ref::<FinalFailure>().expect("typed final failure");
            assert!(!failure.retryable, "{status} refusal stays non-retryable");
            assert!(tokio::time::timeout(Duration::from_millis(20), gate.acquire_paced()).await.is_err(), "{status} must throttle its account gate");
        }
    }

    #[tokio::test]
    async fn model06_failed_remote_stream_feeds_gate_and_settles_reported_usage() {
        let body = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"}}],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2,\"total_tokens\":5}}\n\n",
            "event: error\ndata: {\"error\":{\"message\":\"upstream broke\"}}\n\n"
        );
        let (base, _requests, _count, handle) = server_sequence(vec![("200 OK", body.as_bytes().to_vec())]);
        let mut model = Model::new(&base, None, "stream-failure").unwrap();
        let gate = crate::scheduler::Gate::new(crate::scheduler::Policy::default());
        model.provider = Some(gate.clone());
        let states = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = states.clone();
        let budget = crate::scheduler::Budget(
            crate::scheduler::Policy::default(),
            Arc::new(std::sync::Mutex::new(crate::scheduler::Spend {
                persist: Some(Arc::new(move |requests, tokens, in_flight, state| {
                    recorded.lock().unwrap().push((requests, tokens, in_flight, state));
                    Ok(())
                })),
                ..crate::scheduler::Spend::default()
            })),
            Arc::default(),
            None,
        );
        model.budget = Some(budget.clone());
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        let error = model.complete(&[], &[], &tx).await.unwrap_err().to_string();
        handle.join().unwrap();
        assert!(error.contains("upstream broke"), "{error}");
        {
            let spend = budget.1.lock().unwrap();
            assert_eq!((spend.requests, spend.tokens, spend.in_flight), (1, 5, 0));
        }
        assert_eq!(states.lock().unwrap().last().unwrap(), &(1, 5, 0, "settled"));
        assert!(tokio::time::timeout(Duration::from_millis(20), gate.acquire_paced()).await.is_err(), "failed stream throttles the gate");
    }

    #[tokio::test]
    async fn model06_error_replies_settle_reported_usage() {
        let cases: [(&'static [u8], Api, &'static str, u64); 2] = [
            (
                br#"{"error":{"message":"denied"},"usage":{"prompt_tokens":4,"completion_tokens":1,"total_tokens":5}}"#,
                Api::Chat,
                "model returned an error",
                5,
            ),
            (
                br#"{"status":"failed","error":{"message":"denied"},"usage":{"input_tokens":4,"output_tokens":1,"total_tokens":5}}"#,
                Api::Responses,
                "incomplete or rejected",
                5,
            ),
        ];
        for (body, api, expected, tokens) in cases {
            let (base, _requests, handle) = server("200 OK", "application/json", body, false);
            let mut model = Model::configure(&base, None, "error-usage", false, api).unwrap();
            let states = Arc::new(std::sync::Mutex::new(Vec::new()));
            let recorded = states.clone();
            let budget = crate::scheduler::Budget(
                crate::scheduler::Policy::default(),
                Arc::new(std::sync::Mutex::new(crate::scheduler::Spend {
                    persist: Some(Arc::new(move |requests, tokens, in_flight, state| {
                        recorded.lock().unwrap().push((requests, tokens, in_flight, state));
                        Ok(())
                    })),
                    ..crate::scheduler::Spend::default()
                })),
                Arc::default(),
                None,
            );
            model.budget = Some(budget.clone());
            let (tx, _rx) = tokio::sync::mpsc::channel(16);
            let error = model.complete(&[], &[], &tx).await.unwrap_err().to_string();
            handle.join().unwrap();
            assert!(error.contains(expected), "{error}");
            let spend = budget.1.lock().unwrap();
            assert_eq!((spend.requests, spend.tokens, spend.in_flight), (1, tokens, 0));
            assert_eq!(states.lock().unwrap().last().unwrap().3, "settled");
        }
    }

    #[tokio::test]
    async fn model06_first_delta_failure_settles_reported_usage() {
        let truncated = b"data: {\"choices\":[{\"index\":0,\"delta\":{},\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":1,\"total_tokens\":4}}]}\n\n".to_vec();
        let ok = format!("{}data: [DONE]\r\n\r\n", event(json!({"content":"ok"}), json!("stop"))).into_bytes();
        let (base, _requests, _count, handle) = server_sequence(vec![("200 OK", truncated), ("200 OK", ok)]);
        let mut model = Model::configure(&base, None, "first-delta-usage", false, Api::Chat).unwrap();
        let states = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = states.clone();
        let budget = crate::scheduler::Budget(
            crate::scheduler::Policy::default(),
            Arc::new(std::sync::Mutex::new(crate::scheduler::Spend {
                persist: Some(Arc::new(move |requests, tokens, in_flight, state| {
                    recorded.lock().unwrap().push((requests, tokens, in_flight, state));
                    Ok(())
                })),
                ..crate::scheduler::Spend::default()
            })),
            Arc::default(),
            None,
        );
        model.budget = Some(budget.clone());
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        let reply = model.complete(&[], &[], &tx).await.unwrap();
        handle.join().unwrap();
        assert_eq!(reply, json!({"role":"assistant","content":"ok"}));
        let spend = budget.1.lock().unwrap();
        assert_eq!((spend.requests, spend.tokens, spend.in_flight), (2, 4, 0));
        assert_eq!(states.lock().unwrap().last().unwrap().3, "settled");
    }

    /// A native stream that fails after it already reported usage settles those tokens: an
    /// interruption and a terminal stream error are final, so refunding them would
    /// undercount the provider's billing.
    #[tokio::test]
    async fn model06_native_stream_faults_after_output_settle_observed_usage() {
        let prefix = concat!(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"role\":\"assistant\",\"usage\":{\"input_tokens\":10,\"output_tokens\":1}}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"partial\"}}\n\n",
        );
        let error_event = "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"upstream broke\"}}\n\n";
        let cases: [(&'static str, String, &'static str); 2] = [
            ("cut", prefix.to_owned(), "model response interrupted"),
            ("200 OK", format!("{prefix}{error_event}"), "upstream broke"),
        ];
        for (status, body, expected) in cases {
            let (base, _requests, _count, handle) =
                server_sequence(vec![(status, body.into_bytes())]);
            let mut model = Model::configure_with(
                &base,
                Some("sk-ant-fixture".to_owned()),
                "claude-sonnet-4-5",
                true,
                Api::Anthropic,
                Options::default(),
            )
            .unwrap();
            let states = Arc::new(std::sync::Mutex::new(Vec::new()));
            let recorded = states.clone();
            let budget = crate::scheduler::Budget(
                crate::scheduler::Policy::default(),
                Arc::new(std::sync::Mutex::new(crate::scheduler::Spend {
                    persist: Some(Arc::new(move |requests, tokens, in_flight, state| {
                        recorded.lock().unwrap().push((requests, tokens, in_flight, state));
                        Ok(())
                    })),
                    ..crate::scheduler::Spend::default()
                })),
                Arc::default(),
                None,
            );
            model.budget = Some(budget.clone());
            let (tx, _rx) = tokio::sync::mpsc::channel(16);
            let history = [json!({"role":"user","content":"hi"})];
            let error = model.complete(&history, &[], &tx).await.unwrap_err();
            handle.join().unwrap();
            assert!(error.to_string().contains(expected), "{error}");
            assert!(
                error
                    .downcast_ref::<StreamFailure>()
                    .is_some_and(|failure| failure.remote && failure.usage.total() == 11),
                "{status}: {error}"
            );
            let spend = budget.1.lock().unwrap();
            assert_eq!((spend.requests, spend.tokens, spend.in_flight), (1, 11, 0), "{status}");
            assert_eq!(states.lock().unwrap().last().unwrap().3, "settled");
        }
    }

    /// A native stream whose `message_start` reported usage and that then failed before
    /// any output delta settles those tokens too: the error is final, so refunding them
    /// would undercount the provider's billing.
    #[tokio::test]
    async fn model06_native_stream_faults_before_output_settle_observed_usage() {
        let body = concat!(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"role\":\"assistant\",\"usage\":{\"input_tokens\":12,\"output_tokens\":3}}}\n\n",
            "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"upstream broke\"}}\n\n",
        );
        let (base, _requests, count, handle) = server_sequence(vec![("200 OK", body.as_bytes().to_vec())]);
        let mut model = Model::configure_with(
            &base,
            Some("sk-ant-fixture".to_owned()),
            "claude-sonnet-4-5",
            true,
            Api::Anthropic,
            Options::default(),
        )
        .unwrap();
        let states = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = states.clone();
        let budget = crate::scheduler::Budget(
            crate::scheduler::Policy::default(),
            Arc::new(std::sync::Mutex::new(crate::scheduler::Spend {
                persist: Some(Arc::new(move |requests, tokens, in_flight, state| {
                    recorded.lock().unwrap().push((requests, tokens, in_flight, state));
                    Ok(())
                })),
                ..crate::scheduler::Spend::default()
            })),
            Arc::default(),
            None,
        );
        model.budget = Some(budget.clone());
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        let history = [json!({"role":"user","content":"hi"})];
        let error = model.complete(&history, &[], &tx).await.unwrap_err();
        handle.join().unwrap();
        assert!(error.to_string().contains("upstream broke"), "{error}");
        assert!(
            error
                .downcast_ref::<StreamFailure>()
                .is_some_and(|failure| failure.remote && failure.usage.total() == 15),
            "{error}"
        );
        let spend = budget.1.lock().unwrap();
        assert_eq!((spend.requests, spend.tokens, spend.in_flight), (1, 15, 0));
        assert_eq!(states.lock().unwrap().last().unwrap(), &(1, 15, 0, "settled"));
        assert_eq!(count.load(Ordering::SeqCst), 1, "an error event never retries");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn model06_remote_failure_publishes_cooldown_before_releasing_provider_slot() {
        let mut body = Vec::new();
        for _ in 0..20 {
            body.extend_from_slice(b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"x\"}}]}\n\n");
        }
        body.extend_from_slice(b"event: error\ndata: {\"error\":{\"message\":\"upstream broke\"}}\n\n");
        let (base, _requests, handle) = server("200 OK", "text/event-stream", &body, true);
        let mut first = Model::configure(&base, None, "cooldown-race", true, Api::Chat).unwrap();
        let gate = crate::scheduler::Gate::new_provider(crate::scheduler::Policy::default());
        first.provider = Some(gate.clone());
        let second = first.clone();
        let (tx, _rx) = tokio::sync::mpsc::channel(128);
        let first_task = tokio::spawn(async move { first.complete(&[], &[], &tx).await });
        tokio::time::sleep(Duration::from_millis(40)).await;
        let competing = tokio::spawn(async move {
            let (tx, _rx) = tokio::sync::mpsc::channel(16);
            second.complete(&[], &[], &tx).await
        });
        assert!(first_task.await.unwrap().is_err());
        let early = tokio::time::timeout(Duration::from_millis(150), competing).await;
        if let Ok(joined) = early {
            handle.join().unwrap();
            panic!("competing request started before cooldown was published: {joined:?}");
        }
        handle.join().unwrap();
    }

    #[tokio::test]
    async fn model10_protocol_fallback_expires_and_failed_fallback_is_not_cached() {
        let (base, requests, _count, handle) = server_sequence(vec![
            ("404 Not Found", br#"{\"error\":{\"message\":\"missing\"}}"#.to_vec()),
            ("400 Bad Request", br#"{\"error\":{\"message\":\"bad fallback\",\"retryable\":false}}"#.to_vec()),
            ("404 Not Found", br#"{\"error\":{\"message\":\"still missing\"}}"#.to_vec()),
        ]);
        let model = Model::configure(&base, None, "fallback", true, Api::Responses).unwrap();
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        let _ = model.complete(&[], &[], &tx).await.unwrap_err();
        assert_eq!(model.effective_api(), Api::Responses, "rejected fallback must not be cached");
        let _ = model.complete(&[], &[], &tx).await.unwrap_err();
        handle.join().unwrap();
        let first = requests.recv().unwrap();
        let second = requests.recv().unwrap();
        let third = requests.recv().unwrap();
        assert!(first.starts_with("POST /v1/responses"), "{first}");
        assert!(second.starts_with("POST /v1/chat/completions"), "{second}");
        assert!(third.starts_with("POST /v1/responses"), "unvalidated Chat fallback must reprobe: {third}");

        let (base, requests, _count, handle) = server_sequence(vec![
            ("404 Not Found", br#"{\"error\":{\"message\":\"missing\"}}"#.to_vec()),
            ("200 OK", format!("{}data: [DONE]\r\n\r\n", event(json!({"content":"ok"}), json!("stop"))).into_bytes()),
            ("404 Not Found", br#"{\"error\":{\"message\":\"reprobe\"}}"#.to_vec()),
        ]);
        let model = Model::configure(&base, None, "fallback-ok", true, Api::Responses).unwrap();
        let reply = model.complete(&[], &[], &tx).await.unwrap();
        assert_eq!(reply, json!({"role":"assistant","content":"ok"}));
        assert_eq!(model.effective_api(), Api::Chat, "validated fallback is cached");
        *model.api_fallback.lock().unwrap() = Some(Instant::now() - API_FALLBACK_TTL - Duration::from_secs(1));
        assert_eq!(model.effective_api(), Api::Responses, "expired cache reprobes Responses");
        let _ = model.complete(&[], &[], &tx).await.unwrap_err();
        handle.join().unwrap();
        assert!(requests.recv().unwrap().starts_with("POST /v1/responses"));
        assert!(requests.recv().unwrap().starts_with("POST /v1/chat/completions"));
        assert!(requests.recv().unwrap().starts_with("POST /v1/responses"));
    }
}
