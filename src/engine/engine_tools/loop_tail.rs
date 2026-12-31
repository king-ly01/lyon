// Part loop_tail of `engine_tools.rs`, textually included via `include!` so every item keeps its
// module, paths and visibility. Edit here; do not declare this file as a module.

{
        let read_preapproved = levels.read == Level::Allow
            || session.is_some_and(|s| {
                self.inner
                    .grants
                    .lock()
                    .unwrap()
                    .contains(&(s.to_owned(), "read".to_owned()))
            });
        let web_preapproved = levels.web == Level::Allow
            || session.is_some_and(|s| {
                self.inner
                    .grants
                    .lock()
                    .unwrap()
                    .contains(&(s.to_owned(), "web".to_owned()))
            });
        let write_preapproved = levels.write == Level::Allow
            || session.is_some_and(|s| {
                self.inner
                    .grants
                    .lock()
                    .unwrap()
                    .contains(&(s.to_owned(), "write".to_owned()))
            });
        let text_only = !pending.iter().any(|(_, name, args)| {
            name == "view_image" || name == "read_file" && Call::parse(args).text("path").is_some_and(crate::context::image_path)
        });
        let is_parallel_read = |name: &str| -> bool {
            self.hooks.is_empty() && (text_only || !matches!(name, "read_file" | "view_image"))
                && (matches!(name, "read_tasks" | "recall_memory")
                    || (READ_TOOLS.contains(&name) && read_preapproved)
                    || (matches!(name, "web_fetch" | "web_search") && web_preapproved))
        };
        // The key is normalized, so `./a.rs` and `a.rs` never land in the same wave.
        let parallel_write_path = |name: &str, args: &str| -> Option<String> {
            if !self.hooks.is_empty()
                || !write_preapproved
                || !matches!(name, "office_create" | "write_file" | "edit_file")
            {
                return None;
            }
            Call::parse(args)
                .text("path")
                .and_then(write_path_key)
        };
        // Read per batch: a checkpoint replaces the revision.
        let writer = turn.as_ref().map(|(id, write)| (*id, &write.revision));
        let shell_evidence = std::sync::Mutex::new(HashMap::new());
        let verify_shell = check.is_some();
        // A fallback may use a different credential from the original route.
        let mut tool_secrets = crate::model::wire::Secrets::new(key);
        for extra in [model.key.as_deref(), self.inner.model.key.as_deref()].into_iter().flatten() {
            tool_secrets.add(extra);
        }
        let execute = async |(id, name, args): (String, String, String),
                             registry: Option<&Mutex<crate::mcp::Registry>>,
                             history: &[Value],
                             slot: &mut Value|
               -> Result<BatchResult> {
            let mut call = Call::parse(&args);
            if name == "read_file" && !self.isolated_workspace && let Some(budget) = &self.budget {
                let mut spend = budget.1.lock().unwrap();
                if !spend.read_paths.insert(canonical_json_str(&args)) {
                    self.notice("Repeated file read · 相同路径和范围已读取");
                }
            }
            if (name == "delegate" && call.args["writable"] == true)
                || (name != "delegate" && !READ_TOOLS.contains(&name.as_str())) {
                reports.lock().await.clear();
                if let Some(budget) = &self.budget { budget.1.lock().unwrap().read_paths.clear(); }
            }
            let title = tool_title(&name, &call, key);
            self.update_agent_tool(&id, Some(&crate::progress::redact_shapes(&title)));
            let position = positions.get(id.as_str()).copied();
            progress
                .send(Event::ToolStart {
                    call_id: Some(id.clone()),
                    name: name.clone(),
                    title: title.clone(),
                })
                .await?;
            // Poll sibling reads before a cached result can finish the entire call inline.
            if positions.len() > 1 && is_parallel_read(&name) {
                tokio::task::yield_now().await;
            }
            // Shell and MCP run serially: an earlier call in this batch may just have timed out.
            let operation = retry_key(&name, &call);
            let request = shell_request(&name, &call);
            let escalated = matches!(request, Ok(Some(_)));
            let eligible = ask && parent.is_none() && !detached && !self.isolated_workspace && !plan
                && matches!(name.as_str(), "shell" | "background_run")
                && levels.effective_sandbox() == crate::sandbox::SandboxPolicy::WorkspaceWrite;
            let shell_call = matches!(name.as_str(), "shell" | "background_run");
            let isolation = levels.effective_sandbox();
            let unavailable = shell_call && isolation.backend() == "unavailable";
            let once = eligible && session.is_some_and(|id| {
                self.inner.prompt_next_shell.lock().unwrap().contains(id)
            });
            let session_unsandboxed = eligible && session.is_some_and(|id| self.inner.unsandboxed_sessions.lock().unwrap().contains(id));
            let global_unsandboxed = eligible && unavailable && levels.mode != Mode::Plan && levels.shell != Level::Deny && crate::permissions::global_auto();
            let interactive_unavailable = eligible && unavailable && self.approvals.is_some() && levels.mode != Mode::Plan && levels.shell != Level::Deny;
            let preflight = shell_call.then_some({
                if eligible && (escalated || once || session_unsandboxed || global_unsandboxed || interactive_unavailable) { crate::sandbox::SandboxPolicy::Off } else { isolation }
            }).and_then(|p| p.preflight());
            let audit_id = (shell_call || name == "manage_task").then(next_attempt);
            let execution_event = |stage: String, outcome: String, source: Option<String>| {
                json!({"time_ms":crate::log::now_ms(),"attempt":audit_id,"session":session.map(short_prefix_hash),
                    "call":short_prefix_hash(&id),"operation":short_prefix_hash(&args),
                    "tool":if name.starts_with("mcp__") {"mcp"} else {&name},
                    "stage":stage,"outcome":outcome,"source":source,"requested_escalation":escalated,
                    "policy":isolation.label(),"unsandboxed_once":source.as_deref() == Some("review_unsandboxed_once"),
                    "unsandboxed_session":matches!(source.as_deref(), Some("review_unsandboxed_session" | "session_unsandboxed" | "global_auto_unsandboxed")),
                    "network":isolation.effective_network()})
            };
            let audit = |stage: &str, outcome: &str, source: Option<&str>| {
                let event = execution_event(stage.to_owned(), outcome.to_owned(), source.map(str::to_owned));
                crate::log::info("execution", event.clone());
                let store = self.inner.store.clone();
                async move {
                    if audit_id.is_some() {
                        store.audit_async(event.clone()).await.map_err(|_| "execution audit unavailable".to_owned())?;
                    }
                    Ok::<(), String>(())
                }
            };
            let refusal = if let Err(error) = request {
                Some(error)
            } else if escalated && !eligible {
                Some(EscalationRefusal::before_review(
                    plan,
                    parent.is_some() || self.isolated_workspace,
                    detached,
                    ask,
                    !shell_call || levels.effective_sandbox() != crate::sandbox::SandboxPolicy::WorkspaceWrite,
                )
                .message())
            } else if let Some(reason) = preflight {
                shell_blocked.store(true, Ordering::Relaxed);
                let message = format!("tool error ({name}): {reason}");
                audit("preflight", "backend_unavailable", None).await?;
                self.update_agent_tool(&id, None);
                *slot = json!({"role":"tool", "tool_call_id":id,"content":message,"lyon_failed":true});
                progress.send(Event::ToolEnd {call_id:Some(id), status:ToolStatus::Blocked,
                    name, summary:message, ok:false,elapsed:Duration::ZERO,preview:Vec::new()}).await?;
                return Ok(None);
            } else if operation.as_ref().is_some_and(|op| unknown_operations.lock().unwrap().contains(op)) {
                Some("[lyon guard] 上次执行结果未知，本轮已拦截重复操作。请先核对副作用，避免重复执行。")
            } else {
                position.and_then(|index| refusals[index].as_deref())
            };
            if let Some(refusal) = refusal {
                if shell_call { shell_blocked.store(true, Ordering::Relaxed); }
                audit("preflight", "blocked", None).await?;
                self.update_agent_tool(&id, None);
                *slot = json!({"role": "tool", "tool_call_id": id, "content": refusal, "lyon_failed":true});
                progress
                    .send(Event::ToolEnd {
                        call_id: Some(id),
                        status: ToolStatus::Blocked,
                        name,
                        summary: format!("{title} · {refusal}"),
                        ok: false,
                        elapsed: Duration::ZERO,
                        preview: Vec::new(),
                    })
                    .await?;
                return Ok(None);
            }
            if audit_id.is_some() {
                audit("preflight", "passed", None).await?;
            }
            let mut awaiting_review = PendingAudit(audit_id.map(|_| || {
                let _ = self.inner.store.audit(&execution_event("result".into(), "interrupted".into(), Some("before_authorization".into())));
            }));
            // A pre_tool hook that fails skips the tool before any approval is asked for;
            // post_tool hooks only see tools that actually ran, and their verdict is
            // advisory.
            let blocked = self.hooks.run(HookEvent::PreTool, &name, &args, key).await;
            let screenshot = name == "browser" && call.text("action") == Some("screenshot");
            let sandbox_choice = if eligible {
                if escalated || unavailable {
                    SandboxChoice::Required { allow_session: unavailable }
                } else {
                    SandboxChoice::Optional
                }
            } else {
                SandboxChoice::None
            };
            let approval_started = Instant::now();
            let mut approval = if blocked.is_some() {
                Ok(Permit::Denied)
            } else {
                let identity = if name.starts_with("mcp__") && let Some(registry) = registry {
                    registry.lock().await.tool_identity(&name)
                } else { None };
                self.authorize_call(session.unwrap_or_default(), &name, &args, identity.as_deref(), sandbox_choice, audit_id).await
            };
            // Only a reviewer decision (or a matching session grant) settles the child's
            // write capability; a parent-level `Allow`, rule or auto-approval never consulted
            // anyone about a stricter per-call `permissions.write: "ask"`.
            if matches!(approval, Ok(Permit::Normal("review_once" | "review_session" | "session_grant")))
                && matches!(name.as_str(), "delegate" | "orchestrate")
                && delegation::requests_write(&args)
            {
                self.carry_delegation_approval(&name, &args);
            }
            let mut refused_path: Option<String> = None;
            if name == "manage_task"
                && call.text("action") == Some("verify")
                && matches!(approval, Ok(Permit::Normal(_)))
                && let Err((path, permit)) = delegation::authorize_paths(
                    self,
                    session.unwrap_or_default(),
                    &delegation::verify_paths(&call),
                )
                .await
            {
                refused_path = Some(delegation::refusal_reason(&path, &permit));
                approval = permit;
            }
            if screenshot && matches!(approval, Ok(Permit::Normal(_))) {
                approval = if write {
                    self.authorize_call(session.unwrap_or_default(), "screenshot", &args, None, SandboxChoice::None, None).await
                } else { Ok(Permit::Denied) };
            }
            {
                let wait_ms = approval_started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
                self.diag_update(session.unwrap_or("local"), |diag| {
                    diag.approval_wait_ms = diag.approval_wait_ms.saturating_add(wait_ms);
                });
            }
            let unsandboxed = matches!(approval, Ok(Permit::UnsandboxedOnce | Permit::UnsandboxedSession(_)));
            let allowed = unsandboxed || (!escalated && matches!(approval, Ok(Permit::Normal(_))));
            if shell_call && !allowed { shell_blocked.store(true, Ordering::Relaxed); }
            let source = match &approval {
                Ok(Permit::Normal(source) | Permit::UnsandboxedSession(source)) => Some(*source),
                Ok(Permit::UnsandboxedOnce) => Some("review_unsandboxed_once"),
                _ => None,
            };
            let decision = match &approval {
                _ if blocked.is_some() => "hook_blocked",
                Ok(Permit::NoReviewer) => "reviewer_unavailable",
                Ok(Permit::PolicyDenied) => "policy_denied",
                Ok(Permit::Denied) => "user_denied",
                Ok(Permit::UnsandboxedOnce) => "approved_once_outside_file_sandbox",
                Ok(Permit::UnsandboxedSession(_)) => "approved_session_outside_file_sandbox",
                Ok(Permit::Normal(_)) => "allowed",
                Err(e) if e.is::<crate::permissions::autosafe::DangerHit>() => "policy_denied",
                Err(_) => "approval_error",
            };
            audit("authorization", decision, source).await?;
            awaiting_review.0 = None;
            drop(awaiting_review);
            let denial = approval.err().map_or_else(|| match decision {
                "reviewer_unavailable" => "tool permission requires an interactive reviewer; not executed",
                "policy_denied" => "tool permission denied by policy; not executed",
                _ => "tool permission denied by user",
            }.to_string(), |e| {
                if let Some(hit) = e.downcast_ref::<crate::permissions::autosafe::DangerHit>() {
                    return format!("{hit}; not executed");
                }
                let message = format!("permission denied: {}", shield(&one_line(&e.to_string()), key));
                self.notice(&format!("✗ {message}"));
                "permission denied: unable to verify or save approval; tool not executed".to_owned()
            });
            let denial = refused_path.map_or(denial, |reason| format!("{reason}; not executed"));
            // An escalated request that authorization did not grant names why (plan
            // mode, no reviewer, the user's denial), never a generic permission error.
            let denial = if escalated && !allowed {
                EscalationRefusal::after_review(decision, levels.mode == Mode::Plan).message().to_owned()
            } else {
                denial
            };
            let mut pending = PendingAudit((allowed && audit_id.is_some()).then_some(|| {
                let _ = self.inner.store.audit(&execution_event("result".into(), "interrupted".into(), source.map(str::to_owned)));
            }));
            let started = Instant::now();
            let wal = if allowed
                && let Some((session, revision)) = writer
                && (WRITE_TOOLS.contains(&name.as_str())
                    || screenshot
                    || matches!(
                        name.as_str(),
                        "shell"
                            | "remember"
                            | "background_run"
                            | "manage_task"
                            | "update_tasks"
                            | "load_mcp_tools"
                    )
                    || name.starts_with("mcp__")
                    || (name == "delegate" && call.args["writable"] == true))
            {
                Some((
                    revision,
                    self.inner
                        .store
                        .start_tool(revision, session, &id, &name, args.len())
                        .await?,
                ))
            } else {
                None
            };
            let mut images = Vec::new();
            let mut mcp_is_error = false;
            // Structural per-task outcomes of a delegate/orchestrate call, for failure tracking.
            let mut batch_tasks: Option<Vec<delegation::TaskOutcome>> = None;
            let result = if !allowed {
                Ok(denial.clone())
            } else if name == "ask_question" {
                self.ask_user(&args).await
            } else if name.starts_with("mcp__") {
                let locked = registry.ok_or("MCP unavailable")?.lock().await;
                let registry = crate::mcp::Registry::clone(&*locked);
                drop(locked);
                registry
                    .call_with_images(&name, &args)
                    .await
                    .map(|result| {
                        mcp_is_error = result.is_error;
                        for image in result.images {
                            if !key.is_some_and(|k| !k.is_empty() && image.data.contains(k)) {
                                images.push(json!({"type":"image_url","image_url":{"url":format!("data:{};base64,{}",image.mime,image.data)}}));
                            }
                        }
                        result.text
                    })
            } else if name == "orchestrate" {
                self.orchestrate(&args, progress, track, tool_limit, write && !plan).await.map(|batch| {
                    batch_tasks = Some(batch.tasks);
                    batch.text
                })
            } else if name == "delegate" {
                let mut settled = Vec::new();
                let run = self.delegate(&args, progress, track, tool_limit, write && !plan, &mut *reports.lock().await, &mut settled).await;
                batch_tasks = (!settled.is_empty()).then_some(settled);
                run.map(|batch| batch.text)
            } else if name == "read_tasks" {
                if call.args != json!({}) {
                    Err("read_tasks takes no arguments".into())
                } else if let Some(tasks) = latest_tasks(history) {
                    Ok(tasks.to_string())
                } else {
                    self.inner
                        .store
                        .load(session.unwrap_or_default())
                        .await
                        .map(|saved| latest_tasks(&saved).unwrap_or(json!([])).to_string())
                }
            } else if matches!(name.as_str(), "read_file" | "view_image")
                && let Some(workspace) = tools.as_ref()
            {
                let root = workspace.clone();
                let request = call.args.clone();
                let tool = name.clone();
                match tokio::task::spawn_blocking(move || root.media_call(&tool, &request))
                    .await?
                {
                    Ok(Some((mut summary, attachments))) => {
                        for url in attachments {
                            if !key.is_some_and(|k| !k.is_empty() && url.contains(k)) {
                                images
                                    .push(json!({"type":"image_url","image_url":{"url":url}}));
                                summary.push_str(" attached for visual inspection.");
                            }
                        }
                        Ok(summary)
                    }
                    Ok(None) => {
                        self.call_tool(
                            &name,
                            &args,
                            tools.as_ref(),
                            session.unwrap_or_default(),
                            &mut call.changes,
                        )
                        .await
                    }
                    Err(error) => Err(error),
                }
            } else if name == "load_mcp_tools" {
                let srv = serde_json::from_str::<Value>(&args)
                    .ok()
                    .and_then(|v| v["server"].as_str().map(str::trim).map(str::to_owned))
                    .unwrap_or_default();
                let lazy_arc = if registry.is_none() && mcp_lazy_available {
                    Some(self.inner.mcp.get_for_workspace(mcp_workspace.as_deref()).await)
                } else {
                    None
                };
                let mcp_ref = registry.or(lazy_arc.as_deref());
                if srv.is_empty() {
                    Err("load_mcp_tools requires a non-empty `server` name".into())
                } else if let Some(mcp) = mcp_ref {
                    let locked = mcp.lock().await;
                    let new_defs = locked.definitions_for_server(&srv);
                    if new_defs.is_empty() {
                        Err(format!(
                            "unknown MCP server `{srv}`; available: {}",
                            locked.server_summary()
                        )
                        .into())
                    } else {
                        let mut names = Vec::new();
                        let mut pending = pending_mcp_defs.lock().unwrap();
                        for d in new_defs {
                            if let Some(tname) = d["function"]["name"].as_str() {
                                names.push(tname.to_owned());
                                pending.push(d);
                            }
                        }
                        Ok(format!(
                            "Loaded {} tools from MCP server `{srv}`: {}. You can now call them directly.",
                            names.len(),
                            names.join(", ")
                        ))
                    }
                } else {
                    Err("MCP registry is not available".into())
                }
            } else {
                let one_call = if unsandboxed {
                    tools.as_ref().map(|t| t.clone().with_sandbox(crate::sandbox::SandboxPolicy::Off))
                } else { None };
                let mut execution_args = args.clone();
                if matches!(name.as_str(), "shell" | "background_run") && call.args.get("sandbox_permissions").is_some() {
                    let mut data = call.args.clone();
                    if let Some(object) = data.as_object_mut() {
                        object.remove("sandbox_permissions");
                        object.remove("justification");
                    }
                    execution_args = data.to_string();
                }
                self.call_tool(&name, &execution_args, one_call.as_ref().or(tools.as_ref()), session.unwrap_or_default(), &mut call.changes)
                    .await
            };
            // Whatever a tool echoes of the model key is redacted before it reaches the
            // next model request, the preview and the store.
            let result = result.map(|output| crate::progress::redact_known(&output, &tool_secrets))
                .map_err(|error| -> Box<dyn std::error::Error + Send + Sync> {
                    let text = error.to_string();
                    let clean = crate::progress::redact_known(&text, &tool_secrets);
                    if clean == text { error } else { clean.into() }
                });
            let (summary, ok, preview) = match (&blocked, &result) {
                (Some(reason), _) => (
                    format!("{title} · blocked by pre_tool hook: {reason}"),
                    false,
                    Vec::new(),
                ),
                (None, Ok(output)) if allowed => tool_summary(mcp_is_error, &name, &call, output, key),
                (None, Ok(_)) => (
                    format!("{title} · {denial}"),
                    false,
                    Vec::new(),
                ),
                (None, Err(error)) => {
                    let model = &self.inner.model;
                    crate::log::tool_failure(
                        model.profile.as_deref().unwrap_or("direct"),
                        &model.name,
                        &name,
                        crate::log::error_kind(&error.to_string()),
                    );
                    (
                    format!(
                        "{title} · error: {}",
                        shield(&one_line(&error.to_string()), key)
                    ),
                    false,
                    Vec::new(),
                    )
                }
            };
            // A delegation is only as good as its children: one failed or unverified-failed
            // task makes the call fail, whatever the per-tool summary could tell.
            let (summary, ok) = match &batch_tasks {
                Some(tasks) if ok => {
                    let failed = tasks.iter().filter(|task| !task.ok).count();
                    if failed == 0 { (summary, ok) } else {
                        (format!("{summary} · {failed} failed"), false)
                    }
                }
                _ => (summary, ok),
            };
            let status = tool_status(&name, allowed, &result, ok);
            pending.0 = None;
            drop(pending);
            let ok = status == ToolStatus::Succeeded;
            let summary = if allowed && !ok && sandbox_choice == SandboxChoice::Optional && !unsandboxed
                && let Ok(output) = &result
                && ["Permission denied", "Operation not permitted", "no new privileges", "Read-only file system"]
                    .iter().any(|reason| output.contains(reason))
            {
                format!("{summary} · 可能受沙箱限制，核对副作用后用 /permissions once 审核下一条命令")
            } else {
                summary
            };
            // Progress scoring runs for every turn of the host, not only under
            // the elastic ceiling: an explicit budget still needs the idle-loop
            // stop, and a named test's verdict is evidence whether it passed or failed.
            let observation = if ok && call.changes.as_ref().is_some_and(|c| c.deltas.is_empty()) {
                Observation::Edit(Vec::new())
            } else if scoring && allowed && matches!(name.as_str(), "shell" | "background_run")
                && let Some(command) = call.args["command"].as_str()
                && shell_is_test(command)
            {
                match &result {
                    // A run that collected no tests is not a verdict: only a real
                    // pass/fail outcome earns named-test credit.
                    Ok(output) => verification::test_outcome(command, output)
                        .map(|passed| Observation::ShellTest(command.trim().to_owned(), passed))
                        .unwrap_or(Observation::Other),
                    Err(_) => Observation::ShellTest(command.trim().to_owned(), false),
                }
            } else if scoring && ok && let Ok(output) = &result {
                Observation::success(&name, &call, output, &aliases)
            } else { Observation::Other };
            let succeeded = result.is_ok();
            let blocked_by_hook = blocked.is_some();
            if shell_call && blocked_by_hook { shell_blocked.store(true, Ordering::Relaxed); }
            // The read ledger: a file read a third time unchanged earns a nudge; writes
            // mark the path so it is reported as modified and never nudged again.
            let mut reread_note = String::new();
            let read_paths = tool_read_paths(&name, &args);
            if allowed && blocked.is_none() && succeeded {
                let mut ledger = ledger.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if WRITE_TOOLS.contains(&name.as_str()) {
                    for path in patch_paths(&name, &call) {
                        ledger.record_write(&path);
                    }
                }
                let root = self.tools.as_ref().map(|t| t.root_path());
                for path in read_paths {
                    if let Some(note) =
                        ledger.record_read(&path, root, used_before + position.unwrap_or_default() + 1)
                    {
                        reread_note = note;
                    }
                }
            }
            let mut result = match blocked {
                Some(reason) => format!("pre_tool hook blocked {name}: {reason}"),
                None => result.unwrap_or_else(|error| {
                    format!(
                        "tool error ({name}): {}",
                        crate::progress::redact(&error.to_string(), key)
                    )
                }),
            };
            if !ok && (result.contains("path must be relative and cannot traverse parents")
                || result.contains("outside workspace") || result.contains("未知工作区别名")) {
                result.push_str("\nhint: path is outside workspace; do not retry via shell, ask user to run /add-dir <dir>");
            }
            // Fingerprint the tool result, not the changing read-count notice or spill handle.
            let fingerprint = if ok { stall_print(&name, &canonical_json_str(&args), &result) } else { None };
            if succeeded && !reread_note.is_empty() {
                result.push_str(&reread_note);
            }
            let summary = if status == ToolStatus::Unknown {
                if let Some(operation) = operation {
                    unknown_operations.lock().unwrap().insert(operation);
                }
                let warning = "结果未知，请先核对副作用，避免重复执行";
                result.push_str(&format!("。{warning}。"));
                format!("{warning} · {summary}")
            } else {
                summary
            };
            // Record before any await: a hook or blocked display can be cancelled.
            let bytes = result.len();
            let content = if let Some(session) = session && matches!(name.as_str(), "shell" | "read_file" | "grep_search") {
                // The summary may spill up to 4 MiB to disk and fsync it (FS-P1-037).
                let summary = {
                    let (store, tool, text) = (self.inner.store.clone(), name.clone(), result.clone());
                    let session = session.to_owned();
                    tokio::task::spawn_blocking(move || summarize_result(&store, &session, &tool, &text))
                        .await
                        .unwrap_or_else(|_| tool_content(&name, result.clone()))
                };
                if name == "shell" && verify_shell && summary != result {
                    shell_evidence.lock().unwrap().insert(id.clone(), result);
                }
                summary
            } else { tool_content(&name, result) };
            *slot = json!({"role": "tool", "tool_call_id": id, "content": content});
            if !ok { slot["lyon_failed"] = json!(true); }
            if let Some((revision, row)) = wal {
                self.inner
                    .store
                    .finish_tool(revision, row, status, bytes)
                    .await?;
            }
            // Past this point the result and its WAL row are recorded: a cancelled
            // audit, progress event or hook can no longer leave a completed side
            // effect looking incomplete (FS-P1-037).
            if audit("result", status.as_str(), source).await.is_err() {
                self.notice("执行结果审计写入失败，请核对实际结果，勿重复执行");
            }
            if ok && name == "update_tasks" {
                progress.send(task_event(&call.args["tasks"], key)).await?;
            }
            if !ok && !self.hooks.is_empty() {
                let category = if blocked_by_hook {
                    "pre_tool"
                } else if !allowed {
                    "permission"
                } else {
                    "execution"
                };
                let payload = json!({"category":category, "bytes":bytes});
                self.hooks.run(HookEvent::ToolError, &name, &payload.to_string(), key).await;
            }
            if allowed {
                self.hooks.run(HookEvent::PostTool, &name, &args, key).await;
                if succeeded
                    && let Some(track) = track
                    && matches!(
                        name.as_str(),
                        "read_file"
                            | "view_image"
                            | "office_create"
                            | "write_file"
                            | "edit_file"
                    )
                    && let Some(path) = call.text("path")
                {
                    self.touch(track, path).await;
                }
            }
            self.update_agent_tool(&id, None);
            {
                let elapsed_ms = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
                let tool_name = name.clone();
                self.diag_update(session.unwrap_or("local"), |diag| {
                    diag.record_tool(&tool_name, elapsed_ms, ok);
                });
            }
            progress
                .send(Event::ToolEnd {
                    call_id: Some(id),
                    status,
                    name,
                    summary,
                    ok,
                    elapsed: started.elapsed(),
                    preview,
                })
                .await?;
            let deltas = call.changes.map(|c| c.deltas).unwrap_or_default();
            Ok(Some((ok, images, observation, fingerprint, deltas, batch_tasks)))
        };
        let batch_signatures: Vec<(String, String)> = pending
            .iter()
            .map(|(_, name, args)| (name.clone(), canonical_json_str(args)))
            .collect();
        let mut batch_ok = Vec::with_capacity(batch_signatures.len());
        let mut batch_outcomes: Vec<Option<Vec<delegation::TaskOutcome>>> = Vec::with_capacity(batch_signatures.len());
        let mut batch_images = Vec::with_capacity(batch_signatures.len());
        let mut batch_refused = Vec::with_capacity(batch_signatures.len());
        let mut batch_print = Vec::with_capacity(batch_signatures.len());
        // A vision model describes images in text instead; only then are they not retained.
        let retain_inspected = self.vision.is_none();
        let mut observations = Vec::new();
        let mut batch_deltas = Vec::new();
        let mut record = |result: BatchResult| {
            let (name, args) = &batch_signatures[batch_images.len()];
            batch_refused.push(result.is_none());
            ran_tool |= result.is_some();
            let (ok, imgs, observation, fingerprint, deltas, tasks) = result.unwrap_or_default();
            batch_outcomes.push(tasks);
            batch_deltas.push(deltas);
            batch_print.push(fingerprint);
            observations.push(observation);
            batch_ok.push(ok);
            if ok
                && retain_inspected
                && matches!(name.as_str(), "view_image" | "read_file")
                && let Some(path) = Call::parse(args).text("path")
            {
                for image in &imgs {
                    inspected.push(path, image.clone());
                }
            }
            batch_images.push(CallImages::append(&mut attachments, imgs));
        };
        let mut batch_skipped = vec![false; batch_signatures.len()];
        let mut skipped_tools = 0usize;
        let mut cp2_claimed: Option<Vec<SteeringItem>> = None;
        let cp2_can_continue = can_steer
            && (step + 1 < max_steps || steer_extensions < steering::STEER_CAPACITY);
        let mut pending_iter = pending.into_iter().peekable();
        while let Some(first) = pending_iter.next() {
            // CP2: Between tool waves, atomically claim steering FIRST; only skip remaining
            // unexecuted calls if a steering batch was actually claimed, so a concurrent
            // `/steer clear` can never leave tools skipped without delivering a steer.
            if cp2_can_continue {
                let claimed = self.steering.drain_steer();
                if !claimed.is_empty() {
                    cp2_claimed = Some(claimed);
                    for (id, name, args) in std::iter::once(first).chain(pending_iter.by_ref()) {
                    let idx = messages.len().saturating_sub(latest + 1);
                    messages.push(steering::skipped_tool_result(&id));
                    if let Some(slot) = batch_skipped.get_mut(idx) {
                        *slot = true;
                    }
                    skipped_tools += 1;
                    if !admitted_free.get(idx).copied().unwrap_or(true)
                        && refusals.get(idx).is_none_or(Option::is_none)
                    {
                        charged = charged.saturating_sub(1);
                        let was_read = is_read_only_tool(&name, &args);
                        if was_read {
                            read_calls = read_calls.saturating_sub(1);
                        }
                        if let Some(budget) = &self.budget {
                            let mut spend = budget.1.lock().unwrap();
                            spend.tools = spend.tools.saturating_sub(1);
                            if was_read {
                                spend.reads = spend.reads.saturating_sub(1);
                            }
                        }
                    }
                    progress
                        .send(Event::ToolEnd {
                            call_id: Some(id),
                            status: ToolStatus::Blocked,
                            name: name.clone(),
                            summary: format!("{name} · skipped (steered)"),
                            ok: false,
                            elapsed: Duration::ZERO,
                            preview: Vec::new(),
                        })
                        .await?;
                    record(None);
                    }
                    break;
                }
            }
            if is_parallel_read(&first.1)
                && pending_iter
                    .peek()
                    .is_some_and(|next| is_parallel_read(&next.1))
            {
                let mut wave = vec![first];
                while let Some(next) = pending_iter.peek() {
                    if !is_parallel_read(&next.1) {
                        break;
                    }
                    wave.push(pending_iter.next().unwrap());
                }
                let start = messages.len();
                messages.resize(start + wave.len(), Value::Null);
                let (history, slots) = messages.split_at_mut(start);
                let batches = futures_util::future::try_join_all(
                    wave.into_iter()
                        .zip(slots)
                        .map(|(call, slot)| execute(call, None, history, slot)),
                )
                .await?;
                for result in batches {
                    record(result);
                }
            } else if let Some(first_path) = parallel_write_path(&first.1, &first.2)
                && pending_iter.peek().is_some_and(|next| {
                    parallel_write_path(&next.1, &next.2)
                        .is_some_and(|p| p != first_path)
                })
            {
                let mut seen_paths = HashSet::from([first_path]);
                let mut wave = vec![first];
                while let Some(next) = pending_iter.peek() {
                    let Some(path) = parallel_write_path(&next.1, &next.2) else {
                        break;
                    };
                    if !seen_paths.insert(path) {
                        break;
                    }
                    wave.push(pending_iter.next().unwrap());
                }
                let start = messages.len();
                messages.resize(start + wave.len(), Value::Null);
                let (history, slots) = messages.split_at_mut(start);
                let batches = futures_util::future::try_join_all(
                    wave.into_iter()
                        .zip(slots)
                        .map(|(call, slot)| execute(call, None, history, slot)),
                )
                .await?;
                for result in batches {
                    record(result);
                }
            } else {
                messages.push(Value::Null);
                let (slot, history) = messages.split_last_mut().unwrap();
                record(execute(first, registry.as_deref(), history, slot).await?);
            }
        }
        // The batch's tool results follow its assistant message in order.
        let results_at = latest + 1;
        if let Some(gate) = &mut check {
            for (i, ((name, args), ok)) in batch_signatures.iter().zip(&batch_ok).enumerate() {
                if batch_skipped[i] {
                    continue;
                }
                let message = &messages[results_at + i];
                let original = shell_evidence.lock().unwrap().remove(message["tool_call_id"].as_str().unwrap_or_default());
                let output = original.as_deref().or_else(|| message["content"].as_str()).unwrap_or_default();
                let image = batch_images[i]
                    .verification_url(&attachments, name, args, *ok)
                    .and_then(verification::Picture::inspect);
                // Byte-identical edits neither prove implementation nor invalidate a prior check.
                if !matches!(&observations[i], Observation::Edit(v) if v.is_empty()) {
                    gate.observe(name, args, *ok, output, image.as_ref());
                    if *ok && !batch_deltas[i].is_empty() {
                        gate.record_files(&batch_deltas[i]);
                    }
                }
            }
        }
        if messages.len() == results_at + batch_signatures.len() {
            let root = self.tools.as_ref().map(Tools::root_path);
            annotate_edits(
                &mut messages[results_at..],
                &batch_signatures,
                &batch_ok,
                &mut edit_ledger,
                root,
            );
        }
        if !attachments.is_empty() && let Some(vision) = self.vision.as_deref() {
            let urls = attachments.drain(..).filter_map(|p| p["image_url"]["url"].as_str().map(str::to_owned)).collect::<Vec<_>>();
            let note = self.consult(vision, &request, "Tool images in call order", &urls, tx).await;
            if let Some(gate) = &mut check { gate.vision_note(&note); }
            messages.push(synthetic_prompt(&note));
        }
        let mut batch_wrote = false;
        for (index, (sig, ok)) in batch_signatures
            .iter()
            .zip(batch_ok.iter().copied())
            .enumerate()
        {
            if batch_skipped[index] {
                continue;
            }
            let content = &mut messages[results_at + index]["content"];
            let raw = content.as_str().unwrap_or_default();
            if let Some((_, write)) = &mut turn {
                match &batch_outcomes[index] {
                    Some(tasks) => write.failed_delegates.observe_tasks(tasks),
                    None if matches!(sig.0.as_str(), "delegate" | "orchestrate") => {
                        // The call refused before any child could report: every task in it
                        // stays unresolved under its own identity, so a focused retry clears it.
                        if !ok {
                            write.failed_delegates.observe_tasks(&delegation::refused_tasks(&sig.0, &sig.1));
                        }
                    }
                    None => {}
                }
            }
            let repeated = loop_steer.observe_failure_streak(&sig.0, &sig.1, ok, raw);
            if repeated {
                *content = json!(format!("{}\n[self-heal hint] Identical failure repeated twice; do not retry the same call—inspect full context or switch strategy.", content.as_str().unwrap_or_default()));
            }
            // Refusals, including same-batch retries, must not trip the repeat-abort.
            let steered_call = batch_refused[index];
            let edit = WRITE_TOOLS.contains(&sig.0.as_str()) || sig.0 == "shell"
                && Call::parse(&sig.1).text("command").is_some_and(shell_is_write);
            if ok && edit && !matches!(&observations[index], Observation::Edit(v) if v.is_empty()) {
                batch_wrote = true;
            }
            if refusals[index].is_some() && preset[index].is_none() {
                budget_blocked = true;
                write_blocked |= edit;
            } else if ok {
                write_blocked &= !edit;
                budget_blocked = write_blocked;
            }
            if ok && sig.0 == "update_tasks" {
                if let Ok(v) = serde_json::from_str::<Value>(&sig.1)
                    && let Some(arr) = v["tasks"].as_array()
                {
                    tasks_incomplete = arr.iter().any(|t| {
                        matches!(t["status"].as_str(), Some("pending" | "in_progress"))
                    });
                }
            } else if sig.0 == "shell" {
                if let Ok(args) = serde_json::from_str::<Value>(&sig.1)
                    && let Some(command) = args["command"].as_str()
                {
                    if ok && shell_is_write(command) {
                        wrote_code = true;
                        verified_since_edit = false;
                    }
                    if ok {
                        verified_since_edit |= shell_is_test(command) || verification::is_check_command(command);
                        failed_checks.remove(command.trim());
                        verified_runs += usize::from(shell_is_test(command));
                    } else if wrote_code && !steered_call && shell_is_test(command) {
                        failed_checks.insert(command.trim().to_owned());
                    }
                }
            } else if ok
                && matches!(
                    sig.0.as_str(),
                    "office_create" | "write_file" | "edit_file" | "apply_patch"
                )
            {
                wrote_code = true;
                verified_since_edit = false;
            }
        }
        // One model request only, never a user turn in the checkpoint or summary.
        budget_hint = read_thrash_note.map(str::to_owned);
        let remaining = tool_limit - charged;
        if can_act && (edit_requested || wrote_code) && tool_limit >= 4
            && (remaining <= reserve || reserve_active(remaining, tool_limit, verified_runs))
            && reminded.insert("reserve")
        {
            budget_hint = Some(check.as_ref().map_or_else(|| reserve_prompt(remaining), |gate| {
                format!("[lyon reserve] {remaining} calls left. Verify authorized changes only. {} {}", gate.report(), gate.guide())
            }));
        }
        let loop_outcome = loop_steer.evaluate_batch(
            &batch_signatures,
            &batch_ok,
            &batch_refused,
            &batch_skipped,
            &preset,
            &batch_print,
            batch_wrote,
            relaxed,
        );
        // CP2: Inject the atomically claimed steering batch (or claim one that arrived
        // during the final tool wave), taking precedence over stale loop/stall aborts.
        let cp2_items = if let Some(items) = cp2_claimed.take() {
            items
        } else if cp2_can_continue {
            self.steering.drain_steer()
        } else {
            Vec::new()
        };
        if !cp2_items.is_empty() {
            if step + 1 >= max_steps && steer_extensions < steering::STEER_CAPACITY {
                max_steps += 1;
                steer_extensions += 1;
            }
            if step + 1 < max_steps {
                let steer_msg = steering::steering_user_message(&cp2_items);
                messages.push(steer_msg);
                if let Some(window) = &mut window {
                    window.extend_from_slice(&messages[latest..]);
                }
                if let Some((id, write)) = turn.as_mut() {
                    self.checkpoint(id, write, messages).await?;
                }
                loop_steer.reset_on_user_steer();
                reminded.clear();
                failed_checks.clear();
                tasks_incomplete = false;
                seen_read_calls.clear();
                consecutive_read_calls = 0;
                budget_hint = None;
                think_retry = false;
                model.effort = turn_effort;
                let turn_id = turn
                    .as_ref()
                    .map(|(id, _)| (*id).to_owned())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| format!("turn-{step}"));
                let cp = lyon_contracts::steering::SteeringCheckpoint::Cp2ToolWaveSkip;
                tx.send(Event::Steered {
                    turn_id,
                    checkpoint: cp.as_str().to_owned(),
                    delivered: steering::to_contract_items(&cp2_items, cp),
                    queue_depth_after: self.steering.counts().0,
                    text: steering::steering_summary_text(&cp2_items),
                    mode: self.steering.mode().as_contract_str().to_owned(),
                    skipped_tools,
                })
                .await?;
                continue;
            } else {
                self.steering.requeue_and_close(cp2_items);
            }
        }
        if loop_outcome.stall_stop {
            if let Some(window) = &mut window {
                window.extend_from_slice(&messages[latest..]);
            }
            let reason = format!("连续 {STALL_STOP} 批工具调用没有新结果，已停止重复轮询。可核对现有结果或更换方法后继续。");
            if let Some((_, write)) = &mut turn {
                write.stop_reason = Some("poll_stall");
                if check.is_some() { write.verdict = "BLOCKED"; }
            }
            if !defer_body { tx.send(Event::Delta(reason.clone())).await?; }
            messages.push(json!({"role":"assistant","content":reason}));
            if parent.is_some() {
                return Err("incomplete: poll_stall".into());
            }
            return Ok(());
        }
        if loop_outcome.stall_hint && parent.is_none() {
            tx.send(Event::PollWarning).await?;
        }
        if loop_outcome.stall_hint
            && let Some(last_tool) = messages.last_mut()
            && let Some(content) = last_tool["content"].as_str()
        {
            last_tool["content"] = json!(format!(
                "{content}\n[lyon hint] 最近 {STALL_HINT} 批调用没有新结果，没有新进展。若在等后台任务，请用 manage_task wait（不带 task_id 即等任一任务完成）而不是反复查询；否则请换一种方法。"
            ));
        }
        if let Some(left) = loop_outcome.relaxed_hint_remaining
            && let Some(last_tool) = messages.last_mut()
            && let Some(content) = last_tool["content"].as_str()
        {
            last_tool["content"] = json!(format!(
                "{content}\n[lyon hint] 同一操作已连续失败多次。请先定位根因（读完整报错、检查环境/依赖/路径），换一种方案；再重复 {left} 次相同失败将停止本回合。"
            ));
        }
        if loop_outcome.abort_loop {
            if let Some(window) = &mut window {
                window.extend_from_slice(&messages[latest..]);
            }
            return Err(
                "检测到重复失败循环，已自动中止以避免无效耗时。请换一种方案或调整指令后重试。"
                    .into(),
            );
        }
        if loop_outcome.repeat_hint
            && let Some(last_tool) = messages.last_mut()
            && let Some(content) = last_tool["content"].as_str()
        {
            let steered = format!(
                "{content}\n[提示：检测到重复调用或连续工具失败，请勿继续重复相同尝试；请换一种思路排查根因，或直接向用户简明说明当前卡点。]"
            );
            last_tool["content"] = json!(steered);
        }
        if let Some(window) = &mut window {
            window.extend_from_slice(&messages[latest..]);
        }
        if let Some((id, write)) = turn.as_mut() {
            self.checkpoint(id, write, messages).await?;
        }
        if scoring && evidence.observe_free(observations, used_before, !edit_requested, &refusals, &admitted_free) {
            stalled = true;
            break;
        }
}
