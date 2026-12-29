use super::*;

impl Engine {
    /// `session` is the stored conversation this run belongs to (a subagent has none, so it
    /// runs detached); `track` is the session whose `/open` list receives file tool activity,
    /// which the parent passes down to its subagents.
    pub(crate) async fn run_messages(
        &self,
        messages: &mut Vec<Value>,
        tx: &Events,
        mut turn: Option<(&str, &mut TurnWrite)>,
        parent: Option<&Events>,
        track: Option<&str>,
        snapshot: RequestSnapshot,
    ) -> Result<()> {
        pub(crate) type BatchResult = Option<(
            bool,
            Vec<Value>,
            Observation,
            Option<u64>,
            Vec<ChangeDigest>,
            Option<Vec<delegation::TaskOutcome>>,
        )>;
        let session = turn.as_ref().map(|(id, _)| *id);
        let detached = session.is_none();
        let progress = parent.unwrap_or(tx);
        // A live display that can prompt lets `Ask` through; nowhere else does.
        let ask = !detached && self.approvals.is_some();
        // Where a display can ask, every class is offered at its level; elsewhere the
        // command line alone says what a level may allow.
        let levels = self.effective_permissions(session);
        let plan = levels.mode == Mode::Plan;
        let tools = self.tools.as_ref().map(|tools| {
            let tools = if ask {
                tools.authorized()
            } else {
                tools.clone()
            };
            let tools = tools.with_sandbox(levels.effective_sandbox());
            // Sensitive desktop actions reach the host only from the interactive main
            // session; a subagent or a detached run has no reviewer, so none may run.
            let tools = match self.approvals.clone() {
                Some(tx) if ask && parent.is_none() => tools.with_approvals(tx),
                _ => tools,
            };
            match session {
                Some(id) if parent.is_none() => tools.with_session(id),
                _ => tools,
            }
        });
        let (write, shell, web) = tools.as_ref().map_or((false, false, false), |tools| {
            (
                tools.can_write() && permits(levels.write, ask),
                tools.can_shell() && permits(levels.shell, ask),
                tools.can_web() && permits(levels.web, ask),
            )
        });
        let edits = write || (self.accept_edits && levels.write == Level::Ask && !plan
            && tools.as_ref().is_some_and(Tools::can_write));
        let mut definitions = tools.as_ref().map_or_else(Vec::new, Tools::definitions);
        retain_tools(&mut definitions, permits(levels.read, ask), &READ_TOOLS);
        retain_tools(&mut definitions, edits, &WRITE_TOOLS);
        retain_tools(&mut definitions, shell, &["shell", "desktop_windows", "desktop_observe", "desktop_act", "desktop_reflex"]);
        retain_tools(&mut definitions, web, &["web_fetch", "web_search", "browser"]);
        if detached || plan {
            definitions.retain(|definition| {
                definition["function"]["name"].as_str().is_some_and(|name| {
                    READ_TOOLS.contains(&name)
                        || (parent.is_some()
                            && !plan
                            && ((write && self.isolated_workspace && WRITE_TOOLS.contains(&name))
                                || (shell && name == "shell")))
                })
            });
        }
        // A delegated child has no session of its own; it still reaches the session
        // mailbox through the same `manage_task` name, with only the mailbox actions, so
        // the parent and the child share one tool contract.
        if detached && parent.is_some() && self.peer.is_some() && permits(levels.read, ask) {
            definitions.push(delegation::mailbox_definition());
        }
        if !detached {
            if shell && !plan {
                definitions.push(json!({"type":"function","function":{"name":"background_run","description":"Start a shell command in the background. Returns a task_id. On Linux, new sessions (setsid) are blocked; use foreground shell for commands needing one. EPERM alone does not indicate a read-only filesystem.","parameters":{"type":"object","properties":{"command":{"type":"string"}},"required":["command"],"additionalProperties":false}}}));
                definitions.push(delegation::manage_task_definition(true));
            } else if permits(levels.read, ask) && (self.agents > 0 || subagent_record::list_in(self.inner.store.directory(), session.unwrap_or_default(), &self.subagent_workspace()).is_ok_and(|entries| !entries.is_empty())) {
                definitions.push(delegation::manage_task_definition(false));
            }
            if self.tools.is_some() && !self.isolated_workspace {
                if permits(levels.read, ask) {
                    definitions.push(json!({"type":"function","function":{"name":"recall_memory","description":"Read project notes. Optional substring query.","parameters":{"type":"object","properties":{"query":{"type":"string"}},"additionalProperties":false}}}));
                }
                if !plan && write {
                    definitions.push(json!({"type":"function","function":{"name":"remember","description":"Save a project note for future sessions (1 to 4096 bytes).","parameters":{"type":"object","properties":{"note":{"type":"string"}},"required":["note"],"additionalProperties":false}}}));
                }
            }
            if permits(levels.read, ask) && tools.is_some() && !plan {
                definitions.push(read_output_definition());
            }
            if !plan || self.status.is_some() || self.tools.is_some() {
                definitions.push(json!({"type":"function","function":{"name":"read_tasks","description":"Read the current session checklist.","parameters":{"type":"object","properties":{},"additionalProperties":false}}}));
            }
            if !plan {
                definitions.push(definition("update_tasks", "Replace the task checklist.", json!({"tasks":{"type":"array","maxItems":32,"items":{"type":"object","properties":{
                    "text":{"type":"string"},"id":{"type":"string"},"priority":{"enum":["high","medium","low"]},
                    "status":{"enum":["pending","in_progress","completed","cancelled"]}},"required":["text","status"],"additionalProperties":false}}})));
            }
            {
                let can_read = !plan || self.status.is_some() || self.tools.is_some();
                let can_manage = shell && !plan;
                let can_records = permits(levels.read, ask)
                    && (self.agents > 0 || subagent_record::list_in(self.inner.store.directory(), session.unwrap_or_default(), &self.subagent_workspace()).is_ok_and(|entries| !entries.is_empty()));
                let mut actions: Vec<&str> = Vec::new();
                if can_read {
                    actions.push("read");
                    if !plan {
                        actions.push("update");
                    }
                }
                if can_manage {
                    actions.extend(["list", "status", "wait", "kill"]);
                } else if can_records {
                    actions.push("subagents");
                }
                if can_read || can_manage || can_records {
                    let mut tasks_schema = json!({"type":"array","maxItems":32,"items":{"type":"object","properties":{
                        "text":{"type":"string"},"id":{"type":"string"},"priority":{"enum":["high","medium","low"]},
                        "status":{"enum":["pending","in_progress","completed","cancelled"]}},"required":["text","status"],"additionalProperties":false}});
                    if plan {
                        tasks_schema = json!({"type":"array","maxItems":0,"items":{}});
                    }
                    definitions.push(json!({"type":"function","function":{
                        "name":"tasks",
                        "description":"Session checklist and managed background tasks. action=read returns the checklist; action=update replaces it with tasks; action=list/status/wait/kill manage background tasks (same as manage_task).",
                        "parameters":{"type":"object","properties":{
                            "action":{"type":"string","enum":actions},
                            "tasks":tasks_schema,
                            "task_id":{"type":"string"},
                            "timeout_secs":{"type":"integer","minimum":0,"maximum":600}
                        },"required":["action"],"additionalProperties":false}}}));
                }
            }
            // Only a live display can ask: without one the model's call is refused like any
            // unadvertised tool. Planning may ask too: a question changes nothing.
            if self.questions.is_some() {
                definitions.push(json!({"type":"function","function":{"name":"ask_question","description":"Ask the user to choose among options when the next step depends on their preference. The user cancelling (Esc) returns a cancellation.","parameters":{"type":"object","properties":{"question":{"type":"string"},"options":{"type":"array","minItems":2,"maxItems":9,"items":{"type":"string"}},"multi_select":{"type":"boolean"}},"required":["question","options"],"additionalProperties":false}}}));
            }
            if self.agents > 0 {
                let mut properties = json!({"tasks":{"type":"array","minItems":1,"maxItems":self.agents,"items":{"type":"string"}}});
                properties["timeout_secs"] = json!({"type":"integer","minimum":1,"maximum":3600,"default":900,"description":"Per agent after workspace preparation. Retry only failed tasks; inspect unfinished worktrees first."});
                if write && !plan {
                    properties["writable"] = json!({"type":"boolean","default":false,"description":"Use a separate writable worktree per task. Requires a clean Git root."});
                }
                for (key, value) in delegation::delegate_properties().as_object().into_iter().flatten() {
                    properties[key] = value.clone();
                }
                definitions.push(swarm::schema(self.agents, write && !plan));
                definitions.push(definition("delegate", "For simple work, act directly. Batch independent tasks in one call. Use 1-2 for investigation, 3-4 for multi-module changes, more only for large independent tasks. Include an independent review when warranted. Avoid duplicate reads and overlapping edits. Supply all context. Read-only by default. Retry only failed items. No recursive delegation.", properties));
            }
        }
        for tool in &mut definitions {
            let function = &mut tool["function"];
            if matches!(function["name"].as_str(), Some("shell" | "background_run")) {
                if let Some(description) = function["description"].as_str() {
                    function["description"] = json!(format!("{description} Execute permitted steps directly. Stdin is closed: never request passwords. File isolation approval does not grant administrator privileges. Verify the actual artifact or service receipt before reporting completion; exit 0 alone is insufficient. For long jobs keep the command in the foreground inside background_run; its descendants end with the launcher."));
                }
                #[cfg(windows)]
                if let Some(description) = function["description"].as_str() {
                    function["description"] = json!(format!("{description} Stdin is redirected: use PowerShell Start-Sleep instead of timeout /t. Check stderr even on exit 0; cmd & reports only the last status. Avoid nested Python exec strings. Verify GUI import and job acceptance separately; a process or window title alone proves neither."));
                }
                let props = &mut function["parameters"]["properties"];
                props["sandbox_permissions"] = json!({"type":"string","enum":["use_default","require_escalated"],"description":"Assess side effects before executing. Default use_default. For necessary writes outside allowed roots, request require_escalated on this exact call with justification. Never replay failed or denied commands automatically or run /permissions."});
                props["justification"] = json!({"type":"string","description":"Only for require_escalated. Explain the affected paths, side effects and need, without secrets."});
            }
        }
        let mut registry = None;
        let mcp_workspace = self.tools.as_ref().map(|t| t.root_path().to_path_buf());
        let mut mcp_lazy_available = false;
        if self.local.is_some() && !detached && !plan && permits(levels.mcp, ask) {
            let configured = crate::mcp::configured_server_names(mcp_workspace.as_deref())
                .unwrap_or_else(|error| {
                    if self.status.is_some() {
                        self.notice(&format!("✗ {error}"));
                    } else {
                        eprintln!("Lyon: {error}");
                    }
                    Vec::new()
                });
            if configured.len() > 1 {
                // Zero-spawn lazy MCP: do not launch stdio MCP subprocesses until load_mcp_tools is called!
                mcp_lazy_available = true;
                let summary = configured.join(", ");
                definitions.push(load_mcp_tools_definition(&format!(
                    "Load MCP tools from a server on demand (saves startup time, RAM, and context tokens). Available MCP servers: {summary}. Pass the server name to enable its tools."
                )));
            } else if !configured.is_empty() {
                let mcp = self.inner.mcp.get_for_workspace(mcp_workspace.as_deref()).await;
                {
                    let locked = mcp.lock().await;
                    for failure in locked.failures() {
                        if self.status.is_some() {
                            self.notice(&format!("✗ {failure}"));
                        } else {
                            eprintln!("Lyon: {failure}");
                        }
                    }
                    pub(crate) const MCP_EAGER_LIMIT: usize = 12;
                    if locked.tool_count() <= MCP_EAGER_LIMIT {
                        definitions.extend(locked.definitions());
                    } else {
                        let summary = locked.server_summary();
                        definitions.push(load_mcp_tools_definition(&format!(
                            "Load MCP tools from a server on demand (saves context tokens). Available MCP servers: {summary}. Pass the server name to enable its tools."
                        )));
                    }
                }
                registry = Some(mcp);
            }
        }
        let force_router = std::env::var("LYON_TOOL_ROUTER")
            .ok()
            .is_some_and(|v| matches!(v.trim(), "1" | "true" | "on"));
        if force_router || definitions.len() > 15 {
            let base_intent = messages
                .iter()
                .rev()
                .find(|m| m["role"] == "user")
                .and_then(|m| m["content"].as_str())
                .unwrap_or("general task");
            let has_delegation = self.agents > 0
                && definitions.iter().any(|d| {
                    matches!(d["function"]["name"].as_str(), Some("orchestrate" | "delegate"))
                });
            let routing_intent = if has_delegation {
                format!("{base_intent} orchestrate delegate")
            } else {
                base_intent.to_owned()
            };
            let turn_key = session.unwrap_or("turn_1");
            let (routed, _) = route_tool_definitions_for_intent(&definitions, turn_key, &routing_intent, &[], Some(15));
            definitions = routed;
        }
        let mut call_ids = HashSet::new();
        let mut charged = 0usize;
        let reports = Mutex::new(HashMap::new());
        let mut guarded = 0usize;
        let mut budget_blocked = false;
        let mut write_blocked = false;
        let unknown_operations = std::sync::Mutex::new(HashSet::new());
        let mut model = snapshot.model();
        self.bind_limits(&mut model);
        self.attribute_model(&model.name);
        let mut turn_effort = model.effort;
        model.cache_key = self.prompt_cache_key(session);
        if let Some(local) = &self.local {
            let cache_key = session.map(|sid| {
                let extras: Vec<String> = local
                    .root
                    .extra_dirs()
                    .into_iter()
                    .map(|(alias, _)| alias)
                    .collect();
                let agent_name = self.agent.as_ref().map_or("", |a| a.name.as_str());
                format!("{sid}|{}|{agent_name}", extras.join(","))
            });
            let persist_eligible = local.root.extra_dirs().is_empty() && self.agent.is_none();
            let mut cached_proj = cache_key.as_ref().and_then(|k| {
                self.inner
                    .system_prompts
                    .lock()
                    .ok()
                    .and_then(|map| map.get(k).cloned())
            });
            if cached_proj.is_none() && persist_eligible
                && let Some(sid) = session
                    && let Some(saved) = self.inner.store.get_system_prompt(sid).await {
                        if let Some(k) = &cache_key
                            && let Ok(mut map) = self.inner.system_prompts.lock() {
                                map.insert(k.clone(), saved.clone());
                            }
                        cached_proj = Some(saved);
                    }
            if let Some(proj) = cached_proj {
                model.project = proj;
                if let Some(agent) = &self.agent {
                    model.effort = agent.effort.unwrap_or(turn_effort);
                }
            } else {
                let root = local.root.clone();
                model.project = tokio::task::spawn_blocking(move || crate::context::system(&root))
                    .await
                    .unwrap_or_default();
                // A delegated subagent has no `local` and keeps its own instructions and effort.
                if let Some(agent) = &self.agent {
                    model.project.push_str(&format!(
                        "\n\nYou are acting as the custom agent \"{}\".\n{}\n\n{}\n",
                        agent.name, agent.description, agent.prompt
                    ));
                    model.effort = agent.effort.unwrap_or(turn_effort);
                }
                if let Some(k) = cache_key
                    && let Ok(mut map) = self.inner.system_prompts.lock() {
                        if map.len() >= 32 {
                            map.clear();
                        }
                        map.insert(k, model.project.clone());
                    }
                if persist_eligible
                    && let Some(sid) = session {
                        self.inner.store.set_system_prompt(sid, &model.project).await;
                    }
            }
        }
        turn_effort = model.effort;
        model.plan = plan && !detached;
        model.progress = parent.is_none().then_some(self.thinking);
        let _ = self.record_kv_cache_prefix(
            session.unwrap_or("ephemeral"),
            &model.project,
            &definitions,
            &model.name,
            messages,
        );
        let key = self.routed.as_deref().unwrap_or(&self.inner.model).key.as_deref();
        let mut attachments = Vec::<Value>::new();
        // Images inspected with view_image/read_file stay in view for the whole turn, labelled
        // by path, so comparing two never means re-opening one (which the read guard refuses).
        let mut inspected = InspectedImages::default();
        let user = messages.len() - 1;
        let request = turn.as_ref().map(|(_, w)| w.request.clone()).unwrap_or_default();
        let can_act = !plan && !detached && (edits || shell);
        let edit_requested = can_act && requests_edit(&request);
        // A note for the next model request alone: never a user turn in the store.
        let mut budget_hint: Option<String> = None;
        let mut check = if plan || detached { None } else { self.verification.start(&request) };
        let defer_body = check.is_some();
        if defer_body && parent.is_none() {
            tx.send(Event::Checking).await?;
        }
        if let Some((_, write)) = &mut turn {
            write.defer_body = defer_body;
        }
        // Stable for this turn, never mutate the cached system prefix or stored prompt.
        if let Some(vision) = self.vision.as_deref() {
            let images = crate::context::image_urls(&messages[user]);
            if !images.is_empty() {
                let note = self.consult(vision, &request, "User-supplied images", &images, tx).await;
                if let Some(gate) = &mut check {
                    gate.vision_note(&note);
                }
                if let Some(parts) = messages[user]["content"].as_array_mut() {
                    parts.retain(|p| p["type"] != "image_url");
                    parts.push(json!({"type":"text", "text":note}));
                }
            }
        }
        if let Some(gate) = &mut check {
            gate.availability(edits, shell, web, permits(levels.read, ask) && self.max_read_calls != Some(0));
            let content = &mut messages[user]["content"];
            if let Some(parts) = content.as_array_mut() {
                parts.push(json!({"type":"text", "text":gate.guide()}));
            } else if let Some(text) = content.as_str() {
                *content = json!(format!("{text}\n\n{}", gate.guide()));
            }
        }
        let mut window: Option<Vec<Value>> = None;
        let mut history_budget = HistoryBudget::default();
        let mut spill_checked = 0;
        let mut latest = user + 1;
        let mut fallback_summary_index = None;
        let mut loop_steer = LoopSteerTracker::new();
        let can_steer = parent.is_none();
        let primary_model = model.clone();
        let mut fallback_queue: Option<Vec<crate::model::Model>> = None;
        let mut quota_waited = Duration::ZERO;
        let mut tasks_incomplete = false;
        let mut wrote_code = false;
        let mut reviewed_edits = false;
        let mut failed_checks = HashSet::new();
        let mut reminded = HashSet::new();
        let mut ran_tool = false;
        let mut edit_ledger = EditLedger::default();
        let scratch = SessionScratch::start(
            self.tools.as_ref().map(|tools| tools.root_path().to_path_buf()),
            session,
        );
        let mut verified_runs = 0usize;
        let mut verified_since_edit = false;
        let shell_blocked = std::sync::atomic::AtomicBool::new(false);
        let mut think_retry = false;
        let think_limit = Duration::from_secs(max_think_secs());
        let mut seen_read_calls: std::collections::HashMap<(String, String), usize> =
            std::collections::HashMap::new();
        let mut consecutive_read_calls: usize = 0;
        let mut read_calls = 0usize;
        let mut pagination_calls = 0usize;
        let ledger = std::sync::Mutex::new(ReadLedger::default());
        let mut budget_reminded = false;
        let pending_mcp_defs: std::sync::Mutex<Vec<Value>> = std::sync::Mutex::new(Vec::new());
        let elastic = !detached && parent.is_none() && self.elastic_parent();
        // Scoring is not a privilege of the elastic ceiling: every host turn records
        // what its tools showed, so a loop of re-reads stops under an explicit budget too.
        let scoring = !detached && parent.is_none();
        let aliases = tools.as_ref().map(Tools::extra_dirs).unwrap_or_default();
        let mut evidence = TurnProgress::default();
        let mut tool_limit = self.child_budget.as_ref().map_or(self.max_tool_calls, |b| b.session_limit).max(1);
        let mut max_steps = if elastic { ELASTIC_STEPS } else { turn_steps(self.max_tool_calls) };
        let mut steer_extensions = 0usize;
        struct CloseSteeringGuard<'a>(&'a SteeringChannel);
        impl Drop for CloseSteeringGuard<'_> {
            fn drop(&mut self) {
                self.0.close();
            }
        }
        let _close_steering_guard = can_steer.then(|| CloseSteeringGuard(&self.steering));
        let mut stalled = false;
        let mut step_index = 0usize;
        loop {
            if step_index >= max_steps {
                break;
            }
            let step = step_index;
            step_index += 1;
            if let Some(next) = self.take_handoff() {
                // A staged switch replaces the turn's model at the next boundary. When it
                // lands on the model the turn already runs, the turn's own effort (the
                // per-turn `/boost`) stays authoritative.
                let current = RequestSnapshot::capture(model.clone(), turn_effort, self.explicit_off);
                if !next.same_model(&current) {
                    let mut next = next.model();
                    next.project.clone_from(&model.project);
                    next.cache_key.clone_from(&model.cache_key);
                    next.plan = model.plan;
                    next.progress = model.progress;
                    self.bind_limits(&mut next);
                    model = next;
                    turn_effort = model.effort;
                    self.attribute_model(&model.name);
                }
            }
            if !detached && permits(levels.read, ask)
                && !definitions.iter().any(|d| d["function"]["name"] == "read_tool_output")
                && (request.contains("read_tool_output") || request.contains("out-")
                    || messages[spill_checked..].iter().any(|m| m["role"] == "tool" && m["content"].as_str().is_some_and(|text| text.contains("\"spilled\":true"))))
            {
                definitions.push(read_output_definition());
            }
            spill_checked = messages.len();
            {
                let drained: Vec<Value> = pending_mcp_defs.lock().unwrap().drain(..).collect();
                if !drained.is_empty() {
                    if registry.is_none() && mcp_lazy_available {
                        registry = Some(self.inner.mcp.get_for_workspace(mcp_workspace.as_deref()).await);
                    }
                    let existing: HashSet<String> = definitions
                        .iter()
                        .filter_map(|d| d["function"]["name"].as_str().map(str::to_owned))
                        .collect();
                    for d in drained {
                        if let Some(tname) = d["function"]["name"].as_str()
                            && !existing.contains(tname)
                        {
                            definitions.push(d);
                        }
                    }
                }
            }
            // Only shrink the model window. The transcript and read_tasks still
            // see every group. Never split a batch or summarize the newest one.
            let history = window.as_deref().unwrap_or(messages);
            if step >= 2 && history_budget.exceeded(history, self.compact_limit(&model)) {
                history_budget = HistoryBudget::default();
                let had_window = window.is_some();
                let tail = messages.len() - latest;
                let mut older = match window.take() {
                    Some(mut previous) => {
                        previous.truncate(previous.len() - tail);
                        previous
                    }
                    None => messages[..latest].to_vec(),
                };
                let ledger_text = ledger
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .summary(LEDGER_LIMIT);
                let (mut shortened, mut summary) =
                    if fallback_summary_index.is_none()
                        && let Ok(summary) = self.summary_with_session(older.clone(), tx, None, Some(&model)).await
                    {
                        let systems: Vec<_> = messages[..user]
                            .iter()
                            .filter(|m| m["role"] == "system")
                            .cloned()
                            .collect();
                        (systems, summary)
                    } else {
                        if let Some(index) = fallback_summary_index {
                            older.remove(index);
                        }
                        let transcript_summary = local_compact_fallback(&messages[..latest]);
                        for message in &mut older {
                            if message["role"] == "tool"
                                && let Some(text) = message["content"].as_str()
                                && text.len() > 256
                            {
                                message["content"] = json!(clip(text, 256));
                            }
                        }
                        fallback_summary_index = Some(older.len());
                        (older, transcript_summary)
                    };
                if !ledger_text.is_empty()
                    && let Some(Value::String(content)) = summary.get_mut("content")
                {
                    content.push_str("\n\n");
                    content.push_str(&ledger_text);
                }
                if fallback_summary_index.is_some() {
                    // Clipping shortened tool output but kept every message, so a long turn
                    // stayed over its budget and compacted again at every step, growing until
                    // the provider refused the request. The transcript summary stands for the
                    // older groups: keep the prompts, the request and the newest whole groups.
                    // The request already rides in `shortened` (after the prompts of a system
                    // window, or the earlier summary of a summarizer window).
                    let request_at = if had_window {
                        shortened
                            .iter()
                            .take_while(|m| m["role"] == "system")
                            .count()
                    } else {
                        user
                    };
                    let free = self
                        .compact_limit(&model)
                        .saturating_sub(message_units(&summary) + units(&messages[latest..]));
                    shortened = fallback_window(&shortened, request_at, free);
                    fallback_summary_index = Some(shortened.len());
                }
                if fallback_summary_index.is_some() {
                    // Native projection preserves this boundary as a developer note.
                    shortened.push(summary);
                } else {
                    let free = self.compact_limit(&model).saturating_sub(
                        units(&shortened) + message_units(&summary) + message_units(&messages[user])
                            + units(&messages[latest..]),
                    );
                    shortened.push(summary);
                    shortened.push(messages[user].clone());
                    shortened.extend(recent_context(&messages[user + 1..latest], free / 2));
                }
                shortened.extend_from_slice(&messages[latest..]);
                window = Some(shortened);
            }
            let mut assistant = {
                let history = window.as_deref().unwrap_or(messages);
                let mut attached;
                let has_images = !attachments.is_empty() || !inspected.is_empty();
                let saved_attachments = (!attachments.is_empty()).then(|| attachments.clone());
                let history = if !has_images {
                    history
                } else {
                    // Ephemeral model slice only: neither part is ever written to the store.
                    attached = history.to_vec();
                    // The ring already carries the images inspected by this batch; the rest
                    // (MCP output) ride once.
                    let mut fresh = std::mem::take(&mut attachments);
                    if !inspected.is_empty() {
                        let retained = inspected.urls().into_iter().collect::<HashSet<_>>();
                        fresh.retain(|part| !retained.contains(part["image_url"]["url"].as_str().unwrap_or_default()));
                    }
                    if !fresh.is_empty() {
                        attached.push(json!({"role":"user","content":fresh}));
                    }
                    if let Some(message) = inspected.message() {
                        attached.push(message);
                    }
                    &attached
                };
                pub(crate) const STREAM_OPEN: u8 = 0;
                pub(crate) const STREAM_BODY_COMMITTED: u8 = 1;
                pub(crate) const STREAM_SOFT_CANCELLED: u8 = 2;
                let stream_gate = Arc::new(AtomicU8::new(STREAM_OPEN));
                let gate_task = stream_gate.clone();
                let (tee_tx, mut tee_rx) = mpsc::channel::<Event>(32);
                let forward_tx = tx.clone();
                let tally = Arc::new(StreamTally::default());
                let tally_task = tally.clone();
                let thinking_task = tokio::spawn(async move {
                    let mut thought = String::new();
                    let mut thought_ms: u64 = 0;
                    pub(crate) const THINKING_LIMIT: usize = 16 * 1024;
                    while let Some(ev) = tee_rx.recv().await {
                        if gate_task.load(Ordering::Acquire) == STREAM_SOFT_CANCELLED {
                            break;
                        }
                        match &ev {
                            Event::Thinking(text) => {
                                tally_task
                                    .reasoning_chars
                                    .fetch_add(text.len(), Ordering::Relaxed);
                                if defer_body { continue; }
                                if thought.len() < THINKING_LIMIT {
                                    let room = THINKING_LIMIT - thought.len();
                                    let slice = if text.len() <= room {
                                        text.as_str()
                                    } else {
                                        &text[..text.floor_char_boundary(room)]
                                    };
                                    thought.push_str(slice);
                                }
                            }
                            Event::Delta(text) => {
                                tally_task
                                    .body_chars
                                    .fetch_add(text.len(), Ordering::Relaxed);
                                // Count even a discarded draft for the reasoning timeout.
                                if defer_body {
                                    continue;
                                }
                                if !text.is_empty() {
                                    // Atomically commit visible body streaming before forwarding any delta.
                                    // If CP1 soft-cancel already won, drop this and all remaining deltas.
                                    match gate_task.compare_exchange(
                                        STREAM_OPEN,
                                        STREAM_BODY_COMMITTED,
                                        Ordering::AcqRel,
                                        Ordering::Acquire,
                                    ) {
                                        Ok(_) | Err(STREAM_BODY_COMMITTED) => {}
                                        Err(_) => break,
                                    }
                                }
                            }
                            Event::Thought(dur) => {
                                thought_ms = thought_ms.saturating_add(dur.as_millis() as u64);
                            }
                            _ => {}
                        }
                        if gate_task.load(Ordering::Acquire) == STREAM_SOFT_CANCELLED {
                            break;
                        }
                        if forward_tx.send(ev).await.is_err() {
                            break;
                        }
                    }
                    (thought, thought_ms)
                });
                let pruned_history = prune_stale_tool_outputs_if_large(history);
                let effective_history = pruned_history.as_deref().unwrap_or(history);
                // When tests cannot be executed, request a contract check in the
                // next normal model call. Keep this out of the stored transcript.
                let review = if !shell && wrote_code && !reviewed_edits {
                    session.and_then(|id| self.review_hint(id))
                } else {
                    None
                };
                reviewed_edits |= review.is_some();
                let hint = match (review, budget_hint.take()) {
                    (Some(review), Some(note)) => Some(format!("{review}\n{note}")),
                    (review, note) => review.or(note),
                };
                let plain_chat = !self.structured_tasks && self.tools.is_none() && self.status.is_none()
                    && definitions.iter().all(|d| matches!(d["function"]["name"].as_str(), Some("read_tasks" | "update_tasks" | "tasks")))
                    && step == 0 && !request.contains("update_tasks") && request.lines().count() < 3
                    && latest_tasks(messages).is_none();
                // The compacted window is the request; the whole transcript only
                // reserves the call ids its completed exchanges still hold.
                let mut request = Box::pin(model.complete_with_transcript(
                    effective_history,
                    messages,
                    if plain_chat { &[] } else { &definitions },
                    &tee_tx,
                    hint,
                ));
                // CP1: During model wait / thinking (body_chars == 0), a user steer immediately
                // soft-cancels the in-flight request without writing a dirty assistant message.
                // Once visible body streaming starts (body_chars > 0), never truncate mid-reply.
                // A step that only reasons for longer than LYON_MAX_THINK_SECS is also cancelled.
                pub(crate) const STEER_CANCEL: &str = "lyon_steer_soft_cancel";
                self.diag_update(session.unwrap_or("local"), |diag| {
                    diag.steps = diag.steps.saturating_add(1);
                });
                let started = Instant::now();
                let mut deadline = (!think_limit.is_zero() && !think_retry)
                    .then(|| tokio::time::Instant::from_std(started + think_limit));
                let mut cp1_claimed: Option<Vec<SteeringItem>> = None;
                let cp1_can_continue = can_steer
                    && (step + 1 < max_steps || steer_extensions < steering::STEER_CAPACITY);
                let try_claim_cp1 = || -> Option<Vec<SteeringItem>> {
                    if !cp1_can_continue || stream_gate.load(Ordering::Acquire) != STREAM_OPEN {
                        return None;
                    }
                    let items = self.steering.drain_steer();
                    if items.is_empty() {
                        return None;
                    }
                    match stream_gate.compare_exchange(
                        STREAM_OPEN,
                        STREAM_SOFT_CANCELLED,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => Some(items),
                        Err(_) => {
                            // Body streaming already committed a visible delta; return the
                            // claimed steer items to the head of the queue for CP3.
                            self.steering.requeue_front(items);
                            None
                        }
                    }
                };
                let result = loop {
                    let steer_notified = self.steering.notified();
                    tokio::pin!(steer_notified);
                    if let Some(items) = try_claim_cp1() {
                        cp1_claimed = Some(items);
                        break Err(STEER_CANCEL.to_owned().into());
                    }
                    let gate_open = stream_gate.load(Ordering::Acquire) == STREAM_OPEN;
                    tokio::select! {
                        biased;
                        res = request.as_mut() => {
                            break res;
                        }
                        _ = &mut steer_notified, if cp1_can_continue && gate_open => {
                            if let Some(items) = try_claim_cp1() {
                                cp1_claimed = Some(items);
                                break Err(STEER_CANCEL.to_owned().into());
                            }
                        }
                        _ = async {
                            if let Some(dl) = deadline {
                                tokio::time::sleep_until(dl).await;
                            } else {
                                std::future::pending::<()>().await;
                            }
                        }, if deadline.is_some() => {
                            if think_too_long(
                                think_limit,
                                started.elapsed(),
                                tally.reasoning_chars.load(Ordering::Relaxed),
                                tally.body_chars.load(Ordering::Relaxed),
                            ) {
                                break Err(THINK_TIMEOUT.to_owned().into());
                            }
                            deadline = None;
                        }
                    }
                };
                drop(request);
                drop(tee_tx);
                {
                    let wait_ms = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
                    self.diag_update(session.unwrap_or("local"), |diag| {
                        diag.model_wait_ms = diag.model_wait_ms.saturating_add(wait_ms);
                    });
                }
                let (captured_thinking, captured_thinking_ms) =
                    thinking_task.await.unwrap_or_default();
                let (mut assistant, used) = match result {
                    Ok(pair) => pair,
                    Err(error) if error.to_string() == STEER_CANCEL => {
                        if let Some(saved) = saved_attachments {
                            attachments = saved;
                        }
                        let items = cp1_claimed.take().unwrap_or_default();
                        if !items.is_empty() {
                            if step + 1 >= max_steps && steer_extensions < steering::STEER_CAPACITY {
                                max_steps += 1;
                                steer_extensions += 1;
                            }
                            let steer_msg = steering::steering_user_message(&items);
                            let steer_idx = messages.len();
                            messages.push(steer_msg.clone());
                            if let Some(window) = &mut window {
                                window.push(steer_msg);
                            }
                            latest = steer_idx;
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
                            let cp = lyon_contracts::steering::SteeringCheckpoint::Cp1ThinkingSoftCancel;
                            tx.send(Event::Steered {
                                turn_id,
                                checkpoint: cp.as_str().to_owned(),
                                delivered: steering::to_contract_items(&items, cp),
                                queue_depth_after: self.steering.counts().0,
                                text: steering::steering_summary_text(&items),
                                mode: self.steering.mode().as_contract_str().to_owned(),
                                skipped_tools: 0,
                            })
                            .await?;
                        }
                        continue;
                    }
                    Err(error) if error.to_string() == THINK_TIMEOUT => {
                        // Keep what the step reasoned, tell it to act, and run this
                        // step once more with one level less effort.
                        let mut partial = json!({"role": "assistant", "content": ""});
                        if !captured_thinking.trim().is_empty() {
                            partial["lyon_thinking"] = json!(captured_thinking);
                        }
                        if captured_thinking_ms > 0 {
                            partial["lyon_thinking_ms"] = json!(captured_thinking_ms);
                        }
                        messages.push(partial.clone());
                        let nudge = synthetic_prompt(THINK_NUDGE);
                        messages.push(nudge.clone());
                        if let Some(window) = &mut window {
                            window.push(partial);
                            window.push(nudge);
                        }
                        model.effort = lower_effort(model.effort);
                        think_retry = true;
                        continue;
                    }
                    Err(error) => {
                        let text = error.to_string();
                        let Some(switch) = crate::model::switchable_error(&*error) else { return Err(error) };
                        if self.outer_fallback { return Err(error); }
                        let role = self.swarm_role.as_ref().map(|(name, _)| name.as_str())
                            .or(self.role.as_deref());
                        let queue = fallback_queue.get_or_insert_with(|| fallback_chain(&primary_model, role));
                        if let Some(index) = queue.iter().position(|m| m.name != model.name || m.profile != model.profile) {
                            let mut next = queue.remove(index);
                            self.bind_limits(&mut next);
                            next.project.clone_from(&model.project);
                            next.progress = model.progress;
                            next.plan = model.plan;
                            // Destination credentials, effort and prompt-cache identity stay bound to its own profile.
                            let why = if switch == crate::model::Switch::Quota { "配额不可用" } else { "暂不可用" };
                            let line = format!("模型 {} {why}，本回合内自动切换到 {} 继续", model.name, next.name);
                            self.notice(&line);
                            crate::log::info("model_fallback", json!({"from": model.name, "to": next.name, "reason": why}));
                            model = next;
                            self.attribute_model(&model.name);
                            continue;
                        }
                        // A refused connection is not a depleted account. Only automated
                        // chains or an explicit opt-in should wait after transient failures.
                        if std::env::var("LYON_MAX_RETRIES").is_ok_and(|v| v.trim() == "0")
                            || (std::env::var_os("LYON_QUOTA_WAIT_MINS").is_none()
                                && switch == crate::model::Switch::Unavailable && model.origin() == primary_model.origin() && model.name == primary_model.name)
                        { return Err(error); }
                        let limit = quota_wait_limit(std::env::var("LYON_QUOTA_WAIT_MINS").ok().as_deref());
                        if quota_waited >= limit {
                            return Err(error);
                        }
                        let pause = probe_wait(limit, quota_waited);
                        self.notice(&format!(
                            "所有可用模型暂不可用（{}），{} 秒后自动重试；已等待 {} 分钟，最多 {} 分钟",
                            clip(&text, 120), pause.as_secs(), quota_waited.as_secs() / 60, limit.as_secs() / 60
                        ));
                        crate::log::info("model_quota_wait", json!({"model": model.name, "seconds": pause.as_secs()}));
                        tokio::time::sleep(pause).await;
                        quota_waited += pause;
                        model = primary_model.clone();
                        self.attribute_model(&model.name);
                        fallback_queue = None;
                        continue;
                    }
                };
                if parent.is_none() && (used.prompt > 0 || used.completion > 0 || used.total > 0) {
                    let prefix_hash = short_prefix_hash(&model.project);
                    let _ = tx.send(Event::Usage { usage: used, prefix_hash }).await;
                }
                if let Some(obj) = assistant.as_object_mut() {
                    if !captured_thinking.trim().is_empty() {
                        obj.insert("lyon_thinking".into(), json!(captured_thinking));
                    }
                    if captured_thinking_ms > 0 {
                        obj.insert("lyon_thinking_ms".into(), json!(captured_thinking_ms));
                    }
                }
                if has_images {
                    let mut images = crate::context::image_urls(history.last().unwrap());
                    images.extend(inspected.urls());
                    crate::context::scrub_images(std::slice::from_mut(&mut assistant), &images);
                }
                let mut usage = self.inner.usage.lock().await;
                *usage = usage.saturating_add(&used);
                if used.prompt > 0 {
                    self.inner
                        .last_context_tokens
                        .store(used.prompt, Ordering::Relaxed);
                }
                assistant
            };
            if think_retry {
                think_retry = false;
                model.effort = turn_effort;
            }
            let invalid = repair_tool_calls(&mut assistant, &call_ids, step);
            let calls = tool_calls(&assistant)?;
            if calls.is_empty() {
                let empty_reply = assistant["content"]
                    .as_str()
                    .unwrap_or("")
                    .trim()
                    .is_empty();
                // CP3: Before finalizing or firing old self-reminders/checklist nudges,
                // atomically claim pending user steering (even on the final step, granting a
                // bounded steer continuation step up to STEER_CAPACITY).
                if can_steer {
                    let items = self.steering.drain_steer();
                    if !items.is_empty() {
                        if step + 1 >= max_steps && steer_extensions < steering::STEER_CAPACITY {
                            max_steps += 1;
                            steer_extensions += 1;
                        }
                        if step + 1 < max_steps {
                            let tail_start = messages.len();
                            if !empty_reply {
                                if defer_body {
                                    filter_verification_body(&mut assistant, false);
                                }
                                messages.push(assistant.clone());
                                if let Some(window) = &mut window {
                                    window.push(assistant);
                                }
                            }
                            let steer_msg = steering::steering_user_message(&items);
                            messages.push(steer_msg.clone());
                            if let Some(window) = &mut window {
                                window.push(steer_msg);
                            }
                            latest = tail_start;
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
                            let turn_id = turn
                                .as_ref()
                                .map(|(id, _)| (*id).to_owned())
                                .filter(|s| !s.is_empty())
                                .unwrap_or_else(|| format!("turn-{step}"));
                            let cp = lyon_contracts::steering::SteeringCheckpoint::Cp3PreFinish;
                            tx.send(Event::Steered {
                                turn_id,
                                checkpoint: cp.as_str().to_owned(),
                                delivered: steering::to_contract_items(&items, cp),
                                queue_depth_after: self.steering.counts().0,
                                text: steering::steering_summary_text(&items),
                                mode: self.steering.mode().as_contract_str().to_owned(),
                                skipped_tools: 0,
                            })
                            .await?;
                            continue;
                        } else {
                            self.steering.requeue_and_close(items);
                        }
                    }
                }
                if empty_reply && (!ran_tool || plan || !reminded.insert("empty")) {
                    return Err("empty model response".into());
                }
                let mut assessment = None;
                if let Some(gate) = &mut check {
                    let remaining = tool_limit.saturating_sub(charged);
                    let review = self.review_check(gate, &request, tx).await;
                    let retry = step + 2 < max_steps && gate.retry(remaining);
                    if step + 1 < max_steps && (retry || review.is_some()) {
                        let instruction = if retry {
                            "补验：只填补缺失的证据或修复失败，遵守原要求和权限，不能执行则如实收尾。"
                        } else {
                            "仅总结已有证据、限制及未完成项，不再调用工具。"
                        };
                        assessment = Some(format!("{}\n{}\n{instruction}\n{}", gate.report(), gate.guide(), review.unwrap_or_default()));
                    }
                }
                let nudge = if !plan && shell && levels.shell == Level::Allow && step + 1 < max_steps
                    && !verified_since_edit && !shell_blocked.load(Ordering::Relaxed)
                    && assistant["content"].as_str().is_some_and(command_handoff)
                    && reminded.insert("narrated_shell")
                {
                    Some("请不要把待执行命令交给用户。立即通过 shell 等工具自行执行获准的诊断、构建或测试命令，并核验实际产物后再报告结果。")
                } else if check.is_some() {
                    assessment.as_deref()
                } else if step + 2 < max_steps && !plan {
                    if empty_reply {
                        Some(EMPTY_REPLY_NUDGE)
                    } else if tasks_incomplete && reminded.insert("tasks") {
                        Some("[Lyon supervisor: checklist; not a user request] 你的任务清单（update_tasks）中仍有 pending 或 in_progress 未完成项。请完成剩余项并调用 update_tasks 全部标记为 completed，或明确说明阻塞原因后再结束。")
                    } else if wrote_code && !failed_checks.is_empty() && reminded.insert("checks") {
                        Some("你在本轮修改了代码，但仍有失败的 Shell 命令未通过复验。请修复后重新运行验证确认通过；如果确实无法修复，请在答复中明确说明失败根因与当前状态后再结束。")
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let Some(prompt_nudge) = nudge {
                    if empty_reply {
                        // A reply rejected for being blank never enters the transcript.
                        // Its reminder is for the next request alone.
                        budget_hint = Some(prompt_nudge.to_owned());
                        continue;
                    }
                    if defer_body {
                        filter_verification_body(&mut assistant, false);
                    }
                    messages.push(assistant);
                    let reminder = synthetic_prompt(prompt_nudge);
                    messages.push(reminder.clone());
                    if let Some(window) = &mut window {
                        window.push(messages[messages.len() - 2].clone());
                        window.push(reminder);
                    }
                    continue;
                }
                if empty_reply {
                    return Err("empty model response".into());
                }
                // Unresolved failed children are settled before the footer is written so the
                // stored report, the returned verdict and the stop reason never disagree.
                let unresolved_delegates = turn.as_ref().map(|(_, write)| write.failed_delegates.len()).filter(|unresolved| *unresolved > 0);
                if let Some(gate) = &mut check {
                    if let Some(unresolved) = unresolved_delegates {
                        gate.fail_delegates(unresolved);
                    }
                    if let Some((_, write)) = &mut turn {
                        write.verdict = gate.verdict();
                    }
                    append_verification(&mut assistant, gate, Vec::new());
                } else if let Some(unresolved) = unresolved_delegates {
                    if let Some((_, write)) = &mut turn {
                        write.verdict = "FAILED";
                    }
                    append_report(&mut assistant, &[format!("[lyon verification] FAILED · delegate | unresolved_failed_delegates={unresolved}")]);
                }
                if can_steer
                    && let Some(items) = self.steering.try_close_or_drain()
                {
                    if step + 1 >= max_steps && steer_extensions < steering::STEER_CAPACITY {
                        max_steps += 1;
                        steer_extensions += 1;
                    }
                    if step + 1 < max_steps {
                        let tail_start = messages.len();
                        if !empty_reply {
                            if defer_body {
                                filter_verification_body(&mut assistant, false);
                            }
                            messages.push(assistant.clone());
                            if let Some(window) = &mut window {
                                window.push(assistant);
                            }
                        }
                        let steer_msg = steering::steering_user_message(&items);
                        messages.push(steer_msg.clone());
                        if let Some(window) = &mut window {
                            window.push(steer_msg);
                        }
                        latest = tail_start;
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
                        let turn_id = turn
                            .as_ref()
                            .map(|(id, _)| (*id).to_owned())
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| format!("turn-{step}"));
                        let cp = lyon_contracts::steering::SteeringCheckpoint::Cp3PreFinish;
                        tx.send(Event::Steered {
                            turn_id,
                            checkpoint: cp.as_str().to_owned(),
                            delivered: steering::to_contract_items(&items, cp),
                            queue_depth_after: self.steering.counts().0,
                            text: steering::steering_summary_text(&items),
                            mode: self.steering.mode().as_contract_str().to_owned(),
                            skipped_tools: 0,
                        })
                        .await?;
                        continue;
                    } else {
                        self.steering.requeue_and_close(items);
                    }
                }
                if budget_blocked && let Some((_, write)) = &mut turn {
                    write.stop_reason = Some("budget_guard");
                }
                messages.push(assistant);
                return Ok(());
            }
            let relaxed = !self.explicit_tool_limit && tool_limit >= DEFAULT_TOOL_CEILING;
            let mut pending = Vec::with_capacity(calls.len());
            // A malformed or unknown call becomes an error result the model can correct,
            // never a dead turn (calls were made well-formed by `repair_tool_calls`).
            let mut preset: Vec<Option<String>> = Vec::with_capacity(calls.len());
            for (index, call) in calls.iter().enumerate() {
                let id = call["id"].as_str().unwrap_or_default();
                call_ids.insert(id.to_owned());
                let name = call["function"]["name"].as_str().unwrap_or_default();
                let args = call["function"]["arguments"].as_str().unwrap_or("{}");
                let error = if calls.len() > MAX_TOOL_CALLS {
                    Some(format!("tool call limit exceeded: at most {MAX_TOOL_CALLS} per batch; no calls executed. Split the batch."))
                } else if let Some(reason) = invalid.get(&index) {
                    Some(format!("tool error: {reason}; not executed. Retry with a unique ID."))
                } else if name == "lyon_missing_tool_id" {
                    Some("tool error: missing tool call ID; not executed. Retry with a unique ID.".to_owned())
                } else if name == "lyon_invalid_arguments" {
                    Some("tool error: invalid tool arguments; not executed. Retry with a JSON object.".to_owned())
                } else if !definitions.iter().any(|definition| definition["function"]["name"] == name)
                    || (name == "manage_task" && (!shell || plan) && !Call::parse(args).text("action").is_some_and(|a| a == "subagents" || is_mailbox_action(a)))
                {
                    // A `require_escalated` request that reached the tool although the tool
                    // is not advertised here (plan mode, detached run, delegated run) gets
                    // the explicit escalation refusal, so the model stops asking for
                    // something no answer can make eligible instead of learning that
                    // the tool does not exist. A malformed request names what is wrong.
                    let escalation = match name {
                        "shell" | "background_run" if Call::parse(args).args.get("sandbox_permissions").is_some() => {
                            let call = Call::parse(args);
                            match shell_request(name, &call) {
                                Ok(Some(_)) => Escalation::Requested,
                                Err(reason) => Escalation::Malformed(reason),
                                Ok(None) => Escalation::None,
                            }
                        }
                        _ => Escalation::None,
                    };
                    match escalation {
                        Escalation::Requested => Some(EscalationRefusal::before_review(
                            plan,
                            parent.is_some() || self.isolated_workspace,
                            detached,
                            ask,
                            levels.effective_sandbox() != crate::sandbox::SandboxPolicy::WorkspaceWrite,
                        )
                        .message()
                        .to_owned()),
                        Escalation::Malformed(reason) => Some(format!("tool error: {reason}; not executed.")),
                        Escalation::None => {
                    // An unavailable permission class is not an unknown tool typo.
                    if READ_TOOLS.contains(&name) || WRITE_TOOLS.contains(&name) || name.starts_with("mcp__")
                        || matches!(name, "shell" | "background_run" | "manage_task" | "remember" | "recall_memory"
                            | "web_fetch" | "web_search" | "browser" | "ask_question" | "delegate" | "swarm"
                            | "screenshot" | "desktop_windows" | "desktop_observe" | "desktop_act" | "desktop_reflex")
                    {
                        return Err("model requested an unadvertised tool".into());
                    }
                    let available: Vec<&str> = definitions.iter().filter_map(|d| d["function"]["name"].as_str()).collect();
                    Some(format!("tool error: tool `{name}` is not available in this turn; not executed. Available tools: {}", available.join(", ")))
                        }
                    }
                } else {
                    None
                };
                preset.push(error);
                pending.push((id.to_owned(), name.to_owned(), args.to_owned()));
            }
            let guard_on = edit_requested && !wrote_code;
            let reserve_edits = can_act && (edit_requested || wrote_code);
            let reserve;
            let used_before;
            // IDs include refusals for replay protection. Only admitted calls spend execution slots.
            let mut needs_check = wrote_code && check.as_ref().is_some_and(|g| g.needs_code_check());
            let mut refusals = Vec::with_capacity(pending.len());
            // Aligned with `pending` and `refusals`: whether each call, if executed, is free.
            let mut admitted_free = Vec::with_capacity(pending.len());
            let child_budget = self.child_budget.as_deref();
            {
            let mut shared = self.budget.as_ref().map(|b| b.1.lock().unwrap());
            if let Some(spend) = &shared {
                charged = spend.tools;
                read_calls = spend.reads;
            }
            used_before = charged;
            // Renew from checkpointed results only, under the same lock as batch admission.
            // Free pagination reads what the turn already paid for: it is neither usage
            // that earns a renewal nor pending work the renewal must make room for.
            let charged_pending = charged_pending_count(&pending, &preset, pagination_calls);
            if elastic && !guard_on && evidence.renew(charged, charged_pending, &mut tool_limit) {
                reminded.remove("reserve");
                if self.default_requests && let Some(budget) = &mut model.budget {
                    let allowance = tool_limit + MAX_GUARD_REFUSALS + 4;
                    budget.0.requests = budget.0.requests.max(allowance);
                }
            }
            reserve = check.as_ref().map_or(RESERVE_CALLS, |g| g.reserve(tool_limit).max(RESERVE_CALLS));
            for (index, (_, name, args)) in pending.iter().enumerate() {
                if let Some(error) = &preset[index] {
                    refusals.push(Some(error.clone()));
                    admitted_free.push(false);
                    continue;
                }
                // Bookkeeping and waiting are free: they never end or shorten a turn.
                let free = bookkeeping_call(name, args);
                // Paging back a spilled result is free for the first FREE_PAGINATION_CALLS
                // calls of a turn: it reads what the turn already paid for. Beyond that it
                // is charged like any other call, so a runaway loop stays bounded. The
                // slot is only spent once the call is admitted, so a refused page does
                // not burn one.
                let wants_paging = free_pagination(name);
                // Computed here so the gates below see the final `free`; the slot itself is
                // only spent in the admitted branch, so a refused page does not burn one.
                let paging = wants_paging && pagination_calls < FREE_PAGINATION_CALLS;
                let free = free || paging;
                if !free && (charged >= tool_limit
                    || guarded > MAX_GUARD_REFUSALS
                    || child_budget.is_some_and(|budget| budget.exhausted(charged - used_before)))
                {
                    break;
                }
                let read = is_read_only_tool(name, args);
                let verifying = check.as_ref().is_some_and(|g| g.verification_call(name, args));
                let control = name == "read_tasks"
                    || (name == "manage_task" && Call::parse(args).text("action").is_some_and(|a| a == "subagents" || is_mailbox_action(a)));
                let left = tool_limit - charged;
                let refusal = if !free && read && self.max_read_calls.is_some_and(|limit| read_calls >= limit) {
                    Some(format!("[lyon guard] 已达 --max-read-calls {read_calls}，请基于已有证据总结并说明限制。"))
                } else if !relaxed && !verifying && read && !control && !paging && guard_on && budget_stage(charged, tool_limit) == Some(BudgetStage::Block) {
                    Some(format!("[lyon guard] 已用 {charged}/{tool_limit} 次工具调用且尚未修改任何文件，只读调用已暂停、不会执行。仅执行已授权的改动或验证，否则说明阻塞。"))
                } else if !relaxed && !verifying && !control && reserve_edits && tool_limit >= 4 && left <= reserve && ((read && !paging) || (reserve_refuses(name) && !paging)) {
                    Some(format!("[lyon guard] 收尾预留：最后 {reserve} 次仅允许写入、验证或清理。请完成后总结。"))
                } else if !relaxed && !verifying && shell && can_act && tool_limit >= 4 && left == 1 && needs_check
                    && name != "manage_task" && !paging {
                    Some("[lyon guard] 最后一次已为代码验证预留，请运行测试或构建。".to_owned())
                } else {
                    if paging {
                        pagination_calls += 1;
                    }
                    if !free {
                        charged += 1;
                        read_calls += usize::from(read);
                    }
                    needs_check |= WRITE_TOOLS.contains(&name.as_str()) && check.as_ref().is_some_and(|g| g.is_code());
                    None
                };
                guarded += usize::from(refusal.is_some());
                refusals.push(refusal);
                admitted_free.push(free);
            }
            if refusals.len() == pending.len() && guarded <= MAX_GUARD_REFUSALS {
                if let Some(budget) = child_budget { budget.admit(charged - used_before); }
                if let Some(spend) = &mut shared {
                    spend.tools = charged;
                    spend.reads = read_calls;
                }
            }
            }
            if refusals.len() < pending.len() || guarded > MAX_GUARD_REFUSALS {
                let reason = if guarded > MAX_GUARD_REFUSALS {
                    "guard_limit"
                } else if charged >= tool_limit {
                    "tool_limit"
                } else if child_budget.is_some_and(|budget| budget.exhausted(charged - used_before)) {
                    "agent_tool_limit"
                } else {
                    "tool_limit"
                };
                if parent.is_some() { return Err(format!("incomplete: {reason}").into()); }
                if let Some((_, write)) = &mut turn { write.stop_reason = Some(reason); }
                let ledger_report = ledger_report(&ledger, tasks_incomplete, &failed_checks);
                // The engine cleans up itself; the wrap-up call spends no tool budget.
                let cleanup = scratch.finish(tools.as_ref().and_then(Tools::session_tmp));
                if let Some(gate) = &mut check
                    && let Some(review) = self.review_check(gate, &request, tx).await {
                        messages.push(synthetic_prompt(&review));
                    }
                let wrap_prompt = format!(
                    "本批超过工具调用上限或拦截上限（{reason}，已执行预算 {used_before}/{tool_limit}），整批未执行。请停止调用工具，按原任务总结已有证据、结果及未完成项。{ledger_report}如需继续，可运行 `lyon -c -p \"继续\"` 续跑。"
                );
                let wrap_history = prune_stale_tool_outputs_if_large(messages);
                let wrap_eff = wrap_history.as_deref().unwrap_or(messages);
                let wrap = if defer_body {
                    verified_wrap_up(&model, wrap_eff, tx, wrap_prompt).await
                } else {
                    model.complete_with_hint(wrap_eff, &[], tx, Some(wrap_prompt)).await
                };
                let mut wrap_msg = match wrap {
                    Ok((reply, used)) => {
                        let mut usage = self.inner.usage.lock().await;
                        *usage = usage.saturating_add(&used);
                        if used.prompt > 0 {
                            self.inner
                                .last_context_tokens
                                .store(used.prompt, Ordering::Relaxed);
                        }
                        reply
                    },
                    Err(_) => {
                        let text = format!("已达到工具上限（{tool_limit} 次）。{ledger_report}\n可用 lyon -c -p \"继续\" 续跑。");
                        if !defer_body {
                            tx.send(Event::Delta(text.clone())).await?;
                        }
                        json!({"role":"assistant", "content":text})
                    }
                };
                if !defer_body && !cleanup.is_empty() {
                    tx.send(Event::Delta(format!("\n\n{}", cleanup.join("\n")))).await?;
                }
                if let Some(gate) = &check {
                    if let Some((_, write)) = &mut turn {
                        write.verdict = gate.verdict();
                    }
                    append_verification(&mut wrap_msg, gate, cleanup);
                } else {
                    append_report(&mut wrap_msg, &cleanup);
                }
                messages.push(wrap_msg);
                return Ok(());
            }
            let mut read_thrash_note: Option<&'static str> = None;
            let batch_has_edit = pending.iter().any(|(_, n, _)| {
                matches!(
                    n.as_str(),
                    "office_create" | "write_file" | "edit_file" | "apply_patch"
                )
            });
            if batch_has_edit {
                seen_read_calls.clear();
                consecutive_read_calls = 0;
            } else if edit_requested {
                for (_, n, a) in &pending {
                    if is_read_only_tool(n, a) && !check.as_ref().is_some_and(|g| g.verification_call(n, a)) {
                        let count = seen_read_calls.entry((n.clone(), a.clone())).or_insert(0);
                        *count += 1;
                        consecutive_read_calls += 1;
                        if *count >= 2 && (!relaxed || (*count >= 3 && reminded.insert("repeat_read"))) {
                            read_thrash_note = Some("[lyon guard] 相同查询已执行多次，请复用已有结果或换个角度补充证据。");
                        } else if !relaxed && !wrote_code && consecutive_read_calls >= 12 && consecutive_read_calls % 6 == 0 {
                            read_thrash_note = Some("[lyon guard] 已连续查询 12 次以上，请聚焦原任务，优先补齐关键证据并留出总结时间。");
                        }
                    }
                }
            }
            if !relaxed && guard_on && !batch_has_edit && !budget_reminded && budget_stage(charged, tool_limit).is_some() {
                budget_reminded = true;
                read_thrash_note = Some(BUDGET_REMIND_NOTE);
            }
            let positions: HashMap<String, usize> = pending
                .iter()
                .enumerate()
                .map(|(index, (id, _, _))| (id.clone(), index))
                .collect();
            latest = messages.len();
            if defer_body {
                filter_verification_body(&mut assistant, false);
            }
            messages.push(assistant);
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
                    (None, Err(error)) => (
                        format!(
                            "{title} · error: {}",
                            shield(&one_line(&error.to_string()), key)
                        ),
                        false,
                        Vec::new(),
                    ),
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
        let report = ledger_report(&ledger, tasks_incomplete, &failed_checks);
        let (reason, explanation) = if stalled {
            ("no_progress", format!("检测到重复查询循环（阈值 {IDLE_BATCHES} 批），已停止空转。请复用已有结果，改查其他证据或等待任务状态变化后再继续。"))
        } else {
            ("step_limit", format!("本轮已达 {max_steps} 步。"))
        };
        if let Some((_, write)) = &mut turn { write.stop_reason = Some(reason); }
        if parent.is_some() { return Err("incomplete: step_limit".into()); }
        let mut summary = json!({"role":"assistant", "content":format!(
            "{explanation}{report}\n可用 lyon -c -p \"继续\" 续跑。"
        )});
        append_report(&mut summary, &scratch.finish(tools.as_ref().and_then(Tools::session_tmp)));
        if let Some(gate) = &mut check {
            let _ = self.review_check(gate, &request, tx).await;
            if let Some((_, write)) = &mut turn {
                write.verdict = gate.verdict();
            }
            append_report(&mut summary, &[gate.report()]);
        } else {
            tx.send(Event::Delta(summary["content"].as_str().unwrap().to_owned())).await?;
        }
        messages.push(summary);
        Ok(())
    }
}
