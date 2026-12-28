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
pub(super) enum Step {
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
pub(super) struct Field {
    pub(super) text: String,
    pub(super) cursor: usize,
}

impl Field {
    pub(super) fn new(text: &str) -> Self {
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
    pub(super) fn align_cursor(&mut self) {
        if self.cursor < self.text.len() {
            self.cursor = self.text.grapheme_indices(true)
                .find(|(i, _)| *i >= self.cursor).map_or(self.text.len(), |(i, _)| i);
        }
    }

    pub(super) fn backspace(&mut self) {
        let end = self.cursor;
        self.left();
        self.text.drain(self.cursor..end);
        self.align_cursor();
    }

    pub(super) fn delete(&mut self) {
        if let Some(g) = self.text[self.cursor..].graphemes(true).next() {
            self.text.drain(self.cursor..self.cursor + g.len());
            self.align_cursor();
        }
    }

    pub(super) fn left(&mut self) {
        self.cursor = self.text[..self.cursor]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(i, _)| i);
    }

    pub(super) fn right(&mut self) {
        self.cursor += self.text[self.cursor..]
            .graphemes(true)
            .next()
            .map_or(0, str::len);
    }

    pub(super) fn delete_before_cursor(&mut self) {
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

pub(super) enum Outcome {
    Keep,
    Cancel,
    Save,
}

pub(super) enum Polled {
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

pub(super) fn is_discovery_auth_error(error: &str) -> bool {
    error.contains("HTTP status 401")
        || error.contains("HTTP status 403")
        || error.contains("HTTP 401")
        || error.contains("HTTP 403")
}

pub(super) struct Connect {
    runtime: tokio::runtime::Handle,
    pub(super) step: Step,
    picker: Picker,
    pub(super) field: Field,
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
    pub(super) fn start(runtime: tokio::runtime::Handle) -> Self {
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

    pub(super) fn discovering(&self) -> bool {
        self.job.is_some()
    }

    /// Whether the saved profile names its protocol: a native preset, or the
    /// `custom-native` entry once its protocol is chosen.
    fn pinned(&self) -> bool {
        self.provider
            .is_some_and(|provider| provider.api.is_some() || provider.id == "custom-native")
    }

    pub(super) fn key(&mut self, key: KeyEvent, selected: &mut usize) -> Outcome {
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

    pub(super) fn insert(&mut self, text: &str, selected: &mut usize) {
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

    pub(super) fn picker(&self) -> Option<&Picker> {
        matches!(
            self.step,
            Step::Provider | Step::Protocol | Step::Auth | Step::Model
        )
        .then_some(&self.picker)
    }

    pub(super) fn prompt(&self) -> (Cow<'_, str>, usize) {
        match self.step {
            Step::Region | Step::Base | Step::Version => self.field.display(false),
            Step::Key => self.field.display(true),
            Step::Provider | Step::Protocol | Step::Auth | Step::Model => {
                (Cow::Borrowed(&self.picker.query), self.picker.query.len())
            }
            Step::Discover => (Cow::Borrowed(""), 0),
        }
    }

    pub(super) fn hint(&self, rows: &[(String, String)], start: usize, end: usize) -> String {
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

    pub(super) fn poll(&mut self) -> Option<Polled> {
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

    pub(super) fn save(self) -> crate::Result<crate::model::Model> {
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
mod tests {
    use super::*;
    use crate::terminal::{Action, State};
    use crossterm::event::KeyModifiers;
    use std::io::{Read, Write};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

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

    /// Types `id` at a provider step and confirms the row whose key it is, so a
    /// query that also matches a neighbour still lands on the wanted entry.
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

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap()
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

    fn settle(connect: &mut Connect) -> Polled {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            match connect.poll() {
                Some(polled) => break polled,
                None => assert!(Instant::now() < deadline, "discovery never finished"),
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn rows(connect: &Connect) -> Vec<(String, String)> {
        connect
            .picker()
            .map(|picker| {
                picker
                    .matches()
                    .into_iter()
                    .map(|index| {
                        let choice = &picker.items[index];
                        (choice.label.clone(), choice.note.clone())
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn wizard_prompts_follow_the_interface_language() {
        let _guard = crate::i18n::scoped(crate::i18n::Lang::En);
        let runtime = runtime();
        let mut connect = Connect::start(runtime.handle().clone());
        let entries = rows(&connect);
        assert!(
            entries
                .iter()
                .any(|(label, _)| label == "Ollama (OpenAI-compatible)"),
            "{entries:?}"
        );
        assert!(
            connect
                .hint(&entries, 1, entries.len())
                .starts_with("select provider")
        );
        insert(&mut connect, "ollama");
        assert_eq!(rows(&connect)[0].0, "Ollama (OpenAI-compatible)");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(
            connect.step,
            Step::Base,
            "a compatible preset goes straight to the address"
        );
        assert_eq!(
            connect.hint(&[], 1, 0),
            "Base URL · Enter confirm · Ctrl-U clear · Esc cancel"
        );
        ctrl(&mut connect, KeyCode::Char('u'));
        insert(&mut connect, "ftp://host/v1");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert!(
            connect
                .notice
                .as_deref()
                .is_some_and(|notice| notice.contains("invalid Base URL")),
            "{:?}",
            connect.notice
        );
        ctrl(&mut connect, KeyCode::Char('u'));
        insert(&mut connect, "http://127.0.0.1:11434/v1");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(connect.step, Step::Key);
        assert!(
            connect
                .hint(&[], 1, 0)
                .starts_with("API Key · supports $ENV references ·")
        );
    }

    #[test]
    fn provider_step_filters_prefills_base_url_and_ctrl_u_clears_it() {
        let runtime = runtime();
        let mut connect = Connect::start(runtime.handle().clone());
        assert_eq!(connect.step, Step::Provider);
        assert_eq!(
            connect.picker().unwrap().items.len(),
            profiles::PROVIDERS.len()
        );
        let entries = rows(&connect);
        assert!(
            entries.iter().any(|(label, _)| label == "OpenAI"),
            "the preset list names OpenAI first: {entries:?}"
        );
        assert!(
            connect
                .hint(&entries, 1, entries.len())
                .contains("选择供应商 [1-")
        );
        insert(&mut connect, "OLLA");
        let entries = rows(&connect);
        assert_eq!(
            entries
                .iter()
                .map(|(label, _)| label.as_str())
                .collect::<Vec<_>>(),
            ["Ollama（OpenAI 兼容）", "Ollama 原生"],
            "search is case-insensitive over labels"
        );
        assert!(
            connect
                .hint(&entries, 1, 2)
                .contains("选择供应商 [OLLA] [1-2/2]")
        );
        assert!(matches!(
            ctrl(&mut connect, KeyCode::Char('u')),
            Outcome::Keep
        ));
        assert!(connect.picker.query.is_empty());

        let mut selected = 0;
        insert(&mut connect, "ollama");
        assert!(matches!(
            connect.key(
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                &mut selected
            ),
            Outcome::Keep
        ));
        assert_eq!(connect.step, Step::Base);
        assert_eq!(connect.field.text, "http://127.0.0.1:11434/v1");
        assert_eq!(connect.field.cursor, connect.field.text.len());
        let (shown, cursor) = connect.prompt();
        assert_eq!(shown, "http://127.0.0.1:11434/v1");
        assert_eq!(cursor, shown.len());
        assert!(connect.picker().is_none(), "text steps have no list");
        let hint = connect.hint(&[], 1, 0);
        assert!(
            hint.contains("Base URL") && hint.contains("Esc 取消"),
            "{hint}"
        );

        key(&mut connect, KeyCode::Char('u'));
        assert_eq!(
            connect.field.text, "http://127.0.0.1:11434/v1u",
            "plain u is text"
        );
        assert!(matches!(
            ctrl(&mut connect, KeyCode::Char('u')),
            Outcome::Keep
        ));
        assert_eq!(connect.field.text, "", "Ctrl-U clears the prefill");
        assert_eq!(connect.field.cursor, 0);
        insert(&mut connect, "http://127.0.0.1:11434/v1");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(connect.step, Step::Key, "a loopback address needs no key");
        assert!(connect.field.text.is_empty() && connect.field.cursor == 0);
        assert!(connect.hint(&[], 1, 0).starts_with("API Key · "));
    }

    #[test]
    fn base_url_must_be_a_valid_endpoint() {
        let runtime = runtime();
        let mut connect = Connect::start(runtime.handle().clone());
        pick(&mut connect, "custom");
        assert_eq!(connect.step, Step::Base);
        assert_eq!(connect.field.text, "", "custom has no prefill");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(connect.step, Step::Base);
        let notice = connect.notice.clone().unwrap();
        assert!(notice.contains("请输入 Base URL"), "{notice}");
        assert!(connect.hint(&[], 1, 0).starts_with(&notice));

        insert(&mut connect, "ftp://host/v1");
        assert!(connect.notice.is_none(), "editing clears the notice");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(connect.step, Step::Base);
        assert!(connect.notice.as_deref().unwrap().contains("无效"));
        key(&mut connect, KeyCode::Backspace);
        assert!(connect.notice.is_none());
        assert!(matches!(
            ctrl(&mut connect, KeyCode::Char('u')),
            Outcome::Keep
        ));
        assert!(connect.field.text.is_empty());

        insert(&mut connect, "host/v1");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(connect.step, Step::Base, "a bare host is not a URL");
        assert!(
            connect
                .notice
                .as_deref()
                .is_some_and(|notice| notice.contains("无效"))
        );
        assert!(matches!(
            ctrl(&mut connect, KeyCode::Char('u')),
            Outcome::Keep
        ));
        insert(&mut connect, "https://example.org/v1/");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(connect.step, Step::Key);
        assert_eq!(
            connect.base, "https://example.org/v1",
            "trailing slash is dropped"
        );
        assert!(!connect.reuse, "nothing is stored for this provider yet");
    }

    #[test]
    fn base_url_loses_a_copied_endpoint_path() {
        let runtime = runtime();
        let connect = at_key_step(
            &runtime,
            "custom",
            Some(" https://example.org/v1/chat/completions/ "),
        );
        assert_eq!(connect.base, "https://example.org/v1");

        let mut connect = Connect::start(runtime.handle().clone());
        pick(&mut connect, "custom");
        insert(&mut connect, "https://example.org/models");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(
            connect.step,
            Step::Key,
            "{}",
            connect.notice.clone().unwrap_or_default()
        );
        assert_eq!(connect.base, "https://example.org");
    }

    #[test]
    fn discovery_adopts_the_v1_base_of_a_bare_host() {
        let runtime = runtime();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            for (status, body) in [
                ("404 Not Found", ""),
                ("200 OK", r#"{"data":[{"id":"a-model"}]}"#),
            ] {
                let (mut socket, _) = listener.accept().unwrap();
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
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        let mut connect = at_key_step(&runtime, "custom", Some(&origin));
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(connect.step, Step::Discover);
        assert!(matches!(settle(&mut connect), Polled::Ready));
        assert_eq!(connect.base, format!("{origin}/v1"));
        assert_eq!(
            connect.pending.as_ref().map(profiles::Pending::base_url),
            Some(format!("{origin}/v1").as_str())
        );
        assert_eq!(rows(&connect)[0].0, "a-model");
        handle.join().unwrap();
    }

    #[test]
    fn grapheme_edits_in_connect_picker_and_field() {
        let runtime = runtime();
        let mut connect = Connect::start(runtime.handle().clone());
        let emoji = "👩‍⚕️";
        insert(&mut connect, &format!("a{emoji}"));
        key(&mut connect, KeyCode::Backspace);
        assert_eq!(connect.prompt().0, "a");

        connect.step = Step::Base;
        insert(&mut connect, &format!("a{emoji}{emoji}z"));
        key(&mut connect, KeyCode::Home);
        key(&mut connect, KeyCode::Right);
        key(&mut connect, KeyCode::Right);
        assert_eq!(connect.field.cursor, 1 + emoji.len());
        let (text, cursor) = connect.prompt();
        let wrapped = crate::terminal::wrap_prompt_lines(&text, cursor, 16, 2, None, false);
        assert_eq!((wrapped.cursor_row, wrapped.cursor_col), (0, 5));
        key(&mut connect, KeyCode::Left);
        assert_eq!(connect.field.cursor, 1);
        key(&mut connect, KeyCode::Delete);
        assert_eq!(connect.field.text, format!("a{emoji}z"));
        key(&mut connect, KeyCode::Right);
        key(&mut connect, KeyCode::Backspace);
        assert_eq!((&*connect.field.text, connect.field.cursor), ("az", 1));

        connect.field = Field::new("👩⚕️");
        key(&mut connect, KeyCode::Left);
        key(&mut connect, KeyCode::Char('\u{200d}'));
        assert_eq!((&*connect.field.text, connect.field.cursor), (emoji, emoji.len()));
    }

    #[test]
    fn key_step_masks_input_and_escape_cancels_every_step() {
        let runtime = runtime();
        let mut connect = Connect::start(runtime.handle().clone());
        assert!(matches!(key(&mut connect, KeyCode::Esc), Outcome::Cancel));

        let mut connect = Connect::start(runtime.handle().clone());
        insert(&mut connect, "custom");
        enter(&mut connect);
        assert!(matches!(key(&mut connect, KeyCode::Esc), Outcome::Cancel));
        assert!(connect.job.is_none(), "nothing leaves without Enter");

        let mut connect = at_key_step(&runtime, "custom", Some("https://example.org/v1"));
        insert(&mut connect, "sk-live-secret");
        let (shown, cursor) = connect.prompt();
        assert_eq!(shown, "••••••••••••••");
        assert_eq!(cursor, shown.len());
        assert!(!shown.contains("secret"));
        let hint = connect.hint(&[], 1, 0);
        assert!(
            hint.contains("API Key") && hint.contains("留空则不发送"),
            "{hint}"
        );
        key(&mut connect, KeyCode::Left);
        key(&mut connect, KeyCode::Left);
        let (shown, cursor) = connect.prompt();
        assert_eq!(cursor, shown.len() - 2 * "•".len());
        key(&mut connect, KeyCode::Backspace);
        key(&mut connect, KeyCode::Delete);
        assert_eq!(connect.field.text, "sk-live-sect");
        assert_eq!(connect.prompt().0, "•".repeat("sk-live-sect".len()));
        key(&mut connect, KeyCode::Home);
        key(&mut connect, KeyCode::Char('$'));
        assert_eq!(connect.field.text, "$sk-live-sect");
        insert(&mut connect, "\x1b\n\r\t");
        assert_eq!(
            connect.field.text, "$sk-live-sect",
            "control codes never enter the key"
        );
        assert!(matches!(
            ctrl(&mut connect, KeyCode::Char('c')),
            Outcome::Cancel
        ));

        let mut connect = at_key_step(&runtime, "ollama-openai", None);
        insert(&mut connect, "$MOCK_TOKEN");
        assert_eq!(connect.prompt().0, "•••••••••••");
        assert!(matches!(key(&mut connect, KeyCode::Esc), Outcome::Cancel));
    }

    #[test]
    fn invalid_key_is_reported_without_echoing_it() {
        let runtime = runtime();
        let mut connect = at_key_step(&runtime, "custom", Some("http://example.org/v1"));
        insert(&mut connect, "secret-with-\u{7f}?no");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(
            connect.step,
            Step::Key,
            "a remote HTTP address cannot take a key"
        );
        assert_eq!(
            connect.field.text, "secret-with-?no",
            "the input stays editable, minus control codes"
        );
        assert_eq!(connect.field.cursor, connect.field.text.len());
        let notice = connect.notice.clone().unwrap();
        assert!(!notice.contains("secret-with"), "{notice}");
        assert!(!connect.hint(&[], 1, 0).contains("secret-with"));
        assert!(connect.job.is_none());

        let mut connect = at_key_step(&runtime, "ollama-openai", None);
        insert(&mut connect, "$NOT_A_VALID_NAME-1");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(connect.step, Step::Key);
        assert!(connect.job.is_none());
        assert!(connect.notice.is_some());
    }

    #[test]
    fn failed_discovery_leaves_manual_entry_available() {
        let runtime = runtime();
        let port = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };
        let mut connect = at_key_step(
            &runtime,
            "custom",
            Some(&format!("http://127.0.0.1:{port}/v1")),
        );
        assert!(
            matches!(enter(&mut connect), Outcome::Keep),
            "an empty key is allowed"
        );
        assert_eq!(connect.step, Step::Discover);
        assert!(
            connect.field.text.is_empty(),
            "the key moved into the pending profile"
        );
        assert!(connect.discovering());
        let hint = connect.hint(&[], 1, 0);
        assert!(
            hint.starts_with("发现模型中 ") && hint.ends_with("Esc 取消"),
            "{hint}"
        );
        assert!(matches!(
            key(&mut connect, KeyCode::Char('x')),
            Outcome::Keep
        ));
        assert!(matches!(
            connect.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &mut 0),
            Outcome::Keep
        ));
        assert_eq!(
            connect.step,
            Step::Discover,
            "typing during discovery is ignored"
        );

        let Polled::Failed(error) = settle(&mut connect) else {
            panic!("a closed port must fail");
        };
        assert!(!error.is_empty() && !error.contains("127.0.0.1"), "{error}");
        assert!(!connect.discovering());
        assert_eq!(connect.step, Step::Model);
        assert!(connect.failed && connect.picker().unwrap().items.is_empty());
        let hint = connect.hint(&[], 1, 0);
        assert!(
            hint.contains("未发现模型")
                && hint.contains("输入模型 ID")
                && hint.contains("Esc 取消"),
            "{hint}"
        );
        assert!(
            matches!(enter(&mut connect), Outcome::Keep),
            "an empty ID saves nothing"
        );
        insert(&mut connect, " manual/model ");
        assert!(
            connect
                .hint(&[], 1, 0)
                .starts_with("未发现模型 [ manual/model ]")
        );
        assert!(matches!(enter(&mut connect), Outcome::Save));
        assert_eq!(connect.chosen.as_deref(), Some("manual/model"));
        assert!(
            connect.pending.is_some(),
            "a manual ID still saves after a failure"
        );
    }

    #[test]
    fn connect_rejects_leading_slash_model_id_and_keeps_middle_slash() {
        let runtime = runtime();
        let port = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };
        let mut connect = at_key_step(
            &runtime,
            "custom",
            Some(&format!("http://127.0.0.1:{port}/v1")),
        );
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        let Polled::Failed(_) = settle(&mut connect) else {
            panic!("expected failed discovery");
        };
        insert(&mut connect, "/mo");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert!(connect.chosen.is_none(), "slash command must not be saved as model id");
        let notice = connect.notice.as_deref().unwrap_or_default();
        assert!(notice.contains("不能以 / 开头"), "expected slash notice, got {notice:?}");

        ctrl(&mut connect, KeyCode::Char('u'));
        insert(&mut connect, "deepseek-ai/DeepSeek-R1");
        assert!(matches!(enter(&mut connect), Outcome::Save));
        assert_eq!(connect.chosen.as_deref(), Some("deepseek-ai/DeepSeek-R1"));
    }

    #[test]
    fn connect_discovery_auth_401_403_shows_clear_auth_hint() {
        assert!(is_discovery_auth_error("model list HTTP status 401"));
        assert!(is_discovery_auth_error("model list HTTP status 403"));
        assert!(!is_discovery_auth_error("model list HTTP status 404"));
        assert!(!is_discovery_auth_error("model list HTTP status 500"));

        for status in ["401 Unauthorized", "403 Forbidden"] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let resp = format!(
                "HTTP/1.1 {status}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
            );
            let server = std::thread::spawn(move || {
                if let Ok((mut stream, _)) = listener.accept() {
                    let mut buf = [0u8; 1024];
                    let _ = stream.read(&mut buf);
                    let _ = stream.write_all(resp.as_bytes());
                }
            });
            let runtime = runtime();
            let mut connect = at_key_step(
                &runtime,
                "custom",
                Some(&format!("http://127.0.0.1:{}/v1", addr.port())),
            );
            assert!(matches!(enter(&mut connect), Outcome::Keep));
            let Polled::Failed(error) = settle(&mut connect) else {
                panic!("expected auth failure for {status}");
            };
            let _ = server.join();
            assert!(is_discovery_auth_error(&error), "unexpected error: {error}");
            assert!(connect.auth_failed, "auth_failed must be set for {status}");
            let hint = connect.hint(&[], 1, 0);
            assert!(
                hint.contains("鉴权失败：API Key 无效或与接口地址不匹配，按 Esc 返回重填"),
                "hint for {status}: {hint}"
            );
        }
    }

    #[test]
    fn tri18_ctrl_s_on_overlong_model_id_keeps_notice_until_edit() {
        let runtime = runtime();
        let port = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };
        let mut connect = at_key_step(
            &runtime,
            "custom",
            Some(&format!("http://127.0.0.1:{port}/v1")),
        );
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(connect.step, Step::Discover);
        let Polled::Failed(_) = settle(&mut connect) else {
            panic!("a closed port must fail");
        };
        assert_eq!(connect.step, Step::Model);
        assert!(connect.notice.is_none());

        insert(&mut connect, &"x".repeat(MODEL_ID_LIMIT + 1));
        assert!(connect.notice.is_none());
        assert!(matches!(ctrl(&mut connect, KeyCode::Char('s')), Outcome::Keep));
        assert!(connect.chosen.is_none(), "an overlong ID must not save");
        let notice = connect.notice.as_deref().unwrap_or_default();
        assert!(
            notice.contains(&MODEL_ID_LIMIT.to_string()) && !notice.is_empty(),
            "Ctrl+S must keep the overlong notice: {notice:?}"
        );

        key(&mut connect, KeyCode::Backspace);
        assert!(
            connect.notice.is_none(),
            "editing clears the notice"
        );
        assert_eq!(connect.picker.query.len(), MODEL_ID_LIMIT);
    }

    #[test]
    fn escape_during_discovery_aborts_the_request() {
        let runtime = runtime();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let mut connect = at_key_step(&runtime, "custom", Some(&base));
        let (started, began) = mpsc::channel();
        let (closed, finished) = mpsc::channel();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut chunk = [0u8; 512];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                let read = stream.read(&mut chunk).unwrap();
                assert!(read > 0, "the client closed before sending the request");
                request.extend_from_slice(&chunk[..read]);
            }
            assert!(
                request.starts_with(b"GET /v1/models HTTP/1.1"),
                "{request:?}"
            );
            assert!(
                request.windows(13).all(|w| w != b"authorization"),
                "{request:?}"
            );
            started.send(()).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(4)))
                .unwrap();
            let eof = stream
                .read(&mut chunk)
                .map(|read| read == 0)
                .unwrap_or(false);
            closed.send(eof).unwrap();
        });
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(connect.step, Step::Discover);
        assert!(connect.poll().is_none(), "the server never answers");
        began.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(key(&mut connect, KeyCode::Esc), Outcome::Cancel));
        drop(connect);
        assert!(
            finished.recv_timeout(Duration::from_secs(10)).unwrap(),
            "the server must observe the socket close"
        );
    }

    #[test]
    fn highlighted_model_wins_on_enter_while_ctrl_s_uses_raw_input() {
        let runtime = runtime();
        let mut connect = Connect::start(runtime.handle().clone());
        connect.step = Step::Model;
        connect.picker = Picker::models(&["mini".into(), "mini-preview".into()]);
        insert(&mut connect, "mini");
        assert!(matches!(connect.choose(0), Outcome::Save));
        assert_eq!(connect.chosen.as_deref(), Some("mini"));
        assert!(matches!(connect.choose(1), Outcome::Save));
        assert_eq!(
            connect.chosen.as_deref(),
            Some("mini-preview"),
            "Enter saves the highlighted model even when the query also matches another model exactly"
        );
        insert(&mut connect, "-pre");
        assert!(matches!(
            ctrl(&mut connect, KeyCode::Char('s')),
            Outcome::Save
        ));
        assert_eq!(connect.chosen.as_deref(), Some("mini-pre"));
    }

    #[test]
    fn model_list_is_searchable_and_enter_saves_the_selection() {
        let runtime = runtime();
        let mut connect = Connect::start(runtime.handle().clone());
        connect.step = Step::Model;
        connect.picker = Picker::models(&["b-model".to_owned(), "a-model".to_owned()]);
        let mut selected = 0;
        connect.key(
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            &mut selected,
        );
        assert_eq!(selected, 1);
        let entries = rows(&connect);
        assert_eq!(entries[1].0, "a-model");
        assert!(
            connect
                .hint(&entries, 1, 2)
                .contains("选择模型 [1-2/2] ↑↓ 选择 · Enter 保存")
        );
        assert!(connect.hint(&entries, 1, 2).contains("直接输入模型 ID"));
        insert(&mut connect, "B");
        assert_eq!(rows(&connect)[0].0, "b-model");
        assert!(matches!(enter(&mut connect), Outcome::Save));
        assert_eq!(connect.chosen.as_deref(), Some("b-model"));
        connect.insert("zz", &mut selected);
        assert!(rows(&connect).is_empty());
        let hint = connect.hint(&[], 1, 0);
        assert!(
            hint.contains("无匹配") && hint.contains("输入模型 ID"),
            "{hint}"
        );
        assert!(matches!(enter(&mut connect), Outcome::Save));
        assert_eq!(
            connect.chosen.as_deref(),
            Some("Bzz"),
            "the query is saved exactly as typed"
        );
        connect.insert(&"x".repeat(MODEL_ID_LIMIT + 1), &mut selected);
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert!(connect.notice.as_deref().unwrap().contains("模型 ID"));
        assert_eq!(
            connect.chosen.as_deref(),
            Some("Bzz"),
            "a rejected ID keeps the last choice"
        );
    }

    #[test]
    fn wizard_state_stays_out_of_draft_history_and_renders_masked() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut state = State {
            connect: Some(Connect::start(runtime.handle().clone())),
            ..State::default()
        };
        state.insert("ollama-opena");
        assert!(state.draft.is_empty() && state.candidates().is_empty() && state.menu().is_none());
        assert_eq!(
            state.entries().len(),
            1,
            "the provider list replaces the menu"
        );
        assert!(matches!(
            state.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            Action::None
        ));
        state.insert("/connect secret");
        assert!(state.draft.is_empty(), "typing never reaches the draft");
        assert!(state.history.is_empty());
        assert!(matches!(
            state.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            Action::None
        ));
        assert_eq!(state.connect.as_ref().unwrap().step, Step::Key);
        state.insert("mock-secret");
        assert!(state.entries().is_empty(), "text steps have no rows");

        let mut out = crate::terminal::Screen::new(Vec::new(), false);
        crate::terminal::plain_input(&mut out, &mut state).unwrap();
        let text = String::from_utf8(out.writer).unwrap();
        assert!(
            text.contains("•••••••••••") && !text.contains("mock-secret"),
            "{text:?}"
        );
        assert!(
            text.contains("API Key") && text.ends_with("› •••••••••••"),
            "{text:?}"
        );
        let mut out = crate::terminal::Screen::new(Vec::new(), true);
        crate::terminal::draw_input_row(&mut out, &mut state).unwrap();
        let text = String::from_utf8_lossy(&out.writer).into_owned();
        assert!(
            text.contains("•••••••••••") && !text.contains("mock-secret"),
            "{text:?}"
        );
        assert!(
            text.contains("API Key") && !text.contains("就绪"),
            "{text:?}"
        );

        assert!(matches!(
            state.key(KeyEvent::new(KeyCode::F(6), KeyModifiers::NONE)),
            Action::None
        ));
        assert!(matches!(
            state.key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)),
            Action::None
        ));
        assert!(state.connect.is_some());
        assert!(matches!(
            state.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            Action::None
        ));
        assert!(state.connect.is_none() && state.selected == 0);
        assert!(state.entries().is_empty() && state.history.is_empty());
        state.insert("/help");
        assert_eq!(state.draft, "/help", "the draft works again after cancel");

        state.connect = Some(Connect::start(runtime.handle().clone()));
        assert!(matches!(
            state.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Action::None
        ));
        assert!(state.connect.is_none(), "Ctrl+C cancels instead of exiting");
        state.insert("x");
        assert_eq!(state.draft, "/helpx", "the draft survives the wizard");

        let mut state = State {
            connect: Some(Connect::start(runtime.handle().clone())),
            ..State::default()
        };
        state.insert("custom-nativ");
        state.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(state.connect.as_ref().unwrap().step, Step::Protocol);
        state.insert("chat");
        state.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(state.connect.as_ref().unwrap().step, Step::Base);
        state.insert("http://127.0.0.1:11434/v1");
        state.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(state.connect.as_ref().unwrap().step, Step::Key);
        assert!(matches!(
            state.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            Action::None
        ));
        assert!(
            state.connect.is_none(),
            "Esc leaves the wizard from every step"
        );
    }

    /// Answers one request on `listener` with `body`, after `check` saw the headers.
    fn serve_once(
        listener: std::net::TcpListener,
        status: &'static str,
        body: String,
        check: impl FnOnce(&str) + Send + 'static,
    ) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = Vec::new();
            let mut byte = [0];
            while !request.ends_with(b"\r\n\r\n") {
                socket.read_exact(&mut byte).unwrap();
                request.push(byte[0]);
            }
            check(std::str::from_utf8(&request).unwrap());
            write!(
                socket,
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        })
    }

    /// A port nothing listens on, for a discovery that must fail.
    fn closed_port() -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    }

    fn step_key(
        connect: &mut Connect,
        code: KeyCode,
        modifiers: KeyModifiers,
        selected: &mut usize,
    ) -> Outcome {
        connect.key(KeyEvent::new(code, modifiers), selected)
    }

    #[test]
    fn native_presets_ask_for_a_key_and_list_with_their_own_headers() {
        let runtime = runtime();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let handle = serve_once(
            listener,
            "200 OK",
            r#"{"data":[{"id":"claude-sonnet-4-5"}],"has_more":false}"#.to_owned(),
            |request| {
                assert!(request.starts_with("GET /v1/models HTTP/1.1"), "{request}");
                let lower = request.to_ascii_lowercase();
                assert!(
                    lower.contains("\nx-api-key: sk-ant-fixture\r\n"),
                    "{request}"
                );
                assert!(lower.contains("\nanthropic-version: "), "{request}");
                assert!(!lower.contains("authorization"), "{request}");
                assert!(lower.contains("accept: application/json"), "{request}");
            },
        );
        let mut connect = Connect::start(runtime.handle().clone());
        insert(&mut connect, "anthropic");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(connect.step, Step::Base);
        assert_eq!(connect.field.text, "https://api.anthropic.com/v1");
        ctrl(&mut connect, KeyCode::Char('u'));
        insert(&mut connect, &format!("{origin}/v1/messages"));
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(
            connect.step,
            Step::Key,
            "a preset with a pinned protocol asks for nothing between the address and the key"
        );
        assert_eq!(connect.base, format!("{origin}/v1/messages"));
        let hint = connect.hint(&[], 1, 0);
        assert!(
            hint.starts_with("API Key · ") && hint.contains("留空则不发送"),
            "{hint}"
        );
        assert!(
            matches!(enter(&mut connect), Outcome::Keep),
            "an empty key stays"
        );
        assert_eq!(connect.step, Step::Key);
        assert!(connect.job.is_none());
        assert!(
            connect
                .notice
                .as_deref()
                .is_some_and(|notice| notice.contains("此协议需要 API Key")),
            "{:?}",
            connect.notice
        );
        insert(&mut connect, "sk-ant-fixture");
        assert_eq!(connect.prompt().0, "•".repeat("sk-ant-fixture".len()));
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(connect.step, Step::Discover);
        assert!(connect.hint(&[], 1, 0).starts_with("发现模型中 "));
        assert!(matches!(settle(&mut connect), Polled::Ready));
        assert_eq!(rows(&connect)[0].0, "claude-sonnet-4-5");
        assert_eq!(
            connect.pending.as_ref().map(profiles::Pending::api),
            Some(Api::Anthropic)
        );
        handle.join().unwrap();
    }

    #[test]
    fn azure_presets_require_https_then_version_auth_and_a_deployment() {
        let runtime = runtime();
        let mut connect = Connect::start(runtime.handle().clone());
        let mut selected = 0;
        insert(&mut connect, "azure-responses");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(connect.step, Step::Base);
        assert_eq!(connect.field.text, "", "the resource address is the user's");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        let notice = connect.notice.clone().unwrap();
        assert!(
            notice.contains("请输入 Base URL") && notice.contains("openai.azure.com"),
            "{notice}"
        );
        insert(&mut connect, "http://res.openai.azure.com");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(connect.step, Step::Base);
        assert!(
            connect
                .notice
                .as_deref()
                .is_some_and(|notice| notice.contains("Base URL 无效")),
            "a key only travels over HTTPS"
        );
        ctrl(&mut connect, KeyCode::Char('u'));
        insert(&mut connect, "https://res.openai.azure.com/");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(connect.step, Step::Version);
        assert_eq!(connect.base, "https://res.openai.azure.com");
        assert!(
            connect
                .hint(&[], 1, 0)
                .contains("留空用默认 2025-03-01-preview")
        );
        insert(&mut connect, "2024/10/01");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(connect.step, Step::Version);
        assert!(
            connect
                .notice
                .as_deref()
                .is_some_and(|notice| notice.contains("API 版本无效"))
        );
        assert_eq!(connect.field.text, "2024/10/01", "the input stays editable");
        ctrl(&mut connect, KeyCode::Char('u'));
        assert!(
            matches!(enter(&mut connect), Outcome::Keep),
            "an empty field keeps the default"
        );
        assert_eq!(connect.step, Step::Auth);
        assert_eq!(
            rows(&connect)
                .iter()
                .map(|(label, _)| label.as_str())
                .collect::<Vec<_>>(),
            ["api-key", "bearer"]
        );
        let entries = rows(&connect);
        assert!(connect.hint(&entries, 1, 2).starts_with("认证方式 [1-2/2]"));
        assert!(connect.options.api_version.is_none());
        // bearer: the key step takes the token, and it is required.
        assert!(matches!(
            step_key(
                &mut connect,
                KeyCode::Down,
                KeyModifiers::NONE,
                &mut selected
            ),
            Outcome::Keep
        ));
        assert!(matches!(
            step_key(
                &mut connect,
                KeyCode::Enter,
                KeyModifiers::NONE,
                &mut selected
            ),
            Outcome::Keep
        ));
        assert_eq!(connect.step, Step::Key);
        assert!(connect.hint(&[], 1, 0).starts_with("API Key · "));
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert!(connect.job.is_none());
        assert!(
            connect
                .notice
                .as_deref()
                .is_some_and(|notice| notice.contains("此协议需要 API Key"))
        );
        insert(&mut connect, "azure-fixture-key");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(
            connect.step,
            Step::Model,
            "Azure has no listing: the deployment is typed"
        );
        assert!(connect.manual && connect.job.is_none() && connect.pending.is_some());
        assert_eq!(connect.options.auth, Some(wire::AuthMode::Bearer));
        let hint = connect.hint(&[], 1, 0);
        assert!(
            hint.contains("部署名") && hint.contains("Esc 取消"),
            "{hint}"
        );
        insert(&mut connect, "dep/loy");
        assert!(
            matches!(enter(&mut connect), Outcome::Keep),
            "a deployment never carries a slash"
        );
        assert!(
            connect
                .notice
                .as_deref()
                .is_some_and(|notice| notice.contains("模型 ID 对此协议无效"))
        );
        assert!(matches!(
            step_key(
                &mut connect,
                KeyCode::Char('u'),
                KeyModifiers::CONTROL,
                &mut selected
            ),
            Outcome::Keep
        ));
        insert(&mut connect, "gpt-4o");
        assert!(matches!(enter(&mut connect), Outcome::Save));
        assert_eq!(connect.chosen.as_deref(), Some("gpt-4o"));

        // The chat preset defaults to the chat version and the api-key auth.
        let mut connect = Connect::start(runtime.handle().clone());
        insert(&mut connect, "azure");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        insert(&mut connect, "https://res.openai.azure.com");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(connect.step, Step::Version);
        assert!(connect.hint(&[], 1, 0).contains("留空用默认 2024-10-21"));
        insert(&mut connect, "2025-01-01-preview");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(connect.step, Step::Auth);
        assert!(matches!(
            step_key(
                &mut connect,
                KeyCode::Enter,
                KeyModifiers::NONE,
                &mut selected
            ),
            Outcome::Keep
        ));
        assert_eq!(connect.step, Step::Key, "api-key is the first choice");
        insert(&mut connect, "k");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(connect.step, Step::Model);
        assert_eq!(
            connect.options.api_version.as_deref(),
            Some("2025-01-01-preview")
        );
        assert_eq!(connect.options.auth, Some(wire::AuthMode::ApiKey));
        assert_eq!(
            connect.pending.as_ref().map(profiles::Pending::api),
            Some(Api::Azure)
        );
    }

    #[test]
    fn bedrock_derives_its_root_from_the_region_and_never_asks_for_aws_secrets() {
        let runtime = runtime();
        let mut connect = Connect::start(runtime.handle().clone());
        let mut selected = 0;
        insert(&mut connect, "bedrock");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(
            connect.step,
            Step::Region,
            "no address: the root follows the region"
        );
        assert!(connect.hint(&[], 1, 0).starts_with("AWS 区域"));
        insert(&mut connect, "us-east");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(connect.step, Step::Region);
        assert!(
            connect
                .notice
                .as_deref()
                .is_some_and(|notice| notice.contains("AWS 区域无效"))
        );
        assert!(
            connect.pending.is_none(),
            "nothing is prepared on a bad region"
        );
        ctrl(&mut connect, KeyCode::Char('u'));
        insert(&mut connect, "us-east-1");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(connect.step, Step::Auth);
        assert_eq!(
            rows(&connect)
                .iter()
                .map(|(label, _)| label.as_str())
                .collect::<Vec<_>>(),
            ["sigv4", "bearer", "auto"]
        );
        let entries = rows(&connect);
        let hint = connect.hint(&entries, 1, 3);
        assert!(
            hint.contains("AWS_ACCESS_KEY_ID") && hint.contains("认证方式 [1-3/3]"),
            "{hint}"
        );
        // sigv4: the ambient AWS credentials sign; no key step exists.
        assert!(matches!(
            step_key(
                &mut connect,
                KeyCode::Enter,
                KeyModifiers::NONE,
                &mut selected
            ),
            Outcome::Keep
        ));
        assert_eq!(connect.step, Step::Model);
        assert!(connect.manual && connect.job.is_none() && connect.pending.is_some());
        assert_eq!(
            connect.base,
            "https://bedrock-runtime.us-east-1.amazonaws.com"
        );
        assert_eq!(connect.options.region.as_deref(), Some("us-east-1"));
        assert_eq!(connect.options.auth, Some(wire::AuthMode::Sigv4));
        assert!(
            connect
                .hint(&[], 1, 0)
                .contains("此协议不支持模型列表，请手动填写模型 ID")
        );
        let arn = "arn:aws:bedrock:us-east-1:123456789012:inference-profile/us.anthropic.claude-sonnet-4-5-20250929-v1:0";
        insert(&mut connect, arn);
        assert!(
            matches!(enter(&mut connect), Outcome::Save),
            "an inference profile ARN keeps its slashes"
        );
        assert_eq!(connect.chosen.as_deref(), Some(arn));

        // The cn partition, and a bearer token as the credential.
        let mut connect = Connect::start(runtime.handle().clone());
        insert(&mut connect, "bedrock");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        insert(&mut connect, "cn-north-1");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert!(matches!(
            step_key(
                &mut connect,
                KeyCode::Down,
                KeyModifiers::NONE,
                &mut selected
            ),
            Outcome::Keep
        ));
        assert!(matches!(
            step_key(
                &mut connect,
                KeyCode::Enter,
                KeyModifiers::NONE,
                &mut selected
            ),
            Outcome::Keep
        ));
        assert_eq!(connect.step, Step::Key);
        assert_eq!(
            connect.base,
            "https://bedrock-runtime.cn-north-1.amazonaws.com.cn"
        );
        assert!(connect.hint(&[], 1, 0).starts_with("Bearer 令牌"));
        assert!(
            matches!(enter(&mut connect), Outcome::Keep),
            "a token is required"
        );
        assert!(
            connect
                .notice
                .as_deref()
                .is_some_and(|notice| notice.contains("此协议需要 API Key"))
        );
        insert(&mut connect, "bedrock-bearer-fixture");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(connect.step, Step::Model);
        assert_eq!(connect.options.auth, Some(wire::AuthMode::Bearer));

        // `auto` pins nothing: the default auth applies at run time.
        let mut connect = Connect::start(runtime.handle().clone());
        insert(&mut connect, "bedrock");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        insert(&mut connect, "eu-west-1");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert!(matches!(
            step_key(
                &mut connect,
                KeyCode::Down,
                KeyModifiers::NONE,
                &mut selected
            ),
            Outcome::Keep
        ));
        assert!(matches!(
            step_key(
                &mut connect,
                KeyCode::Down,
                KeyModifiers::NONE,
                &mut selected
            ),
            Outcome::Keep
        ));
        assert!(matches!(
            step_key(
                &mut connect,
                KeyCode::Enter,
                KeyModifiers::NONE,
                &mut selected
            ),
            Outcome::Keep
        ));
        assert_eq!(connect.step, Step::Model, "{:?}", connect.notice);
        assert_eq!(connect.options.auth, None);
        assert_eq!(connect.options.region.as_deref(), Some("eu-west-1"));
        assert_eq!(
            connect.base,
            "https://bedrock-runtime.eu-west-1.amazonaws.com"
        );
    }

    #[test]
    fn custom_native_picks_a_protocol_and_legacy_custom_detects_without_pinning() {
        let runtime = runtime();
        let port = closed_port();
        let mut connect = Connect::start(runtime.handle().clone());
        insert(&mut connect, "custom-native");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(connect.step, Step::Protocol);
        assert_eq!(
            rows(&connect)
                .iter()
                .map(|(label, _)| label.as_str())
                .collect::<Vec<_>>(),
            [
                "chat",
                "responses",
                "anthropic",
                "gemini",
                "azure",
                "azure-responses",
                "ollama",
                "bedrock"
            ],
            "protocol labels are never translated"
        );
        assert!(
            connect
                .hint(&rows(&connect), 1, 8)
                .starts_with("选择协议 [1-8/8]")
        );
        insert(&mut connect, "zzz");
        assert!(connect.hint(&[], 1, 0).contains("无匹配"));
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(connect.step, Step::Protocol);
        assert!(
            connect
                .notice
                .as_deref()
                .is_some_and(|notice| notice.contains("请从列表中选择一项"))
        );
        assert!(connect.picker().is_some(), "the protocol step is a list");
        ctrl(&mut connect, KeyCode::Char('u'));
        insert(&mut connect, "gemini");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(connect.step, Step::Base);
        assert_eq!(connect.field.text, "", "no address is presumed");
        assert_eq!(connect.api, Api::Gemini);
        insert(&mut connect, &format!("http://127.0.0.1:{port}"));
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(connect.step, Step::Key, "Gemini needs a key");
        assert!(!connect.reuse, "nothing is saved for this entry yet");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert!(
            connect
                .notice
                .as_deref()
                .is_some_and(|notice| notice.contains("此协议需要 API Key"))
        );
        insert(&mut connect, "AIza-fixture");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(connect.step, Step::Discover);
        assert!(matches!(settle(&mut connect), Polled::Failed(_)));
        assert_eq!(connect.step, Step::Model);
        assert!(
            !connect.manual,
            "Gemini has a listing; this one merely failed"
        );
        assert!(connect.hint(&[], 1, 0).contains("未发现模型"));

        // Bedrock through `custom-native` asks for the region like the preset.
        let mut connect = Connect::start(runtime.handle().clone());
        insert(&mut connect, "custom-native");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        insert(&mut connect, "bedrock");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(connect.step, Step::Region);

        // A native address under the legacy entry is detected, never pinned, and
        // asks for none of the native steps.
        let mut connect = Connect::start(runtime.handle().clone());
        pick(&mut connect, "custom");
        insert(&mut connect, "https://res.openai.azure.com");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(
            connect.step,
            Step::Key,
            "no version or auth step for the legacy entry"
        );
        assert_eq!(connect.api, Api::Azure);
        assert!(!connect.pinned());
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert!(
            connect
                .notice
                .as_deref()
                .is_some_and(|notice| notice.contains("此协议需要 API Key"))
        );
        insert(&mut connect, "fixture-key");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(connect.step, Step::Model);
        assert!(connect.manual);
        let pending = connect.pending.as_ref().unwrap();
        assert_eq!(pending.base_url(), "https://res.openai.azure.com");
        assert!(
            pending.api() == Api::Azure,
            "the saved profile resolves the address at run time"
        );
    }

    #[test]
    fn native_steps_speak_the_interface_language() {
        let _guard = crate::i18n::scoped(crate::i18n::Lang::En);
        let runtime = runtime();
        let mut selected = 0;
        let mut connect = Connect::start(runtime.handle().clone());
        let entries = rows(&connect);
        assert!(
            entries
                .iter()
                .any(|(label, note)| label == "AWS Bedrock Converse"
                    && note == "enter the AWS region"),
            "{entries:?}"
        );
        assert!(
            entries
                .iter()
                .any(|(label, _)| label == "Custom native-protocol endpoint"),
            "{entries:?}"
        );
        insert(&mut connect, "custom-native");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert!(
            connect
                .hint(&rows(&connect), 1, 8)
                .starts_with("select protocol [1-8/8]")
        );
        insert(&mut connect, "azure");
        assert_eq!(rows(&connect).len(), 2, "azure and azure-responses");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(connect.step, Step::Base);
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert!(
            connect
                .notice
                .as_deref()
                .is_some_and(|notice| notice.starts_with("enter a Base URL, for example")),
            "{:?}",
            connect.notice
        );
        insert(&mut connect, "https://res.openai.azure.com");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(connect.step, Step::Version);
        assert!(connect.hint(&[], 1, 0).starts_with(
            "API version (YYYY-MM-DD, optionally -preview) · empty keeps the default 2024-10-21"
        ));
        insert(&mut connect, "x");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert!(
            connect
                .notice
                .as_deref()
                .is_some_and(|notice| notice.starts_with("invalid API version"))
        );
        assert!(matches!(
            step_key(
                &mut connect,
                KeyCode::Char('u'),
                KeyModifiers::CONTROL,
                &mut selected
            ),
            Outcome::Keep
        ));
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(connect.step, Step::Auth);
        let entries = rows(&connect);
        assert!(
            connect
                .hint(&entries, 1, 2)
                .starts_with("authentication [1-2/2] ↑↓ select · Enter confirm · Esc cancel")
        );
        assert!(matches!(
            step_key(
                &mut connect,
                KeyCode::Enter,
                KeyModifiers::NONE,
                &mut selected
            ),
            Outcome::Keep
        ));
        assert_eq!(connect.step, Step::Key);
        assert!(
            connect
                .hint(&[], 1, 0)
                .starts_with("API Key · supports $ENV references ·")
        );
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert!(
            connect
                .notice
                .as_deref()
                .is_some_and(|notice| notice.starts_with("this protocol needs an API key"))
        );
        insert(&mut connect, "k");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        let hint = connect.hint(&[], 1, 0);
        assert!(
            hint.contains("Azure routes by deployment") && hint.contains("Esc cancel"),
            "{hint}"
        );

        let mut connect = Connect::start(runtime.handle().clone());
        insert(&mut connect, "bedrock");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert!(
            connect
                .hint(&[], 1, 0)
                .starts_with("AWS region (e.g. us-east-1; empty reads AWS_REGION)")
        );
        insert(&mut connect, "us-east");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert!(
            connect
                .notice
                .as_deref()
                .is_some_and(|notice| notice.starts_with("invalid AWS region"))
        );
        assert!(matches!(
            step_key(
                &mut connect,
                KeyCode::Char('u'),
                KeyModifiers::CONTROL,
                &mut selected
            ),
            Outcome::Keep
        ));
        insert(&mut connect, "us-east-1");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        let entries = rows(&connect);
        let hint = connect.hint(&entries, 1, 3);
        assert!(
            hint.contains("credentials come from the AWS environment")
                && hint.contains("authentication [1-3/3]"),
            "{hint}"
        );
        assert!(matches!(
            step_key(
                &mut connect,
                KeyCode::Down,
                KeyModifiers::NONE,
                &mut selected
            ),
            Outcome::Keep
        ));
        assert!(matches!(
            step_key(
                &mut connect,
                KeyCode::Enter,
                KeyModifiers::NONE,
                &mut selected
            ),
            Outcome::Keep
        ));
        assert_eq!(connect.step, Step::Key);
        assert!(
            connect
                .hint(&[], 1, 0)
                .starts_with("Bearer token · $ENV references supported")
        );
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        insert(&mut connect, "t");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert!(
            connect
                .hint(&[], 1, 0)
                .contains("this protocol has no model listing; type the model ID")
        );
    }

    #[test]
    fn macos_paste_over_default_and_clean_base_url_enter_advances() {
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let mut connect = Connect::start(rt.handle().clone());
        let mut selected = 0;
        // Pick openai (pre-filled https://api.openai.com/v1)
        connect.insert("openai", &mut selected);
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(connect.step, Step::Base);
        // Pasting a full URL replaces untouched preset default instead of concatenating
        connect.insert("https://tsen.ai-union.club/v1\n", &mut selected);
        assert_eq!(connect.field.text, "https://tsen.ai-union.club/v1");
        assert!(matches!(enter(&mut connect), Outcome::Keep));
        assert_eq!(connect.step, Step::Key);
        assert_eq!(connect.base, "https://tsen.ai-union.club/v1");

        // Bare host, zero-width spaces, quotes, and full-width Chinese IME colons clean cleanly
        assert_eq!(clean_user_base_url("tsen.ai-union.club/v1"), "https://tsen.ai-union.club/v1");
        assert_eq!(clean_user_base_url("`\"https：//api.example.com/v1\u{200B}\"`"), "https://api.example.com/v1");
        assert_eq!(clean_user_base_url("localhost:11434/v1"), "http://localhost:11434/v1");
        assert_eq!(clean_user_base_url("ftp://host/v1"), "ftp://host/v1");
    }
}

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
