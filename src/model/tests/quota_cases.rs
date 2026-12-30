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
