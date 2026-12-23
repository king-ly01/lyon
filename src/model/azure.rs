//! Azure OpenAI: the Chat and Responses codecs over a deployment route. The URL,
//! the single `api-version` query and the `api-key`/Bearer choice live in
//! `wire::route`; this module only shapes the body and reads Azure's error envelope.
use super::{Api, wire};
use serde_json::Value;
#[cfg(test)]
use serde_json::json;

/// The body as the Azure codecs send it: Chat addresses the deployment in the URL
/// and refuses a `model`, Responses names the deployment as `model`.
pub(super) fn body(api: Api, body: &Value) -> Value {
    let mut body = body.clone();
    if api == Api::Azure {
        if let Some(object) = body.as_object_mut() {
            object.remove("model");
        }
    }
    body
}

/// Azure's nested error code, when the OpenAI-shaped `error.code` is missing:
/// `error.innererror.code`, an allowlisted token.
pub(crate) fn inner_code(value: &Value) -> Option<String> {
    wire::error_code(
        value,
        &[
            "/error/innererror/code",
            "/error/innererror/content_filter_result",
            "/innererror/code",
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::wire::{Options, root, route};

    fn url(api: Api, base: &str, model: &str, options: &Options) -> String {
        route(api, &root(api, base).unwrap(), model, options, None)
            .unwrap()
            .url
            .to_string()
    }

    #[test]
    fn chat_routes_carry_the_deployment_and_exactly_one_version() {
        let options = Options::default();
        assert_eq!(
            url(
                Api::Azure,
                "https://res.openai.azure.com",
                "gpt-4o",
                &options
            ),
            "https://res.openai.azure.com/openai/deployments/gpt-4o/chat/completions?api-version=2024-10-21"
        );
        assert_eq!(
            url(
                Api::Azure,
                "https://res.openai.azure.com/openai",
                "gpt-4o",
                &options
            ),
            "https://res.openai.azure.com/openai/deployments/gpt-4o/chat/completions?api-version=2024-10-21"
        );
        assert_eq!(
            url(
                Api::Azure,
                "https://res.openai.azure.com/openai/deployments/other/chat/completions",
                "gpt-4o",
                &options
            ),
            "https://res.openai.azure.com/openai/deployments/gpt-4o/chat/completions?api-version=2024-10-21"
        );
        // A copied query is never trusted: the configuration is refused.
        assert!(
            root(
                Api::Azure,
                "https://res.openai.azure.com/openai/deployments/x/chat/completions?api-version=bad"
            )
            .is_err()
        );
        assert_eq!(
            url(
                Api::Azure,
                "https://res.openai.azure.com/openai/v1",
                "gpt-4o",
                &options
            ),
            "https://res.openai.azure.com/openai/deployments/gpt-4o/chat/completions?api-version=2024-10-21"
        );
        let versioned = Options {
            api_version: Some("2025-01-01-preview".into()),
            ..Default::default()
        };
        assert_eq!(
            url(
                Api::Azure,
                "https://res.openai.azure.com",
                "gpt-4o",
                &versioned
            ),
            "https://res.openai.azure.com/openai/deployments/gpt-4o/chat/completions?api-version=2025-01-01-preview"
        );
        assert_eq!(
            url(
                Api::Azure,
                "https://res.services.ai.azure.com",
                "a b",
                &options
            )
            .split('?')
            .next()
            .unwrap(),
            "https://res.services.ai.azure.com/openai/deployments/a%20b/chat/completions"
        );
        assert!(
            route(
                Api::Azure,
                &root(Api::Azure, "https://res.openai.azure.com").unwrap(),
                "a/b",
                &options,
                None,
            )
            .is_err(),
            "a deployment name never carries a path separator"
        );
    }

    #[test]
    fn responses_routes_keep_an_explicit_v1_root() {
        let options = Options::default();
        assert_eq!(
            url(
                Api::AzureResponses,
                "https://res.openai.azure.com",
                "gpt-5",
                &options
            ),
            "https://res.openai.azure.com/openai/responses?api-version=2025-03-01-preview"
        );
        assert_eq!(
            url(
                Api::AzureResponses,
                "https://res.openai.azure.com/openai/v1",
                "gpt-5",
                &options
            ),
            "https://res.openai.azure.com/openai/v1/responses?api-version=2025-03-01-preview"
        );
        assert_eq!(
            url(
                Api::AzureResponses,
                "https://res.openai.azure.com/openai/v1/responses",
                "gpt-5",
                &options
            ),
            "https://res.openai.azure.com/openai/v1/responses?api-version=2025-03-01-preview"
        );
        let versioned = Options {
            api_version: Some("2025-04-01-preview".into()),
            ..Default::default()
        };
        assert_eq!(
            url(
                Api::AzureResponses,
                "https://res.openai.azure.com/openai/v1",
                "gpt-5",
                &versioned
            ),
            "https://res.openai.azure.com/openai/v1/responses?api-version=2025-04-01-preview"
        );
    }

    #[test]
    fn bodies_and_errors_follow_the_codec() {
        assert_eq!(
            body(Api::Azure, &json!({"model": "gpt-4o", "messages": []})),
            json!({"messages": []})
        );
        assert_eq!(
            body(Api::AzureResponses, &json!({"model": "gpt-5", "input": []})),
            json!({"model": "gpt-5", "input": []})
        );
        let error = json!({"error": {"code": "404", "message": "x", "innererror": {"code": "DeploymentNotFound"}}});
        assert_eq!(inner_code(&error).as_deref(), Some("DeploymentNotFound"));
        assert!(
            wire::error_code(
                &json!({"error": {"code": "429 has spaces!"}}),
                &["/error/code"]
            )
            .is_none()
        );
    }
}
