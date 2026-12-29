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
include!("model/impl_model.rs");
include!("model/support.rs");

#[cfg(test)]
#[path = "model/tests/mod.rs"]
mod tests;
#[cfg(test)]
#[path = "model/tests/quota_cases.rs"]
mod quota_cases;
#[cfg(test)]
#[path = "model/tests/w4_02_failure.rs"]
mod w4_02_failure_tests;
#[cfg(test)]
#[path = "model/tests/protocol.rs"]
mod protocol;
