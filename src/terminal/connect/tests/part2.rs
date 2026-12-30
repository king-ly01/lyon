#[allow(unused_imports)]
use super::*;

    #[test]
    pub(crate) fn bedrock_derives_its_root_from_the_region_and_never_asks_for_aws_secrets() {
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
    pub(crate) fn custom_native_picks_a_protocol_and_legacy_custom_detects_without_pinning() {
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
    pub(crate) fn native_steps_speak_the_interface_language() {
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
    pub(crate) fn macos_paste_over_default_and_clean_base_url_enter_advances() {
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
