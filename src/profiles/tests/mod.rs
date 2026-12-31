use super::*;
use serde_json::json;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

fn parse(value: Value) -> Result<Config> {
    Config::parse(value.to_string().as_bytes())
}

fn key_dir(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("lyon-profiles-{tag}-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    root
}

/// `bytes` at `path` with the Unix mode `mode`; Windows has no mode to set.
fn key_file(path: &Path, bytes: &[u8], mode: u32) -> PathBuf {
    std::fs::write(path, bytes).unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    #[cfg(not(unix))]
    let _ = mode;
    path.to_path_buf()
}

#[test]
fn round40_model_efforts_do_not_change_defaults() -> Result<()> {
    let p = json!({"base_url":"http://127.0.0.1:8123/v1", "model":"gpt-5", "effort":"low"});
    let mut cfg = parse(json!({"profiles":{"a":p,"b":p}}))?;
    cfg.set_model_effort("a", Some(" gpt-5 "), Effort::Minimal)?;
    let mut cfg = parse(cfg.to_value())?;
    assert_eq!(cfg.profiles["a"].effort, Some(Effort::Low));
    assert_eq!(cfg.profiles["a"].model_efforts["gpt-5"], Effort::Minimal);
    assert!(cfg.profiles["b"].model_efforts.is_empty());
    let saved = cfg.to_value();
    for invalid in [" ", "a\nb"] {
        assert!(cfg.set_model_effort("a", Some(invalid), Effort::Max).is_err());
        assert_eq!(cfg.to_value(), saved);
    }
    cfg.set_model_effort("a", None, Effort::Medium)?;
    assert_eq!(cfg.profiles["a"].effort, Some(Effort::Medium));
    assert_eq!(cfg.profiles["a"].model_efforts["gpt-5"], Effort::Minimal);
    Ok(())
}

#[test]
fn profiles_load_utf8_bom() {
    let root = key_dir("bom");
    let path = root.join("profiles.json");
    let data = json!({"default":"local", "profiles":{
        "local":{"base_url":"http://127.0.0.1:11434/v1", "model":"a"}
    }});
    std::fs::write(&path, format!("\u{FEFF}{data}")).unwrap();
    assert_eq!(read(&path).unwrap().default.as_deref(), Some("local"));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn validates_schema_and_never_echoes_configuration() {
    for value in [
        json!({}),
        json!([]),
        json!({"profiles": {}, "api_key": "secret-fixture"}),
        json!({"profiles": {}, "default": "missing"}),
        json!({"profiles": {}, "default": null}),
    ] {
        let error = parse(value).err().unwrap().to_string();
        assert!(!error.contains("secret-fixture"));
    }
    for (field, bad) in [
        ("api_key", json!("secret-fixture")),
        ("api", json!("secret-fixture")),
        ("api", json!(null)),
        ("api", json!(1)),
        ("key_env", json!("BAD=secret-fixture")),
        ("key_env", json!(null)),
        ("key_env", json!("1BAD")),
        ("no_proxy", json!("secret-fixture")),
        ("no_proxy", json!(1)),
        ("no_proxy", json!(null)),
        ("model", json!("\u{1b}secret-fixture")),
        ("base_url", json!("https://secret-fixture@example.org")),
        ("base_url", json!("https://example.org?secret-fixture")),
        ("base_url", json!("file:///secret-fixture")),
        ("base_url", json!("http://example.org/v1")),
    ] {
        let mut profile =
            json!({"base_url":"https://example.org/v1", "model":"test", "key_env":"TEST_KEY"});
        profile[field] = bad;
        let error = parse(json!({"profiles":{"local":profile}}))
            .err()
            .unwrap()
            .to_string();
        assert!(!error.contains("secret-fixture"));
    }
    for bad in [
        json!("relative/secret-fixture"),
        json!("~other/secret-fixture"),
        json!(42),
        json!(null),
    ] {
        let mut profile = json!({"base_url":"https://example.org/v1", "model":"test"});
        profile["key_file"] = bad;
        let error = parse(json!({"profiles":{"local":profile}}))
            .err()
            .unwrap()
            .to_string();
        assert!(!error.contains("secret-fixture"));
    }
    let both = json!({"profiles":{"local":{
        "base_url":"https://example.org/v1", "model":"test",
        "key_env":"TEST_KEY", "key_file":"/absolute/secret-fixture"
    }}});
    assert_eq!(
        parse(both).err().unwrap().to_string(),
        "profile may set key_env or key_file, not both"
    );
    for (field, value) in [
        ("key_file", json!("/run/secrets/lyon-key")),
        ("key_file", json!("~/.lyon/key")),
        ("no_proxy", json!(true)),
        ("no_proxy", json!(false)),
    ] {
        let mut profile = json!({"base_url":"https://example.org/v1", "model":"test"});
        profile[field] = value;
        assert!(parse(json!({"profiles":{"local":profile}})).is_ok());
    }
    for name in ["", "../other", "has space", "\u{1b}", "-start", "中文"] {
        assert!(
            parse(
                json!({"profiles":{name:{"base_url":"http://localhost/v1", "model":"test"}}})
            )
            .is_err()
        );
    }
    assert!(
        !Config::parse(b"{secret-fixture")
            .err()
            .unwrap()
            .to_string()
            .contains("secret-fixture")
    );
}

#[test]
fn credentials_are_explicit_and_validated_only_on_resolve() {
    let config = parse(json!({"default":"local", "profiles":{
        "local":{"base_url":"http://127.0.0.1/v1", "model":"test", "key_env":"LOCAL_KEY"},
        "public":{"base_url":"https://example.org/v1", "model":"test"}
    }}))
    .unwrap();
    assert_eq!(config.default.as_deref(), Some("local"));
    assert!(
        config
            .resolve("public", |_| panic!("must not read implicit credentials"))
            .is_ok()
    );
    assert!(
        config
            .resolve("local", |key| {
                assert_eq!(key, "LOCAL_KEY");
                Ok("fixture".into())
            })
            .is_ok()
    );
    assert!(
        config
            .resolve("local", |_| Err("missing fixture env".into()))
            .is_err()
    );
    for value in ["", "   ", "fixture\r\nInjected: bad", "\0"] {
        assert!(config.resolve("local", |_| Ok(value.into())).is_err());
    }
    assert!(
        config
            .resolve("absent", |_| panic!("must not read credentials"))
            .is_err()
    );
}

#[test]
fn key_file_must_be_a_private_regular_file_with_a_valid_key() {
    // Mode bits and links exist only on Unix; where they do not, the fixtures that
    // relied on them are left out rather than read as something else.
    #[cfg(unix)]
    use std::os::unix::fs::symlink;
    let root = key_dir("key");
    let long = [b'k'; 4097];
    for (name, bytes, mode) in [
        ("good", &b"file-fixture-credential\r\n"[..], 0o600),
        ("readonly", b"file-fixture-credential", 0o400),
        ("crlf", b"\r\nfile-fixture-credential\r\n\r\n", 0o600),
        ("limit", &long[..4096], 0o600),
        #[cfg(unix)]
        ("group", b"secret-fixture", 0o640),
        #[cfg(unix)]
        ("other", b"secret-fixture", 0o604),
        #[cfg(unix)]
        ("world", b"secret-fixture", 0o666),
        ("empty", b"", 0o600),
        ("crlf-only", b"\r\n", 0o600),
        ("injection", b"secret-fixture\r\nInjected: yes", 0o600),
        ("nul", b"secret-fixture\0", 0o600),
        ("not-utf8", b"\xff\xfe", 0o600),
        ("too-long", &long, 0o600),
    ] {
        key_file(&root.join(name), bytes, mode);
    }
    std::fs::hard_link(
        key_file(&root.join("original"), b"linked-fixture", 0o600),
        root.join("hardlink"),
    )
    .unwrap();
    #[cfg(unix)]
    {
        symlink(root.join("good"), root.join("symlink")).unwrap();
        symlink(root.join("missing"), root.join("dangling")).unwrap();
        symlink(&root, root.join("parent-link")).unwrap();
    }
    std::fs::create_dir(root.join("directory")).unwrap();
    for name in [
        "good",
        "readonly",
        "crlf",
        "limit",
        #[cfg(unix)]
        "group",
        #[cfg(unix)]
        "other",
        #[cfg(unix)]
        "world",
        "empty",
        "crlf-only",
        "injection",
        "nul",
        "not-utf8",
        "too-long",
        "hardlink",
        #[cfg(unix)]
        "symlink",
        #[cfg(unix)]
        "dangling",
        #[cfg(unix)]
        "parent-link/good",
        "directory",
        "missing",
    ] {
        let accepted = matches!(name, "good" | "readonly" | "crlf" | "limit");
        let path = root.join(name);
        let config = parse(json!({"profiles":{"local":{
            "base_url":"http://127.0.0.1/v1", "model":"test", "key_file": path
        }}}))
        .unwrap();
        let result = config.resolve("local", |_| {
            panic!("key_file must not read the environment")
        });
        assert_eq!(result.is_ok(), accepted, "{name}");
        if let Err(error) = result {
            let error = error.to_string();
            assert!(
                !error.contains("secret-fixture")
                    && !error.contains("file-fixture-credential")
                    && !error.contains("linked-fixture")
                    && !error.contains(root.to_str().unwrap()),
                "{name}: {error}"
            );
        }
    }
    std::fs::remove_dir_all(&root).unwrap();
}

fn provider(id: &str) -> &'static Provider {
    PROVIDERS.iter().find(|p| p.id == id).unwrap()
}

#[test]
fn providers_are_ordered_validated_and_keep_their_settings() {
    assert_eq!(
        PROVIDERS.iter().map(|p| p.id).collect::<Vec<_>>(),
        [
            "openai",
            "deepseek",
            "volcengine-ark",
            "zhipu",
            "openrouter",
            "ollama-openai",
            "anthropic",
            "gemini",
            "azure",
            "azure-responses",
            "ollama",
            "bedrock",
            "custom-native",
            "custom"
        ]
    );
    assert_eq!(
        PROVIDERS.iter().map(|p| p.base_url).collect::<Vec<_>>(),
        [
            "https://api.openai.com/v1",
            "https://api.deepseek.com/v1",
            "https://ark.cn-beijing.volces.com/api/v3",
            "https://open.bigmodel.cn/api/paas/v4",
            "https://openrouter.ai/api/v1",
            "http://127.0.0.1:11434/v1",
            "https://api.anthropic.com/v1",
            "https://generativelanguage.googleapis.com/v1beta",
            "",
            "",
            "http://127.0.0.1:11434",
            "",
            "",
            "",
        ]
    );
    assert_eq!(
        PROVIDERS.iter().map(|p| p.label).collect::<Vec<_>>(),
        [
            "OpenAI",
            "DeepSeek",
            "火山方舟",
            "智谱 GLM",
            "OpenRouter",
            "Ollama（OpenAI 兼容）",
            "Anthropic Messages",
            "Google Gemini",
            "Azure OpenAI Chat",
            "Azure OpenAI Responses",
            "Ollama 原生",
            "AWS Bedrock Converse",
            "自定义原生协议端点",
            "自定义 OpenAI 兼容端点"
        ]
    );
    // The OpenAI-compatible presets and the two custom entries stay auto; every
    // native preset pins exactly one protocol, and `custom` stays last.
    assert_eq!(
        PROVIDERS
            .iter()
            .filter_map(|p| p.api.map(|api| (p.id, api)))
            .collect::<Vec<_>>(),
        [
            ("anthropic", Api::Anthropic),
            ("gemini", Api::Gemini),
            ("azure", Api::Azure),
            ("azure-responses", Api::AzureResponses),
            ("ollama", Api::Ollama),
            ("bedrock", Api::Bedrock),
        ]
    );
    assert_eq!(PROVIDERS.last().unwrap().id, "custom");
    for api in [
        Api::Anthropic,
        Api::Gemini,
        Api::Azure,
        Api::AzureResponses,
        Api::Ollama,
        Api::Bedrock,
    ] {
        assert_eq!(
            super::provider(api).map(|p| p.api),
            Some(Some(api)),
            "{}",
            api.label()
        );
    }
    assert!(PROVIDERS.iter().all(|p| !p.no_proxy));
    for provider in PROVIDERS {
        assert!(valid_name(provider.id), "{}", provider.id);
        if provider.base_url.is_empty() {
            assert!(matches!(
                provider.id,
                "azure" | "azure-responses" | "bedrock" | "custom-native" | "custom"
            ));
            continue;
        }
        let api = provider.api.unwrap_or(Api::Chat);
        assert!(
            Model::configure(
                provider.base_url,
                Some("fixture".into()),
                "test",
                false,
                api
            )
            .is_ok(),
            "{}",
            provider.id
        );
        assert_eq!(
            normalize_base(provider, "").unwrap(),
            provider.base_url,
            "{}",
            provider.id
        );
    }
}

#[test]
fn prepare_validates_keys_env_references_and_endpoints_without_echoing() {
    let openai = provider("openai");
    let custom = provider("custom");
    let pending = prepare_with(openai, "", "  direct-fixture-key \n", |_| {
        panic!("a typed key must not read the environment")
    })
    .unwrap();
    assert_eq!(pending.base_url, openai.base_url);
    assert!(
        matches!(&pending.secret, Some(Secret::Key(key)) if key == "direct-fixture-key"),
        "typed keys are trimmed and kept in memory only"
    );
    assert!(
        prepare_with(openai, "", &"k".repeat(4096), |_| unreachable!()).is_ok(),
        "a key up to the key file limit is accepted"
    );

    let pending = prepare_with(
        custom,
        " https://proxy.example/api/v1/ ",
        "$MY_KEY",
        |name| {
            assert_eq!(name, "MY_KEY");
            Ok("env-fixture-key".into())
        },
    )
    .unwrap();
    assert_eq!(pending.base_url, "https://proxy.example/api/v1");
    assert!(
        matches!(&pending.secret, Some(Secret::Reference(Credential::Env(name))) if name == "MY_KEY")
    );

    let pending = prepare_with(
        custom,
        "http://127.0.0.1:11434",
        "loopback-fixture-key\r\n",
        |_| unreachable!("a typed key must not read the environment"),
    )
    .unwrap();
    assert!(
        matches!(&pending.secret, Some(Secret::Key(key)) if key == "loopback-fixture-key"),
        "loopback endpoints accept keys and input is trimmed"
    );

    let long = "k".repeat(4097);
    for input in [
        "$",
        "$1BAD",
        "$BAD-NAME",
        "$BAD=secret-fixture",
        "bad\r\nsecret-fixture",
        "\0",
        long.as_str(),
    ] {
        let error = prepare_with(openai, "", input, |_| Ok("env-fixture-key".into()))
            .err()
            .unwrap()
            .to_string();
        assert!(
            !error.contains("secret-fixture") && !error.contains("env-fixture-key"),
            "{error}"
        );
    }
    assert_eq!(
        prepare_with(openai, "", "$MY_KEY", |_| Err("unavailable".into()))
            .err()
            .unwrap()
            .to_string(),
        "unavailable"
    );
    let error = prepare_with(
        openai,
        "",
        "$MY_KEY",
        |_| Ok("env\r\nsecret-fixture".into()),
    )
    .err()
    .unwrap()
    .to_string();
    assert!(!error.contains("secret-fixture"), "{error}");

    for (provider, base, input) in [
        (openai, "http://evil.example/v1", "direct-fixture-key"),
        (custom, "", "direct-fixture-key"),
        (custom, "   ", ""),
        (custom, "not a url secret-fixture", ""),
        (custom, "file:///secret-fixture", ""),
        (openai, "https://user:secret-fixture@api.openai.com/v1", ""),
        (openai, "https://api.openai.com/v1?secret-fixture", ""),
    ] {
        let error = prepare_with(provider, base, input, |_| {
            panic!("must not read the environment")
        })
        .err()
        .unwrap()
        .to_string();
        assert!(
            !error.contains("secret-fixture") && !error.contains("direct-fixture-key"),
            "{error}"
        );
    }
    assert_eq!(
        prepare_with(custom, "", "", |_| unreachable!())
            .err()
            .unwrap()
            .to_string(),
        "endpoint address is required for this provider"
    );
    assert_eq!(
        prepare_with(
            openai,
            "http://evil.example/v1",
            "direct-fixture-key",
            |_| unreachable!()
        )
        .err()
        .unwrap()
        .to_string(),
        "authenticated remote model endpoints require HTTPS"
    );
}

#[test]
fn base_addresses_lose_a_copied_endpoint_path() {
    let custom = provider("custom");
    for (typed, kept) in [
        (
            "https://proxy.example/v1/chat/completions/",
            "https://proxy.example/v1",
        ),
        ("https://proxy.example/models", "https://proxy.example"),
        ("https://proxy.example/responses", "https://proxy.example"),
        (
            "https://proxy.example/api/v3/",
            "https://proxy.example/api/v3",
        ),
    ] {
        assert_eq!(normalize_base(custom, typed).unwrap(), kept, "{typed}");
        assert_eq!(
            prepare_with(custom, typed, "", |_| unreachable!())
                .unwrap()
                .base_url,
            kept,
            "a profile keeps the clean base: {typed}"
        );
    }
}

#[tokio::test]
async fn listing_keeps_the_v1_base_discovery_adopted() {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let handle = std::thread::spawn(move || {
        for (status, body) in [
            ("404 Not Found", ""),
            ("200 OK", r#"{"data":[{"id":"a-model"}]}"#),
        ] {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let mut head = Vec::new();
            let mut byte = [0];
            while !head.ends_with(b"\r\n\r\n") {
                socket.read_exact(&mut byte).unwrap();
                head.push(byte[0]);
            }
            write!(
                socket,
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    });
    let mut pending = prepare_with(
        provider("custom"),
        &origin,
        "typed-fixture-key",
        |_| unreachable!(),
    )
    .unwrap();
    assert_eq!(pending.base_url(), origin);
    assert_eq!(pending.list().await.unwrap(), ["a-model"]);
    assert_eq!(
        pending.base_url(),
        format!("{origin}/v1"),
        "the base discovery adopted is the base the profile saves"
    );
    handle.join().unwrap();
}

#[test]
fn detail_shows_host_and_port_without_the_path() {
    assert_eq!(host("https://api.openai.com/v1"), "api.openai.com");
    assert_eq!(
        host("https://ark.cn-beijing.volces.com/api/v3"),
        "ark.cn-beijing.volces.com"
    );
    assert_eq!(host("http://127.0.0.1:11434/v1"), "127.0.0.1:11434");
    assert_eq!(host("http://[::1]:11434/v1"), "[::1]:11434");
    assert_eq!(host("http://localhost:80/v1"), "localhost");
    assert_eq!(host("not a url"), "not a url");
}

#[test]
fn configuration_round_trips_and_edits_preserve_other_profiles() {
    let empty = parse(json!({"profiles":{}})).unwrap();
    assert_eq!(empty.to_value(), json!({"profiles":{}}), "no null default");
    let config = parse(json!({"default":"alpha", "profiles":{
        "alpha":{"base_url":"https://example.org/v1", "model":"a", "key_env":"A_KEY", "api":"chat"},
        "local":{"base_url":"http://127.0.0.1:11434/v1", "model":"b", "key_file":"/run/secrets/k", "no_proxy":true,"api":"responses"},
        "plain":{"base_url":"https://other.org/v1", "model":"c"}
    }}))
    .unwrap();
    let mut edited = parse(config.to_value()).unwrap();
    assert_eq!(edited.to_value(), config.to_value());
    assert_eq!(edited.fresh_name("openai"), "openai");
    assert_eq!(edited.fresh_name("alpha"), "alpha-2");
    edited.profiles.insert(
        "alpha-2".into(),
        Profile {
            api: None,
            base_url: "https://example.org/v1".into(),
            model: "a".into(),
            credential: None,
            no_proxy: false,
            effort: None,
            model_efforts: BTreeMap::new(),
            fallback: Vec::new(),
            role_fallbacks: BTreeMap::new(),
            env: BTreeMap::new(),
            tmpdir: None,
            options: Options::default(),
        },
    );
    assert_eq!(edited.fresh_name("alpha"), "alpha-3");
    assert_eq!(
        edited.set_default("missing").unwrap_err().to_string(),
        "profile not found"
    );
    assert_eq!(
        edited.remove("missing").unwrap_err().to_string(),
        "profile not found"
    );
    assert_eq!(edited.default.as_deref(), Some("alpha"));
    edited.set_default("local").unwrap();
    assert_eq!(edited.default.as_deref(), Some("local"));
    edited.remove("plain").unwrap();
    assert_eq!(
        edited.default.as_deref(),
        Some("local"),
        "other default kept"
    );
    let mut round = parse(edited.to_value()).unwrap();
    assert_eq!(round.to_value(), edited.to_value());
    assert_eq!(round.profiles.len(), 3);
    assert_eq!(round.profiles["local"].api, Some(Api::Responses));
    assert_eq!(round.profiles["alpha"].api, Some(Api::Chat));
    assert_eq!(round.profiles["alpha-2"].api, None);
    assert!(matches!(
        round.profiles["alpha"].credential,
        Some(Credential::Env(ref name)) if name == "A_KEY"
    ));
    assert!(round.profiles["alpha-2"].credential.is_none());
    assert!(!round.profiles["alpha-2"].no_proxy);
    assert!(matches!(
        round.profiles["local"].credential,
        Some(Credential::File(ref path)) if path == "/run/secrets/k"
    ));
    assert!(round.profiles["local"].no_proxy);
    assert!(!round.profiles["alpha"].no_proxy);
    round.remove("local").unwrap();
    assert_eq!(round.default, None, "removing the default clears it");
    assert_eq!(round.profiles.len(), 2);
}

#[test]
fn fallback_round_trips_and_resolves_beside_the_main_model() {
    let config = parse(json!({"profiles":{
        "main":{"base_url":"https://example.org/v1", "model":"a", "fallback":["b", "other/c"]},
        "other":{"base_url":"https://other.org/v1", "model":"c"}
    }}))
    .unwrap();
    assert_eq!(config.profiles["main"].fallback, ["b", "other/c"]);
    let round = parse(config.to_value()).unwrap();
    assert_eq!(round.to_value(), config.to_value());
    assert!(
        round.to_value()["profiles"]["other"].get("fallback").is_none(),
        "an empty list is not written"
    );
    let fallbacks = config.fallbacks("main").unwrap();
    assert_eq!(
        fallbacks.iter().map(|model| model.name.as_str()).collect::<Vec<_>>(),
        ["b", "other/c"]
    );
    assert!(fallbacks
        .iter()
        .all(|model| model.profile.as_deref() == Some("main")));
    assert!(config.fallbacks("missing").unwrap().is_empty());

    // A bare id stays beside the main model; a profile name or `<profile>/<model_id>`
    // is a spec for another profile.
    let primary = config.resolve("main", credential).unwrap();
    let beside = config
        .fallback_beside(&primary, "d", || unreachable!("a profile has an endpoint"))
        .unwrap()
        .unwrap();
    assert_eq!(beside.name, "d");
    assert_eq!(beside.profile.as_deref(), Some("main"));
    for spec in ["other", "other/c"] {
        assert!(
            config
                .fallback_beside(&primary, spec, || unreachable!("left to resolve_spec"))
                .is_none(),
            "{spec}"
        );
    }
    let plain = Model::new("https://example.org/v1", None, "a").unwrap();
    let beside = config
        .fallback_beside(&plain, "b", || Model::new("https://example.org/v1", None, "b"))
        .unwrap()
        .unwrap();
    assert_eq!(beside.name, "b");
    assert!(beside.profile.is_none());

    for bad in [
        json!("b"),
        json!(1),
        json!(null),
        json!([""]),
        json!([" "]),
        json!([1]),
        json!(["b\u{1b}"]),
    ] {
        let error = parse(json!({"profiles":{"main":{
            "base_url":"https://example.org/v1", "model":"a", "fallback": bad
        }}}))
        .err()
        .unwrap()
        .to_string();
        assert_eq!(
            error,
            "profile fallback must be a list of model names",
            "{bad}"
        );
    }
}

#[test]
fn tri48_fallback_beside_without_primary_profile_resolves_aliases() {
    let config = parse(json!({"profiles":{
        "other":{"base_url":"https://other.org/v1", "model":"c"}
    }}))
    .unwrap();
    let plain = Model::new("https://example.org/v1", None, "a").unwrap();
    for spec in ["other", "other/c"] {
        assert!(
            config
                .fallback_beside(&plain, spec, || unreachable!("left to resolve_spec"))
                .is_none(),
            "{spec}"
        );
    }
    let beside = config
        .fallback_beside(&plain, "b", || Model::new("https://example.org/v1", None, "b"))
        .unwrap()
        .unwrap();
    assert_eq!(beside.name, "b");
    assert!(beside.profile.is_none());
}

#[test]
fn effort_round_trips_at_both_levels_and_is_omitted_when_absent() {
    let bare =
        parse(json!({"profiles":{"local":{"base_url":"http://127.0.0.1/v1", "model":"test"}}}))
            .unwrap();
    assert_eq!(
        bare.to_value(),
        json!({"profiles":{"local":{"base_url":"http://127.0.0.1/v1", "model":"test"}}}),
        "no null effort"
    );
    assert!(bare.effort.is_none() && bare.profiles["local"].effort.is_none());
    let config = parse(json!({"effort":"low", "profiles":{
        "local":{"base_url":"http://127.0.0.1/v1", "model":"test", "effort":"max"},
        "other":{"base_url":"http://127.0.0.1/v1", "model":"test"}
    }}))
    .unwrap();
    assert_eq!(config.effort, Some(Effort::Low));
    assert_eq!(config.profiles["local"].effort, Some(Effort::Max));
    assert!(config.profiles["other"].effort.is_none());
    let round = parse(config.to_value()).unwrap();
    assert_eq!(round.to_value(), config.to_value());
    assert_eq!(round.to_value()["effort"], "low");
    assert_eq!(round.to_value()["profiles"]["local"]["effort"], "max");
    assert!(
        round.to_value()["profiles"]["other"]
            .get("effort")
            .is_none()
    );
    for name in ["none", "low", "medium", "high", "max"] {
        let config = parse(json!({"effort": name, "profiles":{
            "local":{"base_url":"http://127.0.0.1/v1", "model":"test", "effort": name}
        }}))
        .unwrap();
        assert_eq!(config.to_value()["effort"], name);
        assert_eq!(config.to_value()["profiles"]["local"]["effort"], name);
    }
    for bad in [
        json!("extreme"),
        json!("HIGH"),
        json!(""),
        json!(null),
        json!(1),
        json!(["high"]),
        json!("secret-fixture"),
    ] {
        for (field, document) in [
            ("effort", json!({"effort": bad, "profiles":{}})),
            (
                "profile effort",
                json!({"profiles":{"local":{
                    "base_url":"http://127.0.0.1/v1", "model":"test", "effort": bad
                }}}),
            ),
        ] {
            assert_eq!(
                parse(document).err().unwrap().to_string(),
                format!("{field} must be none, minimal, low, medium, high, xhigh or max"),
                "{bad}"
            );
        }
    }
    assert!(
        parse(json!({"efforts":"high", "profiles":{}})).is_err(),
        "the schema stays strict"
    );
    assert!(
        parse(json!({"profiles":{"local":{
            "base_url":"http://127.0.0.1/v1", "model":"test", "efforts":"high"
        }}}))
        .is_err()
    );
}

#[test]
fn model_families_are_matched_case_insensitively() {
    for (name, reasoning, responses) in [
        ("gpt-5", true, true),
        ("GPT-5-Mini", true, true),
        ("openai/gpt-5.1", true, true),
        ("gpt-6", true, true),
        ("o3-mini", true, true),
        ("o4-mini", true, true),
        ("codex-mini-latest", true, true),
        ("o1-preview", true, false),
        ("DeepSeek-R1", true, false),
        ("QwQ-32B", true, false),
        ("kimi-k2-thinking", true, false),
        ("alpha", false, false),
        ("slash-test", false, false),
        ("fixture", false, false),
        ("test", false, false),
        ("gpt-4o", false, false),
        ("llama3", false, false),
    ] {
        assert_eq!(reasoning_model(name), reasoning, "{name}");
        assert_eq!(wire::responses_family(name), responses, "{name}");
    }
}

#[test]
fn resolve_takes_the_profile_effort_then_the_preference_then_the_model() {
    let effort = |preference: Option<&str>, model: &str, profile: Option<&str>| {
        let mut document = json!({"profiles":{"local":{
            "base_url":"http://127.0.0.1/v1", "model":model
        }}});
        if let Some(effort) = preference {
            document["effort"] = json!(effort);
        }
        if let Some(effort) = profile {
            document["profiles"]["local"]["effort"] = json!(effort);
        }
        parse(document)
            .unwrap()
            .resolve("local", |_| unreachable!("no credential to read"))
            .unwrap()
            .effort
    };
    for model in [
        "gpt-5",
        "GPT-5-Mini",
        "openai/gpt-5.1",
        "gpt-6",
        "o1-preview",
        "o3-mini",
        "o4-mini",
        "codex-mini-latest",
        "DeepSeek-R1",
        "QwQ-32B",
        "kimi-k2-thinking",
    ] {
        assert_eq!(effort(None, model, None), Effort::High, "{model}");
    }
    for model in ["alpha", "slash-test", "fixture", "test", "gpt-4o", "llama3"] {
        assert_eq!(effort(None, model, None), Effort::None, "{model}");
    }
    assert_eq!(
        effort(Some("low"), "gpt-5", None),
        Effort::Low,
        "the preference beats the model"
    );
    assert_eq!(effort(Some("low"), "alpha", None), Effort::Low);
    assert_eq!(effort(None, "gpt-5", Some("max")), Effort::Max);
    assert_eq!(
        effort(Some("low"), "gpt-5", Some("max")),
        Effort::Max,
        "the profile beats the preference"
    );
    assert_eq!(
        effort(Some("low"), "gpt-5", Some("none")),
        Effort::None,
        "a saved none is kept"
    );
    assert_eq!(
        effort(Some("none"), "gpt-5", None),
        Effort::None,
        "a saved none is kept over the model"
    );
}

#[test]
fn public_api_child() {
    let Ok(case) = std::env::var("LYON_PROFILES_TEST_CASE") else {
        return;
    };
    match case.as_str() {
        "missing" => {
            assert!(names().unwrap().is_empty());
            assert!(default_name().unwrap().is_none());
            assert!(resolve("local").is_err());
        }
        "configured" => {
            assert_eq!(names().unwrap(), ["alpha", "local"]);
            assert_eq!(default_name().unwrap().as_deref(), Some("local"));
            assert!(resolve("alpha").is_ok());
            assert!(resolve("local").is_ok());
        }
        "missing_key" => {
            assert_eq!(names().unwrap(), ["alpha", "local"]);
            assert!(resolve("local").is_err());
        }
        "key_file_ready" => {
            assert_eq!(
                availability().unwrap(),
                [("alpha", true), ("local", true)]
                    .map(|(name, ready)| (name.to_owned(), ready))
            );
            assert!(resolve("local").is_ok());
        }
        "key_file_exposed" => {
            assert_eq!(
                availability().unwrap(),
                [("alpha", true), ("local", false)]
                    .map(|(name, ready)| (name.to_owned(), ready))
            );
            let error = resolve("local").err().unwrap().to_string();
            assert!(!error.contains("fixture-not-a-real-key"));
        }
        "invalid" => {
            assert!(names().is_err());
            assert!(
                preference().is_none(),
                "an unreadable preference must not fail startup"
            );
        }
        _ => panic!("unknown case"),
    }
}

fn endpoint() -> (
    std::net::SocketAddr,
    std::sync::mpsc::Receiver<(String, Value)>,
) {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        let mut headers = Vec::new();
        let mut byte = [0];
        while !headers.ends_with(b"\r\n\r\n") {
            socket.read_exact(&mut byte).unwrap();
            headers.push(byte[0]);
        }
        let headers = String::from_utf8(headers).unwrap();
        let length: usize = headers
            .lines()
            .find_map(|line| {
                let (key, value) = line.split_once(':')?;
                key.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse().unwrap())
            })
            .unwrap();
        let mut body = vec![0; length];
        socket.read_exact(&mut body).unwrap();
        let response = r#"{"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"ok"}}]}"#;
        write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}", response.len()).unwrap();
        tx.send((headers, serde_json::from_slice(&body).unwrap()))
            .unwrap();
    });
    (address, rx)
}

#[tokio::test]
async fn resolved_profile_sends_bound_credentials_and_model_to_its_endpoint() {
    let file = key_file(
        &key_dir("bound").join("key"),
        b"bound-fixture-credential\r\n",
        0o600,
    );
    for (field, value) in [("key_env", json!("BOUND_KEY")), ("key_file", json!(file))] {
        let (address, captured) = endpoint();
        let config = parse(json!({"profiles":{"bound":{
            "base_url":format!("http://{address}/custom/v1"),
            "model":"bound-model",
            field: value
        }}}))
        .unwrap();
        let model = config
            .resolve("bound", |name| {
                assert_eq!(name, "BOUND_KEY");
                Ok("bound-fixture-credential".into())
            })
            .unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        assert_eq!(
            model.complete(&[], &[], &tx).await.unwrap()["content"],
            "ok"
        );
        assert_eq!(
            rx.recv().await.unwrap(),
            crate::progress::Event::Delta("ok".into())
        );
        let (headers, body) = captured.recv().unwrap();
        assert!(headers.starts_with("POST /custom/v1/chat/completions HTTP/1.1"));
        assert!(
            headers
                .to_ascii_lowercase()
                .contains("authorization: bearer bound-fixture-credential\r\n")
        );
        assert_eq!(body["model"], "bound-model");
    }
    std::fs::remove_dir_all(file.parent().unwrap()).unwrap();
}

#[test]
fn public_api_uses_dedicated_read_only_config_and_live_env() {
    let root = std::env::temp_dir().join(format!("lyon-profiles-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let config = |case: &str| {
        let local = if case.starts_with("key_file") {
            json!({"base_url":"http://127.0.0.1/v1", "model":"test", "key_file":"~/lyon-profile-key"})
        } else {
            json!({"base_url":"http://127.0.0.1/v1", "model":"test", "key_env":"LYON_PROFILE_FIXTURE_KEY"})
        };
        json!({"default":"local", "profiles":{
            "local": local,
            "alpha":{"base_url":"https://example.org/v1", "model":"test", "no_proxy":true}
        }})
        .to_string()
    };
    for (case, use_xdg) in [
        ("missing", true),
        ("configured", true),
        ("configured", false),
        ("missing_key", true),
        ("key_file_ready", true),
        ("key_file_exposed", false),
        ("invalid", true),
    ] {
        let home = root.join(format!("{case}-{use_xdg}"));
        let xdg = home.join("xdg");
        let config_root = if use_xdg {
            xdg.clone()
        } else {
            home.join(".config")
        };
        let dir = config_root.join("lyon-rust");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("profiles.json");
        if case == "invalid" {
            std::fs::write(&path, "invalid secret-fixture").unwrap();
        } else if case != "missing" {
            std::fs::write(&path, config(case)).unwrap();
        }
        if case.starts_with("key_file") {
            key_file(
                &home.join("lyon-profile-key"),
                b"fixture-not-a-real-key\n",
                if case == "key_file_ready" {
                    0o600
                } else {
                    0o644
                },
            );
        }
        let before = std::fs::read(&path).ok();
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "profiles::tests::public_api_child",
                "--nocapture",
            ])
            .env("HOME", &home)
            .env(
                "XDG_CONFIG_HOME",
                if use_xdg {
                    xdg.as_os_str()
                } else {
                    std::ffi::OsStr::new("")
                },
            )
            .env("LYON_PROFILES_TEST_CASE", case)
            .env_remove("LYON_PROFILE_FIXTURE_KEY");
        if case == "configured" {
            command.env("LYON_PROFILE_FIXTURE_KEY", "fixture-not-a-real-key");
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert_eq!(std::fs::read(&path).ok(), before);
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn no_proxy_child() {
    if std::env::var_os("LYON_PROFILES_NO_PROXY").is_none() {
        return;
    }
    let (direct, _direct_request) = endpoint();
    let (listing, requests) = model_server(1);
    const DIRECT_PROVIDER: Provider = Provider {
        id: "direct-gateway",
        label: "Direct Gateway",
        base_url: "https://gateway.example.com/v1",
        no_proxy: true,
        api: None,
        key_env: &[],
    };
    let mut pending = prepare(
        &DIRECT_PROVIDER,
        &format!("http://{listing}/v1"),
        "fixture-token",
    )
    .unwrap();
    assert_eq!(pending.list().await.unwrap(), ["a-model", "b-model"]);
    assert!(captured(&requests).0.starts_with("GET /v1/models "));
    let (local, requests) = model_server(2);
    let base = format!("http://{local}/v1");
    prepare(provider("custom"), &base, "local-secret")
        .unwrap()
        .list()
        .await
        .unwrap();
    assert!(captured(&requests).0.starts_with("GET /v1/models "));
    let local = Model::new(&base, Some("local-secret".into()), "test").unwrap();
    chat(&local).await;
    assert!(
        captured(&requests)
            .0
            .starts_with("POST /v1/chat/completions ")
    );
    let (proxied, _proxied_request) = endpoint();
    let dir = PathBuf::from(std::env::var_os("XDG_CONFIG_HOME").unwrap()).join("lyon-rust");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("profiles.json"),
        json!({"profiles":{
            "direct":{"base_url":format!("http://{direct}/v1"), "model":"test", "no_proxy":true},
            "proxied":{"base_url":format!("http://{proxied}/v1"), "model":"test"}
        }})
        .to_string(),
    )
    .unwrap();
    for (name, ready) in [("direct", true), ("proxied", false)] {
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        let result = resolve(name).unwrap().complete(&[], &[], &tx).await;
        assert_eq!(result.is_ok(), ready, "{name}");
    }
}

#[test]
fn no_proxy_profile_connects_directly_despite_proxy_environment() {
    use std::io::{Read, Write};
    let proxy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = proxy.local_addr().unwrap();
    let (tx, contacted) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        let (mut socket, _) = proxy.accept().unwrap();
        let mut head = [0u8; 4];
        if socket.read_exact(&mut head).is_ok() {
            let _ = tx.send(());
        }
        let _ = socket.write_all(
            b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
    });
    let home = key_dir("proxy").join("home");
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", "profiles::tests::no_proxy_child", "--nocapture"])
        .env("LYON_PROFILES_NO_PROXY", "1")
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join("xdg"))
        .env("http_proxy", format!("http://{address}"))
        .env_remove("HTTP_PROXY")
        .env_remove("HTTPS_PROXY")
        .env_remove("https_proxy")
        .env_remove("ALL_PROXY")
        .env_remove("all_proxy")
        .env_remove("NO_PROXY")
        .env_remove("no_proxy");
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(contacted.try_recv().is_ok());
    drop(std::net::TcpStream::connect(address));
    handle.join().unwrap();
    std::fs::remove_dir_all(home.parent().unwrap()).unwrap();
}

fn model_server(
    requests: usize,
) -> (
    std::net::SocketAddr,
    std::sync::mpsc::Receiver<(String, Value)>,
) {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for turn in 0..requests {
            let Ok((mut socket, _)) = listener.accept() else {
                break;
            };
            socket
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let mut head = Vec::new();
            let mut byte = [0];
            while !head.ends_with(b"\r\n\r\n") {
                socket.read_exact(&mut byte).unwrap();
                head.push(byte[0]);
            }
            let head = String::from_utf8(head).unwrap();
            let length: usize = head
                .lines()
                .find_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    key.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse().unwrap())
                })
                .unwrap_or(0);
            let mut body = vec![0; length];
            socket.read_exact(&mut body).unwrap();
            let body = if length == 0 {
                Value::Null
            } else {
                serde_json::from_slice(&body).unwrap()
            };
            let responses = head.starts_with("POST /v1/responses ");
            let response = if responses && turn == 0 {
                concat!(
                    "data: {\"type\":\"response.output_item.added\",\"output_index\":1,\"item\":{\"type\":\"function_call\",\"id\":\"fc_1\",\"call_id\":\"call_1\",\"name\":\"lookup\",\"arguments\":\"\"}}\n\n",
                    "data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":1,\"delta\":\"{\"}\n\n",
                    "data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":1,\"delta\":\"}\"}\n\n",
                    "data: {\"type\":\"response.function_call_arguments.done\",\"output_index\":1,\"arguments\":\"{}\"}\n\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[{\"type\":\"reasoning\"},{\"type\":\"function_call\",\"call_id\":\"call_1\",\"name\":\"lookup\",\"arguments\":\"{}\"}],\"usage\":{\"input_tokens\":5,\"output_tokens\":2}}}\n\n"
                )
            } else if responses {
                "event: response.output_text.delta\ndata: {\"delta\":\"ok\"}\n\nevent: response.completed\ndata: {\"response\":{\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok\"}]}]}}\n\n"
            } else if head.starts_with("GET ") {
                r#"{"object":"list","data":[{"id":"b-model"},{"id":"a-model"},{"id":"a-model"}]}"#
            } else {
                r#"{"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"ok"}}]}"#
            };
            let mime = if responses {
                "text/event-stream"
            } else {
                "application/json"
            };
            let status = if head.starts_with("GET /models ") { "404 Not Found" } else { "200 OK" };
            write!(socket, "HTTP/1.1 {status}\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}", response.len()).unwrap();
            tx.send((head, body)).unwrap();
        }
    });
    (address, rx)
}

fn captured(rx: &std::sync::mpsc::Receiver<(String, Value)>) -> (String, Value) {
    rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap()
}

#[tokio::test]
async fn responses_profile_replays_images_and_tool_results_across_turns() {
    let (address, requests) = model_server(3);
    let config = parse(json!({"default":"test","profiles":{"test":{
        "api":"responses","base_url":format!("http://{address}/v1/responses"),
        "no_proxy":true,"key_env":"TEST_KEY","model":"test-model"
    }}}))
    .unwrap();
    let mut model = config
        .resolve("test", |_| Ok("fixture-key".into()))
        .unwrap();
    model.effort = crate::Effort::High;
    model.project = "project prompt".into();
    let tools = [
        json!({"type":"function","function":{"name":"lookup","description":"Look up","parameters":{"type":"object"}}}),
    ];
    let mut history = vec![
        json!({"role":"user","content":[{"type":"text","text":"look"},
        {"type":"image_url","image_url":{"url":"data:image/png;base64,AA==","detail":"low"}}]}),
    ];
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let (mut call, usage) = model
        .complete_with_usage(&history, &tools, &tx)
        .await
        .unwrap();
    assert_eq!((usage.prompt, usage.completion, usage.total()), (5, 2, 7));
    assert_eq!(
        call["tool_calls"],
        json!([{"type":"function","id":"call_1","function":{"name":"lookup","arguments":"{}"}}])
    );
    let (head, first) = captured(&requests);
    assert!(head.starts_with("POST /v1/responses HTTP/1.1"));
    assert!(
        head.to_lowercase()
            .contains("authorization: bearer fixture-key")
    );
    assert_eq!(first["model"], "test-model");
    assert_eq!(first["stream"], true);
    assert_eq!(first["reasoning"], json!({"effort":"high","summary":"auto"}));
    assert!(first.get("messages").is_none() && first.get("reasoning_effort").is_none());
    assert_eq!(
        first["tools"],
        json!([{"type":"function","name":"lookup","description":"Look up","parameters":{"type":"object"},"strict":false}])
    );
    assert_eq!(first["instructions"], "project prompt");
    assert_eq!(
        first["input"],
        json!([{"role":"user","content":[
        {"type":"input_text","text":"look"},{"type":"input_image","image_url":"data:image/png;base64,AA==","detail":"low"}]}])
    );
    call["lyon_elapsed_ms"] = json!(30);
    history.push(call);
    history.push(json!({"role":"tool","tool_call_id":"call_1","content":"result"}));
    let answer = model.complete(&history, &tools, &tx).await.unwrap();
    assert_eq!(answer, json!({"role":"assistant","content":"ok"}));
    assert_eq!(
        rx.try_recv().unwrap(),
        crate::progress::Event::Delta("ok".into())
    );
    let (_, second) = captured(&requests);
    assert_eq!(
        second["input"][1],
        json!({"type":"function_call","call_id":"call_1","name":"lookup","arguments":"{}"})
    );
    assert_eq!(
        second["input"][2],
        json!({"type":"function_call_output","call_id":"call_1","output":"result"})
    );
    history.push(answer);
    history.push(json!({"role":"user","content":"again"}));
    model.effort = crate::Effort::None;
    model.clone().complete(&history, &[], &tx).await.unwrap();
    let (_, third) = captured(&requests);
    assert_eq!(third["input"][3], history[3]);
    assert_eq!(third["input"][4], history[4]);
    assert!(!third.to_string().contains("lyon_elapsed_ms"));
    assert!(third.get("tools").is_none() && third.get("reasoning").is_none());
}

async fn chat(model: &Model) -> Value {
    let (tx, _rx) = tokio::sync::mpsc::channel(4);
    model.complete(&[], &[], &tx).await.unwrap()
}

async fn bearer(model: &Model, rx: &std::sync::mpsc::Receiver<(String, Value)>) -> String {
    assert_eq!(chat(model).await["content"], "ok");
    let (head, _) = captured(rx);
    head.to_ascii_lowercase()
        .lines()
        .find_map(|line| line.strip_prefix("authorization: "))
        .unwrap_or_default()
        .to_owned()
}

#[tokio::test]
async fn interactive_child() {
    let Ok(case) = std::env::var("LYON_PROFILES_INTERACTIVE") else {
        return;
    };
    let root = PathBuf::from(std::env::var_os("XDG_CONFIG_HOME").unwrap()).join("lyon-rust");
    let config = root.join("profiles.json");
    let contents =
        || -> Value { serde_json::from_slice(&std::fs::read(&config).unwrap()).unwrap() };
    let openai = provider("openai");
    let custom = provider("custom");
    match case.as_str() {
        "round46_native" => {
            let (address, requests) = model_server(1);
            let base = format!("http://{address}/v1");
            let mut pending = prepare_native(provider("custom-native"), &base, "fixture-key46", Api::Anthropic, Options::default()).unwrap();
            pending.list().await.unwrap();
            let (head, _) = captured(&requests);
            assert!(head.starts_with("GET /v1/models"));
            assert!(!config.exists());
            pending.save("a-model").unwrap();
            let saved = load().unwrap();
            assert!(can_reuse(provider("custom-native"), &base, Api::Anthropic));
            assert!(!can_reuse(provider("custom-native"), &base, Api::Gemini));
            let repeated = prepare_native(provider("custom-native"), &base, "", Api::Anthropic, Options::default()).unwrap();
            assert!(matches!(repeated.secret, Some(Secret::Reference(Credential::File(_)))));
            let key = saved.profiles["custom-native"].cache_key().unwrap();
            assert!(key.starts_with("native-"));
            let cache = load_model_cache();
            assert_eq!(cache.len(), 1);
            assert!(cache[&key].models.iter().any(|s| s == "b-model"));
            assert!(!std::fs::read_to_string(model_cache_path().unwrap()).unwrap().contains("fixture-key46"));
            assert!(requests.try_recv().is_err());
            for (id, api) in [("gemini", Api::Gemini), ("ollama", Api::Ollama), ("anthropic", Api::Anthropic)] {
                let mut pending = prepare_native(provider(id), &base, "test-key46", api, Options::default()).unwrap();
                pending.discovered = vec![format!("{id}-model")];
                pending.save("selected").unwrap();
                let key = load().unwrap().profiles[id].cache_key().unwrap();
                assert_eq!(load_model_cache()[&key].models, [format!("{id}-model")]);
            }
        }
        "refresh_v1" => {
            let (address, requests) = model_server(4);
            let live = prepare(custom, &format!("http://{address}"), "fixture-token")
                .unwrap().save("initial").unwrap();
            let before = contents();
            assert_eq!(refresh_cached_models().await.unwrap(), (1, 2));
            assert!(captured(&requests).0.starts_with("GET /models "));
            assert!(captured(&requests).0.starts_with("GET /v1/models "));
            for model in [live, resolve_spec("a-model", None).unwrap()] {
                chat(&model).await;
                assert!(captured(&requests).0.starts_with("POST /v1/chat/completions "));
            }
            assert_eq!(contents(), before);
        }
        "direct" => {
            let (address, requests) = model_server(2);
            let mut pending = prepare(
                openai,
                &format!("http://{address}/v1/"),
                "  direct-fixture-key \n",
            )
            .unwrap();
            assert_eq!(pending.list().await.unwrap(), ["a-model", "b-model"]);
            let (head, body) = captured(&requests);
            assert!(head.starts_with("GET /v1/models HTTP/1.1"));
            assert!(
                head.to_ascii_lowercase()
                    .contains("authorization: bearer direct-fixture-key\r\n")
            );
            assert!(body.is_null(), "listing sends no body");
            assert!(!root.exists(), "nothing is written before save");

            let model = pending.save(" a-model ").unwrap();
            assert_eq!(model.profile.as_deref(), Some("openai"));
            assert_eq!(bearer(&model, &requests).await, "bearer direct-fixture-key");
            let value = contents();
            assert_eq!(value["default"], "openai", "first profile becomes default");
            assert_eq!(
                value["profiles"]["openai"]["base_url"],
                format!("http://{address}/v1")
            );
            assert_eq!(value["profiles"]["openai"]["model"], "a-model");
            assert!(value["profiles"]["openai"].get("no_proxy").is_none());
            let key = value["profiles"]["openai"]["key_file"].as_str().unwrap();
            assert!(
                key.starts_with(root.join("keys").to_str().unwrap()),
                "{key}"
            );
            assert_eq!(std::fs::read(key).unwrap(), b"direct-fixture-key");
            // Only Unix has mode bits to keep private.
            #[cfg(unix)]
            {
                let mode =
                    |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode(Path::new(key)), 0o600);
                assert_eq!(mode(&root.join("keys")), 0o700);
                assert_eq!(mode(&root) & 0o077, 0o000, "config dir is private");
            }
            assert_eq!(default_name().unwrap().as_deref(), Some("openai"));
            assert_eq!(
                choices().unwrap(),
                [(
                    "openai".to_owned(),
                    format!("a-model · 127.0.0.1:{} · [默认] · ✓ 可连接", address.port())
                )]
            );
            assert_eq!(availability().unwrap(), [("openai".to_owned(), true)]);
            assert_eq!(
                resolve("openai").unwrap().profile.as_deref(),
                Some("openai")
            );
        }
        "direct_no_proxy" => {
            const DIRECT_PROVIDER: Provider = Provider {
                id: "direct-gateway",
                label: "Direct Gateway",
                base_url: "https://gateway.example.com/v1",
                no_proxy: true,
                api: None,
                key_env: &[],
            };
            prepare(&DIRECT_PROVIDER, "", "direct-fixture-key")
                .unwrap()
                .save("ep-fixture")
                .unwrap();
            let value = contents();
            assert_eq!(value["profiles"]["direct-gateway"]["no_proxy"], true);
            assert_eq!(
                value["profiles"]["direct-gateway"]["base_url"],
                "https://gateway.example.com/v1"
            );
            let key = value["profiles"]["direct-gateway"]["key_file"]
                .as_str()
                .unwrap();
            assert!(key.ends_with("/keys/direct-gateway.key"), "{key}");
            assert_eq!(std::fs::read(key).unwrap(), b"direct-fixture-key");
            assert_eq!(
                resolve("direct-gateway").unwrap().profile.as_deref(),
                Some("direct-gateway")
            );
        }
        "names" => {
            prepare(openai, "", "first-fixture-key")
                .unwrap()
                .save("m1")
                .unwrap();
            prepare(openai, "", "second-fixture-key")
                .unwrap()
                .save("m2")
                .unwrap();
            let third = prepare(openai, "https://other.example/v1", "")
                .unwrap()
                .save("m3")
                .unwrap();
            assert_eq!(third.profile.as_deref(), Some("openai-3"));
            prepare(provider("deepseek"), "", "")
                .unwrap()
                .save("m4")
                .unwrap();
            let value = contents();
            assert_eq!(value["default"], "openai", "default is not replaced");
            assert_eq!(
                names().unwrap(),
                ["deepseek", "openai", "openai-2", "openai-3"]
            );
            assert_eq!(
                value["profiles"]["openai-3"],
                json!({"base_url":"https://other.example/v1", "model":"m3"})
            );
            assert_eq!(
                value["profiles"]["deepseek"],
                json!({"base_url":"https://api.deepseek.com/v1", "model":"m4"})
            );
            assert_ne!(
                value["profiles"]["openai"]["key_file"],
                value["profiles"]["openai-2"]["key_file"],
                "new credentials must not replace other profiles"
            );
            assert_eq!(
                std::fs::read(value["profiles"]["openai"]["key_file"].as_str().unwrap())
                    .unwrap(),
                b"first-fixture-key"
            );
        }
        "reuse" => {
            prepare(openai, "", "first-fixture-key")
                .unwrap()
                .save("m1")
                .unwrap();
            assert!(can_reuse(openai, "https://api.openai.com/v1/", Api::Chat));
            assert!(!can_reuse(openai, "https://api.openai.com.example.org/v1", Api::Chat));
            let reused = prepare(openai, "https://api.openai.com/v1/", "")
                .unwrap()
                .save("m2")
                .unwrap();
            assert_eq!(reused.profile.as_deref(), Some("openai-2"));
            prepare(provider("ollama-openai"), "", "")
                .unwrap()
                .save("m3")
                .unwrap();
            let value = contents();
            assert_eq!(
                value["profiles"]["openai"]["key_file"],
                value["profiles"]["openai-2"]["key_file"],
                "blank input reuses the saved key for the same base"
            );
            assert_eq!(
                std::fs::read(value["profiles"]["openai"]["key_file"].as_str().unwrap())
                    .unwrap(),
                b"first-fixture-key"
            );
            assert_eq!(
                value["profiles"]["ollama-openai"],
                json!({"base_url":"http://127.0.0.1:11434/v1", "model":"m3"}),
                "no saved key means unauthenticated"
            );
        }
        "custom_isolation" => {
            let (a, captured_a) = model_server(2);
            let (b, captured_b) = model_server(1);
            prepare(custom, &format!("http://{a}/v1"), "key-for-a")
                .unwrap()
                .save("ma")
                .unwrap();
            prepare(custom, &format!("http://{b}/v1"), "key-for-b")
                .unwrap()
                .save("mb")
                .unwrap();
            prepare(custom, &format!("http://{a}/v1"), "")
                .unwrap()
                .save("mc")
                .unwrap();
            let value = contents();
            let key = |name: &str| value["profiles"][name]["key_file"].as_str().unwrap();
            assert_ne!(key("custom"), key("custom-2"));
            assert_eq!(std::fs::read(key("custom")).unwrap(), b"key-for-a");
            assert_eq!(std::fs::read(key("custom-2")).unwrap(), b"key-for-b");
            assert_eq!(
                value["profiles"]["custom-3"],
                json!({"base_url":format!("http://{a}/v1"), "model":"mc", "key_file":key("custom")})
            );
            assert_eq!(
                bearer(&resolve("custom").unwrap(), &captured_a).await,
                "bearer key-for-a"
            );
            assert_eq!(
                bearer(&resolve("custom-2").unwrap(), &captured_b).await,
                "bearer key-for-b"
            );
            assert_eq!(
                bearer(&resolve("custom-3").unwrap(), &captured_a).await,
                "bearer key-for-a"
            );
        }
        "env" => {
            let (address, requests) = model_server(2);
            let mut pending = prepare(
                custom,
                &format!("http://{address}/v1"),
                "$LYON_PROFILE_INTERACTIVE_KEY",
            )
            .unwrap();
            assert_eq!(pending.list().await.unwrap(), ["a-model", "b-model"]);
            let (head, _) = captured(&requests);
            assert!(
                head.to_ascii_lowercase()
                    .contains("authorization: bearer env-fixture-key\r")
            );
            pending.save("a-model").unwrap();
            assert_eq!(
                contents(),
                json!({"default":"custom", "profiles":{"custom":{
                    "base_url":format!("http://{address}/v1"), "model":"a-model",
                    "key_env":"LYON_PROFILE_INTERACTIVE_KEY"
                }}})
            );
            assert!(!root.join("keys").exists(), "$ENV never writes a key file");
            assert_eq!(availability().unwrap(), [("custom".to_owned(), true)]);
            assert_eq!(
                bearer(&resolve("custom").unwrap(), &requests).await,
                "bearer env-fixture-key"
            );
        }
        "env_missing" => {
            let error = prepare(
                custom,
                "http://127.0.0.1:1/v1",
                "$LYON_PROFILE_INTERACTIVE_MISSING",
            )
            .err()
            .unwrap()
            .to_string();
            assert_eq!(
                error,
                "profile credential environment variable is unavailable"
            );
            assert!(!root.exists());
        }
        "choices" => {
            std::fs::create_dir_all(&root).unwrap();
            std::fs::write(
                &config,
                json!({"default":"alpha", "profiles":{
                    "alpha":{"base_url":"https://api.openai.com/v1", "model":"gpt-4o"},
                    "local":{"base_url":"http://127.0.0.1:11434/v1", "model":"llama3", "key_env":"LYON_PROFILE_INTERACTIVE_MISSING"}
                }})
                .to_string(),
            )
            .unwrap();
            assert_eq!(
                choices().unwrap(),
                [
                    (
                        "alpha".to_owned(),
                        "gpt-4o · api.openai.com · [默认] · ✓ 可连接".to_owned()
                    ),
                    (
                        "local".to_owned(),
                        "llama3 · 127.0.0.1:11434 · ✗ 不可用".to_owned()
                    )
                ]
            );
            assert_eq!(
                availability().unwrap(),
                [("alpha".to_owned(), true), ("local".to_owned(), false)]
            );
        }
        "remove" => {
            let key = root.join("keys/openai.key");
            std::fs::create_dir_all(key.parent().unwrap()).unwrap();
            key_file(&key, b"kept-fixture-key", 0o600);
            let beta = json!({"base_url":"https://api.openai.com/v1", "model":"gpt-4o", "key_env":"LYON_PROFILE_INTERACTIVE_KEY", "no_proxy":true});
            let original = json!({"default":"alpha", "profiles":{
                "alpha":{"base_url":"http://127.0.0.1:11434/v1", "model":"llama3", "key_file": key},
                "beta": beta.clone()
            }});
            std::fs::write(&config, original.to_string()).unwrap();
            assert_eq!(
                remove("missing").err().unwrap().to_string(),
                "profile not found"
            );
            assert_eq!(
                remove("../escape").err().unwrap().to_string(),
                "invalid profile name"
            );
            assert_eq!(
                set_default("missing").err().unwrap().to_string(),
                "profile not found"
            );
            assert_eq!(
                set_default("bad name").err().unwrap().to_string(),
                "invalid profile name"
            );
            assert_eq!(
                std::fs::read(&config).unwrap(),
                original.to_string().as_bytes()
            );
            remove("alpha").unwrap();
            assert_eq!(contents(), json!({"profiles":{"beta": beta}}));
            assert_eq!(
                default_name().unwrap(),
                None,
                "default cleared with its profile"
            );
            assert_eq!(
                std::fs::read(&key).unwrap(),
                b"kept-fixture-key",
                "keys are preserved"
            );
            set_default("beta").unwrap();
            assert_eq!(contents()["default"], "beta");
            assert_eq!(resolve("beta").unwrap().profile.as_deref(), Some("beta"));
            remove("beta").unwrap();
            assert_eq!(contents(), json!({"profiles":{}}));
            assert_eq!(names().unwrap(), Vec::<String>::new());
            assert_eq!(std::fs::read(&key).unwrap(), b"kept-fixture-key");
        }
        "links" => {
            let keys = root.join("keys");
            std::fs::create_dir_all(&keys).unwrap();
            let target = root.join("target");
            std::fs::write(&target, b"original").unwrap();
            // A symbolic link can only be made where a test may make one; a hard
            // link can be made everywhere.
            #[cfg(unix)]
            let links: [fn(&Path, &Path) -> std::io::Result<()>; 2] = [
                |target: &Path, file: &Path| std::os::unix::fs::symlink(target, file),
                |target: &Path, file: &Path| std::fs::hard_link(target, file),
            ];
            #[cfg(not(unix))]
            let links: [fn(&Path, &Path) -> std::io::Result<()>; 1] =
                [|target: &Path, file: &Path| std::fs::hard_link(target, file)];
            for file in [keys.join("custom.key"), config.clone()] {
                for link in links {
                    link(&target, &file).unwrap();
                    let pending = prepare(custom, "http://localhost/v1", "test-token").unwrap();
                    assert!(pending.save("model").is_err());
                    assert_eq!(std::fs::read(&target).unwrap(), b"original");
                    std::fs::remove_file(&file).unwrap();
                    assert!(!config.exists());
                    assert_eq!(std::fs::read_dir(&keys).unwrap().count(), 0);
                }
            }
        }
        "no_writes" => {
            drop(prepare(openai, "", "direct-fixture-key").unwrap());
            drop(prepare(custom, "https://proxy.example/v1", "").unwrap());
            assert!(!root.exists(), "prepare writes nothing");
            assert!(names().unwrap().is_empty());
            assert_eq!(
                set_default("openai").err().unwrap().to_string(),
                "profile not found"
            );
            assert!(!root.exists(), "failed edits write nothing");
        }
        "effort" => {
            assert!(preference().is_none(), "nothing saved yet");
            assert_eq!(
                set_effort(Some("missing"), Effort::High)
                    .err()
                    .unwrap()
                    .to_string(),
                "profile not found"
            );
            assert_eq!(
                set_effort(Some("bad name"), Effort::High)
                    .err()
                    .unwrap()
                    .to_string(),
                "invalid profile name"
            );
            assert!(!root.exists(), "failed edits write nothing");
            set_effort(None, Effort::Low).unwrap();
            assert_eq!(contents(), json!({"effort":"low", "profiles":{}}));
            assert_eq!(preference(), Some(Effort::Low));
            // Only Unix has mode bits to keep private.
            #[cfg(unix)]
            {
                let mode =
                    |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode(&config), 0o600);
                assert_eq!(mode(&root) & 0o077, 0o000, "config dir is private");
            }
            for model in ["gpt-5", "o3-mini", "manual"] {
                prepare(openai, "", "").unwrap().save(model).unwrap();
            }
            let mut explicit = prepare(openai, "", "").unwrap();
            explicit.api = Some(Api::Chat);
            explicit.save("codex-mini-latest").unwrap();
            let value = contents();
            assert_eq!(
                value["effort"], "low",
                "saving a profile keeps the preference"
            );
            for name in ["openai", "openai-2"] {
                assert!(value["profiles"][name].get("api").is_none());
                assert_eq!(resolve(name).unwrap().api, Api::Responses);
            }
            assert_eq!(value["profiles"]["openai-4"]["api"], "chat");
            assert_eq!(
                value["profiles"]["openai-3"],
                json!({"base_url":"https://api.openai.com/v1", "model":"manual"}),
                "other models keep the chat API"
            );
            assert_eq!(
                resolve("openai").unwrap().effort,
                Effort::Low,
                "the preference beats the model"
            );
            set_effort(Some("openai"), Effort::Max).unwrap();
            set_effort(None, Effort::Medium).unwrap();
            let value = contents();
            assert_eq!(value["effort"], "medium");
            assert_eq!(value["profiles"]["openai"]["effort"], "max");
            assert!(value["profiles"]["openai-2"].get("effort").is_none());
            assert_eq!(preference(), Some(Effort::Medium));
            for (name, effort) in [
                ("openai", Effort::Max),
                ("openai-2", Effort::Medium),
                ("openai-3", Effort::Medium),
                ("openai-4", Effort::Medium),
            ] {
                assert_eq!(
                    resolve(name).unwrap().effort,
                    effort,
                    "{name}: the profile beats the preference"
                );
            }
            let before = std::fs::read(&config).unwrap();
            assert_eq!(
                set_effort(Some("missing"), Effort::High)
                    .err()
                    .unwrap()
                    .to_string(),
                "profile not found"
            );
            assert_eq!(
                std::fs::read(&config).unwrap(),
                before,
                "failed edits write nothing"
            );
        }
        "effort_model" => {
            // Per-model reasoning effort: public edit -> on-disk `model_efforts` ->
            // read back through the real loader for that model only.
            prepare(openai, "https://api.openai.com/v1", "sk-effort-model")
                .unwrap()
                .save("gpt-4o")
                .unwrap();
            assert!(contents()["profiles"]["openai"].get("model_efforts").is_none());
            let before = std::fs::read(&config).unwrap();
            assert_eq!(
                set_model_effort(Some("missing"), Some("gpt-5"), Effort::Low)
                    .err()
                    .unwrap()
                    .to_string(),
                "profile not found"
            );
            assert_eq!(
                set_model_effort(Some("bad name"), Some("gpt-5"), Effort::Low)
                    .err()
                    .unwrap()
                    .to_string(),
                "invalid profile name"
            );
            assert_eq!(
                set_model_effort(Some("openai"), Some("\u{1b}"), Effort::Low)
                    .err()
                    .unwrap()
                    .to_string(),
                "model must be nonempty printable text"
            );
            assert_eq!(
                std::fs::read(&config).unwrap(),
                before,
                "the rejected edits above wrote nothing"
            );
            set_model_effort(Some("openai"), Some("gpt-5"), Effort::Minimal).unwrap();
            assert_eq!(contents()["profiles"]["openai"]["model_efforts"]["gpt-5"], "minimal");
            assert!(
                contents()["profiles"]["openai"].get("effort").is_none(),
                "per-model edit must not touch the profile default"
            );
            set_effort(Some("openai"), Effort::Medium).unwrap();
            assert_eq!(contents()["profiles"]["openai"]["effort"], "medium");
            assert_eq!(
                contents()["profiles"]["openai"]["model_efforts"]["gpt-5"],
                "minimal",
                "profile edit must keep model overrides"
            );
            let by_model = resolve_spec("openai/gpt-5", None).unwrap();
            assert_eq!(by_model.profile.as_deref(), Some("openai"));
            assert_eq!(
                by_model.effort,
                Effort::Minimal,
                "per-model setting must win over the profile default"
            );
            let other = resolve_spec("openai/gpt-4o", None).unwrap();
            assert_eq!(
                other.effort,
                Effort::Medium,
                "another model falls back to the profile default"
            );
            set_model_effort(Some("openai"), None, Effort::Low).unwrap();
            assert_eq!(contents()["profiles"]["openai"]["effort"], "low");
            assert_eq!(contents()["profiles"]["openai"]["model_efforts"]["gpt-5"], "minimal");
            // Only Unix has mode bits to keep private.
            #[cfg(unix)]
            {
                let mode =
                    |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode(&config), 0o600);
            }
        }
        _ => panic!("unknown case"),
    }
}

#[test]
fn interactive_flow_runs_in_isolated_children() {
    let root = key_dir("interactive");
    for case in [
        "round46_native",
        "refresh_v1",
        "direct",
        "direct_no_proxy",
        "names",
        "reuse",
        "custom_isolation",
        "env",
        "env_missing",
        "choices",
        "remove",
        "links",
        "no_writes",
        "effort",
        "effort_model",
    ] {
        let home = root.join(case);
        std::fs::create_dir_all(&home).unwrap();
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "profiles::tests::interactive_child",
                "--nocapture",
            ])
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join("xdg"))
            .env("LYON_PROFILES_INTERACTIVE", case)
            .env("LYON_PROFILE_INTERACTIVE_KEY", "env-fixture-key")
            .env_remove("LYON_PROFILE_INTERACTIVE_MISSING")
            .env_remove("http_proxy")
            .env_remove("HTTP_PROXY")
            .env_remove("https_proxy")
            .env_remove("HTTPS_PROXY")
            .env_remove("all_proxy")
            .env_remove("ALL_PROXY");
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{case}\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn missing_profile_key_never_redirects_to_the_default() {
    let cfg = parse(json!({"default":"alpha", "last_profile":"beta", "profiles":{
        "alpha":{"base_url":"https://alpha.invalid/v1", "model":"normal"},
        "beta":{"base_url":"https://beta.invalid/v1", "model":"solo", "key_env":"LYON_TEST_MISSING_BETA_98575"}
    }})).unwrap();
    assert!(cfg.startup().is_err());
    assert!(cfg.route("solo", Some("alpha"), &ModelCache::new()).is_err());
}

#[test]
fn model_route_prefers_full_ids_and_active_account_and_rejects_ambiguity() {
    let dir = key_dir("routes");
    let a = key_file(&dir.join("a"), b"fixture-key-a", 0o600);
    let b = key_file(&dir.join("b"), b"fixture-key-b", 0o600);
    let cfg = parse(json!({"default":"vendor", "last_profile":"b", "profiles":{
        "vendor":{"base_url":"https://vendor.invalid/v1", "model":"id", "api":"chat"},
        "a":{"base_url":"https://same.invalid/v1", "key_file":a, "model":"shared"},
        "b":{"base_url":"https://same.invalid/v1", "key_file":b, "model":"shared"}
    }})).unwrap();
    let ka = cfg.profiles["a"].cache_key().unwrap();
    let kb = cfg.profiles["b"].cache_key().unwrap();
    assert_ne!(ka, kb);
    assert!(!ka.contains("fixture-key"));
    let cache = ModelCache::from([(ka, EndpointCache {
        models: vec!["vendor/id".into(), "model with spaces".into()], ..Default::default()
    })]);
    let route = |spec, current| cfg.route(spec, current, &cache);
    let bound = cfg.named("a").unwrap();
    assert!(bound.override_base("https://same.invalid/alt").is_ok());
    assert!(bound.override_base("https://same.invalid:9443/v1").is_err());
    assert!(bound.override_base("https://other.invalid/v1").is_err());
    assert_eq!(route("shared", None).unwrap().profile.as_deref(), Some("b"));
    assert!(route("shared", Some("vendor")).is_err());
    assert_eq!(route("vendor/id", None).unwrap().name, "vendor/id");
    assert_eq!(route("@vendor/id", None).unwrap().name, "id");
    assert_eq!(route("a/model with spaces", None).unwrap().name, "model with spaces");
    assert_eq!(route("a/gpt-5", None).unwrap().api, Api::Responses);
    assert_eq!(cfg.selected("a", Some("gpt-5")).unwrap().api, Api::Responses);
    assert_eq!(route("vendor/gpt-5", None).unwrap().api, Api::Chat);
    let rows = build_picker_choices(&cfg, &cache);
    assert_eq!(rows.iter().filter(|r|r.current).count(), 1);
    assert!(rows.iter().any(|r|r.current && r.profile=="b"));
    assert!(rows.iter().any(|r|r.default && r.profile=="vendor"));
    assert!(!rows.iter().any(|r|r.profile=="b" && r.model=="vendor/id"));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn round46_cache_tail_and_budget() {
    let dir = key_dir("cache-tail46");
    let path = dir.join(MODEL_CACHE_FILE);
    let mut ids = (0..650).map(|n| format!("a-{n}")).collect::<Vec<_>>();
    ids.push("x-ai/last".into());
    save_cached_models_at(&path, "fixture", &ids, false).unwrap();
    let cache = load_model_cache_at(&path);
    assert_eq!(cache["fixture"].models.len(), 651);
    assert_eq!(cache["fixture"].models.last().unwrap(), "x-ai/last");
    let before = std::fs::read(&path).unwrap();
    assert!(save_cached_models_at(&path, "fixture", &["x".repeat(MODEL_CACHE_LIMIT as usize)], false).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), before);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn model_cache_replaces_on_success_and_picker_resolves_provider_models() {
    let dir = key_dir("model-cache");
    let cache_file = dir.join(MODEL_CACHE_FILE);
    let endpoint = "https://gateway.example/v1/";
    save_cached_models_at(
        &cache_file,
        endpoint,
        &[
            "gpt-6.3-astra".into(),
            "glm-5.4".into(),
            "claude-sonnet".into(),
        ], false,
    )
    .unwrap();
    // A successful snapshot retires missing IDs.
    save_cached_models_at(
        &cache_file,
        "https://gateway.example/v1",
        &["glm-5.4".into(), "deepseek-r1".into()], false,
    )
    .unwrap();
    // An empty response must also leave the cache intact.
    save_cached_models_at(&cache_file, endpoint, &[], false).unwrap();

    let cache = load_model_cache_at(&cache_file);
    let stored = &cache["https://gateway.example/v1"].models;
    assert_eq!(
        stored,
        &vec![
            "deepseek-r1".to_owned(),
            "glm-5.4".to_owned(),
        ]
    );

    let config = parse(json!({
        "default": "custom",
        "profiles": {
            "custom": {
                "base_url": "https://gateway.example/v1",
                "model": "glm-5.4"
            }
        }
    }))
    .unwrap();
    let choices = build_picker_choices(&config, &cache);
    let keys: Vec<&str> = choices.iter().map(|row| row.key.as_str()).collect();
    assert_eq!(
        keys,
        vec![
            "custom",
            "custom/deepseek-r1",
        ]
    );

    let overridden = config
        .resolve_with_model("custom", "gpt-6.3-astra", |_| Ok(String::new()))
        .unwrap();
    assert_eq!(overridden.profile.as_deref(), Some("custom"));
    assert_eq!(overridden.name, "gpt-6.3-astra");
    assert_eq!(overridden.effort, Effort::High);

    // Persisting last_profile + last_model survives serialization and resets on set_default/remove.
    let mut remembered = parse(json!({
        "default": "custom",
        "last_profile": "custom",
        "last_model": "gpt-6.3-astra",
        "profiles": {
            "custom": {
                "base_url": "https://gateway.example/v1",
                "model": "glm-5.4"
            }
        }
    }))
    .unwrap();
    let roundtrip = Config::parse(&remembered.bytes().unwrap()).unwrap();
    assert_eq!(roundtrip.last_profile.as_deref(), Some("custom"));
    assert_eq!(roundtrip.last_model.as_deref(), Some("gpt-6.3-astra"));
    remembered.set_default("custom").unwrap();
    assert_eq!(remembered.last_profile, None);
    assert_eq!(remembered.last_model, None);

    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn build_picker_choices_deduplicates_name_and_hides_single_host_and_ready_noise() {
    let single = parse(json!({
        "default": "glm-5.4",
        "profiles": {
            "business-gpt-6-astra": {
                "base_url": "https://tsen.ai-union.club/v1",
                "model": "business-gpt-6-astra"
            },
            "glm-5.4": {
                "base_url": "https://tsen.ai-union.club/v1",
                "model": "glm-5.4"
            },
            "custom": {
                "base_url": "https://tsen.ai-union.club/v1",
                "model": "staff-gpt-6.3-astra"
            },
            "legacy": {
                "base_url": "https://tsen.ai-union.club/v1",
                "model": "legacy",
                "key_env": "LYON_TEST_UNSET_KEY_FOR_PICKER"
            }
        }
    }))
    .unwrap();
    let mut cache = ModelCache::default();
    cache.insert(
        "https://tsen.ai-union.club/v1".into(),
        EndpointCache {
            updated_at: now_secs(),
            v1: false,
            models: vec!["ark-deepseek-v4-flash".into(), "glm-5.4".into()],
        },
    );
    let rows = build_picker_choices(&single, &cache);
    let by_key = |k: &str| rows.iter().find(|r| r.key == k).unwrap();
    assert_eq!(by_key("business-gpt-6-astra").detail, "");
    assert_eq!(by_key("business-gpt-6-astra").host, "tsen.ai-union.club");
    assert!(by_key("business-gpt-6-astra").ready);
    assert_eq!(by_key("glm-5.4").detail, "[默认]");
    assert_eq!(by_key("custom").detail, "→ staff-gpt-6.3-astra");
    assert_eq!(by_key("legacy").detail, "✗ 不可用");
    assert!(!by_key("legacy").ready);
    let cached = rows
        .iter()
        .find(|r| r.model == "ark-deepseek-v4-flash")
        .unwrap();
    assert_eq!(cached.display, "ark-deepseek-v4-flash");
    assert_eq!(cached.detail, "");
    assert_eq!(cached.host, "tsen.ai-union.club");

    let multi = parse(json!({
        "default": "a",
        "profiles": {
            "a": { "base_url": "https://tsen.ai-union.club/v1", "model": "a" },
            "b": { "base_url": "https://api.example.com/v1", "model": "gpt-6" }
        }
    }))
    .unwrap();
    let mrows = build_picker_choices(&multi, &ModelCache::default());
    assert_eq!(
        mrows.iter().find(|r| r.key == "a").unwrap().detail,
        "tsen.ai-union.club · [默认]"
    );
    assert_eq!(
        mrows.iter().find(|r| r.key == "b").unwrap().detail,
        "→ gpt-6 · api.example.com"
    );
}

fn env_config(workspace: &str) -> Config {
    parse(json!({
        "default": "alpha",
        "env": {
            "SHARED": "global",
            "PATH": "/evil/bin",
            "path": "/evil/bin",
            "LYON_RUST_MODEL": "x",
            "NO_COLOR": "1"
        },
        "tmpdir": format!("{workspace}/lyon-global"),
        "profiles": {
            "alpha": {
                "base_url": "http://127.0.0.1:11434/v1",
                "model": "a",
                "key_env": "ALPHA_KEY",
                "env": {
                    "SHARED": "profile",
                    "ALPHA_KEY": "leaked",
                    "alpha_key": "leaked",
                    "AWS_ACCESS_KEY_ID": "leaked",
                    "aws_secret_access_key": "leaked",
                    "AWS_SESSION_TOKEN": "leaked",
                    "AWS_BEARER_TOKEN_BEDROCK": "leaked",
                    "ANTHROPIC_API_KEY": "leaked",
                    "GEMINI_API_KEY": "leaked",
                    "GOOGLE_API_KEY": "leaked",
                    "AZURE_OPENAI_API_KEY": "leaked",
                    "OPENAI_API_KEY": "leaked",
                    "LYON_API_KEY": "leaked",
                    "AWS_REGION": "leaked",
                    "EDITOR": "{workspace}/bin/ed",
                    "TOOLS": "~/tools",
                    "PLAIN": "as-is"
                },
                "tmpdir": "~/lyon-alpha"
            },
            "beta": {
                "base_url": "http://127.0.0.1:11434/v1",
                "model": "b"
            }
        }
    }))
    .unwrap()
}

fn env_map(entries: Vec<(String, String)>) -> BTreeMap<String, String> {
    entries.into_iter().collect()
}

#[test]
fn env_merges_profile_over_global_and_refuses_reserved_names() {
    let root = key_dir("env");
    let workspace = root.join("ws");
    let home = root.join("home");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let config = env_config(workspace.to_str().unwrap());

    fn get<'a>(map: &'a BTreeMap<String, String>, name: &str) -> Option<&'a str> {
        map.get(name).map(String::as_str)
    }
    let restricted = env_map(child_env(&config, Some("alpha"), Some(&workspace), Some(&home), false));
    assert!(!home.join("lyon-alpha").exists());
    assert!(!restricted.contains_key("TMPDIR"));
    let alpha = env_map(child_env(&config, Some("alpha"), Some(&workspace), Some(&home), true));
    assert_eq!(get(&alpha, "SHARED"), Some("profile"));
    assert_eq!(get(&alpha, "PLAIN"), Some("as-is"));
    assert_eq!(get(&alpha, "NO_COLOR"), Some("1"));
    assert_eq!(get(&alpha, "EDITOR"), Some(format!("{}/bin/ed", workspace.display()).as_str()));
    assert_eq!(get(&alpha, "TOOLS"), Some(format!("{}/tools", home.display()).as_str()));
    let alpha_tmp = home.join("lyon-alpha");
    assert!(alpha_tmp.is_dir(), "the profile tmpdir is created");
    let alpha_tmp = alpha_tmp.to_string_lossy().into_owned();
    for name in ["TMPDIR", "TMP", "TEMP"] {
        assert_eq!(get(&alpha, name), Some(alpha_tmp.as_str()));
    }
    for refused in [
        "PATH", "path", "LYON_RUST_MODEL", "ALPHA_KEY", "alpha_key", "HOME", "LYON_API_KEY",
        "AWS_ACCESS_KEY_ID", "aws_secret_access_key", "AWS_SESSION_TOKEN", "AWS_BEARER_TOKEN_BEDROCK",
        "AWS_REGION", "ANTHROPIC_API_KEY", "GEMINI_API_KEY", "GOOGLE_API_KEY",
        "AZURE_OPENAI_API_KEY", "OPENAI_API_KEY",
    ] {
        assert!(!alpha.contains_key(refused), "{refused} must not be injected");
    }

    let beta = env_map(child_env(&config, Some("beta"), Some(&workspace), Some(&home), true));
    assert_eq!(get(&beta, "SHARED"), Some("global"));
    assert_eq!(get(&beta, "EDITOR"), None);
    let global_tmp = workspace.join("lyon-global");
    assert!(global_tmp.is_dir());
    let global_tmp = global_tmp.to_string_lossy().into_owned();
    assert_eq!(get(&beta, "TMPDIR"), Some(global_tmp.as_str()));

    let global = env_map(child_env(&config, None, Some(&workspace), Some(&home), true));
    assert_eq!(get(&global, "SHARED"), Some("global"));
    assert_eq!(get(&global, "TMPDIR"), Some(global_tmp.as_str()));

    let missing_home = env_map(child_env(&config, Some("alpha"), Some(&workspace), None, true));
    assert_eq!(get(&missing_home, "TOOLS"), Some("~/tools"));
    assert!(!missing_home.contains_key("TMPDIR"));

    let roundtrip = Config::parse(&config.bytes().unwrap()).unwrap();
    assert_eq!(roundtrip.env, config.env);
    assert_eq!(roundtrip.tmpdir, config.tmpdir);
    let alpha = &roundtrip.profiles["alpha"];
    assert_eq!(alpha.env["SHARED"], "profile");
    assert_eq!(alpha.tmpdir.as_deref(), Some("~/lyon-alpha"));
    assert_eq!(roundtrip.profiles["beta"].env, BTreeMap::new());

    for value in [
        json!({"profiles": {}, "env": []}),
        json!({"profiles": {}, "env": {"bad-name": "x"}}),
        json!({"profiles": {}, "env": {"OK": 1}}),
        json!({"profiles": {}, "tmpdir": "relative/dir"}),
        json!({"profiles": {}, "tmpdir": 7}),
        json!({"profiles": {"p": {
            "base_url": "http://127.0.0.1:11434/v1", "model": "m", "env": "x"
        }}}),
        json!({"profiles": {"p": {
            "base_url": "http://127.0.0.1:11434/v1", "model": "m", "tmpdir": "./t"
        }}}),
    ] {
        assert!(parse(value.clone()).is_err(), "{value}");
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn tmpdir_placeholders_expand() {
    let workspace = Path::new("/work/space");
    let home = Path::new("/home/u");
    assert_eq!(expand_path("~", None, Some(home)), Some(home.to_path_buf()));
    assert_eq!(expand_path("~/a", None, Some(home)), Some(home.join("a")));
    assert_eq!(expand_path("{workspace}", Some(workspace), None), Some(workspace.to_path_buf()));
    assert_eq!(
        expand_path("{workspace}/x/y", Some(workspace), None),
        Some(workspace.join("x").join("y"))
    );
    assert_eq!(expand_path("/abs/p", None, None), Some(PathBuf::from("/abs/p")));
    assert_eq!(expand_path("rel/p", Some(workspace), Some(home)), None);
    assert_eq!(expand_path("~/a", Some(workspace), None), None);
    assert_eq!(expand_path("{workspace}/a", None, Some(home)), None);
    assert_eq!(expand_value("plain", Some(workspace), Some(home)), "plain");
    assert_eq!(expand_value("{workspace}/v", Some(workspace), Some(home)), "/work/space/v");
}

#[test]
fn probe_status_classification() {
    for (message, expected) in [
        ("model list HTTP status 429", (ProbeStatus::Quota, Some(429))),
        ("model HTTP 402: payment required", (ProbeStatus::Quota, Some(402))),
        (
            "model HTTP 400: quota exhausted (insufficient_quota)",
            (ProbeStatus::Quota, Some(400)),
        ),
        ("model HTTP status 401", (ProbeStatus::Auth, Some(401))),
        ("model HTTP 403: forbidden", (ProbeStatus::Auth, Some(403))),
        (
            "profile credential environment variable is unavailable",
            (ProbeStatus::Auth, None),
        ),
        ("model list timeout (20s)", (ProbeStatus::Timeout, None)),
        ("probe timeout (8s)", (ProbeStatus::Timeout, None)),
        ("model HTTP 400: insufficient parameters", (ProbeStatus::Other, Some(400))),
        ("model list HTTP status 404", (ProbeStatus::Other, Some(404))),
        ("model list HTTP status 503", (ProbeStatus::Other, Some(503))),
        ("model HTTP 504: upstream timeout", (ProbeStatus::Other, Some(504))),
        ("model list request failed", (ProbeStatus::Other, None)),
    ] {
        assert_eq!(classify_error(message), expected, "{message}");
    }
    let line = ProbeResult {
        target: String::new(),
        profile: "p".into(),
        model: "m".into(),
        status: ProbeStatus::Quota,
        http: Some(429),
        detail: "model HTTP 429: rate limited".into(),
        elapsed_ms: 812,
    };
    assert_eq!(line.line(), "p\tm\t配额耗尽\tHTTP 429 · model HTTP 429: rate limited · 812ms");
    assert_eq!(
        line.to_json(),
        json!({"profile": "p", "model": "m", "status": "quota", "http": 429,
               "detail": "model HTTP 429: rate limited", "elapsed_ms": 812})
    );
}

#[test]
fn probe_cache_keeps_recent_ok_results_only() {
    let dir = key_dir("probe");
    let path = dir.join("model_probe.json");
    let mut config = parse(json!({
        "default": "alpha",
        "profiles": {
            "alpha": {"base_url": "http://127.0.0.1:11434/v1", "model": "a"},
            "beta": {"base_url": "http://127.0.0.1:11434/v1", "model": "b"},
            "gamma": {
                "base_url": "http://127.0.0.1:11434/v1", "model": "g",
                "key_env": "LYON_PROBE_TEST_MISSING_7f3a"
            },
            "delta": {"base_url": "http://127.0.0.1:11434/v1", "model": "d"}
        }
    }))
    .unwrap();
    let result = |profile: &str, model: &str, status| ProbeResult {
        target: config.profiles[profile].probe_id(profile),
        profile: profile.into(),
        model: model.into(),
        status,
        http: None,
        detail: String::new(),
        elapsed_ms: 1,
    };
    let now = now_secs();
    save_probe_results_at(
        &path,
        &[
            result("alpha", "a", ProbeStatus::Ok),
            result("beta", "b", ProbeStatus::Quota),
            result("gamma", "g", ProbeStatus::Ok),
            result("delta", "d", ProbeStatus::Ok),
        ],
        now,
    )
    .unwrap();
    let cache = load_probe_cache_at(&path);
    assert_eq!(cache.len(), 4);
    assert_eq!(
        fresh_probe_ok_from(&config, &cache, now + 3600, "alpha"),
        vec![("delta".to_owned(), "d".to_owned())]
    );
    assert_eq!(
        fresh_probe_ok_from(&config, &cache, now + 3600, "zzz"),
        vec![("alpha".to_owned(), "a".to_owned()), ("delta".to_owned(), "d".to_owned())]
    );
    assert!(fresh_probe_ok_from(&config, &cache, now + PROBE_TTL_SECS, "zzz").is_empty());
    config.profiles.get_mut("delta").unwrap().model = "other".into();
    assert_eq!(
        fresh_probe_ok_from(&config, &cache, now + 3600, "zzz"),
        vec![("alpha".to_owned(), "a".to_owned())]
    );

    config.profiles.get_mut("alpha").unwrap().api = Some(Api::Responses);
    assert!(fresh_probe_ok_from(&config, &cache, now, "zzz").is_empty());
    let profile = config.profiles.get_mut("alpha").unwrap();
    profile.api = Some(Api::Chat);
    profile.base_url.push_str("/another");
    assert!(fresh_probe_ok_from(&config, &cache, now, "zzz").is_empty());
    std::fs::write(&path, b"{not json").unwrap();
    assert!(load_probe_cache_at(&path).is_empty());
    std::fs::write(&path, b"{\"alpha\": {\"model\": \"a\", \"status\": \"fine\", \"probed_at\": 1}, \"beta\": {\"model\": 2}}").unwrap();
    assert!(load_probe_cache_at(&path).is_empty());
    std::fs::remove_dir_all(dir).unwrap();
}

/// R48 §2 (Erratum 4): the native protocols' profile fields parse into the tuning,
/// are written back as the same fields, and refuse what a protocol would not send.
#[test]
fn r48_profile_fields_parse_round_trip_and_refuse_bad_values() {
    let config = parse(json!({"profiles": {
        "azure": {"base_url": "https://res.openai.azure.com", "model": "gpt-4o", "key_env": "AZURE_KEY",
                  "api": "azure", "api_version": "2024-10-21", "auth": "bearer"},
        "claude": {"base_url": "https://api.anthropic.com/v1", "model": "claude-sonnet-4-5", "key_env": "ANTHROPIC_API_KEY",
                   "api": "anthropic", "max_tokens": 12000, "prompt_cache": true},
        "local": {"base_url": "http://127.0.0.1:11434", "model": "llama3", "api": "ollama",
                  "num_ctx": 8192, "keep_alive": "10m"},
        "aws": {"base_url": "https://bedrock-runtime.us-east-1.amazonaws.com", "model": "anthropic.claude-3-5-sonnet-20240620-v1:0",
                "api": "bedrock", "auth": "sigv4", "region": "us-east-1"},
        "plain": {"base_url": "https://example.invalid/v1", "model": "gpt-4o", "key_env": "KEY"}
    }}))
    .unwrap();
    let tuning = |name: &str| config.profiles[name].options.clone();
    let azure = tuning("azure");
    assert_eq!(
        (azure.api_version.as_deref(), azure.auth),
        (Some("2024-10-21"), Some(wire::AuthMode::Bearer))
    );
    let claude = tuning("claude");
    assert_eq!(
        (claude.max_tokens, claude.prompt_cache),
        (Some(12000), Some(true))
    );
    let local = tuning("local");
    assert_eq!(
        (local.num_ctx, local.keep_alive.as_deref()),
        (Some(8192), Some("10m"))
    );
    let aws = tuning("aws");
    assert_eq!(
        (aws.auth, aws.region.as_deref()),
        (Some(wire::AuthMode::Sigv4), Some("us-east-1"))
    );
    assert_eq!(tuning("plain"), Options::default());
    // Written back as the same fields, and nothing for an untouched one.
    let value = config.to_value();
    assert_eq!(value["profiles"]["azure"]["api_version"], "2024-10-21");
    assert_eq!(value["profiles"]["azure"]["auth"], "bearer");
    assert_eq!(value["profiles"]["claude"]["max_tokens"], 12000);
    assert_eq!(value["profiles"]["claude"]["prompt_cache"], true);
    assert_eq!(value["profiles"]["local"]["num_ctx"], 8192);
    assert_eq!(value["profiles"]["local"]["keep_alive"], "10m");
    assert_eq!(value["profiles"]["aws"]["auth"], "sigv4");
    assert_eq!(value["profiles"]["aws"]["region"], "us-east-1");
    assert_eq!(value["profiles"]["plain"].as_object().unwrap().len(), 3);
    // Every field's fixed text; the value itself is never echoed.
    for (field, text) in [
        (json!({"api": "claude"}), API_LABELS),
        (json!({"api": "auto"}), API_LABELS),
        (
            json!({"api_version": "2024-02-30"}),
            "profile api_version must be a date like 2024-10-21, optionally -preview",
        ),
        (
            json!({"auth": "auto"}),
            "profile auth must be api-key, bearer or sigv4",
        ),
        (
            json!({"auth": "oauth2"}),
            "profile auth must be api-key, bearer or sigv4",
        ),
        (
            json!({"region": "us east 1"}),
            "profile region must be an AWS region like us-east-1",
        ),
        (
            json!({"max_tokens": 0}),
            "profile max_tokens must be an integer between 1 and 1048576",
        ),
        (
            json!({"prompt_cache": "yes"}),
            "profile prompt_cache must be a boolean",
        ),
        (
            json!({"num_ctx": 0}),
            "profile num_ctx must be an integer between 1 and 2147483647",
        ),
        (
            json!({"keep_alive": "10x"}),
            "profile keep_alive must be 0, -1, or a positive number with s, m or h",
        ),
        (
            json!({"temperature": 0.7}),
            "unsupported profiles configuration field; store credentials in key_env or key_file only",
        ),
    ] {
        let mut profile = json!({"base_url": "https://example.invalid/v1", "model": "m"});
        for (key, value) in field.as_object().unwrap() {
            profile[key] = value.clone();
        }
        assert_eq!(
            parse(json!({"profiles": {"p": profile}}))
                .err()
                .expect("refused")
                .to_string(),
            text,
            "{field}"
        );
    }
    // Tuning of another protocol is refused under a pin, and dropped without one.
    let error = parse(
        json!({"profiles": {"p": {"base_url": "https://example.invalid/v1", "model": "m",
        "api": "anthropic", "num_ctx": 8192}}}),
    )
    .err()
    .expect("refused under a pin")
    .to_string();
    assert_eq!(
        error,
        "profile num_ctx does not apply to the anthropic protocol; configure a separate profile"
    );
    let unpinned = parse(json!({"profiles": {"p": {"base_url": "https://example.invalid/v1", "model": "m", "num_ctx": 8192}}})).unwrap();
    assert_eq!(unpinned.profiles["p"].options.num_ctx, Some(8192));
}

/// R48 §2: a pinned profile speaks its pin; an unpinned one speaks what its address
/// and model say, re-evaluated for every model.
#[test]
fn r48_profile_api_follows_the_pin_then_the_address_and_model() {
    let profile = |fields: Value| {
        let mut fields = fields;
        fields["base_url"] = json!("https://example.invalid/v1");
        fields["model"] = json!("gpt-4o");
        let mut config = parse(json!({"profiles": {"p": fields}})).unwrap();
        config.profiles.remove("p").unwrap()
    };
    let auto = profile(json!({}));
    assert_eq!(auto.api_for("gpt-5"), Api::Responses);
    assert_eq!(auto.api_for("claude-sonnet-4-5"), Api::Chat);
    assert_eq!(auto.api_for("gpt-4o"), Api::Chat);
    let pinned = profile(json!({"api": "anthropic"}));
    assert_eq!(pinned.api_for("gpt-5"), Api::Anthropic);
    assert_eq!(pinned.api_for("llama3"), Api::Anthropic);
    assert_eq!(
        profile(json!({"api": "chat"})).api_for("gpt-5"),
        Api::Chat,
        "a pin beats the model family"
    );
    let mut address = auto;
    address.base_url = "https://api.anthropic.com/v1".into();
    assert_eq!(address.api_for("gpt-5"), Api::Anthropic);
    address.base_url = "http://127.0.0.1:11434/api".into();
    assert_eq!(address.api_for("gpt-5"), Api::Ollama);
    address.base_url = "https://res.openai.azure.com".into();
    assert_eq!(address.api_for("gpt-5"), Api::AzureResponses);
    address.base_url = "not a url".into();
    assert_eq!(address.api_for("gpt-5"), Api::Chat);
}

#[test]
fn bare_model_flag_auto_matches_cached_profile() {
    let config = parse(json!({"profiles":{
        "main":{"base_url":"https://example.org/v1", "model":"primary"},
        "other":{"base_url":"https://other.org/v1", "model":"secondary"}
    }}))
    .unwrap();
    // A bare `-m <model>` names no profile: the one profile that owns the model is chosen.
    let matched = config.spec("secondary").unwrap();
    assert_eq!(matched.profile.as_deref(), Some("other"));
    assert_eq!(matched.name, "secondary");
    assert_eq!(config.spec("other").unwrap().profile.as_deref(), Some("other"));
    assert_eq!(config.spec("@main/secondary").unwrap().profile.as_deref(), Some("main"));
    // Two profiles claiming one model id stays an explicit error.
    let ambiguous = parse(json!({"profiles":{
        "a":{"base_url":"https://a.test/v1", "model":"shared"},
        "b":{"base_url":"https://b.test/v1", "model":"shared"}
    }}))
    .unwrap();
    let Err(error) = ambiguous.spec("shared") else {
        panic!("two profiles owning one model ID must be refused");
    };
    assert_eq!(error.to_string(), "ambiguous model ID; specify --profile or profile/model");
}
