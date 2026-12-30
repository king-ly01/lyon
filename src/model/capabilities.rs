//! Family defaults and 3-layer adaptive reasoning effort detection.
//! Gate image input on vision verification, not this hint.
use super::Api;
use crate::Effort;
use std::collections::HashMap;
use std::sync::{LazyLock, RwLock};

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub(crate) struct ModelCapabilities {
    pub context_window: u64,
    pub supports_vision: bool,
    pub supports_parallel_tools: bool,
    pub supports_reasoning: bool,
    pub supports_prompt_cache: bool,
    pub prefer_responses: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EffortMode {
    /// Model does not support configurable reasoning effort.
    Unsupported,
    /// Model always reasons and exposes no user-tunable levels (e.g. deepseek-reasoner).
    FixedOn,
    /// Binary on/off thinking toggle (e.g. Ollama qwen3/deepseek-r1).
    Binary,
    /// Discrete vendor-native effort levels.
    Levels,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EffortSpec {
    pub mode: EffortMode,
    pub levels: Vec<Effort>,
    pub default: Effort,
    pub source: &'static str,
}

impl EffortSpec {
    pub(crate) fn unsupported(source: &'static str) -> Self {
        Self { mode: EffortMode::Unsupported, levels: Vec::new(), default: Effort::None, source }
    }

    pub(crate) fn fixed_on(source: &'static str) -> Self {
        Self { mode: EffortMode::FixedOn, levels: Vec::new(), default: Effort::None, source }
    }

    pub(crate) fn binary(default: Effort, source: &'static str) -> Self {
        let default = if default == Effort::None { Effort::None } else { Effort::High };
        Self { mode: EffortMode::Binary, levels: vec![Effort::None, Effort::High], default, source }
    }

    pub(crate) fn levels(levels: &[Effort], default: Effort, source: &'static str) -> Self {
        Self { mode: EffortMode::Levels, levels: levels.to_vec(), default, source }
    }

    pub(crate) fn is_configurable(&self) -> bool {
        matches!(self.mode, EffortMode::Binary | EffortMode::Levels) && !self.levels.is_empty()
    }

    pub(crate) fn display_label(&self, effort: Effort) -> &'static str {
        if self.mode == EffortMode::Binary {
            return if effort == Effort::None { "off" } else { "on" };
        }
        if effort == Effort::None && self.levels.contains(&Effort::Max) {
            return "off";
        }
        match effort {
            Effort::None => "none",
            Effort::Minimal => "minimal",
            Effort::Low => "low",
            Effort::Medium => "medium",
            Effort::High => "high",
            Effort::XHigh => "xhigh",
            Effort::Max => "max",
        }
    }

    pub(crate) fn level_description(&self, effort: Effort) -> String {
        if self.mode == EffortMode::Binary {
            return if effort == Effort::None {
                crate::t!("关闭深度思考（最快）").to_owned()
            } else {
                crate::t!("开启深度思考").to_owned()
            };
        }
        match effort {
            Effort::None => crate::t!("关闭深度思考 / 模型默认（最快）").to_owned(),
            Effort::Minimal => crate::t!("极低思考强度（最低延迟，极少推理 Token）").to_owned(),
            Effort::Low => crate::t!("低强度思考（轻量推理，省 Token）").to_owned(),
            Effort::Medium => crate::t!("中等强度思考（平衡速度与质量）").to_owned(),
            Effort::High => crate::t!("高强度思考（复杂编程与排查推荐）").to_owned(),
            Effort::XHigh => crate::t!("超高强度思考（深度架构与复杂难题）").to_owned(),
            Effort::Max => crate::t!("最大思考预算（深度推理上限）").to_owned(),
        }
    }

    pub(crate) fn allowed_labels(&self) -> String {
        self.levels
            .iter()
            .map(|&e| self.display_label(e))
            .collect::<Vec<_>>()
            .join("|")
    }

    /// Maps any requested effort to the nearest supported level for this model.
    pub(crate) fn clamp(&self, requested: Effort) -> Effort {
        match self.mode {
            EffortMode::Unsupported | EffortMode::FixedOn => Effort::None,
            EffortMode::Binary => {
                if requested == Effort::None { Effort::None } else { Effort::High }
            }
            EffortMode::Levels => {
                if self.levels.is_empty() {
                    return Effort::None;
                }
                if self.levels.contains(&requested) {
                    return requested;
                }
                // Treat XHigh and Max as top-tier equivalents across vendors.
                if requested == Effort::Max && self.levels.contains(&Effort::XHigh) {
                    return Effort::XHigh;
                }
                if requested == Effort::XHigh && self.levels.contains(&Effort::Max) {
                    return Effort::Max;
                }
                let rank = |e: Effort| -> i32 {
                    match e {
                        Effort::None => 0,
                        Effort::Minimal => 1,
                        Effort::Low => 2,
                        Effort::Medium => 3,
                        Effort::High => 4,
                        Effort::XHigh => 5,
                        Effort::Max => 6,
                    }
                };
                let target = rank(requested);
                *self
                    .levels
                    .iter()
                    .min_by_key(|&&cand| (rank(cand) - target).abs())
                    .unwrap_or(&self.default)
            }
        }
    }

    /// Parses interactive `/effort <arg>` strictly against this model's supported levels
    /// (while still accepting friendly synonyms like `off`/`default` for `None`, `on` for
    /// Binary, and `xhigh`/`max` top-level equivalence).
    pub(crate) fn parse_input(&self, raw: &str) -> std::result::Result<Effort, String> {
        match self.mode {
            EffortMode::Unsupported => {
                return Err(crate::t!("当前模型不支持思考强度调节").to_owned());
            }
            EffortMode::FixedOn => {
                return Err(crate::t!("当前模型固定开启深度思考，不支持档位调节").to_owned());
            }
            EffortMode::Binary => {
                let lower = raw.trim().to_ascii_lowercase();
                return match lower.as_str() {
                    "off" | "none" | "default" | "false" | "0" => Ok(Effort::None),
                    "on" | "true" | "1" | "high" | "medium" | "low" => Ok(Effort::High),
                    _ => Err(format!("effort: {}", self.allowed_labels())),
                };
            }
            EffortMode::Levels => {}
        }
        let Some(parsed) = Effort::parse_flexible(raw) else {
            return Err(format!("effort: {}", self.allowed_labels()));
        };
        if self.levels.contains(&parsed) {
            return Ok(parsed);
        }
        if parsed == Effort::Max && self.levels.contains(&Effort::XHigh) {
            return Ok(Effort::XHigh);
        }
        if parsed == Effort::XHigh && self.levels.contains(&Effort::Max) {
            return Ok(Effort::Max);
        }
        Err(format!("effort: {}", self.allowed_labels()))
    }

    /// Wire string for OpenAI Chat (`reasoning_effort`) and Responses (`reasoning.effort`).
    pub(crate) fn openai_wire(&self, effort: Effort) -> Option<&'static str> {
        if effort == Effort::None || !self.is_configurable() {
            return None;
        }
        let eff = if self.source == "fallback" && matches!(effort, Effort::Max | Effort::XHigh) {
            effort
        } else {
            self.clamp(effort)
        };
        match eff {
            Effort::None => None,
            Effort::Minimal => Some("minimal"),
            Effort::Low => Some("low"),
            Effort::Medium => Some("medium"),
            Effort::High => Some("high"),
            Effort::XHigh => Some("xhigh"),
            Effort::Max => Some("max"),
        }
    }
}

struct LearnedEffort {
    spec: EffortSpec,
    expires: std::time::SystemTime,
}

/// A learned downgrade expires so a provider that later enables a higher effort is
/// reprobed instead of being pinned to an old refusal forever.
pub(crate) const LEARNED_EFFORT_TTL: std::time::Duration = std::time::Duration::from_secs(30 * 60);

#[allow(clippy::type_complexity)]
static LEARNED_EFFORTS: LazyLock<RwLock<HashMap<(Api, String, String, String), LearnedEffort>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));

fn normalize_scope(origin: &str) -> String {
    let origin = origin.trim();
    if let Some((scheme, rest)) = origin.split_once("://") {
        let split = rest.find('/').unwrap_or(rest.len());
        let path = rest[split..].trim_end_matches('/');
        return format!("{}://{}{}", scheme.to_ascii_lowercase(), rest[..split].to_ascii_lowercase(), path);
    }
    if let Some((host, path)) = origin.split_once('/') {
        return format!("{}/{}", host.to_ascii_lowercase(), path);
    }
    origin.to_ascii_lowercase()
}

fn cache_key(api: Api, origin: &str, model_id: &str, account: &str) -> (Api, String, String, String) {
    (api, normalize_scope(origin), model_id.trim().to_owned(), account.to_owned())
}

/// Records a validated downgrade for one endpoint, model and credential account.
pub(crate) fn record_learned_effort(api: Api, origin: &str, model_id: &str, account: &str, spec: EffortSpec) {
    record_learned_effort_for(api, origin, model_id, account, spec, LEARNED_EFFORT_TTL);
}

pub(crate) fn record_learned_effort_for(
    api: Api,
    origin: &str,
    model_id: &str,
    account: &str,
    spec: EffortSpec,
    ttl: std::time::Duration,
) {
    if origin.is_empty() || model_id.is_empty() {
        return;
    }
    if let Ok(mut guard) = LEARNED_EFFORTS.write() {
        let expires = std::time::SystemTime::now() + ttl;
        guard.insert(cache_key(api, origin, model_id, account), LearnedEffort { spec, expires });
    }
}

fn get_learned_effort(api: Api, origin: &str, model_id: &str, account: &str) -> Option<EffortSpec> {
    let key = cache_key(api, origin, model_id, account);
    let guard = LEARNED_EFFORTS.read().ok()?;
    let entry = guard.get(&key)?;
    if std::time::SystemTime::now() >= entry.expires {
        drop(guard);
        if let Ok(mut guard) = LEARNED_EFFORTS.write() {
            guard.remove(&key);
        }
        return None;
    }
    Some(entry.spec.clone())
}

/// Layer 3: Learns a model's real supported effort levels from an upstream HTTP 400 error.
pub(crate) fn learn_effort_from_400(_api: Api, _origin: &str, _model_id: &str, err_text: &str) -> Option<EffortSpec> {
    let lower = err_text.to_ascii_lowercase();
    let mentions_effort = lower.contains("reasoning_effort")
        || lower.contains("reasoning.effort")
        || lower.contains("reasoning effort")
        || (lower.contains("thinking") && lower.contains("not supported"));
    if !mentions_effort {
        return None;
    }
    // Match a positive enum (not e.g. "unsupported values"), consuming only its quoted list.
    static ENUM: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(
        r#"\b(?:supported values|must be one of|valid values|allowed values)\b(?:\s+are)?\s*:?\s*\[?\s*((?:['"`][a-z0-9_-]+['"`](?:\s*,\s*|\s+)?(?:(?:and|or)\s+)?)+)"#,
    ).unwrap());
    let Some(list) = ENUM.captures(&lower) else {
        // A rejected value is not a rejected parameter. Require an explicit field rejection,
        // e.g. `<field> is not supported` or `<field> is a not-supported parameter`.
        static FIELD: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(
            r#"(?:\b(?:unsupported parameter|unknown parameter|unrecognized request argument(?: supplied)?|does not support)\s*:?\s*['"`]?(?:reasoning[._ ]effort|thinking)\b|\b(?:reasoning[._ ]effort|thinking)['"`]?\s+(?:parameter\s+)?(?:(?:is\s+)?not supported\b|(?:is\s+)?(?:an?\s+)?not[- ]supported\s+parameter\b))"#,
        ).unwrap());
        // `\b` also holds before the space in `parameter value`, and `regex` has no lookahead.
        // `value 'xhigh' for reasoning_effort is a not-supported parameter value` rejects the
        // value, not the field: drop a `parameter` match that `value` continues.
        static PARAMETER_VALUE: LazyLock<regex::Regex> =
            LazyLock::new(|| regex::Regex::new(r"^\s+values?\b").unwrap());
        let rejected_parameter = FIELD.find_iter(&lower).any(|rejection| {
            let tail = &lower[rejection.end()..];
            !(lower[..rejection.end()].ends_with("parameter") && PARAMETER_VALUE.is_match(tail))
        });
        if rejected_parameter {
            return Some(EffortSpec::unsupported("learned"));
        }
        return None;
    };
    let enum_slice = &list[1];
    let mut found = Vec::new();
    for (token, eff) in [
        ("none", Effort::None),
        ("minimal", Effort::Minimal),
        ("low", Effort::Low),
        ("medium", Effort::Medium),
        ("high", Effort::High),
        ("xhigh", Effort::XHigh),
        ("max", Effort::Max),
    ] {
        let quoted = [
            format!("'{token}'"),
            format!("\"{token}\""),
            format!("`{token}`"),
        ];
        if quoted.iter().any(|q| enum_slice.contains(q)) {
            found.push(eff);
        }
    }
    if !found.is_empty() {
        let default = if found.contains(&Effort::Medium) {
            Effort::Medium
        } else if found.contains(&Effort::High) {
            Effort::High
        } else {
            found[0]
        };
        return Some(EffortSpec::levels(&found, default, "learned"));
    }
    None
}

/// Layer 1 + Layer 2 + Layer 3 adaptive effort profile for `(protocol, model_id, origin)`.
pub(crate) fn detect_effort_spec(protocol: Api, model_id: &str, origin: Option<&str>, account: &str) -> EffortSpec {
    if let Some(orig) = origin
        && let Some(learned) = get_learned_effort(protocol, orig, model_id, account)
    {
        return learned;
    }
    let id = model_id.trim().to_ascii_lowercase();
    let id = id.rsplit('/').next().unwrap_or_default();
    let id = id.split(':').next().unwrap_or(id);
    let has = |name| family(id, name);
    let any = |names: &[&str]| names.iter().any(|name| family(id, name));

    // Ollama local models: gpt-oss supports low/medium/high; reasoning models are binary off/on.
    if protocol == Api::Ollama {
        if has("gpt-oss") {
            return EffortSpec::levels(&[Effort::Low, Effort::Medium, Effort::High], Effort::Medium, "family");
        }
        if any(&["deepseek-r1", "r1", "qwq", "thinking"])
            || (has("qwen3") && !any(&["coder", "instruct"]))
            || any(&["glm-4.5", "glm-4.6", "glm-4.7", "glm-5", "glm4"])
        {
            return EffortSpec::binary(Effort::High, "family");
        }
        if any(&["llama", "llama2", "llama3", "llama4", "mistral", "mixtral", "gemma", "gemma2", "gemma3", "codellama", "phi", "phi3", "phi4", "starcoder", "qwen2.5", "qwen3-coder"])
            || id.starts_with("llama")
            || id.starts_with("gemma")
            || id.starts_with("phi")
        {
            return EffortSpec::unsupported("family");
        }
        return EffortSpec::binary(Effort::None, "fallback");
    }

    // OpenAI GPT-5.2+ / GPT-6.x / Codex / Astra (including enterprise gateway prefixes like `business-gpt-6.3-astra`)
    let gpt_xhigh = any(&["gpt-5.2", "gpt-5.3", "gpt-5.4", "gpt-5.5", "gpt-6", "codex", "astra"]);
    if gpt_xhigh {
        return EffortSpec::levels(
            &[Effort::None, Effort::Low, Effort::Medium, Effort::High, Effort::XHigh],
            Effort::High,
            "family",
        );
    }
    if has("gpt-5.1") {
        return EffortSpec::levels(&[Effort::None, Effort::Low, Effort::Medium, Effort::High], Effort::None, "family");
    }
    // OpenAI GPT-5 / 5.0 / mini / nano (minimal/low/medium/high)
    if has("gpt-5") {
        return EffortSpec::levels(
            &[Effort::Minimal, Effort::Low, Effort::Medium, Effort::High],
            Effort::High,
            "family",
        );
    }
    // OpenAI o1 / o3 / o4 reasoning series
    if any(&["o1-mini", "o1-preview"]) {
        return EffortSpec::unsupported("family");
    }
    if any(&["o1", "o3", "o4"]) {
        return EffortSpec::levels(&[Effort::Low, Effort::Medium, Effort::High], Effort::High, "family");
    }
    // OpenAI non-reasoning models
    if any(&["gpt-4o", "gpt-4.1", "gpt-4-turbo", "gpt-4", "gpt-3.5"]) {
        return EffortSpec::unsupported("family");
    }

    // Anthropic Claude (direct & Bedrock)
    if any(&["claude", "sonnet", "opus", "haiku"]) {
        if any(&["4.7", "4-7", "4.6", "4-6", "4.5", "4-5", "4.1", "4-1", "4"]) {
            return EffortSpec::levels(
                &[Effort::None, Effort::Low, Effort::Medium, Effort::High, Effort::Max],
                Effort::High,
                "family",
            );
        }
        if any(&["3.7", "3-7"]) {
            return EffortSpec::levels(
                &[Effort::None, Effort::Low, Effort::Medium, Effort::High],
                Effort::Medium,
                "family",
            );
        }
        return EffortSpec::unsupported("family");
    }

    // Google Gemini 3 & 2.5
    if any(&["gemini-3", "gemini-3.0", "gemini-3.1"]) {
        if has("flash") {
            return EffortSpec::levels(
                &[Effort::Minimal, Effort::Low, Effort::Medium, Effort::High],
                Effort::Medium,
                "family",
            );
        }
        return EffortSpec::levels(&[Effort::Low, Effort::High], Effort::High, "family");
    }
    if has("gemini-2.5") {
        if has("flash") {
            return EffortSpec::levels(
                &[Effort::None, Effort::Low, Effort::Medium, Effort::High],
                Effort::Medium,
                "family",
            );
        }
        return EffortSpec::levels(&[Effort::Low, Effort::Medium, Effort::High], Effort::Medium, "family");
    }
    if any(&["gemini-2.0", "gemini-1.5", "gemini-1.0"]) {
        return EffortSpec::unsupported("family");
    }

    // DeepSeek
    if any(&["deepseek-reasoner", "reasoner", "deepseek-r1", "r1"]) {
        return EffortSpec::fixed_on("family");
    }
    if any(&["deepseek-v3.1", "deepseek-v3.2"]) || (has("deepseek") && any(&["v3.1", "v3.2", "thinking"])) {
        return EffortSpec::levels(&[Effort::None, Effort::Low, Effort::Medium, Effort::High], Effort::Medium, "family");
    }
    if has("deepseek") || id == "v3" {
        return EffortSpec::unsupported("family");
    }

    // Zhipu GLM / Qwen3 / Kimi / MiniMax hybrid reasoning models
    if any(&["glm-5", "glm-4.5", "glm-4.5v", "glm-4.6", "glm-4.6v", "glm-4.7", "glm-z1"]) {
        return EffortSpec::levels(&[Effort::None, Effort::Low, Effort::Medium, Effort::High], Effort::Medium, "family");
    }
    if any(&["glm-4", "glm-4v"]) {
        return EffortSpec::unsupported("family");
    }
    if has("qwq") || (has("qwen3") && !any(&["coder", "instruct"])) {
        return EffortSpec::levels(&[Effort::None, Effort::Low, Effort::Medium, Effort::High], Effort::Medium, "family");
    }
    if any(&["qwen", "qwen2.5", "qwen3-coder"]) {
        return EffortSpec::unsupported("family");
    }
    if (has("kimi-k2") && has("thinking")) || has("minimax-m2") || has("thinking") {
        return EffortSpec::levels(&[Effort::None, Effort::Low, Effort::Medium, Effort::High], Effort::Medium, "family");
    }

    // Layer 3 fallback for unknown custom gateway models
    match protocol {
        Api::Responses | Api::AzureResponses => EffortSpec::levels(
            &[Effort::None, Effort::Low, Effort::Medium, Effort::High, Effort::XHigh],
            Effort::None,
            "fallback",
        ),
        Api::Anthropic | Api::Bedrock => EffortSpec::levels(
            &[Effort::None, Effort::Low, Effort::Medium, Effort::High, Effort::Max],
            Effort::None,
            "fallback",
        ),
        _ => EffortSpec::levels(
            &[Effort::None, Effort::Low, Effort::Medium, Effort::High],
            Effort::None,
            "fallback",
        ),
    }
}

// Require whole family tokens (o3, not foo3 or o30). Deployment prefixes,
// Bedrock regions, OpenRouter namespaces and Ollama tags are common.
fn family(id: &str, name: &str) -> bool {
    id.match_indices(name).any(|(i, _)| {
        let boundary = |b: &u8| !b.is_ascii_alphanumeric();
        let bytes = id.as_bytes();
        (i == 0 || boundary(&bytes[i - 1])) && bytes.get(i + name.len()).is_none_or(boundary)
    })
}

pub(crate) fn detect_capabilities(protocol: Api, model_id: &str) -> ModelCapabilities {
    let id = model_id.trim().to_ascii_lowercase();
    let id = id.rsplit('/').next().unwrap_or_default();
    // Ollama quantization tags and Bedrock revisions aren't model versions.
    let id = id.split(':').next().unwrap_or(id);
    let has = |name| family(id, name);
    let any = |names: &[&str]| names.iter().any(|name| family(id, name));
    let mut c = ModelCapabilities {
        context_window: 128_000,
        supports_vision: false,
        supports_parallel_tools: false,
        supports_reasoning: has("thinking"),
        supports_prompt_cache: false,
        prefer_responses: false,
    };
    let modern = any(&["gpt-5", "gpt-6", "codex"]);
    let o_series = any(&["o1", "o3", "o4"]);
    if modern || o_series || any(&["gpt-4o", "gpt-4.1", "gpt-4-turbo"]) {
        let preview = any(&["o1-preview", "o1-mini"]);
        c.context_window = if any(&["gpt-4.1", "gpt-5.4", "gpt-5.5"]) {
            1_000_000
        } else if modern {
            400_000
        } else if o_series && !preview {
            200_000
        } else {
            128_000
        };
        c.supports_vision = !preview && !has("o3-mini");
        c.supports_parallel_tools = !o_series;
        c.supports_reasoning = modern || o_series;
        c.supports_prompt_cache = !has("gpt-4-turbo");
        c.prefer_responses = modern || has("o3") || has("o4");
    } else if any(&["claude", "sonnet", "opus", "haiku"]) {
        let extended = has("1m") || (any(&["opus", "sonnet"]) && any(&["4.6", "4-6"]));
        c.context_window = if extended { 1_000_000 } else { 200_000 };
        c.supports_vision = true;
        c.supports_parallel_tools = true;
        c.supports_prompt_cache = true;
        c.supports_reasoning |= any(&["3.7", "3-7", "4"]);
    } else if any(&["gemini-1.5", "gemini-2", "gemini-3"]) {
        c.context_window = 1_000_000;
        c.supports_vision = true;
        c.supports_parallel_tools = true;
        c.supports_prompt_cache = true;
        c.supports_reasoning |= any(&["gemini-2.5", "gemini-3"]);
    } else if any(&["deepseek", "r1", "reasoner"]) || id == "v3" {
        c.supports_reasoning |= any(&["r1", "reasoner", "v3.1", "v3.2"]);
        c.supports_parallel_tools = !has("r1") && !has("reasoner");
        c.supports_prompt_cache = true;
    } else if any(&["glm-4", "glm-4v", "glm-4.5v", "glm-4.6v", "glm-5"]) {
        c.supports_vision = any(&["4v", "4.5v", "4.6v"]);
        c.supports_reasoning |= any(&["4.5", "4.5v", "4.6", "4.6v", "4.7", "glm-5"]);
        c.supports_parallel_tools = true;
        c.supports_prompt_cache = true;
        if any(&["glm-5", "4.6", "4.7"]) { c.context_window = 200_000; }
    } else if any(&["qwen", "qwen2.5", "qwen3", "qwq"]) {
        c.supports_reasoning |= has("qwq") || (has("qwen3") && !any(&["coder", "instruct"]));
        c.supports_vision = has("vl") || has("omni");
        c.supports_parallel_tools = !has("qwq");
        c.supports_prompt_cache = true;
        if has("qwen3-coder") { c.context_window = 1_000_000; }
    } else if has("kimi-k2") {
        c.context_window = 200_000;
    } else if has("astra") { c.context_window = 400_000; }
    if protocol == Api::Ollama {
        c.supports_prompt_cache = false;
        c.supports_parallel_tools = false;
    }
    c.prefer_responses &= matches!(protocol, Api::Chat | Api::Responses | Api::Azure | Api::AzureResponses);
    c
}

#[cfg(test)]
mod tests {
    use super::{Api::*, *};

    #[test]
    fn openai_deployments_and_variants() {
        for (name, window, vision, reasoning, responses) in [
            ("gpt-4o-mini", 128_000, true, false, false),
            ("gpt-4.1", 1_000_000, true, false, false),
            ("east-GPT-5.1", 400_000, true, true, true),
            ("business-gpt-6.3-astra", 400_000, true, true, true),
            ("o1", 200_000, true, true, false),
            ("o3-mini", 200_000, false, true, true),
            ("openai/o4-mini", 200_000, true, true, true),
        ] {
            let c = detect_capabilities(Azure, name);
            assert_eq!(
                (c.context_window, c.supports_vision, c.supports_reasoning, c.prefer_responses),
                (window, vision, reasoning, responses),
                "{name}"
            );
        }
    }

    #[test]
    fn native_and_bedrock_multimodal() {
        for (api, id, reasoning) in [
            (Anthropic, "claude-3.5-sonnet", false),
            (Anthropic, "claude-3-7-sonnet-latest", true),
            (Bedrock, "us.anthropic.claude-opus-4-20250514-v1:0", true),
            (Chat, "anthropic/claude-haiku-4.5", true),
            (Gemini, "models/gemini-2.0-flash", false),
            (Gemini, "gemini-2.5-pro", true),
            (Chat, "google/gemini-3-pro-preview:free", true),
        ] {
            let c = detect_capabilities(api, id);
            assert!(
                c.supports_vision && c.supports_parallel_tools && c.supports_prompt_cache && !c.prefer_responses
            );
            assert_eq!(c.supports_reasoning, reasoning, "{id}");
            assert_eq!(c.context_window, if id.contains("gemini") { 1_000_000 } else { 200_000 });
        }
    }

    #[test]
    fn compatible_routes_and_local_tags() {
        for (id, reasoning, vision) in [
            ("deepseek-ai/DeepSeek-R1", true, false),
            ("deepseek-v3", false, false),
            ("deepseek-reasoner", true, false),
            ("glm-4", false, false),
            ("glm-4.6V", true, true),
            ("z-ai/glm-5", true, false),
            ("Qwen/Qwen2.5-VL-72B", false, true),
            ("vllm/qwen3:8b", true, false),
            ("qwq-32b", true, false),
        ] {
            let c = detect_capabilities(Chat, id);
            assert_eq!((c.supports_reasoning, c.supports_vision), (reasoning, vision), "{id}");
            assert!(!c.prefer_responses);
        }
        let local = detect_capabilities(Ollama, "deepseek-r1:7b");
        assert!(local.supports_reasoning && !local.supports_prompt_cache && !local.supports_parallel_tools);
    }

    #[test]
    fn local_and_proxy_versions_do_not_leak_into_family_detection() {
        assert!(!detect_capabilities(Ollama, "claude-3.5-sonnet:4").supports_reasoning);
        assert!(detect_capabilities(Chat, "openrouter/openai/gpt-5:free").prefer_responses);
        assert!(!detect_capabilities(Ollama, "gpt-5").prefer_responses);
        assert!(detect_capabilities(Chat, "deepseek/v3").supports_prompt_cache);
        assert_eq!(detect_capabilities(Bedrock, "us.anthropic.claude-sonnet-4-6-v1:0").context_window, 1_000_000);
        assert!(!detect_capabilities(Chat, "other-model-v3").supports_prompt_cache);
        assert_eq!(detect_capabilities(Chat, "vllm/qwen3-coder").context_window, 1_000_000);
    }

    #[test]
    fn unrelated_ids_do_not_opt_into_openai_features() {
        let unknown = detect_capabilities(Chat, "");
        for id in ["foo3", "o12", "gpt-50", "codex/team", "🌏-o4x", "azure-deployment"] {
            assert_eq!(detect_capabilities(Chat, id), unknown, "{id}");
        }
    }

    #[test]
    fn effort_learning_requires_positive_evidence_for_this_protocol() {
        let origin = "http://learning-fixture.invalid";
        let model = "deployment";
        for text in ["Invalid value 'xhigh' for reasoning_effort.",
            "reasoning_effort 'max' is not supported.",
            "Unsupported values: 'high' for reasoning.effort.",
            "Invalid values: 'high' for reasoning.effort.",
            "Invalid temperature; allowed values: 'low'.",
            "value 'xhigh' for reasoning_effort is a not-supported parameter value"] {
            assert!(learn_effort_from_400(Api::Chat, origin, model, text).is_none(), "{text}");
            assert!(get_learned_effort(Chat, origin, model, "acc").is_none());
        }
        let text = "reasoning_effort 'xhigh' is not supported. Allowed values: 'low', 'medium', 'high'. Not 'max'.";
        let learned = learn_effort_from_400(Api::Chat, origin, model, text).unwrap();
        assert_eq!(learned.levels, [Effort::Low, Effort::Medium, Effort::High]);
        // Recording happens only after a response validates the downgrade.
        assert_eq!(detect_effort_spec(Api::Chat, model, Some(origin), "acc").source, "fallback");
        record_learned_effort(Api::Chat, origin, model, "acc", learned.clone());
        assert_eq!(detect_effort_spec(Api::Chat, model, Some(origin), "acc"), learned);
        assert_ne!(detect_effort_spec(Responses, model, Some(origin), "acc").source, "learned");
        let unsupported = learn_effort_from_400(Responses, origin, model, "Unknown parameter: 'reasoning.effort'").unwrap();
        assert_eq!(unsupported.mode, EffortMode::Unsupported);
        assert_eq!(detect_effort_spec(Responses, model, Some(origin), "acc").source, "fallback");
        assert_eq!(detect_effort_spec(Api::Chat, model, Some(origin), "acc"), learned);
    }

    #[test]
    fn lyon_effort_phrase_rejected_parameter_value_does_not_learn_or_poison_cache() {
        let origin = "http://lyon-effort-phrase-value.invalid";
        let model = "lyon-custom-value-model";
        for text in [
            "value 'xhigh' for reasoning_effort is a not-supported parameter value",
            "Value 'xhigh' for reasoning_effort is a Not-Supported Parameter Value.",
        ] {
            assert!(learn_effort_from_400(Api::Chat, origin, model, text).is_none(), "{text}");
            assert!(get_learned_effort(Chat, origin, model, "acc").is_none(), "{text}");
            let spec = detect_effort_spec(Api::Chat, model, Some(origin), "acc");
            assert_ne!(spec.mode, EffortMode::Unsupported, "{text}");
            assert_eq!(spec.openai_wire(Effort::High), Some("high"), "{text}");
        }
        // An explicit field rejection is still learned, on the same key the value rejection left alone.
        let text = "reasoning_effort is a not-supported parameter";
        let learned = learn_effort_from_400(Api::Chat, origin, model, text)
            .expect("a rejected effort parameter must be learned");
        assert_eq!(learned.mode, EffortMode::Unsupported);
        record_learned_effort(Api::Chat, origin, model, "acc", learned);
        assert_eq!(detect_effort_spec(Api::Chat, model, Some(origin), "acc").mode, EffortMode::Unsupported);
        assert!(detect_effort_spec(Api::Chat, model, Some(origin), "other").is_configurable());
    }

    #[test]
    fn learned_effort_is_account_scoped_and_expires_for_reprobe() {
        let origin = "http://lyon-effort-account.invalid";
        let model = "lyon-custom-account-model";
        let learned = EffortSpec {
            mode: EffortMode::Levels,
            levels: vec![Effort::None, Effort::Low, Effort::Medium, Effort::High],
            default: Effort::None,
            source: "learned",
        };
        let baseline = detect_effort_spec(Api::Chat, model, Some(origin), "acct-b").levels;
        record_learned_effort(Api::Chat, origin, model, "acct-a", learned.clone());
        assert_eq!(detect_effort_spec(Api::Chat, model, Some(origin), "acct-a").levels.len(), 4);
        assert_eq!(detect_effort_spec(Api::Chat, model, Some(origin), "acct-b").levels, baseline);
        record_learned_effort(Api::Chat, origin, model, "acct-a", EffortSpec {
            mode: EffortMode::Unsupported,
            levels: vec![],
            default: Effort::None,
            source: "learned",
        });
        assert_eq!(detect_effort_spec(Api::Chat, model, Some(origin), "acct-a").mode, EffortMode::Unsupported);
        record_learned_effort_for(Api::Chat, origin, model, "acct-a", learned, std::time::Duration::ZERO);
        assert_eq!(detect_effort_spec(Api::Chat, model, Some(origin), "acct-a").levels, baseline, "expired downgrade must reprobe to baseline");
        assert_eq!(detect_effort_spec(Api::Chat, model, Some(origin), "acct-b").levels, baseline, "accounts stay isolated");
    }

    #[test]
    fn effort_gpt51_has_none_but_not_minimal() {
        let spec = detect_effort_spec(Responses, "east-GPT-5.1-2025", None, "");
        assert_eq!(spec.levels, [Effort::None, Effort::Low, Effort::Medium, Effort::High]);
        assert_eq!(spec.parse_input("none"), Ok(Effort::None));
        assert!(spec.parse_input("minimal").is_err());
        assert_ne!(spec.openai_wire(Effort::Minimal), Some("minimal"));
        assert!(detect_effort_spec(Responses, "gpt-5.1-codex-max", None, "").levels.contains(&Effort::XHigh));
    }

    #[test]
    fn tri24_binary_default_aliases_none() {
        let spec = detect_effort_spec(Ollama, "qwen3:32b", None, "");
        assert_eq!(spec.mode, EffortMode::Binary);
        for raw in ["default", "DEFAULT", " Default "] {
            assert_eq!(spec.parse_input(raw), Ok(Effort::None), "{raw:?}");
        }
        assert_eq!(spec.parse_input("off"), Ok(Effort::None));
        assert_eq!(spec.parse_input("on"), Ok(Effort::High));
        assert!(spec.parse_input("bogus").is_err());
    }

    #[test]
    fn adaptive_effort_spec_matches_each_vendor_natively() {
        // OpenAI GPT-5.2+/6.x/Astra -> 5 levels ending in xhigh
        let astra = detect_effort_spec(Responses, "business-gpt-6.3-astra", None, "");
        assert_eq!(astra.levels, vec![Effort::None, Effort::Low, Effort::Medium, Effort::High, Effort::XHigh]);
        assert_eq!(astra.openai_wire(Effort::Max), Some("xhigh"));
        assert_eq!(astra.openai_wire(Effort::XHigh), Some("xhigh"));

        // OpenAI GPT-5 mini -> minimal/low/medium/high (no xhigh)
        let gpt5m = detect_effort_spec(Responses, "gpt-5-mini", None, "");
        assert_eq!(gpt5m.levels, vec![Effort::Minimal, Effort::Low, Effort::Medium, Effort::High]);
        assert_eq!(gpt5m.clamp(Effort::XHigh), Effort::High);

        // OpenAI o3 -> low/medium/high only
        let o3 = detect_effort_spec(Responses, "openai/o3", None, "");
        assert_eq!(o3.levels, vec![Effort::Low, Effort::Medium, Effort::High]);
        assert_eq!(o3.clamp(Effort::None), Effort::Low);

        // Non-reasoning OpenAI -> unsupported
        assert!(!detect_effort_spec(Api::Chat, "gpt-4o", None, "").is_configurable());
        assert!(!detect_effort_spec(Api::Chat, "o1-mini", None, "").is_configurable());

        // Anthropic Claude 4.6 -> off/low/medium/high/max
        let claude46 = detect_effort_spec(Anthropic, "claude-opus-4-6", None, "");
        assert_eq!(claude46.levels, vec![Effort::None, Effort::Low, Effort::Medium, Effort::High, Effort::Max]);
        assert_eq!(claude46.display_label(Effort::None), "off");
        assert!(!detect_effort_spec(Anthropic, "claude-3-5-sonnet", None, "").is_configurable());

        // Google Gemini 3 Pro -> low/high; Gemini 3 Flash -> minimal/low/medium/high; 2.5 Pro -> low/med/high; 2.5 Flash -> none/low/med/high
        assert_eq!(detect_effort_spec(Gemini, "gemini-3-pro", None, "").levels, vec![Effort::Low, Effort::High]);
        assert_eq!(detect_effort_spec(Gemini, "gemini-3-flash", None, "").levels, vec![Effort::Minimal, Effort::Low, Effort::Medium, Effort::High]);
        assert_eq!(detect_effort_spec(Gemini, "gemini-2.5-pro", None, "").levels, vec![Effort::Low, Effort::Medium, Effort::High]);
        assert_eq!(detect_effort_spec(Gemini, "gemini-2.5-flash", None, "").levels, vec![Effort::None, Effort::Low, Effort::Medium, Effort::High]);
        assert!(!detect_effort_spec(Gemini, "gemini-2.0-flash", None, "").is_configurable());

        // DeepSeek R1/Reasoner -> FixedOn; GLM-5.4 & Qwen3 -> none/low/medium/high
        assert_eq!(detect_effort_spec(Api::Chat, "deepseek-reasoner", None, "").mode, EffortMode::FixedOn);
        assert_eq!(detect_effort_spec(Api::Chat, "glm-5.4", None, "").levels, vec![Effort::None, Effort::Low, Effort::Medium, Effort::High]);

        // Ollama gpt-oss -> low/medium/high; qwen3 -> binary off/on; llama3 -> unsupported
        assert_eq!(detect_effort_spec(Ollama, "gpt-oss:20b", None, "").levels, vec![Effort::Low, Effort::Medium, Effort::High]);
        assert_eq!(detect_effort_spec(Ollama, "qwen3:32b", None, "").mode, EffortMode::Binary);
        assert!(!detect_effort_spec(Ollama, "llama3:8b", None, "").is_configurable());

        // Layer 3 HTTP 400 enum learning
        let orig = "https://learn-test.example.invalid";
        let learned = learn_effort_from_400(
            Chat,
            orig,
            "custom-acme-model",
            "Invalid value 'xhigh' for reasoning_effort. Supported values are: 'low', 'medium', and 'high'.",
        )
        .expect("should learn enum from 400");
        assert_eq!(learned.levels, vec![Effort::Low, Effort::Medium, Effort::High]);
        assert_eq!(detect_effort_spec(Api::Chat, "custom-acme-model", Some(orig), "acc").source, "fallback");
        record_learned_effort(Api::Chat, orig, "custom-acme-model", "acc", learned.clone());
        let cached = detect_effort_spec(Api::Chat, "custom-acme-model", Some(orig), "acc");
        assert_eq!(cached.source, "learned");
        assert_eq!(cached.levels, vec![Effort::Low, Effort::Medium, Effort::High]);
    }
}

#[cfg(test)]
mod w4_02_tenant_tests {
    use super::*;

    #[test]
    fn model10_capability_cache_preserves_tenant_path_case_and_model_case() {
        let tenant = "https://Gateway.Example/TenantA/v1";
        let spec = learn_effort_from_400(Api::Chat, tenant, "Acme-Model", "reasoning_effort must be one of: 'low', 'medium', 'high'")
            .unwrap();
        assert_eq!(spec.levels, vec![Effort::Low, Effort::Medium, Effort::High]);
        // Unvalidated parse alone never poisons the cache.
        assert_eq!(detect_effort_spec(Api::Chat, "Acme-Model", Some(tenant), "acct-a").source, "fallback");
        record_learned_effort(Api::Chat, tenant, "Acme-Model", "acct-a", spec.clone());
        assert_eq!(detect_effort_spec(Api::Chat, "Acme-Model", Some(tenant), "acct-a").source, "learned");
        assert_ne!(detect_effort_spec(Api::Chat, "acme-model", Some(tenant), "acct-a").source, "learned");
        assert_ne!(
            detect_effort_spec(Api::Chat, "Acme-Model", Some("https://gateway.example/tenanta/v1"), "acct-a").source,
            "learned",
            "case-sensitive tenant path isolates learned capability"
        );
        assert_eq!(
            detect_effort_spec(Api::Chat, "Acme-Model", Some("https://gateway.example/TenantA/v1/"), "acct-a").source,
            "learned",
            "host case normalization and normalized equivalent path still match"
        );
    }

    #[test]
    fn model10_learned_downgrade_is_account_isolated_and_expires_for_reprobe() {
        let tenant = "https://Gateway.Example/accounts/v1";
        let spec = learn_effort_from_400(Api::Chat, tenant, "Acme-Model", "reasoning_effort must be one of: 'low', 'high'")
            .unwrap();
        record_learned_effort(Api::Chat, tenant, "Acme-Model", "acct-a", spec.clone());
        // Account A sees the downgrade; account B on the same endpoint/model does not.
        assert_eq!(detect_effort_spec(Api::Chat, "Acme-Model", Some(tenant), "acct-a").source, "learned");
        assert_eq!(detect_effort_spec(Api::Chat, "Acme-Model", Some(tenant), "acct-b").source, "fallback");
        // Short TTL: once expired, a reprobe sees the fallback spec and can record a fresh result.
        record_learned_effort_for(Api::Chat, tenant, "Acme-Model", "acct-b", spec, std::time::Duration::ZERO);
        assert_eq!(detect_effort_spec(Api::Chat, "Acme-Model", Some(tenant), "acct-b").source, "fallback");
        let fresh = detect_effort_spec(Api::Chat, "Acme-Model", Some(tenant), "acct-a");
        assert_eq!(fresh.source, "learned");
        let upgraded = learn_effort_from_400(Api::Chat, tenant, "Acme-Model", "reasoning_effort must be one of: 'low', 'medium', 'high'")
            .unwrap();
        record_learned_effort(Api::Chat, tenant, "Acme-Model", "acct-b", upgraded.clone());
        assert_eq!(detect_effort_spec(Api::Chat, "Acme-Model", Some(tenant), "acct-b").levels, vec![Effort::Low, Effort::Medium, Effort::High]);
        // Switching back to account A restores its own earlier learned levels.
        assert_eq!(detect_effort_spec(Api::Chat, "Acme-Model", Some(tenant), "acct-a").levels, vec![Effort::Low, Effort::High]);
    }
}
