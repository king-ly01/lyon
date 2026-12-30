/// A 429 from the primary reaches the secondary through `lyon_ai::ProviderChain` during a
/// live turn: the chain, not the in-engine model switch, carries the retried conversation.
#[tokio::test]
async fn provider_failover_routes_primary_429_through_provider_chain() -> Result<()> {
    const TEST: &str =
        "engine::tests::provider_failover_routes_primary_429_through_provider_chain";
    let Some(mut primary) = Fixture::in_private_config_root(TEST, "LYON_PF_CHILD") else {
        return Ok(());
    };
    let mut secondary = Fixture::new();
    // This child process runs only this test, so the chain configuration is process-wide safe.
    unsafe {
        std::env::set_var(
            "LYON_FALLBACK_PROVIDERS",
            format!("openai-chat|{}|secondary-model", secondary.base),
        );
    }
    let engine = primary.engine(2, false);
    let id = primary.store.create("pf").await?;
    let task = start(&engine, &id, "explain the failover path");
    let request = primary.request().await;
    assert!(
        request.body["messages"][0]["content"]
            .as_str()
            .unwrap_or_default()
            .contains("explain the failover path"),
        "{}",
        request.body
    );
    request.fail(
        429,
        json!({"error": {"message": "account quota exhausted", "type": "insufficient_quota"}}),
    );
    let fallback = secondary.request().await;
    assert_eq!(fallback.body["model"], "secondary-model");
    let forwarded = fallback.body["messages"].as_array().unwrap();
    assert!(
        forwarded
            .iter()
            .any(|message| message["content"]
                .as_str()
                .unwrap_or_default()
                .contains("explain the failover path")),
        "{}",
        fallback.body
    );
    fallback.answer(answer("failover reached the secondary provider"));
    task.await.unwrap()?;
    let transcript = primary.store.snapshot(&id).await?.1;
    assert!(
        transcript.iter().any(|message| message["role"] == "assistant"
            && message["content"]
                .as_str()
                .unwrap_or_default()
                .contains("failover reached the secondary provider")),
        "{transcript:?}"
    );
    Ok(())
}
