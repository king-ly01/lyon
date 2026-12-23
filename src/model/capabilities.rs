//! Family defaults, not a probe. Gate image input on vision verification, not this hint.
use super::Api;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub(crate) struct ModelCapabilities {
    pub context_window: u64,
    pub supports_vision: bool,
    pub supports_parallel_tools: bool,
    pub supports_reasoning: bool,
    pub supports_prompt_cache: bool,
    pub prefer_responses: bool,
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
}
