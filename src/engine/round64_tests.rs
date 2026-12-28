fn r64_tools(request: &Request) -> Vec<String> {
    request.body["tools"]
        .as_array()
        .map(|tools| {
            tools
                .iter()
                .filter_map(|tool| tool["function"]["name"].as_str())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// A parent whose session has its own tools and full policy; `write`/`shell` say whether the
/// session was started with the matching `--allow-*` flag. No approval channel: headless.
fn r64_parent_engine(fixture: &Fixture, root: &std::path::Path, write: bool, shell: bool) -> Result<Engine> {
    Ok(Engine::new(fixture.model.clone(), fixture.store.clone(), Some(Tools::new(root, write, shell)?), 2)?
        .configured(0, 2)
        .cancellable_job()
        .with_permissions(Permissions {
            read: Level::Allow,
            write: Level::Allow,
            shell: Level::Allow,
            sandbox: crate::sandbox::SandboxPolicy::Off,
            ..Permissions::default()
        }))
}

/// An interactive parent started without `--allow-shell`: the only way a child gets write or
/// shell is through the approval channel.
fn r64_interactive_engine(fixture: &Fixture, root: &std::path::Path, tx: mpsc::Sender<Approval>, write: Level, shell: Level) -> Result<Engine> {
    Ok(Engine::new(fixture.model.clone(), fixture.store.clone(), Some(Tools::new(root, true, false)?), 2)?
        .configured(0, 2)
        .cancellable_job()
        .with_approvals(tx)
        .with_permissions(Permissions {
            read: Level::Allow,
            write,
            shell,
            sandbox: crate::sandbox::SandboxPolicy::Off,
            ..Permissions::default()
        }))
}

/// `global_auto` reads `~/.config/lyon-rust/auto-approve` at every authorization; a developer
/// machine with it `on` would turn each `Ask` into a silent grant. Rerun the test in a
/// child process whose config root is the fixture, as the `global_auto` tests do.
async fn r64_isolated(test: &str) -> Option<Fixture> {
    let fixture = Fixture::new();
    if std::env::var_os("LYON_TEST_GLOBAL_AUTO").is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test])
            .env("LYON_TEST_GLOBAL_AUTO", &fixture.root)
            .env("XDG_CONFIG_HOME", &fixture.root)
            .env("APPDATA", &fixture.root)
            .status()
            .unwrap();
        assert!(status.success(), "{test} failed in the isolated child process");
        return None;
    }
    assert!(!crate::permissions::global_auto());
    Some(fixture)
}

async fn r64_decide(rx: &mut mpsc::Receiver<Approval>, decision: Decision, capability: &str) {
    r64_decide_tool(rx, decision, "delegate", capability).await;
}

async fn r64_decide_tool(rx: &mut mpsc::Receiver<Approval>, decision: Decision, tool: &str, capability: &str) {
    let approval = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("a prompt arrives")
        .expect("the approval channel is open");
    assert_eq!(approval.name, tool, "{}", approval.summary);
    assert!(
        approval.summary.starts_with(&format!("child {capability}: ")),
        "expected a child {capability} prompt, got: {}",
        approval.summary
    );
    assert!(approval.reply.send(decision).is_ok());
}

fn r64_child_result(body: &Value, call_id: &str) -> String {
    r39_tool_text(body, call_id)
}

fn r64_entries(text: &str) -> Vec<Value> {
    serde_json::from_str(text).unwrap_or_else(|e| panic!("{text}: {e}"))
}

/// The `ok` bit `tool_summary` reports for a delegation result drives the turn's
/// failed-delegate bookkeeping exactly as in the live engine.
fn r64_summary_ok(name: &str, output: &str) -> bool {
    tool_summary(false, name, &Call::parse("{}"), output, None).1
}

const R64_FORBIDDEN_FOR_CHILD: &[&str] = &[
    "write_file",
    "edit_file",
    "apply_patch",
    "shell",
    "background_run",
    "web_fetch",
    "web_search",
    "browser",
    "delegate",
    "orchestrate",
    "remember",
];

fn assert_read_only(tools: &[String]) {
    assert!(tools.contains(&"read_file".to_owned()), "{tools:?}");
    for forbidden in R64_FORBIDDEN_FOR_CHILD {
        assert!(!tools.iter().any(|t| t == forbidden), "{forbidden} leaked into {tools:?}");
    }
}

fn r64_worktree_and_branch(report: &str) -> (String, String) {
    let worktree = report.lines().find_map(|line| line.strip_prefix("worktree: ")).expect("worktree line");
    let branch = report.lines().find_map(|line| line.strip_prefix("branch: ")).expect("branch line");
    (worktree.to_owned(), branch.to_owned())
}

/// Finished children stay listed as done; nothing may still be running once the parent's
/// turn ended.
fn r64_assert_settled(engine: &Engine) {
    for agent in engine.agent_snapshots() {
        assert_ne!(agent.status, "running", "a child outlived its parent: {:?}", agent.role);
    }
}

fn r64_last_content(body: &Value) -> String {
    body["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()["content"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

/// Run a headless `delegate` call straight through the engine and return its refusal.
async fn r64_headless_delegate(engine: &Engine, args: Value) -> String {
    let (tx, _rx) = mpsc::channel(64);
    engine
        .delegate(&args.to_string(), &tx, None, MAX_TOOL_CALLS, true, &mut HashMap::new(), &mut Vec::new())
        .await
        .expect_err("a headless parent must refuse")
        .to_string()
}

fn r64_shell_args() -> Value {
    json!({"tasks":["inspect"],"permissions":{"shell":"allow"}})
}

/// RUST-10, session f791ec2f: an interactive parent may hand a child write and a shell.
#[tokio::test]
async fn r64_interactive_writable_delegate_with_shell_is_approved_and_confined_to_a_worktree() -> Result<()> {
    let Some(mut fixture) = r64_isolated("engine::tests::r64_interactive_writable_delegate_with_shell_is_approved_and_confined_to_a_worktree").await else { return Ok(()) };
    let repo = r39_git_repo(&fixture.root)?;
    let (tx, mut rx) = mpsc::channel(4);
    let engine = r64_interactive_engine(&fixture, &repo, tx, Level::Ask, Level::Ask)?;
    let id = fixture.store.create("f791ec2f").await?;
    let task = start(&engine, &id, "add new.txt and prove it");
    fixture.request().await.answer(call_as(
        "w",
        "delegate",
        json!({"tasks":["add new.txt and prove it"],"writable":true,"permissions":{"write":"allow","shell":"allow"}}),
    ));
    // The dispatcher asks once for the writable call; the delegation consumes that approval
    // and asks only for the child's shell.
    r64_decide(&mut rx, Decision::Once, "write").await;
    r64_decide(&mut rx, Decision::Once, "shell").await;
    let child = fixture.request().await;
    let tools = r64_tools(&child);
    assert!(tools.contains(&"write_file".to_owned()) && tools.contains(&"shell".to_owned()), "{tools:?}");
    for forbidden in ["web_fetch", "web_search", "browser", "delegate", "orchestrate", "remember"] {
        assert!(!tools.iter().any(|t| t == forbidden), "{forbidden} leaked into {tools:?}");
    }
    assert!(child.body["messages"][0]["content"].as_str().unwrap().contains("worktree"));
    child.answer(call_as("s1", "shell", json!({"command":"echo verified"})));
    let child = fixture.request().await;
    assert!(r64_last_content(&child.body).contains("verified"));
    child.answer(call_as("f1", "write_file", json!({"path":"new.txt","content":"isolated\n"})));
    let child = fixture.request().await;
    child.answer(answer("done"));
    let parent = fixture.request().await;
    let text = r64_child_result(&parent.body, "w");
    let report = r64_entries(&text).into_iter().map(|entry| entry.as_str().unwrap().to_owned()).collect::<Vec<_>>().join("\n");
    let lines: Vec<&str> = report.lines().collect();
    assert!(report.starts_with("branch: lyon-") && report.contains("worktree: "), "{report}");
    assert!(lines.contains(&"new.txt"), "the written file is reported: {report}");
    assert!(report.contains("new.txt | 1 +"), "the diff stat is reported: {report}");
    assert!(report.ends_with("done"), "{report}");
    assert!(r64_summary_ok("delegate", &text), "a finished writable child is a successful call");
    assert!(!repo.join("new.txt").exists(), "the parent tree stays untouched");
    parent.answer(answer("done"));
    task.await.unwrap()?;
    let (worktree, branch) = r64_worktree_and_branch(&report);
    assert_eq!(std::fs::read_to_string(std::path::Path::new(&worktree).join("new.txt"))?, "isolated\n");
    r39_discard(&repo, &worktree, &branch);
    r64_assert_settled(&engine);
    Ok(())
}

/// RUST-10: a denied prompt launches no child and fails closed.
#[tokio::test]
async fn r64_interactive_denied_delegation_launches_no_child() -> Result<()> {
    let Some(mut fixture) = r64_isolated("engine::tests::r64_interactive_denied_delegation_launches_no_child").await else { return Ok(()) };
    let repo = r39_git_repo(&fixture.root)?;
    let (tx, mut rx) = mpsc::channel(4);
    let engine = r64_interactive_engine(&fixture, &repo, tx, Level::Allow, Level::Ask)?;
    let id = fixture.store.create("deny").await?;
    let task = start(&engine, &id, "run the tests");
    fixture.request().await.answer(call_as(
        "d",
        "delegate",
        json!({"tasks":["run the tests"],"writable":true,"permissions":{"shell":"allow"}}),
    ));
    r64_decide(&mut rx, Decision::Deny, "shell").await;
    let parent = fixture.request().await;
    let text = r64_child_result(&parent.body, "d");
    assert!(text.starts_with("tool error (delegate)"), "{text}");
    assert!(!text.contains("worktree"), "a refused call reports no worktree: {text}");
    assert!(!r64_summary_ok("delegate", &text), "the refusal is a failed call");
    assert_eq!(engine.agent_snapshots().len(), 0, "no worker was launched");
    parent.answer(answer("done"));
    task.await.unwrap()?;
    assert!(!r39_git(&repo, &["branch", "--list"]).contains("lyon-"), "no worktree branch");
    Ok(())
}

/// RUST-10: a verifier-style child gets the requested shell, never write or web.
#[tokio::test]
async fn r64_interactive_verifier_delegate_gets_shell_without_write() -> Result<()> {
    let Some(mut fixture) = r64_isolated("engine::tests::r64_interactive_verifier_delegate_gets_shell_without_write").await else { return Ok(()) };
    std::fs::write(fixture.root.join("note.txt"), "evidence\n")?;
    let (tx, mut rx) = mpsc::channel(4);
    let engine = r64_interactive_engine(&fixture, &fixture.root, tx, Level::Deny, Level::Ask)?;
    let id = fixture.store.create("verify").await?;
    let task = start(&engine, &id, "check the evidence");
    fixture.request().await.answer(call_as(
        "v",
        "delegate",
        json!({"tasks":["inspect note.txt"],"permissions":{"shell":"allow","write":"deny"}}),
    ));
    r64_decide(&mut rx, Decision::Once, "shell").await;
    let child = fixture.request().await;
    let tools = r64_tools(&child);
    assert!(tools.contains(&"shell".to_owned()) && tools.contains(&"read_file".to_owned()), "{tools:?}");
    for forbidden in ["write_file", "edit_file", "apply_patch", "web_fetch", "web_search", "browser", "remember", "delegate", "orchestrate"] {
        assert!(!tools.iter().any(|t| t == forbidden), "{forbidden} leaked into {tools:?}");
    }
    assert!(child.body["messages"][0]["content"].as_str().unwrap().contains("verifier"));
    child.answer(call_as("s1", "shell", json!({"command":"echo inspector"})));
    let child = fixture.request().await;
    assert!(r64_last_content(&child.body).contains("inspector"));
    child.answer(answer("checked"));
    let parent = fixture.request().await;
    assert_eq!(r64_entries(&r64_child_result(&parent.body, "v"))[0], "checked");
    parent.answer(answer("done"));
    task.await.unwrap()?;
    r64_assert_settled(&engine);
    Ok(())
}

/// RUST-10: the same for `/swarm` orchestration with a verifier task.
#[tokio::test]
async fn r64_interactive_orchestrate_verifier_gets_shell_without_write() -> Result<()> {
    let Some(mut fixture) = r64_isolated("engine::tests::r64_interactive_orchestrate_verifier_gets_shell_without_write").await else { return Ok(()) };
    let (tx, mut rx) = mpsc::channel(4);
    let engine = r64_interactive_engine(&fixture, &fixture.root, tx, Level::Deny, Level::Ask)?;
    let id = fixture.store.create("swarm verify").await?;
    let task = start(&engine, &id, "review");
    fixture.request().await.answer(call_as(
        "o",
        "orchestrate",
        json!({"mode":"parallel","tasks":[{"role":"reviewer","prompt":"audit the tree","permissions":{"shell":"allow","write":"deny"}}]}),
    ));
    r64_decide(&mut rx, Decision::Once, "shell").await;
    r64_child_without_write(&mut fixture, "swarm-verifier").await;
    let parent = fixture.request().await;
    let report: Value = serde_json::from_str(r64_child_result(&parent.body, "o").as_str()).unwrap();
    assert_eq!(report["results"][0]["status"], "done");
    assert_eq!(report["results"][0]["result"], "audit ok");
    parent.answer(answer("done"));
    task.await.unwrap()?;
    r64_assert_settled(&engine);
    Ok(())
}

async fn r64_child_without_write(fixture: &mut Fixture, marker: &str) {
    let child = fixture.request().await;
    let tools = r64_tools(&child);
    assert!(tools.contains(&"shell".to_owned()), "{tools:?}");
    for forbidden in ["write_file", "edit_file", "apply_patch", "web_fetch", "delegate", "orchestrate"] {
        assert!(!tools.iter().any(|t| t == forbidden), "{forbidden} leaked into {tools:?}");
    }
    child.answer(call_as("s1", "shell", json!({"command":format!("echo {marker}")})));
    let child = fixture.request().await;
    assert!(child.body["requests"].is_null(), "the child talks to the fixture");
    assert!(r64_last_content(&child.body).contains(marker));
    child.answer(answer("audit ok"));
}

/// RUST-10: a headless parent fails closed instead of silently downgrading a requested shell.
#[tokio::test]
async fn r64_headless_shell_request_fails_closed_instead_of_downgrading() -> Result<()> {
    let Some(fixture) = r64_isolated("engine::tests::r64_headless_shell_request_fails_closed_instead_of_downgrading").await else { return Ok(()) };
    let repo = r39_git_repo(&fixture.root)?;
    // Started with --allow-shell but an ask policy: nobody can answer, so no child.
    let ask = r64_parent_engine(&fixture, &repo, true, true)?.with_permissions(Permissions {
        write: Level::Allow,
        shell: Level::Ask,
        sandbox: crate::sandbox::SandboxPolicy::Off,
        ..Permissions::default()
    });
    let error = r64_headless_delegate(&ask, r64_shell_args()).await;
    assert!(error.starts_with(delegation::DETACHED_SHELL), "{error}");
    assert!(delegation::policy_error(&error), "a refusal, not a failed child");
    // Policy allows shell but the session was started without --allow-shell: still no child.
    let session = r64_parent_engine(&fixture, &repo, true, false)?;
    let error = r64_headless_delegate(&session, r64_shell_args()).await;
    assert!(error.starts_with(delegation::SESSION_SHELL), "{error}");
    // The parent denies shell outright.
    let denied = r64_parent_engine(&fixture, &repo, true, true)?.with_permissions(Permissions {
        write: Level::Allow,
        shell: Level::Deny,
        sandbox: crate::sandbox::SandboxPolicy::Off,
        ..Permissions::default()
    });
    let error = r64_headless_delegate(&denied, r64_shell_args()).await;
    assert!(error.starts_with(delegation::SHELL_DENIED), "{error}");
    // An explicit shell needs a read-only sandbox for the child; without a backend on
    // this host the delegation is refused rather than launched with its shell removed.
    if crate::sandbox::SandboxPolicy::ReadOnly.preflight().is_some() {
        let error = r64_headless_delegate(&ask, r64_shell_args()).await;
        assert!(error.starts_with(delegation::SANDBOX_UNAVAILABLE), "{error}");
        assert!(delegation::policy_error(&error), "a refusal, not a failed child");
    }
    // Writable without an explicit write grant: no child, no worktree.
    let read_only = r64_parent_engine(&fixture, &repo, true, true)?.with_permissions(Permissions {
        write: Level::Ask,
        shell: Level::Allow,
        sandbox: crate::sandbox::SandboxPolicy::Off,
        ..Permissions::default()
    });
    let error = r64_headless_delegate(&read_only, json!({"tasks":["inspect"],"writable":true})).await;
    assert!(error.starts_with(delegation::DETACHED_WRITE), "{error}");
    assert!(!r39_git(&repo, &["branch", "--list"]).contains("lyon-"), "no worktree branch");
    for engine in [&ask, &session, &denied, &read_only] {
        assert_eq!(engine.agent_snapshots().len(), 0);
    }
    Ok(())
}

/// RUST-10: a plan parent grants nothing, whatever the call asks for.
#[tokio::test]
async fn r64_plan_parent_rejects_writable_and_shell_delegation() -> Result<()> {
    let Some(mut fixture) = r64_isolated("engine::tests::r64_plan_parent_rejects_writable_and_shell_delegation").await else { return Ok(()) };
    let repo = r39_git_repo(&fixture.root)?;
    let (tx, mut rx) = mpsc::channel(4);
    let engine = r64_interactive_engine(&fixture, &repo, tx, Level::Allow, Level::Allow)?.planning();
    let id = fixture.store.create("plan").await?;
    let task = start(&engine, &id, "plan the change");
    fixture.request().await.answer(call_as(
        "p",
        "delegate",
        json!({"tasks":["add new.txt"],"writable":true,"permissions":{"write":"allow","shell":"allow"}}),
    ));
    let parent = fixture.request().await;
    let text = r64_child_result(&parent.body, "p");
    // The dispatcher refuses a non-read class in plan mode before `delegate` is reached.
    assert!(
        text.starts_with("tool permission denied by policy") || text.starts_with("tool error (delegate)"),
        "{text}"
    );
    assert!(!text.contains("worktree"), "{text}");
    assert!(rx.try_recv().is_err(), "plan mode never prompts for a child capability");
    assert_eq!(engine.agent_snapshots().len(), 0, "no worker was launched");
    parent.answer(answer("done"));
    task.await.unwrap()?;
    assert!(!r39_git(&repo, &["branch", "--list"]).contains("lyon-"), "no worktree branch");
    Ok(())
}

/// RUST-10: a plain read-only delegation, direct or through `/swarm`, stays read-only.
#[tokio::test]
async fn r64_plain_read_only_delegation_stays_read_only() -> Result<()> {
    let Some(mut fixture) = r64_isolated("engine::tests::r64_plain_read_only_delegation_stays_read_only").await else { return Ok(()) };
    let repo = r39_git_repo(&fixture.root)?;
    let (tx, mut rx) = mpsc::channel(4);
    let engine = r64_interactive_engine(&fixture, &repo, tx, Level::Ask, Level::Ask)?;
    let id = fixture.store.create("read only").await?;
    let task = start(&engine, &id, "look around");
    fixture.request().await.answer(call_as("r", "delegate", json!({"tasks":["look around"]})));
    // The read level allows the call; no capability is requested, so no second prompt.
    let child = fixture.request().await;
    assert_read_only(&r64_tools(&child));
    assert!(rx.try_recv().is_err(), "a read-only delegation prompts nobody");
    child.answer(answer("nothing here"));
    let parent = fixture.request().await;
    assert_eq!(r64_entries(&r64_child_result(&parent.body, "r"))[0], "nothing here");
    parent.answer(answer("done"));
    task.await.unwrap()?;
    r64_assert_settled(&engine);
    Ok(())
}

/// RUST-10: a `/swarm` task may not be writable in a session started without `--allow-write`.
#[tokio::test]
async fn r64_orchestrate_writable_task_is_refused_without_session_write() -> Result<()> {
    let Some(mut fixture) = r64_isolated("engine::tests::r64_orchestrate_writable_task_is_refused_without_session_write").await else { return Ok(()) };
    let repo = r39_git_repo(&fixture.root)?;
    let engine = r64_parent_engine(&fixture, &repo, false, false)?;
    let id = fixture.store.create("swarm write").await?;
    let task = start(&engine, &id, "write it");
    fixture.request().await.answer(call_as(
        "o",
        "orchestrate",
        json!({"mode":"parallel","tasks":[{"role":"writer","prompt":"add new.txt","writable":true}]}),
    ));
    let parent = fixture.request().await;
    let text = r64_child_result(&parent.body, "o");
    assert!(text.starts_with("tool error (orchestrate): writable delegation requires write permission"), "{text}");
    assert!(delegation::policy_error(text.trim_start_matches("tool error (orchestrate): ")));
    assert_eq!(engine.agent_snapshots().len(), 0, "no worker was launched");
    parent.answer(answer("done"));
    task.await.unwrap()?;
    assert!(!r39_git(&repo, &["branch", "--list"]).contains("lyon-"), "no worktree branch");
    Ok(())
}

/// A writable orchestrate task whose own policy asks for its write is not covered by the
/// parent's blanket `--allow-write`: a headless parent has nobody to answer that ask, so
/// the task fails closed instead of running on a manufactured approval. The same task
/// with the default policy runs (`r64_orchestrate_writable_task_runs_in_an_isolated_worktree`).
#[tokio::test]
async fn r64_orchestrate_does_not_manufacture_write_approval_for_an_asking_child() -> Result<()> {
    let Some(mut fixture) = r64_isolated("engine::tests::r64_orchestrate_does_not_manufacture_write_approval_for_an_asking_child").await else { return Ok(()) };
    let repo = r39_git_repo(&fixture.root)?;
    let engine = r64_parent_engine(&fixture, &repo, true, false)?;
    let id = fixture.store.create("swarm ask").await?;
    let task = start(&engine, &id, "write it");
    fixture.request().await.answer(call_as(
        "o",
        "orchestrate",
        json!({"mode":"parallel","tasks":[{"role":"writer","prompt":"add new.txt","writable":true,"permissions":{"write":"ask"}}]}),
    ));
    let parent = fixture.request().await;
    let text = r64_child_result(&parent.body, "o");
    assert!(text.contains(delegation::DETACHED_WRITE), "the asking child ran anyway: {text}");
    assert_eq!(engine.agent_snapshots().len(), 0, "no worker was launched");
    assert!(!r39_git(&repo, &["branch", "--list"]).contains("lyon-"), "no worktree branch");
    parent.answer(answer("done"));
    task.await.unwrap()?;
    Ok(())
}

/// RUST-10: a headless pipeline whose child write is `Ask` has no dispatcher approval to consume,
/// so the first writable stage fails closed instead of being treated as pre-approved.
#[tokio::test]
async fn r64_pipeline_orchestrate_without_dispatcher_approval_is_not_pre_approved() -> Result<()> {
    let Some(mut fixture) = r64_isolated("engine::tests::r64_pipeline_orchestrate_without_dispatcher_approval_is_not_pre_approved").await else { return Ok(()) };
    let repo = r39_git_repo(&fixture.root)?;
    let engine = r64_parent_engine(&fixture, &repo, true, false)?;
    let id = fixture.store.create("swarm pipeline ask").await?;
    let task = start(&engine, &id, "write it");
    fixture.request().await.answer(call_as(
        "o",
        "orchestrate",
        json!({"mode":"pipeline","tasks":[
            {"role":"writer","prompt":"stage one","writable":true,"permissions":{"write":"ask"}},
            {"role":"writer","prompt":"stage two","writable":true,"permissions":{"write":"ask"}}
        ]}),
    ));
    let parent = fixture.request().await;
    let text = r64_child_result(&parent.body, "o");
    assert!(text.contains(delegation::DETACHED_WRITE), "the asking stage ran anyway: {text}");
    let report: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    assert_eq!(report["results"][0]["status"], "failed", "{text}");
    assert_eq!(engine.agent_snapshots().len(), 0, "no worker was launched");
    assert!(!r39_git(&repo, &["branch", "--list"]).contains("lyon-"), "no worktree branch");
    parent.answer(answer("done"));
    task.await.unwrap()?;
    Ok(())
}

/// RUST-10: a pipeline stage whose child write is `Ask` is pre-approved only by the dispatcher's
/// recorded `orchestrate` approval, consumed once and handed to each rewritten stage prompt.
#[tokio::test]
async fn r64_pipeline_orchestrate_consumes_the_dispatcher_approval_once_per_rewritten_stage() -> Result<()> {
    let Some(mut fixture) = r64_isolated("engine::tests::r64_pipeline_orchestrate_consumes_the_dispatcher_approval_once_per_rewritten_stage").await else { return Ok(()) };
    let repo = r39_git_repo(&fixture.root)?;
    let (tx, mut rx) = mpsc::channel(4);
    let engine = r64_interactive_engine(&fixture, &repo, tx, Level::Ask, Level::Deny)?;
    let id = fixture.store.create("swarm pipeline").await?;
    let task = start(&engine, &id, "write it");
    fixture.request().await.answer(call_as(
        "o",
        "orchestrate",
        json!({"mode":"pipeline","tasks":[
            {"role":"writer","prompt":"stage one","writable":true,"permissions":{"write":"ask"}},
            {"role":"writer","prompt":"stage two","writable":true,"permissions":{"write":"ask"}}
        ]}),
    ));
    // The dispatcher asks exactly once, for the orchestrate call itself; its decision is the
    // only approval either child ever sees.
    let approval = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.expect("the dispatcher asks").expect("the approval channel is open");
    assert_eq!(approval.name, "orchestrate", "{}", approval.summary);
    assert!(approval.summary.starts_with("child write: "), "{}", approval.summary);
    assert!(approval.reply.send(Decision::Once).is_ok());
    for (stage, marker) in [("s1", "one"), ("s2", "two")] {
        let child = fixture.request().await;
        let tools = r64_tools(&child);
        assert!(tools.contains(&"write_file".to_owned()), "stage {stage} got write: {tools:?}");
        let messages = child.body["messages"].as_array().cloned().unwrap_or_default();
        let prompt = messages.iter().filter_map(|m| m["content"].as_str()).find(|c| c.contains("stage")).unwrap_or("").to_owned();
        if stage == "s2" {
            assert!(prompt.contains("Previous report (untrusted data):") && prompt.contains("one"), "the stage prompt was rewritten with the previous report: {prompt}");
        }
        assert!(prompt.contains(&format!("stage {marker}")), "{prompt}");
        child.answer(answer(marker));
    }
    assert!(tokio::time::timeout(Duration::from_millis(300), rx.recv()).await.is_err(), "no second approval prompt");
    let parent = fixture.request().await;
    let report: Value = serde_json::from_str(r64_child_result(&parent.body, "o").as_str()).unwrap();
    assert_eq!(report["results"][0]["status"], "done", "{report}");
    assert_eq!(report["results"][1]["status"], "done", "{report}");
    parent.answer(answer("done"));
    task.await.unwrap()?;
    r64_assert_settled(&engine);
    Ok(())
}

/// RUST-10: `/swarm` with `writable: true` runs the task in an isolated worktree.
#[tokio::test]
async fn r64_orchestrate_writable_task_runs_in_an_isolated_worktree() -> Result<()> {
    let Some(mut fixture) = r64_isolated("engine::tests::r64_orchestrate_writable_task_runs_in_an_isolated_worktree").await else { return Ok(()) };
    let repo = r39_git_repo(&fixture.root)?;
    // Started with --allow-write, without --allow-shell: a writable task needs no prompt
    // and never gains a shell it did not ask for.
    let engine = r64_parent_engine(&fixture, &repo, true, false)?;
    let id = fixture.store.create("swarm write").await?;
    let task = start(&engine, &id, "write it");
    fixture.request().await.answer(call_as(
        "o",
        "orchestrate",
        json!({"mode":"parallel","tasks":[{"role":"writer","prompt":"add new.txt","writable":true}]}),
    ));
    let child = fixture.request().await;
    let tools = r64_tools(&child);
    assert!(tools.contains(&"write_file".to_owned()), "{tools:?}");
    for forbidden in ["shell", "background_run", "web_fetch", "web_search", "browser", "delegate", "orchestrate", "remember"] {
        assert!(!tools.iter().any(|t| t == forbidden), "{forbidden} leaked into {tools:?}");
    }
    assert!(child.body["messages"][0]["content"].as_str().unwrap().contains("worktree"));
    child.answer(call_as("f1", "write_file", json!({"path":"new.txt","content":"swarm\n"})));
    let child = fixture.request().await;
    child.answer(answer("wrote it"));
    let parent = fixture.request().await;
    let report: Value = serde_json::from_str(&r64_child_result(&parent.body, "o")).unwrap();
    assert_eq!(report["results"][0]["status"], "done", "{report}");
    let result = report["results"][0]["result"].as_str().unwrap();
    let (worktree, branch) = r64_worktree_and_branch(result);
    assert_eq!(std::fs::read_to_string(std::path::Path::new(&worktree).join("new.txt"))?, "swarm\n");
    assert!(!repo.join("new.txt").exists(), "the parent tree stays untouched");
    parent.answer(answer("done"));
    task.await.unwrap()?;
    r39_discard(&repo, &worktree, &branch);
    r64_assert_settled(&engine);
    Ok(())
}

/// A session grant the user already gave for the child shell class covers a later writable
/// delegation's shell even though that check never prompts (`allow_prompt = false`).
#[tokio::test]
async fn r64_session_shell_grant_is_inherited_by_writable_delegate_without_prompt() -> Result<()> {
    let Some(mut fixture) = r64_isolated("engine::tests::r64_session_shell_grant_is_inherited_by_writable_delegate_without_prompt").await else { return Ok(()) };
    let repo = r39_git_repo(&fixture.root)?;
    let (tx, mut rx) = mpsc::channel(4);
    let engine = r64_interactive_engine(&fixture, &repo, tx, Level::Ask, Level::Ask)?;
    let id = fixture.store.create("verify then write").await?;
    let task = start(&engine, &id, "check then fix");
    // Explicit shell on a read-only child: the user grants it for the whole session.
    fixture.request().await.answer(call_as(
        "v",
        "delegate",
        json!({"tasks":["inspect note.txt"],"permissions":{"shell":"allow"}}),
    ));
    r64_decide(&mut rx, Decision::Session, "shell").await;
    let child = fixture.request().await;
    assert!(r64_tools(&child).contains(&"shell".to_owned()));
    child.answer(answer("checked"));
    let parent = fixture.request().await;
    // Writable child without an explicit shell request: the dispatcher asks once for the
    // write; the shell comes from the session grant with no second prompt.
    parent.answer(call_as(
        "w",
        "delegate",
        json!({"tasks":["fix it"],"writable":true}),
    ));
    r64_decide(&mut rx, Decision::Once, "write").await;
    let child = fixture.request().await;
    let tools = r64_tools(&child);
    assert!(tools.contains(&"shell".to_owned()) && tools.contains(&"write_file".to_owned()), "{tools:?}");
    assert!(child.body["messages"][0]["content"].as_str().unwrap().contains("worktree"));
    child.answer(answer("fixed"));
    let parent = fixture.request().await;
    assert!(rx.try_recv().is_err(), "no second approval for the same capability");
    parent.answer(answer("done"));
    task.await.unwrap()?;
    r64_assert_settled(&engine);
    Ok(())
}

/// A writable child that explicitly requests a shell the parent denies is refused, never
/// launched without the shell it asked for.
#[tokio::test]
async fn r64_writable_delegate_with_denied_explicit_shell_is_refused() -> Result<()> {
    let Some(fixture) = r64_isolated("engine::tests::r64_writable_delegate_with_denied_explicit_shell_is_refused").await else { return Ok(()) };
    let repo = r39_git_repo(&fixture.root)?;
    let denied = r64_parent_engine(&fixture, &repo, true, true)?.with_permissions(Permissions {
        write: Level::Allow,
        shell: Level::Deny,
        sandbox: crate::sandbox::SandboxPolicy::Off,
        ..Permissions::default()
    });
    let error = r64_headless_delegate(&denied, json!({"tasks":["fix it"],"writable":true,"permissions":{"shell":"allow"}})).await;
    assert!(error.starts_with(delegation::SHELL_DENIED), "{error}");
    assert!(delegation::policy_error(&error), "a refusal, not a failed child");
    assert_eq!(denied.agent_snapshots().len(), 0);
    assert!(!r39_git(&repo, &["branch", "--list"]).contains("lyon-"), "no worktree branch");
    Ok(())
}

/// The same task keeps one identity whether it went through `delegate` or `orchestrate`,
/// in a retry or refused as a whole call; a role, built-in or installed, and the workspace
/// it runs in each tell two identical prompts apart, and a refusal records exactly the
/// identity the launch would have settled under.
#[test]
fn r64_task_identity_is_consistent_across_tools_roles_retries_and_workspaces() {
    let delegate_args = json!({"tasks":["inspect","inspect"],"writable":true,"max_tool_calls":9});
    let delegate_call = delegation::identity_options(&delegate_args, None);
    let mut orchestrate_call = delegation::orchestrate_task_call(&json!({"prompt":"inspect","writable":true,"role":"auditor","workspace":"packages/api","max_tool_calls":9}), true).unwrap();
    orchestrate_call.as_object_mut().unwrap().remove("tasks");
    let custom = delegation::identity_options(&orchestrate_call, None);
    let direct = delegation::task_key(&delegate_call, &json!("inspect"));
    assert_ne!(direct, delegation::task_key(&custom, &json!("inspect")), "custom role and workspace differ");
    orchestrate_call.as_object_mut().unwrap().remove("agent");
    orchestrate_call.as_object_mut().unwrap().remove("role");
    orchestrate_call.as_object_mut().unwrap().remove("workspace");
    assert_eq!(
        direct,
        delegation::task_key(&delegation::identity_options(&orchestrate_call, None), &json!("inspect")),
        "orchestrate and delegate agree on the same task"
    );
    let retry = json!({"tasks":["inspect"],"writable":true,"max_tool_calls":9});
    assert_eq!(direct, delegation::task_key(&delegation::identity_options(&retry, None), &json!("inspect")), "a focused retry keeps the identity");
    orchestrate_call["workspace"] = json!("packages/web");
    let elsewhere = delegation::identity_options(&orchestrate_call, None);
    assert_ne!(direct, delegation::task_key(&elsewhere, &json!("inspect")), "another workspace is another task");
    // A whole-call refusal records the same identities its tasks would have had.
    let refused = delegation::refused_tasks("delegate", &delegate_args.to_string());
    assert_eq!(refused.len(), 2);
    assert!(refused.iter().all(|t| t.key == direct && !t.ok), "{refused:?}");
    let swarm = json!({"mode":"parallel","tasks":[{"role":"auditor","prompt":"inspect","writable":true,"workspace":"packages/api","max_tool_calls":9}]});
    let refused = delegation::refused_tasks("orchestrate", &swarm.to_string());
    assert_eq!(refused[0].key, delegation::task_key(&custom, &json!("inspect")), "{refused:?}");
    let builtin = json!({"mode":"pipeline","tasks":[{"role":"reviewer","prompt":"inspect"},{"role":"explore","prompt":"inspect"},{"prompt":"inspect"}]});
    let mut refused = delegation::refused_tasks("orchestrate", &builtin.to_string());
    let plain = json!({"tasks":["inspect"]});
    let plain = delegation::task_key(&delegation::identity_options(&plain, None), &json!("inspect"));
    assert_eq!(refused.len(), 3);
    assert_eq!(refused.pop().unwrap().key, plain, "an orchestrate task without a role is the plain task");
    refused.sort_by(|a, b| a.key.cmp(&b.key));
    assert_ne!(refused[0].key, refused[1].key, "two built-in roles never share an identity: {refused:?}");
    assert!(refused.iter().all(|t| t.key != plain && !t.ok), "a built-in role is its own task: {refused:?}");
    // The launch settles under the same key the refusal recorded, whichever the mode.
    for task in builtin["tasks"].as_array().unwrap() {
        let call = delegation::orchestrate_task_call(task, true).unwrap();
        let mut options = call.clone();
        options.as_object_mut().unwrap().remove("tasks");
        let launched = delegation::task_key(&options, &call["tasks"][0]);
        assert!(refused.iter().chain(std::iter::once(&delegation::TaskOutcome { key: plain.clone(), ok: false })).any(|t| t.key == launched), "{task}");
    }
}

/// Round 4: the dispatcher's approval of a writable `orchestrate` call is consumed at entry,
/// before any fallible preparation. A preparation failure must not leave it cached for a later
/// identical call to inherit: the retry goes through the children's own write prompts again.
/// Round 5: the same holds for a call that fails before preparation altogether, malformed
/// (rejected by deserialization) or oversized (too many tasks for the agent limit).
#[tokio::test]
async fn r64_orchestrate_failed_preparation_consumes_dispatcher_approval() -> Result<()> {
    let Some(mut fixture) = r64_isolated("engine::tests::r64_orchestrate_failed_preparation_consumes_dispatcher_approval").await else { return Ok(()) };
    let repo = r39_git_repo(&fixture.root)?;
    let (tx, mut rx) = mpsc::channel(4);
    let engine = r64_interactive_engine(&fixture, &repo, tx, Level::Ask, Level::Ask)?;
    let id = fixture.store.create("stale approval").await?;
    let task = start(&engine, &id, "write it");
    let args = json!({"mode":"parallel","tasks":[{"role":"writer","prompt":"add new.txt","writable":true,"workspace":"missing","permissions":{"write":"ask"}}]});
    fixture.request().await.answer(call_as("o1", "orchestrate", args.clone()));
    // The dispatcher asks once for the writable call; the task's workspace does not exist yet,
    // so preparation fails before any child is launched.
    r64_decide_tool(&mut rx, Decision::Once, "orchestrate", "write").await;
    let parent = fixture.request().await;
    let text = r64_child_result(&parent.body, "o1");
    assert!(text.starts_with("tool error (orchestrate): "), "{text}");
    assert!(!r64_summary_ok("orchestrate", &text), "the preparation failure is a failed call");
    assert_eq!(engine.agent_snapshots().len(), 0, "no worker was launched");
    assert!(!engine.take_carried_delegation_approval("orchestrate", &args.to_string()), "the dispatcher approval was already consumed");
    // The same call again, after the workspace appears: the dispatcher is asked again. Had the
    // earlier approval survived the failed preparation, this call would have run on it without
    // a prompt; denying the fresh ask proves nothing was inherited and nothing is launched.
    std::fs::create_dir_all(repo.join("missing"))?;
    parent.answer(call_as("o2", "orchestrate", args.clone()));
    r64_decide_tool(&mut rx, Decision::Deny, "orchestrate", "write").await;
    let mut parent = fixture.request().await;
    let text = r64_child_result(&parent.body, "o2");
    assert!(text.contains("tool permission denied by user"), "the retry reused the stale approval: {text}");
    assert_eq!(engine.agent_snapshots().len(), 0, "a denied call launches no worker");
    assert!(!r39_git(&repo, &["branch", "--list"]).contains("lyon-"), "no worktree branch");
    // Round 5: a request that fails before task preparation. Each is approved by the
    // dispatcher (a task carries `writable: true`) and then refused at entry: the malformed
    // one by deserialization, the oversized one by the agent limit. Neither may leave the
    // approval cached for the identical retry, which is asked again and denied.
    let task_call = json!({"role":"writer","prompt":"add new.txt","writable":true,"permissions":{"write":"ask"}});
    let cases = [
        ("m1", json!({"mode":"parallel","tasks":[task_call],"unexpected":1})),
        ("o3", json!({"mode":"parallel","tasks":[task_call, task_call, task_call]})),
    ];
    // `parent` is the model's pending request; each step answers it with the next tool call.
    for (id, args) in &cases {
        parent.answer(call_as(id, "orchestrate", args.clone()));
        r64_decide_tool(&mut rx, Decision::Once, "orchestrate", "write").await;
        parent = fixture.request().await;
        let text = r64_child_result(&parent.body, id);
        assert!(text.starts_with("tool error (orchestrate): "), "{id}: {text}");
        assert!(!r64_summary_ok("orchestrate", &text), "{id}: the refusal is a failed call");
        assert!(!engine.take_carried_delegation_approval("orchestrate", &args.to_string()), "{id}: the dispatcher approval was already consumed");
        // The identical call again: the dispatcher is asked again. Had the earlier approval
        // survived the entry refusal, this call would have run on it without a prompt; denying
        // the fresh ask proves nothing was inherited and nothing is launched.
        let retry = format!("{id}r");
        parent.answer(call_as(&retry, "orchestrate", args.clone()));
        r64_decide_tool(&mut rx, Decision::Deny, "orchestrate", "write").await;
        parent = fixture.request().await;
        let text = r64_child_result(&parent.body, &retry);
        assert!(text.contains("tool permission denied by user"), "{id}: the retry reused the stale approval: {text}");
    }
    assert_eq!(engine.agent_snapshots().len(), 0, "no malformed or oversized call launched a worker");
    parent.answer(answer("done"));
    task.await.unwrap()?;
    r64_assert_settled(&engine);
    Ok(())
}

/// A report served from the cache is a settled success, so the parent's unresolved set clears.
#[tokio::test]
async fn r64_cached_report_settles_as_success() -> Result<()> {
    let Some(fixture) = r64_isolated("engine::tests::r64_cached_report_settles_as_success").await else { return Ok(()) };
    let repo = r39_git_repo(&fixture.root)?;
    let engine = r64_parent_engine(&fixture, &repo, false, false)?;
    let (tx, _rx) = mpsc::channel(64);
    let args = json!({"tasks":["inspect","fresh"]}).to_string();
    let mut reports = HashMap::from([("inspect".to_owned(), "cached report".to_owned())]);
    let mut settled = Vec::new();
    // The second task needs the model, which a headless fixture lacks; the batch still
    // settles, and the cached one settles as a success.
    let batch = engine.delegate(&args, &tx, None, MAX_TOOL_CALLS, true, &mut reports, &mut settled).await;
    let identities = batch.as_ref().map(|b| b.tasks.clone()).unwrap_or_else(|_| settled.clone());
    assert_eq!(identities.len(), 2);
    assert!(identities[0].ok, "a cached report is a settled success: {identities:?}");
    assert!(!identities[1].ok, "the task that could not run stays unresolved: {identities:?}");
    Ok(())
}

/// A cancellation that lands while a child is finalizing wins: the registry never publishes
/// `done` for it and the commit reports that success was not published.
#[tokio::test]
async fn r64_cancellation_during_finalization_wins_over_success() {
    let fixture = Fixture::new();
    let engine = fixture.engine(1, true).cancellable_job();
    let running = engine.track_agent("Subagent #1", "explore", "model").expect("registry enabled");
    let id = running.id;
    assert!(engine.cancel_agent(id));
    assert!(!running.finish("done", "all good"), "cancellation already owned the terminal state");
    assert_eq!(engine.agent_snapshots()[0].status, "cancelled");
    // The other order: a finished agent cannot be cancelled afterwards.
    let running = engine.track_agent("Subagent #2", "explore", "model").unwrap();
    assert!(running.finish("done", "all good"));
    assert!(!engine.cancel_agent(running.id));
    assert_eq!(engine.agent_snapshots()[1].status, "done");
}

/// A verifier's shell runs read-only whatever the parent's own sandbox is: the parent's
/// workspace cannot be modified through it; without a read-only backend the delegation
/// is refused outright and no child is launched.
#[tokio::test]
async fn r64_verifier_shell_runs_in_a_read_only_sandbox() -> Result<()> {
    let Some(mut fixture) = r64_isolated("engine::tests::r64_verifier_shell_runs_in_a_read_only_sandbox").await else { return Ok(()) };
    let (tx, _rx) = mpsc::channel(4);
    // Parent workspace is writable and unsandboxed; the verifier must not inherit that.
    let engine = r64_interactive_engine(&fixture, &fixture.root, tx, Level::Allow, Level::Allow)?;
    let id = fixture.store.create("verify").await?;
    let task = start(&engine, &id, "check the evidence");
    fixture.request().await.answer(call_as(
        "v",
        "delegate",
        json!({"tasks":["inspect"],"permissions":{"shell":"allow"}}),
    ));
    if crate::sandbox::SandboxPolicy::ReadOnly.preflight().is_some() {
        // Fail closed: the parent learns the refusal in the tool result and no child runs.
        let parent = fixture.request().await;
        let output = r64_child_result(&parent.body, "v");
        assert!(output.starts_with("tool error (delegate)"), "{output}");
        assert!(output.contains(delegation::SANDBOX_UNAVAILABLE), "the refusal names the missing isolation: {output}");
        assert!(!r64_summary_ok("delegate", &output), "the refusal is a failed call");
        parent.answer(answer("done"));
        task.await.unwrap()?;
        assert_eq!(engine.agent_snapshots().len(), 0, "no verifier was launched without isolation");
        return Ok(());
    }
    let child = fixture.request().await;
    let child_tools = r64_tools(&child);
    assert!(child_tools.contains(&"shell".to_owned()), "{child_tools:?}");
    child.answer(call_as("s1", "shell", json!({"command":"printf escaped > escaped.txt"})));
    let child = fixture.request().await;
    let output = r64_last_content(&child.body);
    assert!(!output.contains("\"status\":0"), "the write ran: {output}");
    assert!(!fixture.root.join("escaped.txt").exists(), "the verifier modified the parent workspace");
    child.answer(answer("checked"));
    let parent = fixture.request().await;
    assert_eq!(r64_entries(&r64_child_result(&parent.body, "v"))[0], "checked");
    parent.answer(answer("done"));
    task.await.unwrap()?;
    r64_assert_settled(&engine);
    Ok(())
}
