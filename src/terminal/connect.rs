use super::{Picker, page_size, spinner};
use crate::model::wire::Options;
use crate::model::{Api, wire};
use crate::profiles::{self, Provider};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use futures_util::FutureExt;
use std::{borrow::Cow, time::Instant};
use unicode_segmentation::UnicodeSegmentation;

const FIELD_LIMIT: usize = 4096;
const MODEL_ID_LIMIT: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Step {
    Provider,
    /// `custom-native` only: which of the eight protocols the endpoint speaks.
    Protocol,
    /// Bedrock only: the region its root is derived from.
    Region,
    Base,
    /// Azure only: the API version the deployment is asked with.
    Version,
    /// Azure and Bedrock: how the request authenticates.
    Auth,
    Key,
    Discover,
    Model,
}

#[derive(Default)]
pub(crate) struct Field {
    pub(crate) text: String,
    pub(crate) cursor: usize,
}

impl Field {
    pub(crate) fn new(text: &str) -> Self {
        let mut field = Self {
            text: text.to_owned(),
            cursor: 0,
        };
        field.cursor = field.text.len();
        field
    }

    fn insert(&mut self, text: &str) {
        let clean = super::sanitize_paste(text, false);
        let room = FIELD_LIMIT.saturating_sub(self.text.chars().count());
        let added: String = clean.chars().take(room).collect();
        self.text.insert_str(self.cursor, &added);
        self.cursor += added.len();
        self.align_cursor();
    }

    // An edit can join the graphemes on either side of the cursor.
    pub(crate) fn align_cursor(&mut self) {
        if self.cursor < self.text.len() {
            self.cursor = self.text.grapheme_indices(true)
                .find(|(i, _)| *i >= self.cursor).map_or(self.text.len(), |(i, _)| i);
        }
    }

    pub(crate) fn backspace(&mut self) {
        let end = self.cursor;
        self.left();
        self.text.drain(self.cursor..end);
        self.align_cursor();
    }

    pub(crate) fn delete(&mut self) {
        if let Some(g) = self.text[self.cursor..].graphemes(true).next() {
            self.text.drain(self.cursor..self.cursor + g.len());
            self.align_cursor();
        }
    }

    pub(crate) fn left(&mut self) {
        self.cursor = self.text[..self.cursor]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(i, _)| i);
    }

    pub(crate) fn right(&mut self) {
        self.cursor += self.text[self.cursor..]
            .graphemes(true)
            .next()
            .map_or(0, str::len);
    }

    pub(crate) fn delete_before_cursor(&mut self) {
        self.text.drain(..self.cursor);
        self.cursor = 0;
    }

    fn display(&self, mask: bool) -> (Cow<'_, str>, usize) {
        if !mask {
            return (Cow::Borrowed(&self.text), self.cursor);
        }
        let before = self.text[..self.cursor].chars().count();
        (
            Cow::Owned("•".repeat(self.text.chars().count())),
            before * "•".len(),
        )
    }
}

type Listed = (Option<profiles::Pending>, crate::Result<Vec<String>>);

struct Discovery {
    task: Option<tokio::task::JoinHandle<Listed>>,
    started: Instant,
}

impl Drop for Discovery {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

pub(crate) enum Outcome {
    Keep,
    Cancel,
    Save,
}

pub(crate) enum Polled {
    Ready,
    Failed(String),
}

/// The protocols a `custom-native` connection picks from, in canonical order.
const PROTOCOLS: [&str; 8] = [
    "chat",
    "responses",
    "anthropic",
    "gemini",
    "azure",
    "azure-responses",
    "ollama",
    "bedrock",
];

/// The auth modes offered: Azure sends a key or a bearer token; Bedrock signs with the
/// ambient AWS credentials, sends a bearer token, or keeps the default.
const AZURE_AUTH: [&str; 2] = ["api-key", "bearer"];
const BEDROCK_AUTH: [&str; 3] = ["sigv4", "bearer", "auto"];

/// The picker of a fixed list of machine labels, which are never translated.
fn labels(list: &[&str]) -> Picker {
    Picker::models(
        &list
            .iter()
            .map(|label| label.to_string())
            .collect::<Vec<_>>(),
    )
}

/// The region the environment names, in the order the CLI reads it.
fn ambient_region() -> Option<String> {
    ["LYON_AWS_REGION", "AWS_REGION", "AWS_DEFAULT_REGION"]
        .iter()
        .find_map(|name| std::env::var(name).ok())
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// Cleans common clipboard/IME artifacts on macOS/Windows Base URL inputs:
/// invisible zero-width/BOM/NBSP characters, surrounding quotes/backticks,
/// Chinese IME full-width colons/slashes, and omitted `https://` on bare hosts.
fn clean_user_base_url(raw: &str) -> String {
    let mut s: String = raw
        .chars()
        .filter(|&c| !matches!(c, '\u{200B}' | '\u{200C}' | '\u{200D}' | '\u{FEFF}'))
        .map(|c| match c {
            '\u{00A0}' => ' ',
            '：' => ':',
            '／' => '/',
            _ => c,
        })
        .collect();
    s = s.trim().trim_matches(|c| matches!(c, '"' | '\'' | '`' | '<' | '>')).trim().to_owned();
    if let Some((scheme, rest)) = s.split_once("://")
        && (scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http"))
    {
        return format!("{}://{rest}", scheme.to_ascii_lowercase());
    }
    if s.is_empty() || s.contains("://") || s.contains(char::is_whitespace) {
        return s;
    }
    let host_part = s.split('/').next().unwrap_or("");
    let host_only = host_part.split(':').next().unwrap_or("");
    // A private host may require HTTP or HTTPS. Require the user to choose instead
    // of silently sending credentials over an inferred plaintext connection.
    if let Ok(url) = reqwest::Url::parse(&format!("https://{s}"))
        && let Some(ip) = url.host_str().and_then(|h| h.trim_matches(['[', ']']).parse::<std::net::IpAddr>().ok())
    {
        if ip.is_loopback() {
            return format!("http://{s}");
        }
        if match ip {
            std::net::IpAddr::V4(v) => v.is_private() || v.is_link_local(),
            std::net::IpAddr::V6(v) => v.is_unique_local() || v.is_unicast_link_local(),
        } {
            return s;
        }
    }
    if host_only.eq_ignore_ascii_case("localhost") {
        format!("http://{s}")
    } else if host_only.contains('.') && !host_part.starts_with('.') && !s.starts_with('/') {
        format!("https://{s}")
    } else {
        s
    }
}

/// The address shape the Base step suggests: the preset's own, else the protocol's
/// canonical root.
fn example(api: Api, provider: &Provider) -> &'static str {
    if !provider.base_url.is_empty() {
        return provider.base_url;
    }
    match api {
        Api::Anthropic => "https://api.anthropic.com/v1",
        Api::Gemini => "https://generativelanguage.googleapis.com/v1beta",
        Api::Azure | Api::AzureResponses => "https://<resource>.openai.azure.com",
        Api::Ollama => "http://127.0.0.1:11434",
        _ => "https://example.org/v1",
    }
}

pub(crate) fn is_discovery_auth_error(error: &str) -> bool {
    error.contains("HTTP status 401")
        || error.contains("HTTP status 403")
        || error.contains("HTTP 401")
        || error.contains("HTTP 403")
}

pub(crate) struct Connect {
    runtime: tokio::runtime::Handle,
    pub(crate) step: Step,
    picker: Picker,
    pub(crate) field: Field,
    provider: Option<&'static Provider>,
    /// The protocol the connection speaks: a preset's pin, the chosen one, or what
    /// the address says for a preset that stays auto.
    api: Api,
    base: String,
    /// The tuning collected after the address; saved with the profile.
    options: Options,
    reuse: bool,
    pending: Option<profiles::Pending>,
    job: Option<Discovery>,
    failed: bool,
    auth_failed: bool,
    /// The protocol has no listing: the model id is typed and nothing is asked.
    manual: bool,
    chosen: Option<String>,
    notice: Option<String>,
}

impl Connect {
    pub(crate) fn start(runtime: tokio::runtime::Handle) -> Self {
        Self {
            runtime,
            step: Step::Provider,
            picker: Picker::providers(),
            field: Field::default(),
            provider: None,
            api: Api::Chat,
            base: String::new(),
            options: Options::default(),
            reuse: false,
            pending: None,
            job: None,
            failed: false,
            auth_failed: false,
            manual: false,
            chosen: None,
            notice: None,
        }
    }

    pub(crate) fn discovering(&self) -> bool {
        self.job.is_some()
    }

    /// Whether the saved profile names its protocol: a native preset, or the
    /// `custom-native` entry once its protocol is chosen.
    fn pinned(&self) -> bool {
        self.provider
            .is_some_and(|provider| provider.api.is_some() || provider.id == "custom-native")
    }

    pub(crate) fn key(&mut self, key: KeyEvent, selected: &mut usize) -> Outcome {
        if key.kind == KeyEventKind::Release
            || (key.kind == KeyEventKind::Repeat && key.code == KeyCode::Enter)
        {
            return Outcome::Keep;
        }
        let before = self.step;
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        if key.code == KeyCode::Esc || (control && key.code == KeyCode::Char('c')) {
            return Outcome::Cancel;
        }
        let typed = match key.code {
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    && !c.is_control() =>
            {
                Some(c.to_string())
            }
            _ => None,
        };
        match self.step {
            Step::Provider | Step::Protocol | Step::Auth | Step::Model => {
                let count = self.picker.matches().len();
                let mut outcome = Outcome::Keep;
                match key.code {
                    KeyCode::Char('s') if control && self.step == Step::Model => {
                        outcome = self.choose(usize::MAX);
                    }
                    KeyCode::Enter => outcome = self.choose(*selected),
                    KeyCode::Char('u') if control => {
                        self.picker.query.clear();
                        *selected = 0;
                    }
                    KeyCode::Backspace => {
                        super::pop_grapheme(&mut self.picker.query);
                        *selected = 0;
                    }
                    KeyCode::Up | KeyCode::Down if count > 0 => {
                        *selected = (*selected
                            + if key.code == KeyCode::Up {
                                count - 1
                            } else {
                                1
                            })
                            % count;
                    }
                    KeyCode::PageUp | KeyCode::PageDown if count > 0 => {
                        let size =
                            page_size(crossterm::terminal::size().map_or(24, |(_, rows)| rows));
                        let pages = count.div_ceil(size);
                        let step = if key.code == KeyCode::PageUp {
                            pages - 1
                        } else {
                            1
                        };
                        *selected = ((*selected / size + step) % pages) * size;
                    }
                    KeyCode::Char(_) => {
                        if let Some(typed) = typed {
                            self.typed(&typed, selected);
                        }
                    }
                    _ => (),
                }
                if matches!(key.code, KeyCode::Backspace | KeyCode::Char(_))
                    && !(control && key.code == KeyCode::Char('s'))
                {
                    self.notice = None;
                }
                if self.step != before {
                    *selected = 0;
                }
                if !matches!(outcome, Outcome::Keep) {
                    return outcome;
                }
            }
            Step::Region | Step::Base | Step::Version | Step::Key => {
                match key.code {
                    KeyCode::Enter | KeyCode::Char('\r') | KeyCode::Char('\n') => {
                        return match self.step {
                            Step::Region => self.confirm_region(),
                            Step::Base => self.confirm_base(),
                            Step::Version => self.confirm_version(),
                            _ => self.confirm_key(),
                        };
                    }
                    KeyCode::Char('u') if control => self.field.delete_before_cursor(),
                    KeyCode::Backspace => self.field.backspace(),
                    KeyCode::Delete => self.field.delete(),
                    KeyCode::Left => self.field.left(),
                    KeyCode::Right => self.field.right(),
                    KeyCode::Home => self.field.cursor = 0,
                    KeyCode::End => self.field.cursor = self.field.text.len(),
                    KeyCode::Char(_) => {
                        if let Some(typed) = typed {
                            self.field.insert(&typed);
                        }
                    }
                    _ => return Outcome::Keep,
                }
                self.notice = None;
            }
            Step::Discover => (),
        }
        if self.step != before {
            *selected = 0;
        }
        Outcome::Keep
    }

    pub(crate) fn insert(&mut self, text: &str, selected: &mut usize) {
        match self.step {
            Step::Provider | Step::Protocol | Step::Auth | Step::Model => {
                self.typed(text, selected)
            }
            Step::Base => {
                let clean = super::sanitize_paste(text, false);
                let normalized = clean_user_base_url(clean.trim());
                let preset_default = self.provider.map_or("", |p| p.base_url);
                // Replacing untouched preset default when pasting a full URL (even with
                // full-width colons, zero-width spaces, or a bare host) avoids
                // accidental `https://api.openai.com/v1https://...` concatenation.
                if !preset_default.is_empty()
                    && self.field.text.trim() == preset_default
                    && (normalized.starts_with("http://") || normalized.starts_with("https://"))
                {
                    self.field = Field::new(&normalized);
                } else {
                    self.field.insert(&clean);
                }
                self.notice = None;
            }
            Step::Region | Step::Version | Step::Key => {
                self.field.insert(text);
                self.notice = None;
            }
            Step::Discover => (),
        }
    }

    fn typed(&mut self, text: &str, selected: &mut usize) {
        let clean = super::sanitize_paste(text, false);
        let limit = if self.step == Step::Model {
            MODEL_ID_LIMIT + 1
        } else {
            64
        };
        self.picker.query.extend(
            clean
                .chars()
                .take(limit.saturating_sub(self.picker.query.chars().count())),
        );
        *selected = 0;
        self.notice = None;
    }

    pub(crate) fn picker(&self) -> Option<&Picker> {
        matches!(
            self.step,
            Step::Provider | Step::Protocol | Step::Auth | Step::Model
        )
        .then_some(&self.picker)
    }

    pub(crate) fn prompt(&self) -> (Cow<'_, str>, usize) {
        match self.step {
            Step::Region | Step::Base | Step::Version => self.field.display(false),
            Step::Key => self.field.display(true),
            Step::Provider | Step::Protocol | Step::Auth | Step::Model => {
                (Cow::Borrowed(&self.picker.query), self.picker.query.len())
            }
            Step::Discover => (Cow::Borrowed(""), 0),
        }
    }

    pub(crate) fn hint(&self, rows: &[(String, String)], start: usize, end: usize) -> String {
        let query = if self.picker.query.is_empty() {
            String::new()
        } else {
            format!(" [{}]", self.picker.query)
        };
        let hint = match self.step {
            Step::Provider if rows.is_empty() => {
                crate::t!("选择供应商{query} · 无匹配 · Esc 取消", query = query)
            }
            Step::Provider => {
                let total = rows.len();
                crate::i18n::render(
                    "选择供应商{query} [{start}-{end}/{}] ↑↓ 选择 · Enter 确认 · Esc 取消",
                    &[&total],
                    &[("query", &query), ("start", &start), ("end", &end)],
                )
            }
            Step::Protocol if rows.is_empty() => {
                crate::t!("选择协议{query} · 无匹配 · Esc 取消", query = query)
            }
            Step::Protocol => {
                let total = rows.len();
                crate::i18n::render(
                    "选择协议{query} [{start}-{end}/{}] ↑↓ 选择 · Enter 确认 · Esc 取消",
                    &[&total],
                    &[("query", &query), ("start", &start), ("end", &end)],
                )
            }
            Step::Auth if rows.is_empty() => {
                crate::t!("认证方式{query} · 无匹配 · Esc 取消", query = query)
            }
            Step::Auth => {
                let total = rows.len();
                crate::i18n::render(
                    "认证方式{query} [{start}-{end}/{}] ↑↓ 选择 · Enter 确认 · Esc 取消",
                    &[&total],
                    &[("query", &query), ("start", &start), ("end", &end)],
                )
            }
            Step::Model if rows.is_empty() && self.manual && matches!(self.api, Api::Azure | Api::AzureResponses) => {
                crate::i18n::render(
                    "Azure 按部署名路由{query} · 输入部署名后 Enter 保存 · Esc 取消",
                    &[],
                    &[("query", &query)],
                )
            }
            Step::Model if rows.is_empty() => {
                let state = if self.manual {
                    crate::t!("此协议不支持模型列表，请手动填写模型 ID")
                } else if self.auth_failed {
                    crate::t!("鉴权失败：API Key 无效或与接口地址不匹配，按 Esc 返回重填")
                } else if self.failed {
                    crate::t!("未发现模型")
                } else {
                    crate::t!("无匹配")
                };
                crate::i18n::render(
                    "{}{query} · 输入模型 ID 后 Enter 保存 · Esc 取消",
                    &[&state],
                    &[("query", &query)],
                )
            }
            Step::Model => {
                let total = rows.len();
                crate::i18n::render(
                    "选择模型{query} [{start}-{end}/{}] ↑↓ 选择 · Enter 保存 · 直接输入模型 ID，Ctrl+S 原样保存 · Esc 取消",
                    &[&total],
                    &[("query", &query), ("start", &start), ("end", &end)],
                )
            }
            Step::Region => crate::t!(
                "AWS 区域（如 us-east-1，留空读取 AWS_REGION）· Enter 确认 · Ctrl-U 清空 · Esc 取消"
            )
            .to_owned(),
            Step::Version => {
                let default = self.options.azure_version(self.api).to_owned();
                crate::i18n::render(
                    "API 版本（YYYY-MM-DD，可加 -preview）· 留空用默认 {} · Enter 确认 · Ctrl-U 清空 · Esc 取消",
                    &[&default],
                    &[],
                )
            }
            Step::Base => crate::t!("Base URL · Enter 确认 · Ctrl-U 清空 · Esc 取消").to_owned(),
            Step::Key if self.api == Api::Bedrock => crate::t!(
                "Bearer 令牌 · 支持 $ENV 引用（如 $AWS_BEARER_TOKEN_BEDROCK）· Enter 确认 · Esc 取消"
            )
            .to_owned(),
            Step::Key => {
                let reuse = if self.reuse {
                    crate::t!("留空复用已有密钥")
                } else {
                    crate::t!("留空则不发送")
                };
                crate::t!(
                    "API Key · 支持 $ENV 引用 · {} · Enter 确认 · Esc 取消",
                    reuse
                )
            }
            Step::Discover => {
                let elapsed = self
                    .job
                    .as_ref()
                    .map_or(Instant::now(), |job| job.started)
                    .elapsed();
                let spin = spinner(elapsed);
                let seconds = elapsed.as_secs();
                crate::i18n::render("发现模型中 {} {}s · Esc 取消", &[&spin, &seconds], &[])
            }
        };
        match &self.notice {
            Some(notice) => format!("{notice} · {hint}"),
            None => hint,
        }
    }

    fn choose(&mut self, selected: usize) -> Outcome {
        let chosen = self
            .picker
            .chosen(selected)
            .map(|choice| choice.key.clone());
        match self.step {
            Step::Provider => {
                let Some(provider) =
                    chosen.and_then(|id| profiles::PROVIDERS.iter().find(|p| p.id == id))
                else {
                    return Outcome::Keep;
                };
                self.provider = Some(provider);
                self.field = Field::new(provider.base_url);
                match provider.api {
                    Some(api) => self.begin(api),
                    None if provider.id == "custom-native" => {
                        self.picker = labels(&PROTOCOLS);
                        self.step = Step::Protocol;
                    }
                    None => self.begin(Api::Chat),
                }
            }
            Step::Protocol => {
                let Some(api) = chosen.as_deref().and_then(Api::parse) else {
                    self.notice = Some(crate::t!("请从列表中选择一项").to_owned());
                    return Outcome::Keep;
                };
                self.begin(api);
            }
            Step::Auth => return self.confirm_auth(chosen.as_deref()),
            Step::Model => {
                let typed = self.picker.query.trim();
                if typed.len() > MODEL_ID_LIMIT {
                    self.notice = Some(crate::t!("模型 ID 不能超过 {} 字节", MODEL_ID_LIMIT));
                    return Outcome::Keep;
                }
                let Some(model) = chosen.or_else(|| (!typed.is_empty()).then(|| typed.to_owned()))
                else {
                    return Outcome::Keep;
                };
                if model.len() > MODEL_ID_LIMIT {
                    self.notice = Some(crate::t!("模型 ID 不能超过 {} 字节", MODEL_ID_LIMIT));
                    return Outcome::Keep;
                }
                if model.trim().starts_with('/') {
                    self.notice = Some(
                        crate::t!("模型 ID 不能以 / 开头（如需执行命令请先按 Esc 退出向导）")
                            .to_owned(),
                    );
                    return Outcome::Keep;
                }
                if wire::check_model_id(self.api, model.trim()).is_err() {
                    self.notice =
                        Some(crate::t!("模型 ID 对此协议无效：不能含 / ? # % 等字符").to_owned());
                    return Outcome::Keep;
                }
                self.chosen = Some(model);
                return Outcome::Save;
            }
            _ => return Outcome::Keep,
        }
        Outcome::Keep
    }

    /// Starts the steps of `api` for the chosen provider: Bedrock asks for a region
    /// and derives its root, everything else asks for the address.
    fn begin(&mut self, api: Api) {
        self.api = api;
        self.options = Options::default();
        self.base.clear();
        self.failed = false;
        self.manual = false;
        self.notice = None;
        if api == Api::Bedrock && self.pinned() {
            self.field = Field::default();
            self.step = Step::Region;
        } else {
            self.field = Field::new(self.provider.map_or("", |provider| provider.base_url));
            self.step = Step::Base;
        }
    }

    fn confirm_region(&mut self) -> Outcome {
        let typed = self.field.text.trim().to_owned();
        let region = if typed.is_empty() {
            ambient_region()
        } else {
            Some(typed.clone())
        };
        let Some(region) = region.filter(|region| wire::valid_region(region)) else {
            self.notice = Some(crate::t!("AWS 区域无效，需形如 us-east-1").to_owned());
            return Outcome::Keep;
        };
        // A typed region is saved with the profile; the ambient one stays with the
        // environment.
        self.options.region = (!typed.is_empty()).then_some(region.clone());
        self.base = wire::bedrock_root(&region);
        self.field = Field::default();
        self.notice = None;
        self.enter_auth(&BEDROCK_AUTH);
        self.notice = Some(crate::t!(
            "凭据取自 AWS 环境变量（AWS_ACCESS_KEY_ID / AWS_SECRET_ACCESS_KEY / AWS_SESSION_TOKEN 或 AWS_BEARER_TOKEN_BEDROCK），不在此输入"
        )
        .to_owned());
        Outcome::Keep
    }

    fn confirm_base(&mut self) -> Outcome {
        let Some(provider) = self.provider else {
            return Outcome::Keep;
        };
        let cleaned = clean_user_base_url(&self.field.text);
        let typed = crate::model::normalize_base(&cleaned);
        let base = if typed.is_empty() {
            provider.base_url
        } else {
            &typed
        };
        let shape = example(self.api, provider);
        let root = wire::root(self.api, base).ok().filter(|root| {
            !matches!(self.api, Api::Azure | Api::AzureResponses) || root.scheme() == "https"
        });
        if base.is_empty() || root.is_none() {
            self.notice = Some(if base.is_empty() {
                crate::t!("请输入 Base URL，例如 {}", shape)
            } else {
                crate::t!("Base URL 无效，需形如 {}", shape)
            });
            return Outcome::Keep;
        }
        // A preset that stays auto speaks what its address says; nothing is pinned.
        if !self.pinned() {
            self.api = Api::detect(&root.expect("checked above"), "");
        }
        self.base = base.to_owned();
        self.reuse = profiles::can_reuse(provider, &self.base, self.api);
        self.field = Field::default();
        self.notice = None;
        if self.pinned() && matches!(self.api, Api::Azure | Api::AzureResponses) {
            self.step = Step::Version;
        } else {
            self.step = Step::Key;
        }
        Outcome::Keep
    }

    fn confirm_version(&mut self) -> Outcome {
        let typed = self.field.text.trim().to_owned();
        if !typed.is_empty() && !wire::valid_api_version(&typed) {
            self.notice =
                Some(crate::t!("API 版本无效，需形如 2024-10-21 或 2025-03-01-preview").to_owned());
            return Outcome::Keep;
        }
        self.options.api_version = (!typed.is_empty()).then_some(typed);
        self.field = Field::default();
        self.enter_auth(&AZURE_AUTH);
        Outcome::Keep
    }

    /// Moves to the auth picker of `modes` with an empty query.
    fn enter_auth(&mut self, modes: &[&str]) {
        self.picker = labels(modes);
        self.step = Step::Auth;
    }

    fn confirm_auth(&mut self, chosen: Option<&str>) -> Outcome {
        let Some(auth) = chosen.and_then(wire::AuthMode::parse) else {
            self.notice = Some(crate::t!("请从列表中选择一项").to_owned());
            return Outcome::Keep;
        };
        // `auto` is the default rather than a pin.
        self.options.auth = (auth != wire::AuthMode::Auto).then_some(auth);
        self.field = Field::default();
        self.notice = None;
        let Some(provider) = self.provider else {
            return Outcome::Keep;
        };
        let bearer = self.api != Api::Bedrock || auth == wire::AuthMode::Bearer;
        if bearer {
            self.reuse = profiles::can_reuse(provider, &self.base, self.api);
            self.step = Step::Key;
            return Outcome::Keep;
        }
        // SigV4 signs with the ambient AWS credentials; the wizard never asks for them.
        self.reuse = false;
        match profiles::prepare_native(provider, &self.base, "", self.api, self.options.clone()) {
            Ok(pending) => {
                self.pending = Some(pending);
                self.manual_only();
            }
            Err(error) => self.notice = Some(error.to_string()),
        }
        Outcome::Keep
    }

    fn confirm_key(&mut self) -> Outcome {
        let Some(provider) = self.provider else {
            return Outcome::Keep;
        };
        let input = std::mem::take(&mut self.field.text);
        self.field.cursor = 0;
        // A protocol that needs a credential gets one here or in the environment; an
        // empty field is refused unless a saved key is lent. Bedrock only reaches this
        // step for a bearer token, which is the credential itself.
        let required = self.api.requires_key()
            || (self.api == Api::Bedrock && self.options.auth == Some(wire::AuthMode::Bearer));
        if input.trim().is_empty() && !self.reuse && required {
            self.field.text = input;
            self.field.cursor = self.field.text.len();
            self.notice = Some(crate::t!("此协议需要 API Key，可填 $ENV 引用").to_owned());
            return Outcome::Keep;
        }
        match profiles::prepare_native(provider, &self.base, &input, self.api, self.options.clone())
        {
            Ok(pending) if self.api.listable() => {
                let task = self.runtime.spawn(async move {
                    let mut pending = pending;
                    let result = pending.list().await;
                    (Some(pending), result)
                });
                self.job = Some(Discovery {
                    task: Some(task),
                    started: Instant::now(),
                });
                self.step = Step::Discover;
                self.notice = None;
            }
            Ok(pending) => {
                self.pending = Some(pending);
                self.manual_only();
            }
            Err(error) => {
                self.field.text = input;
                self.field.cursor = self.field.text.len();
                self.notice = Some(scrub(&error.to_string(), &self.field.text));
            }
        }
        Outcome::Keep
    }

    /// The protocol has no listing: the model step takes a typed id and nothing is
    /// asked of the endpoint.
    fn manual_only(&mut self) {
        self.step = Step::Model;
        self.manual = true;
        self.failed = false;
        self.auth_failed = false;
        self.notice = None;
        self.picker = Picker::models(&[]);
    }

    pub(crate) fn poll(&mut self) -> Option<Polled> {
        let task = self.job.as_ref()?.task.as_ref()?;
        if !task.is_finished() {
            return None;
        }
        let mut job = self.job.take().unwrap();
        let task = job.task.take().unwrap();
        drop(job);
        // An exhausted Tokio task budget can yield Pending even on a finished
        // JoinHandle. Only harvest this already-finished task unconstrained.
        let (pending, result) = tokio::task::unconstrained(task)
            .now_or_never()
            .and_then(|joined| joined.ok())
            .unwrap_or_else(|| {
                (
                    None,
                    Err(crate::t!("发现模型中断，请重新运行 /connect").into()),
                )
            });
        self.step = Step::Model;
        self.manual = false;
        self.pending = pending;
        if let Some(pending) = &self.pending {
            self.base = pending.base_url().to_owned();
        }
        self.picker.query.clear();
        match result {
            Ok(found) => {
                self.failed = false;
                self.auth_failed = false;
                self.picker = Picker::models(&found);
                Some(Polled::Ready)
            }
            Err(error) => {
                let message = error.to_string();
                self.failed = true;
                self.auth_failed = is_discovery_auth_error(&message);
                self.picker = Picker::models(&[]);
                Some(Polled::Failed(message))
            }
        }
    }

    pub(crate) fn save(self) -> crate::Result<crate::model::Model> {
        let model = self
            .chosen
            .as_deref()
            .ok_or_else(|| crate::t!("尚未选择模型"))?;
        self.pending
            .ok_or_else(|| crate::t!("接入已中断，请重新运行 /connect"))?
            .save(model)
    }
}

fn scrub(text: &str, secret: &str) -> String {
    let secret = secret.trim();
    if secret.is_empty() {
        text.to_owned()
    } else {
        text.replace(secret, "•••")
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod connect261 {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use std::io::{Read, Write};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap()
    }

    fn key(connect: &mut Connect, code: KeyCode) -> Outcome {
        connect.key(KeyEvent::new(code, KeyModifiers::NONE), &mut 0)
    }

    fn ctrl(connect: &mut Connect, code: KeyCode) -> Outcome {
        connect.key(KeyEvent::new(code, KeyModifiers::CONTROL), &mut 0)
    }

    fn enter(connect: &mut Connect) -> Outcome {
        key(connect, KeyCode::Enter)
    }

    fn insert(connect: &mut Connect, text: &str) {
        let mut selected = 0;
        connect.insert(text, &mut selected);
    }

    fn pick(connect: &mut Connect, id: &str) {
        insert(connect, id);
        let mut selected = connect
            .picker()
            .unwrap()
            .matches()
            .iter()
            .position(|&index| connect.picker.items[index].key == id)
            .unwrap_or(0);
        assert!(
            matches!(
                connect.key(
                    KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                    &mut selected
                ),
                Outcome::Keep
            ),
            "{}",
            connect.notice.clone().unwrap_or_default()
        );
    }

    fn at_key_step(
        runtime: &tokio::runtime::Runtime,
        provider: &str,
        base: Option<&str>,
    ) -> Connect {
        let mut connect = Connect::start(runtime.handle().clone());
        pick(&mut connect, provider);
        assert_eq!(connect.step, Step::Base);
        if let Some(base) = base {
            ctrl(&mut connect, KeyCode::Char('u'));
            insert(&mut connect, base);
        }
        assert!(
            matches!(enter(&mut connect), Outcome::Keep),
            "{}",
            connect.notice.clone().unwrap_or_default()
        );
        assert_eq!(connect.step, Step::Key);
        connect
    }

    fn assert_ui_thread_context() {
        assert!(
            tokio::runtime::Handle::try_current().is_err(),
            "the terminal UI loop runs on a synchronous thread outside any tokio runtime context"
        );
        assert!(
            tokio::task::coop::has_budget_remaining(),
            "outside a tokio task the cooperative budget is unconstrained"
        );
    }

    fn wait_task_finished(connect: &Connect) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if connect
                .job
                .as_ref()
                .unwrap()
                .task
                .as_ref()
                .unwrap()
                .is_finished()
            {
                break;
            }
            assert!(Instant::now() < deadline, "discovery task never finished");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn spawn_immediate_listener(
        body: &'static str,
    ) -> (String, std::thread::JoinHandle<()>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut request = Vec::new();
            let mut chunk = [0u8; 512];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                let read = socket.read(&mut chunk).unwrap();
                assert!(read > 0, "client closed before sending its request");
                request.extend_from_slice(&chunk[..read]);
            }
            assert!(
                request.starts_with(b"GET /v1/models HTTP/1.1"),
                "{request:?}"
            );
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            socket.flush().unwrap();
        });
        (origin, handle)
    }

    #[test]
    fn connect261_ui_sync_pending_then_completed_poll_preserves_discovery_result() {
        let runtime = runtime();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let (request_seen_tx, request_seen_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut request = Vec::new();
            let mut chunk = [0u8; 512];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                let read = socket.read(&mut chunk).unwrap();
                assert!(read > 0, "client closed before sending its request");
                request.extend_from_slice(&chunk[..read]);
            }
            assert!(
                request.starts_with(b"GET /v1/models HTTP/1.1"),
                "{request:?}"
            );
            request_seen_tx.send(()).unwrap();
            release_rx.recv_timeout(Duration::from_secs(10)).unwrap();
            let body = r#"{"data":[{"id":"qa261-model"}]}"#;
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            socket.flush().unwrap();
        });

        let mut connect = at_key_step(&runtime, "custom", Some(&format!("{origin}/v1")));
        assert!(
            matches!(enter(&mut connect), Outcome::Keep),
            "{}",
            connect.notice.clone().unwrap_or_default()
        );
        assert_eq!(connect.step, Step::Discover);
        assert!(connect.discovering());

        // Same synchronous context as the UI loops: no tokio runtime entry.
        assert_ui_thread_context();
        assert!(
            connect.poll().is_none(),
            "discovery is still waiting on the gated local endpoint"
        );
        request_seen_rx
            .recv_timeout(Duration::from_secs(10))
            .unwrap();
        assert!(
            connect.poll().is_none(),
            "response has not been released yet, so the task is still pending"
        );

        release_tx.send(()).unwrap();
        server.join().unwrap();
        wait_task_finished(&connect);
        assert!(
            tokio::runtime::Handle::try_current().is_err(),
            "polling after completion still happens outside the runtime, as in live_loop"
        );
        let polled = connect
            .poll()
            .expect("a completed task must be harvested on the first poll outside the runtime");
        let Polled::Ready = polled else {
            panic!("completed local discovery must not report the interrupted fallback");
        };
        assert!(!connect.discovering());
        assert_eq!(connect.step, Step::Model);
        assert!(!connect.failed && !connect.manual);
        assert_eq!(connect.picker().unwrap().items.len(), 1);
        assert_eq!(connect.picker().unwrap().items[0].label, "qa261-model");
        assert!(connect.pending.is_some());
        assert_eq!(
            connect.pending.as_ref().unwrap().base_url(),
            format!("{origin}/v1")
        );
        let entries = vec![("qa261-model".to_owned(), String::new())];
        let hint = connect.hint(&entries, 1, entries.len());
        assert!(hint.contains("选择模型"), "{hint}");
    }

    #[test]
    fn connect261_exhausted_coop_budget_preserves_completed_result() {
        let runtime = runtime();
        let (origin, server) = spawn_immediate_listener(r#"{"data":[{"id":"qa261-synthetic"}]}"#);
        let mut connect = at_key_step(&runtime, "custom", Some(&format!("{origin}/v1")));
        assert!(
            matches!(enter(&mut connect), Outcome::Keep),
            "{}",
            connect.notice.clone().unwrap_or_default()
        );
        assert_eq!(connect.step, Step::Discover);
        server.join().unwrap();
        wait_task_finished(&connect);
        assert_ui_thread_context();

        // Synthetic control: enter a runtime task and exhaust tokio's cooperative
        // budget before calling the real Connect::poll on the completed JoinHandle.
        runtime.block_on(async move {
            let mut consumed = 0;
            while tokio::task::coop::has_budget_remaining() {
                tokio::task::coop::consume_budget().await;
                consumed += 1;
                assert!(consumed < 10_000);
            }
            // Negative control on the very same handle, borrowed not consumed.
            let handle = connect.job.as_mut().unwrap().task.as_mut().unwrap();
            assert!(handle.is_finished());
            assert!(handle.now_or_never().is_none(), "the raw join should yield when out of budget");
            assert!(matches!(connect.poll(), Some(Polled::Ready)));
            assert!(!connect.failed && !connect.manual && !connect.discovering());
            assert_eq!(connect.step, Step::Model);
            assert_eq!(connect.pending.as_ref().unwrap().base_url(), format!("{origin}/v1"));
            assert_eq!(connect.picker().unwrap().items[0].label, "qa261-synthetic");
            assert!(connect.poll().is_none(), "only harvest once");
        });
    }
}

#[cfg(test)]
#[test]
fn round46_endpoint_and_scrub() {
    assert_eq!(clean_user_base_url("HTTPS://Test.example/v1"), "https://Test.example/v1");
    assert_eq!(clean_user_base_url("[::1]:11434"), "http://[::1]:11434");
    assert_eq!(clean_user_base_url("192.168.0.4:9000"), "192.168.0.4:9000");
    assert_eq!(clean_user_base_url("http://10.0.0.8/v1"), "http://10.0.0.8/v1");
    assert_eq!(clean_user_base_url("example.org/v1"), "https://example.org/v1");
    assert_eq!(scrub("denied: fake-key", "  fake-key\t"), "denied: •••");
    assert_eq!(scrub("normal text", "   "), "normal text");
}
