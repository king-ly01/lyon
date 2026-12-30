use super::*;

fn execute_or_resume(
    dir: &Path,
    id: &str,
    spec: WorkflowSpec,
    cwd: &Path,
    sandbox: SandboxPolicy,
) -> Result<WorkflowRunState> {
    let mut state = if run_path(dir, id)?.exists() {
        load_run(dir, id)?
    } else {
        new_run(spec, cwd, sandbox)
    };
    state.run_id = id.into();
    execute(
        dir,
        state,
        cwd,
        Permissions {
            sandbox,
            shell: Level::Allow,
            ..Permissions::default()
        },
        None,
        None,
    )
}

#[test]
fn batch45_scope() -> Result<()> {
    let base = std::env::temp_dir().join(format!("wf45-{}-{}", std::process::id(), now_ms()));
    fs::create_dir(&base)?;
    let mut nodes = vec![
        shell_node("a", vec![], ""),
        shell_node("b", vec![], ""),
        shell_node("c", vec!["a"], ""),
    ];
    for n in &mut nodes {
        n.kind = NodeKind::Agent;
        n.prompt = match n.id.as_str() {
            "a" => "allowed",
            "b" => "private",
            _ => "{{dep.a}} {{dep.b}}",
        }
        .into();
    }
    let state = new_run(
        WorkflowSpec {
            name: "scope".into(),
            max_concurrency: 2,
            nodes,
        },
        &base,
        SandboxPolicy::Off,
    );
    let result = execute(
        &base.join("runs"),
        state,
        &base,
        Permissions::default(),
        None,
        Some(&|_, prompt| Box::pin(std::future::ready(Ok(prompt.to_owned())))),
    )?;
    fs::remove_dir_all(&base)?;
    assert_eq!(result.nodes["c"].output, "allowed {{dep.b}}");
    Ok(())
}
#[test]
fn batch45_env_collision() {
    let spec = WorkflowSpec {
        name: "collision".into(),
        max_concurrency: 1,
        nodes: vec![
            shell_node("a-b", vec![], "echo one"),
            shell_node("a_b", vec![], "echo two"),
            shell_node("c", vec!["a-b", "a_b"], "echo $LYON_WF_DEP_A_B"),
        ],
    };
    assert!(topological_waves(&spec).is_err());
}
#[test]
fn batch45_nul() -> Result<()> {
    let base =
        std::env::temp_dir().join(format!("wf45-nul-{}-{}", std::process::id(), now_ms()));
    fs::create_dir(&base)?;
    let spec = WorkflowSpec {
        name: "nul".into(),
        max_concurrency: 1,
        nodes: vec![
            shell_node("a", vec![], r"printf 'a\000b'"),
            shell_node("b", vec!["a"], r#"printf '%s' "$LYON_WF_DEP_A""#),
        ],
    };
    let result = execute_or_resume(&base.join("runs"), "run", spec, &base, SandboxPolicy::Off)?;
    fs::remove_dir_all(&base)?;
    assert_eq!(result.nodes["b"].status, NodeStatus::Completed);
    assert_eq!(result.nodes["b"].output, "a\u{fffd}b");
    Ok(())
}
#[test]
fn workflow_private_outputs57() -> Result<()> {
    let base = std::env::temp_dir().join(format!("privacy57-{}-{}", std::process::id(), now_ms()));
    fs::create_dir(&base)?;
    let mut node = shell_node("private", vec![], "");
    node.kind = NodeKind::Agent;
    node.prompt = "token=SECRETSPEC57".into();
    let mut run = new_run(WorkflowSpec { name: "private".into(), max_concurrency: 1, nodes: vec![node] },
                          &base, SandboxPolicy::Off);
    let id = run.run_id.clone();
    let dir = base.join("runs");
    assert!(save_run(&dir, &run).is_err());
    assert!(!dir.exists());
    run.spec.nodes[0].prompt = "test".into();
    execute(&dir, run, &base, Permissions::default(), None, Some(&|_, _| {
        Box::pin(async { Ok("status: done token=PRIVATE57".into()) })
    }))?;
    let output = &load_run(&dir, &id)?.nodes["private"].output;
    assert!(output.contains("done") && !output.contains("PRIVATE57"));
    assert!(!fs::read_to_string(run_path(&dir, &id)?)?.contains("PRIVATE57"));
    fs::remove_dir_all(base)?;
    Ok(())
}

#[test]
fn agent_timeout_drops_future_before_retry57() -> Result<()> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let base = std::env::temp_dir().join(format!("wf57-{}-{}", std::process::id(), now_ms()));
    fs::create_dir(&base)?;
    let dir = base.join("runs");
    let mut nodes = vec![shell_node("done", vec![], ""), shell_node("slow", vec![], ""),
        shell_node("after", vec!["done", "slow"], "")];
    for node in &mut nodes {
        node.kind = NodeKind::Agent;
        node.prompt = "test".into();
        node.timeout_secs = 1;
    }
    let run = new_run(WorkflowSpec { name: "deadline".into(), max_concurrency: 2, nodes },
                      &base, SandboxPolicy::Off);
    let id = run.run_id.clone();
    let pending = std::sync::Arc::new(AtomicUsize::new(0));
    let calls = Mutex::new(Vec::new());
    let runner = |node: &WorkflowNode, _: &str| -> AgentFuture<'static> {
        let slow = node.id == "slow" && !calls.lock().unwrap().contains(&node.id);
        calls.lock().unwrap().push(node.id.clone());
        let token = pending.clone();
        let path = base.join(&node.id);
        Box::pin(async move {
            if slow {
                token.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
            fs::OpenOptions::new().create_new(true).write(true).open(path)?;
            Ok("once".into())
        })
    };
    let start = Instant::now();
    execute(&dir, run, &base, Permissions::default(), None, Some(&runner))?;
    assert!(start.elapsed() < Duration::from_millis(2500));
    assert_eq!(pending.load(Ordering::SeqCst), 1);
    assert_eq!(std::sync::Arc::strong_count(&pending), 1);
    let state = load_run(&dir, &id)?;
    assert_eq!(state.nodes["slow"].status, NodeStatus::Failed);
    assert!(state.nodes["slow"].output.contains("timed out"));
    assert!(base.join("done").exists());
    assert!(!base.join("slow").exists() && !base.join("after").exists());
    execute(&dir, state, &base, Permissions::default(), None, Some(&runner))?;
    let final_state = load_run(&dir, &id)?;
    assert!(final_state.nodes.values().all(|n| n.status == NodeStatus::Completed));
    assert_eq!(calls.into_inner().unwrap().len(), 4);
    assert!(base.join("slow").exists() && base.join("after").exists());
    fs::remove_dir_all(base)?;
    Ok(())
}

#[test]
fn accept45_cancel() -> Result<()> {
    let base = std::env::temp_dir().join(format!("wf45-cancel-{}-{}", std::process::id(), now_ms()));
    fs::create_dir(&base)?;
    let mut nodes = vec![shell_node("source",vec![],""),shell_node("next",vec!["source"],"")];
    for node in &mut nodes { node.kind=NodeKind::Agent; node.prompt="{{dep.source}}".into(); }
    let run = new_run(WorkflowSpec{name:"cancel".into(),max_concurrency:1,nodes},&base,SandboxPolicy::Off);
    let calls=Mutex::new(Vec::new());
    let state=execute(&base.join("runs"),run,&base,Permissions::default(),None,Some(&|node,_|{
        calls.lock().unwrap().push(node.id.clone()); Box::pin(async { Err("cancelled".into()) })
    }))?;
    assert_eq!(calls.into_inner().unwrap(),["source"]);
    assert_eq!(state.nodes["source"].status,NodeStatus::Failed);
    assert_ne!(state.nodes["next"].status,NodeStatus::Completed);
    fs::remove_dir_all(base)?;
    Ok(())
}
fn shell_node(id: &str, deps: Vec<&str>, command: &str) -> WorkflowNode {
    WorkflowNode {
        id: id.into(),
        kind: NodeKind::Shell,
        depends_on: deps.into_iter().map(ToOwned::to_owned).collect(),
        command: command.into(),
        prompt: String::new(),
        agent: String::new(),
        timeout_secs: DEFAULT_TIMEOUT_SECS,
        description: String::new(),
    }
}

#[test]
fn dag_rejects_cycles_and_resumes_skipping_completed_nodes() -> Result<()> {
    let cyclic = WorkflowSpec {
        name: "cycle".into(),
        max_concurrency: 4,
        nodes: vec![
            shell_node("a", vec!["b"], "echo a"),
            shell_node("b", vec!["a"], "echo b"),
        ],
    };
    assert!(topological_waves(&cyclic).is_err());

    let base = std::env::temp_dir().join(format!("lyon-wf-test-{}", now_ms()));
    let dir = base.join("runs");
    let work = base.join("work");
    fs::create_dir_all(&work)?;
    let marker = work.join("step1.count");
    let spec = WorkflowSpec {
        name: "build-and-test".into(),
        max_concurrency: 2,
        nodes: vec![
            shell_node("step1", vec![], &format!("printf x >> {}", marker.display())),
            shell_node("step2", vec!["step1"], "test -f ready.flag"),
        ],
    };
    let r1 = execute_or_resume(&dir, "run-1", spec.clone(), &work, SandboxPolicy::Off)?;
    assert_eq!(r1.nodes["step1"].status, NodeStatus::Completed);
    assert_eq!(r1.nodes["step2"].status, NodeStatus::Failed);
    assert_eq!(fs::read_to_string(&marker)?, "x");

    fs::write(work.join("ready.flag"), "ok")?;
    let r2 = execute_or_resume(&dir, "run-1", spec, &work, SandboxPolicy::Off)?;
    assert_eq!(r2.nodes["step1"].status, NodeStatus::Completed);
    assert_eq!(r2.nodes["step2"].status, NodeStatus::Completed);
    assert_eq!(fs::read_to_string(&marker)?, "x");

    let _ = fs::remove_dir_all(&base);
    Ok(())
}

#[cfg(unix)]
#[test]
fn workflow_timeout_includes_descendant_pipes() -> Result<()> {
    let mut cmd = tokio::process::Command::new("/bin/sh");
    cmd.args(["-c", "sleep 5 & exit 0"]);
    let (ok, text) = run_command_with_timeout(cmd, Duration::from_secs(1))?;
    assert!(!ok && text.contains("timed out"));
    Ok(())
}

#[test]
fn workflow_respects_read_only_sandbox() -> Result<()> {
    let base = std::env::temp_dir().join(format!("lyon-wf-ro-{}", now_ms()));
    let dir = base.join("runs");
    let work = base.join("work");
    fs::create_dir_all(&work)?;
    let spec = WorkflowSpec {
        name: "ro-check".into(),
        max_concurrency: 2,
        nodes: vec![shell_node("write_attempt", vec![], "touch blocked.txt")],
    };
    assert!(execute_or_resume(&dir, "ro-1", spec, &work, SandboxPolicy::ReadOnly).is_err());
    assert!(!work.join("blocked.txt").exists());
    let _ = fs::remove_dir_all(&base);
    Ok(())
}

#[test]
fn workflow_utf8_dep_truncation_and_save_error_reporting() -> Result<()> {
    let chinese = "中".repeat(2000);
    let pref = utf8_prefix(&chinese, 4096);
    assert!(pref.len() <= 4096);
    assert!(std::str::from_utf8(pref.as_bytes()).is_ok());

    let base = std::env::temp_dir().join(format!("lyon-wf-edge-{}", now_ms()));
    let dir = base.join("runs");
    let work = base.join("work");
    fs::create_dir_all(&work)?;
    let spec = WorkflowSpec {
        name: "utf8-dep".into(),
        max_concurrency: 2,
        nodes: vec![
            shell_node("up", vec![], r#"python3 -c 'print("中"*2000)'"#),
            shell_node("down", vec!["up"], r#"test -n "$LYON_WF_DEP_UP""#),
        ],
    };
    let r = execute_or_resume(&dir, "utf8-1", spec, &work, SandboxPolicy::Off)?;
    assert_eq!(r.nodes["up"].status, NodeStatus::Completed);
    assert_eq!(r.nodes["down"].status, NodeStatus::Completed);

    let bad_dir = base.join("not-a-dir");
    fs::write(&bad_dir, "file")?;
    let spec2 = WorkflowSpec {
        name: "save-err".into(),
        max_concurrency: 1,
        nodes: vec![shell_node("n1", vec![], "echo ok")],
    };
    assert!(execute_or_resume(&bad_dir, "err-1", spec2, &work, SandboxPolicy::Off).is_err());
    let _ = fs::remove_dir_all(&base);
    Ok(())
}

#[tokio::test]
async fn workflow_capture_cut_is_propagated_to_the_decoder() -> Result<()> {
    let limit = MAX_NODE_OUTPUT_BYTES + 1024;
    let mut bytes = vec![b'a'; limit - 1];
    bytes.extend_from_slice("中".as_bytes());
    bytes.extend_from_slice(b"tail");
    // `&[u8]` reads in 4096-byte chunks, so this spans many drain iterations.
    let (captured, cut) = drain_bounded(&bytes[..]).await?;
    assert!(cut);
    assert_eq!(captured.len(), limit);
    let decoded = crate::tools::decode_shell_bytes_cut(&captured, cut);
    assert_eq!(decoded, "a".repeat(limit - 1));
    assert!(!decoded.contains('\u{FFFD}'));

    let whole = "中".repeat(2000);
    let (captured, cut) = drain_bounded(whole.as_bytes()).await?;
    assert!(!cut);
    assert_eq!(crate::tools::decode_shell_bytes_cut(&captured, cut), whole);
    Ok(())
}

#[test]
fn hybrid_dag_supports_agent_approval_and_timeout() -> Result<()> {
    let base = std::env::temp_dir().join(format!("lyon-wf-hybrid-{}", now_ms()));
    let dir = base.join("runs");
    let work = base.join("work");
    fs::create_dir_all(&work)?;

    let spec = WorkflowSpec {
        name: "hybrid-pipeline".into(),
        max_concurrency: 2,
        nodes: vec![
            shell_node("gather", vec![], "echo hello-dag"),
            WorkflowNode {
                id: "review".into(),
                kind: NodeKind::Agent,
                depends_on: vec!["gather".into()],
                command: String::new(),
                prompt: "Review output: {{dep.gather}}".into(),
                agent: "reviewer".into(),
                timeout_secs: 30,
                description: "agent review".into(),
            },
            WorkflowNode {
                id: "gate".into(),
                kind: NodeKind::Approval,
                depends_on: vec!["review".into()],
                command: String::new(),
                prompt: String::new(),
                agent: String::new(),
                timeout_secs: 30,
                description: "approve deploy".into(),
            },
            shell_node("deploy", vec!["gate"], "echo deployed"),
        ],
    };

    let runner = |node: &WorkflowNode, prompt: &str| -> AgentFuture<'static> {
        assert_eq!(node.agent, "reviewer");
        assert_eq!(prompt, "Review output: hello-dag");
        Box::pin(async { Ok("LGTM".into()) })
    };

    let policy = Permissions {
        sandbox: SandboxPolicy::Off,
        shell: Level::Allow,
        ..Permissions::default()
    };
    let r1 = execute(
        &dir,
        new_run(spec, &work, policy.sandbox),
        &work,
        policy,
        None,
        Some(&runner),
    )?;
    assert_eq!(r1.nodes["gather"].status, NodeStatus::Completed);
    assert_eq!(r1.nodes["review"].status, NodeStatus::Completed);
    assert_eq!(r1.nodes["review"].output, "LGTM");
    assert_eq!(r1.nodes["gate"].status, NodeStatus::AwaitingApproval);
    assert_eq!(r1.nodes["deploy"].status, NodeStatus::Pending);

    // Approve gate and resume
    let r2 = execute(
        &dir,
        load_run(&dir, &r1.run_id)?,
        &work,
        policy,
        Some(("gate", None)),
        Some(&runner),
    )?;
    assert_eq!(r2.nodes["deploy"].status, NodeStatus::Completed);
    assert_eq!(r2.nodes["deploy"].output, "deployed");

    // Timeout test
    let mut slow = shell_node("slow", vec![], "sleep 5");
    slow.timeout_secs = 1;
    let t_spec = WorkflowSpec {
        name: "timeout-check".into(),
        max_concurrency: 1,
        nodes: vec![slow],
    };
    let rt = execute_or_resume(&dir, "to-1", t_spec, &work, SandboxPolicy::Off)?;
    assert_eq!(rt.nodes["slow"].status, NodeStatus::Failed);
    assert!(rt.nodes["slow"].output.contains("timed out"));

    let _ = fs::remove_dir_all(&base);
    Ok(())
}

#[test]
fn workflow_refuses_cross_workspace_and_drains_large_output() -> Result<()> {
    let base = std::env::temp_dir().join(format!("lyon-wf-p0-{}", now_ms()));
    let dir = base.join("runs");
    let ws_a = base.join("ws_a");
    let ws_b = base.join("ws_b");
    fs::create_dir_all(&ws_a)?;
    fs::create_dir_all(&ws_b)?;

    // 1. Cross-workspace resume & approve must be refused
    let spec = WorkflowSpec {
        name: "ws-bound".into(),
        max_concurrency: 1,
        nodes: vec![WorkflowNode {
            id: "gate".into(),
            kind: NodeKind::Approval,
            depends_on: vec![],
            command: String::new(),
            prompt: String::new(),
            agent: String::new(),
            timeout_secs: 10,
            description: "gate".into(),
        }],
    };
    let r1 = execute_or_resume(&dir, "ws-1", spec.clone(), &ws_a, SandboxPolicy::Off)?;
    assert_eq!(r1.nodes["gate"].status, NodeStatus::AwaitingApproval);
    assert!(execute(&dir, r1, &ws_b, Permissions::default(), Some(("gate", None)), None).is_err());
    assert!(execute_or_resume(&dir, "ws-1", spec, &ws_b, SandboxPolicy::Off).is_err());

    // 2. Large output (>150 KiB, well above 64 KiB OS pipe buffer) must NOT deadlock
    let big_spec = WorkflowSpec {
        name: "big-out".into(),
        max_concurrency: 1,
        nodes: vec![shell_node("flood", vec![], r#"python3 -c 'print("A"*160000)'"#)],
    };
    let mut big_node = big_spec.nodes[0].clone();
    big_node.timeout_secs = 5;
    let r2 = execute_or_resume(
        &dir,
        "big-1",
        WorkflowSpec {
            name: "big-out".into(),
            max_concurrency: 1,
            nodes: vec![big_node],
        },
        &ws_a,
        SandboxPolicy::Off,
    )?;
    assert_eq!(r2.nodes["flood"].status, NodeStatus::Completed);
    assert!(r2.nodes["flood"].output.ends_with("...[truncated]"));

    let _ = fs::remove_dir_all(&base);
    Ok(())
}

#[test]
fn tri47_panicking_agent_runner_blocks_downstream_approval() {
    let base = std::env::temp_dir().join(format!("lyon-wf-tri47-{}", now_ms()));
    let dir = base.join("runs");
    let work = base.join("work");
    fs::create_dir_all(&work).unwrap();

    let spec = WorkflowSpec {
        name: "tri47-panic".into(),
        max_concurrency: 1,
        nodes: vec![
            WorkflowNode {
                id: "a".into(),
                kind: NodeKind::Agent,
                depends_on: vec![],
                command: String::new(),
                prompt: "do work".into(),
                agent: "worker".into(),
                timeout_secs: 30,
                description: "agent A".into(),
            },
            WorkflowNode {
                id: "b".into(),
                kind: NodeKind::Approval,
                depends_on: vec!["a".into()],
                command: String::new(),
                prompt: String::new(),
                agent: String::new(),
                timeout_secs: 30,
                description: "approve B".into(),
            },
        ],
    };
    let runner = |_: &WorkflowNode, _: &str| -> AgentFuture<'static> {
        panic!("boom")
    };
    let policy = Permissions {
        sandbox: SandboxPolicy::Off,
        shell: Level::Allow,
        ..Permissions::default()
    };

    let initial = new_run(spec, &work, policy.sandbox);
    let run_id = initial.run_id.clone();
    save_run(&dir, &initial).unwrap();
    let err = execute(
        &dir,
        initial,
        &work,
        policy,
        None,
        Some(&runner),
    )
    .expect_err("panicking runner must abort execution");
    assert!(err.to_string().contains("panicked"), "{err}");

    let persisted = load_run(&dir, &run_id).unwrap();
    assert_eq!(persisted.nodes["a"].status, NodeStatus::Pending);
    assert_eq!(persisted.nodes["b"].status, NodeStatus::Pending);

    let _ = fs::remove_dir_all(&base);
}
