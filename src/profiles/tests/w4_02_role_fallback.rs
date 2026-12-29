use super::*;

#[test]
fn model04_role_fallbacks_validate_and_round_trip() {
    let raw = br#"{
            "default":"main",
            "profiles":{"main":{"base_url":"https://example.invalid/v1","model":"main","role_fallbacks":{
                "explore":["explore-small"],"core":["core-large","core-backup"],"audit":["audit-check"]
            }}}
        }"#;
    let config = Config::parse(raw).expect("valid role fallbacks");
    let saved = config.profiles.get("main").unwrap();
    assert_eq!(saved.role_fallbacks.get("audit").unwrap(), &vec!["audit-check".to_owned()]);
    assert_eq!(config.role_fallbacks("main", "audit").unwrap().iter().map(|m| m.name.clone()).collect::<Vec<_>>(), ["audit-check"]);
    assert_eq!(config.role_fallbacks("main", "explore").unwrap().iter().map(|m| m.name.clone()).collect::<Vec<_>>(), ["explore-small"]);
    assert!(config.role_fallbacks("main", "vision").unwrap().is_empty(), "vision never inherits execution/role fallbacks");
    assert!(config.fallbacks("main").unwrap().is_empty(), "audit fallback is not generic execution fallback");
    let reparsed = Config::parse(&config.bytes().unwrap()).expect("round-trip parse");
    assert_eq!(reparsed.profiles.get("main").unwrap().role_fallbacks, saved.role_fallbacks);
    for bad in [
        r#""role_fallbacks":{"vision":["x"]}"#,
        r#""role_fallbacks":{"audit":"x"}"#,
        r#""role_fallbacks":{"audit":[""]}"#,
    ] {
        let doc = format!(r#"{{"profiles":{{"main":{{"base_url":"https://example.invalid/v1","model":"m",{bad}}}}}}}"#);
        assert!(Config::parse(doc.as_bytes()).is_err(), "must reject {bad}");
    }
}
