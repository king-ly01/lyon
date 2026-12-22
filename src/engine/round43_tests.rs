#[tokio::test]
async fn r43_headless_tasks_emit_defaults_and_preserve_custom_fields() -> Result<()> {
    let mut f = Fixture::new();
    let id = f.store.create("tasks").await?;
    let engine = f.engine(1, true);
    let (task, events) = start_events(&engine, &id, "organize");
    let request = f.request().await;
    assert!(request.body["tools"].to_string().contains("update_tasks"));
    request.answer(call(
        "update_tasks",
        json!({"tasks":[
            {"text":"inspect","status":"completed"},
            {"text":"optional","status":"cancelled","priority":"low","id":"later"}
        ]}),
    ));
    f.request().await.answer(answer("done"));
    task.await??;
    let events = events.lock().unwrap();
    let updates: Vec<_> = events
        .iter()
        .filter(|e| e["type"] == "tasks_updated")
        .collect();
    assert_eq!(updates.len(), 1);
    let update = &updates[0];
    assert_eq!(
        update["tasks"][0],
        json!({"id":"t1","text":"inspect","status":"completed","priority":"medium"})
    );
    assert_eq!(update["tasks"][1]["id"], "later");
    assert_eq!(update["tasks"][1]["priority"], "low");
    assert!(update["done"] == 1 && update["total"] == 2);
    Ok(())
}

#[tokio::test]
async fn r43_stream_without_workspace_offers_checklists() -> Result<()> {
    let mut f = Fixture::new();
    let id = f.store.create("tasks").await?;
    let mut engine = f.engine(1, false);
    engine.structured_tasks = true;
    let task = start(&engine, &id, "organize");
    let request = f.request().await;
    let tools = request.body["tools"].to_string();
    assert!(tools.contains("update_tasks") && !tools.contains("read_file"));
    request.answer(answer("done"));
    task.await??;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn r43_shell_capture_retains_original_totals_and_tail() -> Result<()> {
    let f = Fixture::new();
    let id = f.store.create("large").await?;
    let tools = Tools::new(&f.root, false, true)?.with_session(&id);
    let text = format!(
        "{}fatal: last line\n",
        ("x".repeat(1023) + "\n").repeat(4200)
    );
    std::fs::write(f.root.join("huge"), &text)?;
    let raw = tools.call("shell", r#"{"command":"cat huge"}"#).await?;
    let summary = summarize_result(&f.store, &id, "shell", &raw);
    let meta: Value = serde_json::from_str(summary.lines().last().unwrap())?;
    assert_eq!(meta["total_bytes"], text.len());
    assert_eq!(meta["total_lines"], 4201);
    assert!(meta["truncated"] == true && summary.contains("fatal: last line"));
    Ok(())
}

#[tokio::test]
async fn r43_grep_pages_past_legacy_match_limit() -> Result<()> {
    let mut f = Fixture::new();
    let id = f.store.create("grep").await?;
    std::fs::write(f.root.join("fixture"), "needle\n".repeat(350))?;
    let task = start(&f.engine(1, true), &id, "inspect");
    f.request().await.answer(call_as(
        "grep",
        "grep_search",
        json!({"path":"fixture","query":"needle"}),
    ));
    let request = f.request().await;
    let result = r39_tool_text(&request.body, "grep");
    let meta: Value = serde_json::from_str(result.lines().last().unwrap())?;
    assert_eq!(meta["total_lines"], 350);
    assert!(result.contains("fixture:350: needle"));
    request.answer(answer("done"));
    task.await??;
    Ok(())
}

#[tokio::test]
async fn r43_plan_reads_middle_of_spilled_file() -> Result<()> {
    let mut f = Fixture::new();
    let id = f.store.create("read").await?;
    std::fs::write(
        f.root.join("log"),
        format!(
            "{}fatal: probe\n{}",
            "ok\n".repeat(300),
            "done\n".repeat(300)
        ),
    )?;
    let engine = f.engine(1, true).with_permissions(Permissions {
        mode: Mode::Plan,
        ..Permissions::default()
    });
    let task = start(&engine, &id, "inspect");
    let request = f.request().await;
    let tools = request.body["tools"].to_string();
    assert!(!tools.contains("update_tasks"));
    request.answer(call_as("read", "read_file", json!({"path":"log"})));
    let request = f.request().await;
    assert!(
        request.body["tools"]
            .to_string()
            .contains("read_tool_output")
    );
    let summary = r39_tool_text(&request.body, "read");
    assert!(summary.contains("L301: 301: fatal: probe"), "{summary}");
    let meta: Value = serde_json::from_str(summary.lines().last().unwrap())?;
    assert_eq!(meta["total_lines"], 601);
    request.answer(call_as(
        "page",
        "read_tool_output",
        json!({"output_id":meta["output_id"],"offset_line":301,"limit_lines":1}),
    ));
    let request = f.request().await;
    assert_eq!(
        r39_tool_text(&request.body, "page").lines().next(),
        Some("L301: 301: fatal: probe")
    );
    request.answer(answer("done"));
    task.await??;
    Ok(())
}

#[tokio::test]
async fn r43_verify_denials_stay_identical_but_repeated_read_failures_get_a_hint() -> Result<()> {
    let mut f = Fixture::new();
    rules::change(Some(&f.root), Level::Deny, None, Some("read_file(private)")).unwrap();
    let id = f.store.create("verify").await?;
    let engine = r39_engine(&f, &f.root, false)?;
    let task = start(&engine, &id, "inspect");
    f.request().await.answer(call_as("run", "background_run", json!({"command":"exit 0"})));
    f.request().await.answer(call_as(
        "wait", "manage_task", json!({"action":"wait","task_id":"task-1"}),
    ));
    let verify = json!({"action":"verify","task_id":"task-1","checks":[{"kind":"file_exists","path":"private"}]});
    f.request().await.answer(call_as("missing", "manage_task", verify.clone()));
    let request = f.request().await;
    let missing = r39_tool_text(&request.body, "missing");
    assert!(missing.contains("denied"), "{missing}");
    assert!(!missing.contains("[self-heal hint]"));
    std::fs::write(f.root.join("private"), "secret")?;
    request.answer(call_as("existing", "manage_task", verify));
    for call_id in ["first", "second"] {
        f.request().await.answer(call_as(
            call_id, "read_file", json!({"path":"never-created.txt"}),
        ));
    }
    let request = f.request().await;
    assert_eq!(missing, r39_tool_text(&request.body, "existing"));
    assert!(!r39_tool_text(&request.body, "first").contains("[self-heal hint]"));
    assert!(r39_tool_text(&request.body, "second").contains("[self-heal hint]"));
    request.answer(answer("done"));
    task.await??;
    Ok(())
}

#[tokio::test]
async fn r43_post_read_handoff_is_corrected_once_and_retries_get_hints() -> Result<()> {
    let mut f = Fixture::new();
    let id = f.store.create("inspect").await?;
    let engine = f
        .engine(1, false)
        .with_tools(Tools::new(&f.root, false, true)?)
        .with_permissions(Permissions {
            shell: Level::Allow,
            ..Permissions::default()
        });
    let task = start(&engine, &id, "inspect");
    for name in ["a", "b"] {
        f.request()
            .await
            .answer(call_as(name, "read_file", json!({"path":"../private"})));
    }
    let request = f.request().await;
    assert!(r39_tool_text(&request.body, "a").contains("/add-dir <dir>"));
    assert!(!r39_tool_text(&request.body, "a").contains("[self-heal hint]"));
    assert!(r39_tool_text(&request.body, "b").contains("[self-heal hint]"));
    std::fs::write(f.root.join("note"), "hello")?;
    request.answer(call_as("c", "read_file", json!({"path":"note"})));
    f.request().await.answer(answer("```bash\ncargo test\n```"));
    let retry = f.request().await;
    let last = retry.body["messages"].as_array().unwrap().last().unwrap();
    assert!(last["role"] == "user" && last["content"].as_str().unwrap().contains("shell"));
    retry.answer(answer("Run: cargo test"));
    task.await??;
    Ok(())
}

#[test]
fn r43_handoff_matches_command_languages_and_excludes_prose() {
    for language in ["sh", "bash", "shell", "zsh", "powershell", "cmd"] {
        assert!(command_handoff(&format!(
            "```{language}\r\nrun-tests\r\n```"
        )));
    }
    assert!(command_handoff("请运行 `cargo check`"));
    assert!(!command_handoff("```rust\nfn main() {}\n```"));
    assert!(!command_handoff("```sh\n```"));
}

#[cfg(unix)]
#[tokio::test]
async fn r43_verification_only_covers_preceding_edits() -> Result<()> {
    let mut f = Fixture::new();
    let id = f.store.create("verification").await?;
    let engine = f
        .engine(1, false)
        .with_tools(Tools::new(&f.root, true, true)?)
        .with_permissions(Permissions {
            shell: Level::Allow,
            write: Level::Allow,
            ..Permissions::default()
        });
    for edit in [false, true] {
        let task = start(&engine, &id, "inspect");
        f.request()
            .await
            .answer(call_as("check", "shell", json!({"command":"test -d ."})));
        if edit {
            f.request().await.answer(call_as(
                "edit",
                "write_file",
                json!({"path":"sample","content":"ok"}),
            ));
        }
        f.request().await.answer(answer("Run: test -d ."));
        if edit {
            let retry = f.request().await;
            assert_eq!(
                retry.body["messages"].as_array().unwrap().last().unwrap()["role"],
                "user"
            );
            retry.answer(answer("done"));
        }
        tokio::time::timeout(Duration::from_secs(5), task).await???;
    }
    Ok(())
}

#[tokio::test]
async fn r43_mid_turn_http_500_keeps_batch_facts() -> Result<()> {
    let mut f = Fixture::new();
    let id = f.store.create("mid-turn fallback").await?;
    std::fs::write(f.root.join("log"), "line\n".repeat(600))?;
    std::fs::write(f.root.join("edit.txt"), "before")?;
    let engine = f.writable_engine().configured(1, 0);
    let task = start(&engine, &id, "inspect");
    let calls = [
        call_as(
            "tasks",
            "update_tasks",
            json!({"tasks":[{"status":"pending","text":"verify build"}]}),
        ),
        call_as(
            "write",
            "write_file",
            json!({"path":"result.txt","content":"ok"}),
        ),
        call_as(
            "edit",
            "edit_file",
            json!({"path":"edit.txt","target":"before","replacement":"after"}),
        ),
        call_as(
            "patch",
            "apply_patch",
            json!({"patch":"*** Begin Patch\n*** Add File: patch.txt\n+added\n*** End Patch"}),
        ),
        call_as("bad", "read_file", json!({"path":"missing.txt"})),
        call_as("spill", "read_file", json!({"path":"log"})),
    ]
    .map(|msg| msg["tool_calls"][0].clone());
    f.request()
        .await
        .answer(json!({"role":"assistant","content":null,"tool_calls":calls}));
    let second = f.request().await;
    let spill = r39_tool_text(&second.body, "spill");
    let meta: Value = serde_json::from_str(spill.lines().last().unwrap())?;
    let output_id = meta["output_id"].as_str().unwrap();
    second.answer(call_as("recent", "read_tasks", json!({})));
    let summary = f.request().await;
    assert!(summary.body.get("tools").is_none());
    summary
        .reply
        .send((500, json!({"error":{"message":"summary unavailable"}})))
        .unwrap();
    for step in 0..2 {
        let next = f.request().await;
        let mut summaries = next.body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|msg| msg["role"] == "system")
            .filter_map(|msg| msg["content"].as_str())
            .filter(|text| text.contains("[open_tasks]"));
        let text = summaries.next().expect("missing local system summary");
        assert!(summaries.next().is_none());
        for (section, fact) in [
            ("[open_tasks]", "verify build"),
            ("[modified_files]", "result.txt"),
            ("[modified_files]", "edit.txt"),
            ("[modified_files]", "patch.txt"),
            ("[last_error]", "file does not exist"),
            ("[spilled_outputs]", output_id),
        ] {
            let body = text
                .split_once(section)
                .unwrap()
                .1
                .split("\n[")
                .next()
                .unwrap();
            assert!(body.contains(fact), "{section} missing {fact}: {text}");
        }
        next.answer(if step == 0 {
            call_as(
                "done",
                "update_tasks",
                json!({"tasks":[{"status":"completed","text":"verify build"}]}),
            )
        } else {
            answer("continued")
        });
    }
    task.await??;
    Ok(())
}

#[test]
fn r43_fallback_keeps_durable_sections() {
    let tool = |id: &str, text: &str| json!({"role":"tool","tool_call_id":id,"content":text});
    let history = vec![
        call_as(
            "a",
            "update_tasks",
            json!({"tasks":[{"status":"pending","text":"verify"}]}),
        ),
        tool("a", "Task checklist updated."),
        call_as("b", "write_file", json!({"path":"./lib.rs"})),
        tool("b", "File written."),
        call_as("c", "edit_file", json!({"path":"lib.rs"})),
        tool("c", "File edited."),
        call_as("d", "shell", json!({"command":"test"})),
        tool(
            "d",
            "{\"status\":1}\nerror: Bearer private123\n{\"spilled\":true,\"output_id\":\"out-7\",\"total_lines\":404,\"anchor_lines\":[43]}",
        ),
    ];
    let summary = local_compact_fallback(&history);
    let text = summary["content"].as_str().unwrap();
    for part in [
        "[open_tasks]",
        "verify",
        "[modified_files]",
        "[last_error]",
        "shell:",
        "[spilled_outputs]",
        "out-7",
        "total_lines=404",
        "anchor_lines=[43]",
    ] {
        assert!(text.contains(part), "{text}");
    }
    assert_eq!(text.matches("lib.rs").count(), 1);
    assert!(!text.contains("private123"));
}

#[tokio::test]
async fn r43_edit_points_to_nearby_lines() -> Result<()> {
    let f = Fixture::new();
    std::fs::write(
        f.root.join("code"),
        format!("{}let value = 41;\n", "other\n".repeat(41)),
    )?;
    let error = Tools::new(&f.root, true, false)?
        .call(
            "edit_file",
            &json!({
                "path":"code", "target":"let value = 42;", "replacement":"new"
            })
            .to_string(),
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("hint: closest match near lines 42-42") && error.contains("re-read lines"),
        "{error}"
    );
    Ok(())
}
