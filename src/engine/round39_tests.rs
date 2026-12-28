fn r39_child_task(request: &Request) -> Option<String> {
    (request.body["messages"][0]["role"] == "system")
        .then(|| request.body["messages"][1]["content"].as_str())
        .flatten()
        .map(str::to_owned)
}

fn r39_tool_text(body: &Value, call_id: &str) -> String {
    let message = body["messages"]
        .as_array()
        .expect("request messages")
        .iter()
        .find(|message| message["tool_call_id"] == call_id)
        .unwrap_or_else(|| panic!("no tool result for {call_id}: {body}"));
    message["content"]
        .as_str()
        .unwrap_or_else(|| panic!("tool result for {call_id} is not text: {message}"))
        .to_owned()
}

fn r39_line(text: &str, prefix: &str) -> String {
    text.lines()
        .find_map(|line| line.strip_prefix(prefix))
        .unwrap_or_else(|| panic!("no {prefix}line in: {text}"))
        .to_owned()
}

fn r39_entries(text: &str) -> Vec<Value> {
    let value: Value = serde_json::from_str(text).unwrap_or_else(|error| panic!("{error}: {text}"));
    value
        .as_array()
        .cloned()
        .or_else(|| {
            ["subagents", "entries", "tasks"]
                .iter()
                .find_map(|key| value[*key].as_array().cloned())
        })
        .unwrap_or_else(|| panic!("no entries in reply: {text}"))
}

fn r39_audit_rows(store: &Store) -> Vec<Value> {
    std::fs::read_dir(store.directory().join("execution-audit"))
        .unwrap()
        .flat_map(|entry| {
            let log = std::fs::read_to_string(entry.unwrap().path()).unwrap();
            log.lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect::<Vec<_>>()
        })
        .collect()
}

fn r39_record(fixture: &Fixture, id: &str) -> std::path::PathBuf {
    fixture
        .store
        .directory()
        .join("subagents")
        .join(format!("{id}.json"))
}

fn r39_git(dir: &std::path::Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn r39_git_repo(root: &std::path::Path) -> Result<PathBuf> {
    let repo = root.join("repo");
    std::fs::create_dir(&repo)?;
    r39_git(&repo, &["init", "-q"]);
    let tree = r39_git(&repo, &["write-tree"]);
    std::fs::write(
        repo.join(".git/fixture"),
        format!(
            "tree {tree}\nauthor Test <test@example.org> 1 +0000\ncommitter Test <test@example.org> 1 +0000\n\nfixture\n"
        ),
    )?;
    let head = r39_git(
        &repo,
        &["hash-object", "-w", "-t", "commit", ".git/fixture"],
    );
    r39_git(&repo, &["update-ref", "HEAD", &head]);
    Ok(repo)
}

fn r39_discard(repo: &std::path::Path, worktree: &str, branch: &str) {
    if std::path::Path::new(worktree).exists() {
        r39_git(repo, &["worktree", "remove", "--force", worktree]);
        r39_git(repo, &["branch", "-D", branch]);
    }
}

fn r39_engine(fixture: &Fixture, root: &std::path::Path, write: bool) -> Result<Engine> {
    Ok(Engine::new(
        fixture.model.clone(),
        fixture.store.clone(),
        Some(Tools::new(root, write, true)?),
        2,
    )?
    .configured(0, 2)
    .with_permissions(Permissions {
        read: Level::Allow,
        write: Level::Allow,
        shell: Level::Allow,
        sandbox: crate::sandbox::SandboxPolicy::Off,
        ..Permissions::default()
    }))
}

const R39_PROMPT: &str = "CANARY-PARENT-3d8f";
const R39_TASK: &str = "CANARY-TASK-9f3a";
const R39_CHILD: &str = "CANARY-CHILD-7b2d";
const R39_ARTIFACT: &str = "CANARY-ARTIFACT-5c1e";
const R39_INSTRUCTIONS: &str = "CANARY-INSTRUCTION-4a7b";

#[test]
fn r39_omitting_a_failed_check_cannot_clear_it() {
    let mut gate = verification::Config::new("fast", "code").start("verify").unwrap();
    let mut args = json!({"action":"verify","checks":[{"kind":"non_empty","path":"a"},{"kind":"exit_code","expected":0}]});
    let mut report = json!({"task_id":"task-1","business_verified":true,"passed":false,
        "results":[{"kind":"non_empty","passed":true},{"kind":"exit_code","passed":false}]});
    gate.observe("manage_task", &args.to_string(), false, &report.to_string(), None);
    args["checks"].as_array_mut().unwrap().pop();
    report["results"].as_array_mut().unwrap().pop();
    report["passed"] = json!(true);
    gate.observe("manage_task", &args.to_string(), true, &report.to_string(), None);
    assert_eq!(gate.verdict(), "FAILED");
}

fn r39_no_canaries(text: &str, what: &str) {
    for canary in [
        R39_PROMPT,
        R39_TASK,
        R39_CHILD,
        R39_ARTIFACT,
        R39_INSTRUCTIONS,
    ] {
        assert!(!text.contains(canary), "{what} leaks {canary}: {text}");
    }
}

#[tokio::test]
async fn r39_writable_delegate_refuses_denied_and_readonly_call_permissions() -> Result<()> {
    let mut fixture = Fixture::new();
    let repo = r39_git_repo(&fixture.root)?;
    let engine = r39_engine(&fixture, &repo, true)?;
    let id = fixture.store.create("caps").await?;
    let branches = r39_git(&repo, &["branch", "--list"]);
    let worktrees = r39_git(&repo, &["worktree", "list", "--porcelain"]);
    let task = start(&engine, &id, R39_PROMPT);

    fixture.request().await.answer(call_as(
        "a",
        "delegate",
        json!({"tasks": [R39_TASK], "writable": true, "permissions": {"write": "deny"}}),
    ));
    let parent = fixture.request().await;
    assert!(
        r39_child_task(&parent).is_none(),
        "a refused delegation starts no child"
    );
    let denied = r39_tool_text(&parent.body, "a");

    parent.answer(call_as(
        "b",
        "delegate",
        json!({"tasks": [R39_TASK], "writable": true, "permissions": {"sandbox": "read-only"}}),
    ));
    let parent = fixture.request().await;
    assert!(
        r39_child_task(&parent).is_none(),
        "a refused delegation starts no child"
    );
    let readonly = r39_tool_text(&parent.body, "b");
    parent.answer(answer("done"));
    task.await??;

    for text in [denied, readonly] {
        assert!(text.starts_with("tool error (delegate):"), "{text}");
        assert!(text.contains("write permission"), "{text}");
        assert!(!text.contains("worktree:"), "{text}");
    }
    assert_eq!(r39_git(&repo, &["branch", "--list"]), branches);
    assert_eq!(
        r39_git(&repo, &["worktree", "list", "--porcelain"]),
        worktrees
    );
    Ok(())
}

#[tokio::test]
async fn r39_accept_edits_cannot_bypass_child_ask() -> Result<()> {
    let mut fixture = Fixture::new();
    let repo = r39_git_repo(&fixture.root)?;
    let mut engine = r39_engine(&fixture, &repo, true)?;
    engine.accept_edits = true;
    let id = fixture.store.create("ask").await?;
    let task = start(&engine, &id, R39_PROMPT);
    fixture.request().await.answer(call(
        "delegate",
        json!({
            "tasks":[R39_TASK], "writable":true, "permissions":{"write":"ask"}
        }),
    ));
    let parent = fixture.request().await;
    assert!(r39_child_task(&parent).is_none());
    assert!(parent.body.to_string().contains("explicit write permission"));
    parent.answer(answer("done"));
    task.await??;
    assert!(!r39_record(&fixture, &id).exists());
    Ok(())
}

#[tokio::test]
async fn r39_delegate_max_tool_calls_is_counted_per_child_not_per_family() -> Result<()> {
    let mut fixture = Fixture::new();
    std::fs::write(fixture.root.join("input.txt"), "shared evidence\n")?;
    let id = fixture.store.create("budget").await?;
    let engine = fixture
        .engine(2, true)
        .configured(0, 2)
        .with_max_tool_calls(8);
    let task = start(&engine, &id, "research");
    fixture.request().await.answer(call(
        "delegate",
        json!({"tasks": ["alpha", "beta"], "max_tool_calls": 1}),
    ));
    let mut steps: HashMap<String, usize> = HashMap::new();
    let parent = loop {
        let request = fixture.request().await;
        let Some(child) = r39_child_task(&request) else {
            break request;
        };
        let step = steps.entry(child.clone()).or_insert(0);
        *step += 1;
        match (child.as_str(), *step) {
            ("alpha", 1) | ("beta", 1) => {
                request.answer(call("read_file", json!({"path": "input.txt"})))
            }
            ("alpha", 2) => {
                let history = request.body["messages"].to_string();
                assert!(
                    history.contains("shared evidence"),
                    "the first read ran: {history}"
                );
                request.answer(call_as("again", "read_file", json!({"path": "input.txt"})));
            }
            ("beta", 2) => request.answer(answer("beta done")),
            _ => panic!("child {child:?} reached step {step}"),
        }
    };
    assert!(
        (1..=2).contains(&steps["alpha"]),
        "a child over its budget is asked at most once more: {steps:?}"
    );
    assert_eq!(steps["beta"], 2);
    let results: Vec<String> = serde_json::from_str(&r39_tool_text(&parent.body, "call"))?;
    assert!(
        results[0].starts_with("Subagent #1 failed:"),
        "{}",
        results[0]
    );
    assert_eq!(results[1], "beta done");
    parent.answer(call_as("p", "list_dir", json!({"path": "."})));
    let parent = fixture.request().await;
    let listed = r39_tool_text(&parent.body, "p");
    assert!(
        listed.contains("input.txt") && !listed.contains("tool error"),
        "{listed}"
    );
    parent.answer(answer("done"));
    task.await??;
    Ok(())
}

#[tokio::test]
async fn r39_delegate_named_agent_caps_the_run_and_supplies_instructions() -> Result<()> {
    let mut fixture = Fixture::new();
    let agents = fixture.root.join(".lyon/agents");
    std::fs::create_dir_all(&agents)?;
    std::fs::write(
        agents.join("maker.md"),
        format!(
            "---\ndescription: makes proofs\nmax_tool_calls: 1\ntimeout_secs: 15\nshell: deny\n---\n{R39_INSTRUCTIONS} answer in one line\n"
        ),
    )?;
    std::fs::write(fixture.root.join("input.txt"), "evidence\n")?;
    let id = fixture.store.create("named").await?;
    let engine = r39_engine(&fixture, &fixture.root, false)?;
    let task = start(&engine, &id, R39_PROMPT);
    fixture.request().await.answer(call_as(
        "n",
        "delegate",
        json!({"tasks": [R39_TASK], "agent": "maker", "timeout_secs": 50, "permissions": {"read": "allow"}}),
    ));
    let child = fixture.request().await;
    assert_eq!(r39_child_task(&child).as_deref(), Some(R39_TASK));
    let messages = child.body["messages"].to_string();
    assert!(
        messages.contains(R39_INSTRUCTIONS),
        "the agent's instructions reach the child: {messages}"
    );
    let names: Vec<&str> = child.body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|definition| definition["function"]["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"read_file"), "{names:?}");
    for withheld in ["shell", "background_run", "write_file", "delegate"] {
        assert!(
            !names.contains(&withheld),
            "{withheld} offered to a read-only child: {names:?}"
        );
    }
    if let Some(manage) = child.body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|definition| definition["function"]["name"] == "manage_task")
    {
        let action = &manage["function"]["parameters"]["properties"]["action"];
        let actions: Vec<&str> = if let Some(arr) = action["enum"].as_array() {
            arr.iter().map(|s| s.as_str().unwrap()).collect()
        } else {
            action["oneOf"]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|v| v["enum"].as_array().unwrap().iter().map(|s| s.as_str().unwrap()))
                .collect()
        };
        assert!(!actions.is_empty(), "{manage}");
        for a in actions {
            assert!(
                matches!(a, "subagents" | "send_message" | "read_messages" | "schedule_wakeup" | "cancel_wakeup"),
                "unexpected manage_task action {a} on read-only child: {manage}"
            );
        }
    }
    child.answer(call("read_file", json!({"path": "input.txt"})));
    let child = fixture.request().await;
    assert_eq!(r39_child_task(&child).as_deref(), Some(R39_TASK));
    child.answer(answer("made it"));
    let parent = fixture.request().await;
    assert_eq!(
        serde_json::from_str::<Vec<String>>(&r39_tool_text(&parent.body, "n"))?,
        ["made it"]
    );
    parent.answer(call_as("s", "manage_task", json!({"action": "subagents"})));
    let parent = fixture.request().await;
    let reply = r39_tool_text(&parent.body, "s");
    r39_no_canaries(&reply, "subagents reply");
    let entries = r39_entries(&reply);
    assert_eq!(entries.len(), 1, "{reply}");
    let entry = &entries[0];
    assert_eq!(entry["id"], "sub-1");
    assert_eq!(entry["agent"], "maker");
    assert_eq!(entry["status"], "completed");
    assert_eq!(entry["timeout_secs"], 15, "{entry}");
    assert_eq!(entry["permission_cap"]["shell"], "deny", "{entry}");
    assert_eq!(entry["permission_cap"]["read"], "allow", "{entry}");
    assert_eq!(entry["permission_cap"]["write"], "deny", "{entry}");
    assert_eq!(entry["permission_cap"]["web"], "deny", "{entry}");
    assert_eq!(entry["permission_cap"]["mcp"], "deny", "{entry}");
    assert!(entry["verify_passed"].is_null(), "{entry}");
    assert_eq!(entry["verify_rounds"], 0, "{entry}");
    assert!(
        entry["worktree_path"].is_null() && entry["branch"].is_null(),
        "{entry}"
    );
    parent.answer(answer("done"));
    task.await??;
    r39_no_canaries(
        &std::fs::read_to_string(r39_record(&fixture, &id))?,
        "subagent record",
    );
    Ok(())
}

#[tokio::test]
async fn r39_delegate_verification_repairs_once_and_records_pass_and_fail() -> Result<()> {
    let mut fixture = Fixture::new();
    let repo = r39_git_repo(&fixture.root)?;
    let engine = r39_engine(&fixture, &repo, true)?;
    let id = fixture.store.create("verify").await?;
    let task = start(&engine, &id, R39_PROMPT);
    let check = json!([{"kind": "non_empty", "path": "artifact.txt"}]);

    fixture.request().await.answer(call_as(
        "v1",
        "delegate",
        json!({"tasks": [R39_TASK], "writable": true, "verify": check, "max_verify_rounds": 1}),
    ));
    let child = fixture.request().await;
    assert_eq!(r39_child_task(&child).as_deref(), Some(R39_TASK));
    child.answer(answer(R39_CHILD));
    let repair = fixture.request().await;
    assert_eq!(r39_child_task(&repair).as_deref(), Some(R39_TASK));
    let messages = repair.body["messages"].as_array().unwrap();
    let last = messages.last().unwrap();
    assert_eq!(
        last["role"], "user",
        "a failed check goes back to the same child: {messages:?}"
    );
    let asked = last["content"].as_str().unwrap();
    assert!(
        asked.contains("[lyon verification]") && asked.contains("non_empty artifact.txt"),
        "{asked}"
    );
    assert!(
        !asked.contains(R39_CHILD),
        "the child's own reply is not echoed: {asked}"
    );
    repair.answer(call(
        "write_file",
        json!({"path": "artifact.txt", "content": format!("{R39_ARTIFACT}\n")}),
    ));
    let child = fixture.request().await;
    assert_eq!(r39_child_task(&child).as_deref(), Some(R39_TASK));
    child.answer(answer("artifact written"));
    let parent = fixture.request().await;
    assert!(r39_child_task(&parent).is_none());
    let results: Vec<Value> = serde_json::from_str(&r39_tool_text(&parent.body, "v1"))?;
    assert_eq!(results.len(), 1);
    let first = &results[0];
    assert_eq!(first["verification"], "PASS", "{first}");
    assert_eq!(first["verify_passed"], true, "{first}");
    assert_eq!(first["business_verified"], true, "{first}");
    let rounds = first["verify_rounds"]
        .as_u64()
        .expect("verify_rounds is a number");
    assert_eq!(rounds, 2, "{first}");
    assert_eq!(first["results"][0]["kind"], "non_empty", "{first}");
    assert_eq!(first["results"][0]["passed"], true, "{first}");
    assert!(first["error"].is_null(), "{first}");
    let report = first["result"].as_str().unwrap();
    assert!(report.contains("artifact written"), "{report}");
    let worktree = r39_line(report, "worktree: ");
    let branch = r39_line(report, "branch: ");
    assert!(branch.starts_with("lyon-"), "{branch}");
    assert_eq!(
        std::fs::read_to_string(std::path::Path::new(&worktree).join("artifact.txt"))?,
        format!("{R39_ARTIFACT}\n")
    );
    assert!(
        !repo.join("artifact.txt").exists(),
        "the repair stayed in the worktree"
    );

    let again = format!("{R39_TASK} again");
    parent.answer(call_as(
        "v2",
        "delegate",
        json!({"tasks": [again], "writable": true, "verify": check}),
    ));
    let child = fixture.request().await;
    assert_eq!(r39_child_task(&child).as_deref(), Some(again.as_str()));
    child.answer(answer("nothing to write"));
    let parent = fixture.request().await;
    assert!(r39_child_task(&parent).is_none());
    let results: Vec<Value> = serde_json::from_str(&r39_tool_text(&parent.body, "v2"))?;
    let second = &results[0];
    assert_eq!(second["verification"], "FAIL", "{second}");
    assert_eq!(second["verify_passed"], false, "{second}");
    assert_eq!(second["business_verified"], false, "{second}");
    assert_eq!(second["results"][0]["passed"], false, "{second}");
    assert!(
        second["result"]
            .as_str()
            .is_some_and(|text| text.contains("nothing to write")),
        "{second}"
    );
    assert!(
        second["verify_rounds"] == 1,
        "no repair round was allowed: {second}"
    );

    parent.answer(call_as("s", "manage_task", json!({"action": "subagents"})));
    let parent = fixture.request().await;
    let reply = r39_tool_text(&parent.body, "s");
    r39_no_canaries(&reply, "subagents reply");
    assert!(
        !reply.contains("artifact written") && !reply.contains("nothing to write"),
        "{reply}"
    );
    let entries = r39_entries(&reply);
    assert_eq!(entries.len(), 2, "{reply}");
    let (first, second) = (&entries[0], &entries[1]);
    assert_eq!(first["id"], "sub-1");
    assert_eq!(first["status"], "verified");
    assert_eq!(first["verify_passed"], true);
    assert!(first["verify_rounds"] == 2, "{first}");
    assert!(first["agent"].is_null());
    assert_eq!(first["permission_cap"]["write"], "allow", "{first}");
    assert_eq!(first["permission_cap"]["web"], "deny", "{first}");
    assert_eq!(first["task_hash"].as_str().map(str::len), Some(16));
    assert_eq!(first["timeout_secs"], 900);
    assert!(
        first["started_at"].is_u64() && first["finished_at"].is_u64(),
        "{first}"
    );
    let kept = first["worktree_path"]
        .as_str()
        .unwrap_or_else(|| panic!("a dirty tree is retained: {first}"));
    assert_eq!(first["branch"], branch, "{first}");
    assert_eq!(
        std::fs::canonicalize(kept).unwrap(),
        std::fs::canonicalize(std::path::Path::new(&worktree)).unwrap(),
        "{first}"
    );
    assert_eq!(second["id"], "sub-2");
    assert_eq!(second["status"], "verification_failed");
    assert_eq!(second["verify_passed"], false);
    assert!(second["verify_rounds"] == 1, "{second}");
    assert_ne!(first["task_hash"], second["task_hash"]);
    for entry in [first, second] {
        let keys: Vec<&str> = entry
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        for forbidden in [
            "prompt", "task", "output", "result", "command", "pid", "report", "checks",
        ] {
            assert!(!keys.contains(&forbidden), "{keys:?}");
        }
    }
    parent.answer(answer("done"));
    task.await??;

    let record = r39_record(&fixture, &id);
    r39_no_canaries(&std::fs::read_to_string(&record)?, "subagent record");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&record)?.permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "the record is private to the user");
    }
    let rows = r39_audit_rows(&fixture.store);
    let audit = rows
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    r39_no_canaries(&audit, "execution audit");
    assert!(
        !audit.contains("artifact written") && !audit.contains("nothing to write"),
        "{audit}"
    );
    let finals = rows
        .iter()
        .filter(|row| row["stage"] == "subagent_final")
        .count();
    assert_eq!(finals, 2, "one final row per run: {audit}");
    r39_discard(&repo, &worktree, &branch);
    if let (Some(path), Some(name)) = (second["worktree_path"].as_str(), second["branch"].as_str())
    {
        r39_discard(&repo, path, name);
    }
    Ok(())
}

#[tokio::test]
async fn r39_manage_task_subagents_recovers_a_lost_run_once_and_audits_once() -> Result<()> {
    let mut fixture = Fixture::new();
    let id = fixture.store.create("recover").await?;
    let ws = crate::platform::display_path(&fixture.store.directory().canonicalize().unwrap_or_else(|_| fixture.store.directory().to_path_buf()));
    let run = subagent_record::begin_run_in(
        fixture.store.directory(),
        &id,
        &ws,
        &short_prefix_hash(R39_CHILD),
        Some("maker"),
        Permissions {
            write: Level::Deny,
            ..Permissions::default()
        },
        30,
        None,
    )?;
    assert_eq!(run.id, "sub-1");
    drop(run);
    let record = r39_record(&fixture, &id);
    let before = std::fs::read_to_string(&record)?;
    assert!(before.contains("\"running\""), "{before}");
    r39_no_canaries(&before, "subagent record");

    let engine = r39_engine(&fixture, &fixture.root, false)?;
    let task = start(&engine, &id, "inspect");
    let subagents = || json!({"action": "subagents"});
    fixture
        .request()
        .await
        .answer(call_as("a", "manage_task", subagents()));
    let parent = fixture.request().await;
    assert!(r39_child_task(&parent).is_none());
    let first = r39_tool_text(&parent.body, "a");
    parent.answer(call_as("b", "manage_task", subagents()));
    let parent = fixture.request().await;
    assert!(r39_child_task(&parent).is_none());
    let second = r39_tool_text(&parent.body, "b");
    parent.answer(answer("done"));
    task.await??;

    for reply in [&first, &second] {
        r39_no_canaries(reply, "subagents reply");
        let entries = r39_entries(reply);
        assert_eq!(entries.len(), 1, "{reply}");
        let entry = &entries[0];
        assert_eq!(entry["id"], "sub-1");
        assert_eq!(entry["status"], "interrupted", "{reply}");
        assert_eq!(entry["agent"], "maker");
        assert_eq!(entry["timeout_secs"], 30);
        assert_eq!(entry["permission_cap"]["write"], "deny", "{entry}");
        assert!(entry["finished_at"].is_null(), "{entry}");
    }
    let after = std::fs::read_to_string(&record)?;
    assert!(
        after.contains("\"interrupted\"") && !after.contains("\"running\""),
        "{after}"
    );
    let rows = r39_audit_rows(&fixture.store);
    let audit = rows
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    r39_no_canaries(&audit, "execution audit");
    assert_eq!(
        rows.iter()
            .filter(|row| row["stage"] == "subagent_recovery")
            .count(),
        1,
        "{audit}"
    );
    Ok(())
}

#[tokio::test]
async fn r39_manage_task_verify_checks_exit_only_is_not_business_verified() -> Result<()> {
    use sha2::{Digest, Sha256};
    let mut fixture = Fixture::new();
    std::fs::write(fixture.root.join("artifact"), "not-for-logs")?;
    std::fs::write(fixture.root.join("doc"), "{\"a/b\":null}")?;
    let id = fixture.store.create("checks").await?;
    let engine = r39_engine(&fixture, &fixture.root, false)?;
    let task = start(&engine, &id, "inspect");
    fixture
        .request()
        .await
        .answer(call_as("a", "background_run", json!({"command": "exit 0"})));
    fixture.request().await.answer(call_as(
        "b",
        "manage_task",
        json!({"action": "wait", "task_id": "task-1"}),
    ));
    let digest = format!("{:x}", Sha256::digest(b"not-for-logs"));
    let verify = |call_id: &str, checks: Value| {
        call_as(
            call_id,
            "manage_task",
            json!({"action": "verify", "task_id": "task-1", "checks": checks}),
        )
    };
    fixture
        .request()
        .await
        .answer(verify("c", json!([{"kind": "exit_code", "expected": 0}])));
    fixture.request().await.answer(verify(
        "d",
        json!([{"kind": "non_empty", "path": "artifact"}]),
    ));
    let non_empty = json!({"kind": "non_empty", "path": "artifact"});
    fixture.request().await.answer(verify(
        "e",
        json!([
            {"kind": "file_exists", "path": "artifact"},
            {"kind": "regex", "path": "artifact", "pattern": "not-for-logs"},
            {"kind": "file_size", "path": "artifact", "min_bytes": 1},
            {"kind": "json_field", "path": "doc", "pointer": "/a~1b", "equals": null},
            {"kind": "sha256", "path": "artifact", "expected": digest},
            non_empty.clone(),
            {"kind": "exit_code", "expected": 1},
        ]),
    ));
    fixture.request().await.answer(call_as(
        "f",
        "manage_task",
        json!({"action": "verify", "task_id": "task-1", "path": "artifact", "sha256": digest}),
    ));
    let parent = fixture.request().await;
    let texts: Vec<String> = ["c", "d", "e", "f"]
        .map(|call_id| r39_tool_text(&parent.body, call_id))
        .to_vec();
    parent.answer(answer("done"));
    task.await??;

    let c: Value = serde_json::from_str(&texts[0])?;
    assert_eq!(
        c["process"],
        json!({"status": "exited", "exit_code": 0, "exited_ok": true}),
        "{c}"
    );
    assert_eq!(c["business_verified"], false, "{c}");
    assert_eq!(c["passed"], false, "{c}");
    assert_eq!(c["provenance_verified"], false, "{c}");
    let results = c["results"].as_array().unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["kind"], "exit_code");
    assert_eq!(results[0]["passed"], true);
    assert!(results[0]["path"].is_null());

    let d: Value = serde_json::from_str(&texts[1])?;
    assert_eq!(d["process"]["exited_ok"], true, "{d}");
    assert_eq!(d["business_verified"], true, "{d}");
    assert_eq!(d["passed"], true, "{d}");
    assert_eq!(d["provenance_verified"], false, "{d}");
    assert_eq!(d["results"][0]["kind"], "non_empty");
    assert_eq!(d["results"][0]["path"], "artifact");
    assert_eq!(d["results"][0]["passed"], true);

    let e: Value = serde_json::from_str(&texts[2])?;
    let results = e["results"].as_array().unwrap();
    assert_eq!(results.len(), 7, "{e}");
    assert!(
        results[..6].iter().all(|result| result["passed"] == true),
        "{e}"
    );
    assert_eq!(results[4]["kind"], "sha256");
    assert_eq!(results[6]["kind"], "exit_code");
    assert_eq!(results[6]["passed"], false);
    assert_eq!(e["business_verified"], false, "{e}");
    assert_eq!(e["passed"], false, "{e}");
    assert_eq!(e["provenance_verified"], false, "{e}");
    for text in &texts[..3] {
        assert!(!text.contains("not-for-logs"), "{text}");
    }

    let f: Value = serde_json::from_str(&texts[3])?;
    assert_eq!(f["matches"], true, "{f}");
    assert_eq!(f["status"], "artifact_checked", "{f}");
    assert_eq!(f["exit_code"], 0);
    assert_eq!(f["provenance_verified"], false);

    let rows = r39_audit_rows(&fixture.store);
    let verifies: Vec<&Value> = rows.iter().filter(|row| row["stage"] == "verify").collect();
    let verdicts: Vec<(bool, bool)> = verifies
        .iter()
        .filter_map(|row| {
            Some((
                row["business_verified"].as_bool()?,
                row["passed"].as_bool()?,
            ))
        })
        .collect();
    let audit = rows
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(verdicts.len() >= 3, "{audit}");
    assert!(verdicts.contains(&(false, false)), "{audit}");
    assert!(verdicts.contains(&(true, true)), "{audit}");
    assert!(!verdicts.contains(&(true, false)), "{audit}");
    for row in &verifies {
        let text = row.to_string();
        assert!(text.contains("task-1"), "{text}");
        for detail in ["results", "path", "detail", "output", "stdout"] {
            assert!(row[detail].is_null(), "{text}");
        }
        assert!(
            !row["checks"].is_array() && !row["kinds"].is_array(),
            "{text}"
        );
        assert!(!text.contains("not-for-logs"), "{text}");
    }
    let kinds = &verifies
        .iter()
        .find(|row| row["business_verified"] == false && row["passed"] == false && row["kinds"]["sha256"] == 1)
        .unwrap()["kinds"];
    assert_eq!(
        kinds,
        &json!({"non_empty":1,"regex":1,"file_exists":1,"file_size":1,"json_field":1,"sha256":1,"exit_code":1})
    );

    let gated = engine.with_verification("standard", "code");
    for (call_id, checks, pass) in [
        ("g", json!([non_empty.clone()]), true),
        ("h", json!([{"kind": "exit_code", "expected": 0}]), false),
    ] {
        let mut task = start(&gated, &id, "inspect");
        fixture.request().await.answer(verify(call_id, checks));
        let parent = fixture.request().await;
        let result: Value = serde_json::from_str(&r39_tool_text(&parent.body, call_id))?;
        assert_eq!(result["business_verified"], pass, "{result}");
        parent.answer(answer("done"));
        loop {
            tokio::select! {
                outcome = &mut task => { outcome??; break; }
                request = fixture.request() => request.answer(answer("done")),
            }
        }
        let text = fixture.store.load(&id).await?.last().unwrap()["content"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(text.contains("[lyon verification] PASS"), pass, "{text}");
    }
    Ok(())
}

#[tokio::test]
async fn r39_manage_task_verify_authorizes_every_path_before_any_open() -> Result<()> {
    let mut fixture = Fixture::new();
    std::fs::write(fixture.root.join("allowed"), "allowed content")?;
    std::fs::write(fixture.root.join("denied"), "denied content")?;
    rules::change(
        Some(&fixture.root),
        Level::Deny,
        None,
        Some("read_file(denied)"),
    )
    .unwrap();
    let id = fixture.store.create("paths").await?;
    let engine = r39_engine(&fixture, &fixture.root, false)?;
    let task = start(&engine, &id, "inspect");
    fixture
        .request()
        .await
        .answer(call_as("a", "background_run", json!({"command": "exit 0"})));
    fixture.request().await.answer(call_as(
        "b",
        "manage_task",
        json!({"action": "wait", "task_id": "task-1"}),
    ));
    fixture.request().await.answer(call_as(
        "c",
        "manage_task",
        json!({"action": "verify", "task_id": "task-1", "checks": [
            {"kind": "non_empty", "path": "allowed"},
            {"kind": "file_exists", "path": "denied"},
        ]}),
    ));
    fixture.request().await.answer(call_as(
        "d",
        "manage_task",
        json!({"action": "verify", "task_id": "task-1", "path": "denied", "checks": [{"kind": "non_empty", "path": "allowed"}]}),
    ));
    fixture.request().await.answer(call_as(
        "e",
        "manage_task",
        json!({"action": "verify", "task_id": "task-1", "checks": [{"kind": "non_empty", "path": "allowed"}]}),
    ));
    let parent = fixture.request().await;
    let texts: Vec<String> = ["c", "d", "e"]
        .map(|call_id| r39_tool_text(&parent.body, call_id))
        .to_vec();
    for text in &texts[..2] {
        assert!(text.contains("denied"), "{text}");
        assert!(
            !text.contains("\"business_verified\""),
            "a refused call evaluates nothing: {text}"
        );
        assert!(
            !text.contains("denied content") && !text.contains("allowed content"),
            "{text}"
        );
    }
    let e: Value = serde_json::from_str(&texts[2])?;
    assert_eq!(e["business_verified"], true, "{e}");
    assert_eq!(e["passed"], true, "{e}");

    parent.answer(call_as(
        "v",
        "delegate",
        json!({"tasks": [R39_TASK], "permissions": {"read": "deny"}, "verify": [{"kind": "non_empty", "path": "allowed"}]}),
    ));
    let child = fixture.request().await;
    assert_eq!(r39_child_task(&child).as_deref(), Some(R39_TASK));
    child.answer(answer(R39_CHILD));
    let parent = fixture.request().await;
    assert!(r39_child_task(&parent).is_none());
    let text = r39_tool_text(&parent.body, "v");
    if text.starts_with("tool error (delegate):") {
        assert!(text.contains("denied"), "{text}");
    } else {
        let results: Vec<Value> = serde_json::from_str(&text)?;
        let entry = &results[0];
        assert_eq!(entry["verification"], "FAIL", "{entry}");
        assert_eq!(entry["verify_passed"], false, "{entry}");
        assert!(!entry.to_string().contains("allowed content"), "{entry}");
    }
    assert!(!text.contains("allowed content"), "{text}");
    parent.answer(answer("done"));
    task.await??;
    Ok(())
}

#[test]
fn r39_manage_task_summary_names_the_process_exit_and_business_verdict() {
    let summary = |output: &Value| {
        let (text, ok, _) = tool_summary(
            false,
            "manage_task",
            &Call::parse(r#"{"action":"verify","task_id":"task-1"}"#),
            &output.to_string(),
            None,
        );
        (text, ok)
    };
    let passed =
        json!({"kind": "non_empty", "path": "artifact", "passed": true, "detail": "present"});
    let exit = json!({"kind": "exit_code", "passed": true, "detail": "exit code 0"});
    let process =
        |code: i64| json!({"status": "exited", "exit_code": code, "exited_ok": code == 0});
    let (text, ok) = summary(&json!({
        "process": process(0), "business_verified": false, "passed": false, "provenance_verified": false,
        "results": [exit],
    }));
    assert!(text.contains("进程 exit 0"), "{text}");
    assert!(
        text.contains("业务验收未通过") && text.contains("(0/0)"),
        "{text}"
    );
    assert!(!ok, "{text}");
    let (text, ok) = summary(&json!({
        "process": process(0), "business_verified": true, "passed": true, "provenance_verified": false,
        "results": [passed, exit],
    }));
    assert!(
        text.contains("进程 exit 0") && text.contains("业务验收通过") && text.contains("(1/1)"),
        "{text}"
    );
    assert!(ok, "{text}");
    let (text, ok) = summary(&json!({
        "process": process(4), "business_verified": true, "passed": false, "provenance_verified": false,
        "results": [passed.clone(), passed.clone(), passed.clone(), passed.clone(), passed.clone(), passed,
                    {"kind": "exit_code", "passed": false, "detail": "exit code 4, expected 0"}],
    }));
    assert!(
        text.contains("进程 exit 4") && text.contains("业务验收通过") && text.contains("(6/6)"),
        "{text}"
    );
    assert!(!ok, "{text}");
    let (text, ok) = summary(&json!({
        "process": process(0), "business_verified": false, "passed": false, "provenance_verified": false,
        "results": [passed, {"kind": "regex", "path": "artifact", "passed": false, "detail": "pattern absent"}, exit],
    }));
    assert!(
        text.contains("进程 exit 0") && text.contains("业务验收未通过") && text.contains("(1/2)"),
        "{text}"
    );
    assert!(!ok, "{text}");
}
