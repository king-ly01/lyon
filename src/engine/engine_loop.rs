use super::*;

impl Engine {
    pub fn new(model: Model, store: Store, tools: Option<Tools>, jobs: usize) -> Result<Self> {
        if jobs == 0 || jobs > Semaphore::MAX_PERMITS {
            return Err("jobs must be between 1 and Semaphore::MAX_PERMITS".into());
        }
        let policy = crate::scheduler::Policy::fixed(jobs);
        Ok(Self {
            policy,
            requests: crate::scheduler::Gate::new(policy),
            providers: Arc::default(),
            agent_slots: crate::scheduler::Gate::new(policy),
            budget: None,
            routed: None,
            role: None,
            structured_tasks: false,
            verification: verification::Config::default(),
            vision: None,
            review: None,
            local: None,
            approvals: None,
            questions: None,
            plan: false,
            accept_edits: false,
            permissions: Permissions::default(),
            use_session_policy: false,
            effort: model.effort,
            continue_budget: Arc::new(AtomicBool::new(false)),
            explicit_off: model.explicit_off,
            thinking: true,
            isolated_workspace: false,
            parent_rule_root: None,
            tools,
            commit: None,
            cancel: Arc::new(Notify::new()),
            steering: SteeringChannel::from_env(),
            handoff: Arc::new(std::sync::Mutex::new(None)),
            running_agents: None,
            running_id: None,
            peer: None,
            peer_session: None,
            peer_workspace: None,
            active_model: None,
            swarm_role: None,
            status: None,
            compact_bytes: 0,
            agents: 0,
            max_tool_calls: DEFAULT_TOOL_CEILING,
            explicit_tool_limit: false,
            cost_limit: 0,
            cost_in_per_ktok: 0,
            cost_out_per_ktok: 0,
            turn_timeout: None,
            default_requests: true,
            outer_fallback: false,
            max_read_calls: None,
            files: Arc::new(std::sync::Mutex::new(Vec::new())),
            hooks: Arc::new(Hooks::default()),
            agent: None,
            child_budget: None,
            background: Arc::new(background::Tasks::persisting(&store)),
            inner: Arc::new(Inner {
                mcp: crate::mcp::RegistryCache::default(),
                approval_slot: Mutex::new(()),
                prompt_next_shell: Default::default(),
                grants: std::sync::Mutex::default(),
                carried_delegation_approvals: std::sync::Mutex::default(),
                unsandboxed_sessions: std::sync::Mutex::default(),
                session_policy: std::sync::Mutex::default(),
                pending_preset: std::sync::Mutex::default(),
                midturn_override: std::sync::Mutex::default(),
                applied_preset: std::sync::Mutex::default(),
                usage: Mutex::default(),
                last_context_tokens: std::sync::atomic::AtomicU64::new(0),
                model,
                store,
                tool_slots: Semaphore::new(16),
                build_slots: Semaphore::new(2),
                git_slots: Semaphore::new(2),
                sessions: Mutex::new(HashMap::new()),
                touched: Mutex::default(),
                checkpoints: std::sync::Mutex::default(),
                system_prompts: std::sync::Mutex::default(),
                kv_cache_guards: std::sync::Mutex::default(),
                wakeup_loop: std::sync::Mutex::default(),
                turn_active: std::sync::Mutex::default(),
                turn_last: std::sync::Mutex::default(),
            }),
        })
    }

    pub(crate) fn prompt_next_shell(&self, session: &str, enabled: bool) {
        let mut pending = self.inner.prompt_next_shell.lock().unwrap();
        if enabled {
            pending.insert(session.to_owned());
        } else {
            pending.remove(session);
        }
    }

    pub(crate) fn diag_begin(&self, session: &str, sandbox: &str, network: &str) {
        self.inner.turn_active.lock().unwrap().insert(
            session.to_owned(),
            crate::doctor::TurnDiagnostics::new(session, sandbox, network),
        );
    }

    pub(crate) fn diag_update(&self, session: &str, update: impl FnOnce(&mut crate::doctor::TurnDiagnostics)) {
        if let Some(diag) = self.inner.turn_active.lock().unwrap().get_mut(session) {
            update(diag);
        }
    }

    pub(crate) fn last_turn_diagnostics(&self, session: Option<&str>) -> Option<crate::doctor::TurnDiagnostics> {
        let session = session?;
        let last = self.inner.turn_last.lock().unwrap();
        last.iter().rev().find(|(key, _)| key == session).map(|(_, diag)| diag.clone())
    }

    pub(crate) fn active_turn_diagnostics(&self, session: Option<&str>) -> Option<crate::doctor::TurnDiagnostics> {
        let session = session?;
        let mut active = self.inner.turn_active.lock().unwrap();
        active.get_mut(session).map(|diag| {
            diag.elapsed_ms = diag.elapsed_ms.max(1);
            diag.clone()
        })
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn test_publish_turn_diag(
        &self,
        session: &str,
        state: &str,
        stop_reason: &str,
        sandbox: &str,
        network: &str,
        tools: &[(&str, bool)],
        approval_wait_ms: u64,
    ) {
        self.diag_begin(session, sandbox, network);
        self.diag_update(session, |diag| {
            diag.steps = 2;
            diag.approval_wait_ms = approval_wait_ms;
            for &(name, ok) in tools {
                diag.record_tool(name, 4, ok);
            }
        });
        if let Some(mut diag) = self.inner.turn_active.lock().unwrap().remove(session) {
            diag.elapsed_ms = 25;
            diag.complete(state, stop_reason);
            let mut last = self.inner.turn_last.lock().unwrap();
            last.retain(|(key, _)| key != session);
            last.push((session.to_owned(), diag));
        }
    }

    pub(crate) fn clear_grants(&self, session: &str) {
        self.prompt_next_shell(session, false);
        self.inner.grants.lock().unwrap().retain(|(granted_session, _)| granted_session != session);
        self.inner.unsandboxed_sessions.lock().unwrap().remove(session);
    }

    pub(crate) fn task_notice(&self, session: &str) -> Option<String> {
        self.background.take_notice(session)
    }

    pub(crate) async fn drain_tasks(&self, session: &str) -> Vec<serde_json::Value> {
        self.background.drain_session(session).await
    }

    #[cfg(all(test, unix))]
    pub(crate) async fn start_fork_fixture(&self, session: &str, tools: &Tools) -> Result<String> {
        self.background.call(session, tools, "background_run",
            r#"{"command":"while [ ! -f resume56 ]; do sleep 0.02; done; echo once >> proof56"}"#).await
    }

    pub(crate) fn clear_tasks(&self, session: &str) {
        for warning in self.background.clear(session) {
            if self.status.is_some() {
                self.notice(&warning);
            } else {
                eprintln!("[lyon] {warning}");
            }
        }
        self.clear_session_access(session);
    }

    pub(crate) fn clear_session_access(&self, session: &str) {
        self.clear_grants(session);
        self.stop_wakeup_loop(session);
        let mut policy = self.inner.session_policy.lock().unwrap();
        if let Some(SessionPolicy::Active {
            session: bound,
            base_permissions,
            ..
        }) = policy.as_ref()
            && (bound.is_none() || bound.as_deref() == Some(session))
        {
            *policy = Some(SessionPolicy::Cleared {
                base_permissions: *base_permissions,
            });
        }
    }

    /// Starts the wakeup ticker for `session` (AGY-GAP-07): the dispatcher fires due
    /// alarms on its own and announces each fired batch on the status channel, so a
    /// scheduled wakeup never waits for an explicit `read_messages`. Starting it for a
    /// different session halts the ticker bound to the previous one; asking again for
    /// the same session leaves the running ticker alone.
    pub(crate) fn start_wakeup_loop(&self, session: &str) -> Result<()> {
        let session = self.peer_session.as_deref().unwrap_or(session);
        let mut current = self.inner.wakeup_loop.lock().unwrap();
        if current.as_ref().is_some_and(|running| running.session == session) {
            return Ok(());
        }
        *current = None;
        let handle = tokio::runtime::Handle::try_current()
            .map_err(|_| "the wakeup loop needs a tokio runtime")?;
        let store = mailbox::Store::open_in(self.inner.store.directory(), session, &self.subagent_workspace())?;
        let dispatcher = mailbox::WakeupDispatcher::new(store, WAKEUP_TICK_MS);
        let (stop, stop_rx) = tokio::sync::watch::channel(false);
        let status = self.status.clone();
        let bound = session.to_owned();
        let label = bound.clone();
        let task = handle.spawn(async move {
            let _ = dispatcher
                .run(stop_rx, crate::log::now_ms, move |fired| {
                    for (peer, wakeups) in fired {
                        let reasons: Vec<&str> = wakeups
                            .iter()
                            .map(|wakeup| wakeup.reason.as_str())
                            .filter(|reason| !reason.is_empty())
                            .collect();
                        crate::log::record(
                            "info",
                            "wakeup_fired",
                            serde_json::json!({"session": label, "peer": peer, "reason_count": reasons.len()}),
                        );
                        if let Some(tx) = &status {
                            let line = format!("wakeup {peer} {}", reasons.join("; "));
                            let safe: String =
                                line.trim_end().chars().filter(|c| !c.is_control()).take(240).collect();
                            let _ = tx.try_send(safe);
                        }
                    }
                })
                .await;
        });
        *current = Some(WakeupLoop { session: bound, stop, task });
        Ok(())
    }

    /// Halts the wakeup ticker only when it is bound to `session`, so ending access
    /// to one session never silences the ticker of the session that replaced it.
    pub(crate) fn stop_wakeup_loop(&self, session: &str) {
        let session = self.peer_session.as_deref().unwrap_or(session);
        let mut current = self.inner.wakeup_loop.lock().unwrap();
        if current.as_ref().is_some_and(|running| running.session == session) {
            *current = None;
        }
    }

    /// Token usage reported by the provider so far, turns and compaction alike.
    pub async fn usage(&self) -> Usage {
        *self.inner.usage.lock().await
    }

    /// Actual input token occupancy reported by the latest request (current context
    /// window size, not cumulative session totals).
    pub fn context_tokens(&self) -> u64 {
        self.inner.last_context_tokens.load(Ordering::Relaxed)
    }

    /// Resets the observed context-window occupancy (e.g. when switching/clearing session).
    pub fn reset_context_tokens(&self) {
        self.inner.last_context_tokens.store(0, Ordering::Relaxed);
    }

    /// Records the turn's frozen prefix (`system_prompt` + active tool definitions + `model_name`)
    /// into the persistent per-session `KvCachePrefixGuard` so prefix stability and cache reuse
    /// are measured across turns rather than discarded after a single call.
    pub(crate) fn record_kv_cache_prefix(
        &self,
        session_key: &str,
        system_prompt: &str,
        definitions: &[Value],
        model_name: &str,
        tail: &[Value],
    ) -> (String, u64, u64, f64) {
        let schemas: Vec<(String, Value)> = definitions
            .iter()
            .filter_map(|d| d["function"]["name"].as_str().map(|n| (n.to_owned(), d.clone())))
            .collect();
        let candidate = lyon_ai::KvCachePrefixGuard::freeze(system_prompt, schemas, model_name);
        let mut map = self
            .inner
            .kv_cache_guards
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if map.len() >= 64 && !map.contains_key(session_key) {
            map.clear();
        }
        let replace = map
            .get(session_key)
            .is_none_or(|existing| existing.prefix_hash() != candidate.prefix_hash());
        if replace {
            map.insert(session_key.to_owned(), candidate);
        }
        let entry = map.get_mut(session_key).expect("kv_cache_guard inserted");
        let _ = entry.assemble(tail);
        let (hits, total) = entry.counts();
        (entry.prefix_hash().to_owned(), hits, total, entry.reuse_rate())
    }

    #[cfg(test)]
    pub(crate) fn kv_cache_stats(&self, session_key: &str) -> Option<(String, u64, u64, f64)> {
        let map = self
            .inner
            .kv_cache_guards
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.get(session_key).map(|g| {
            let (hits, total) = g.counts();
            (g.prefix_hash().to_owned(), hits, total, g.reuse_rate())
        })
    }

    /// Continues the token count of `previous`: an engine rebuilt by `/models`, `/connect`
    /// or `/cd` belongs to the same run, so its totals do not start over at zero.
    pub async fn inherit_usage(&self, previous: &Engine) {
        let usage = previous.usage().await;
        *self.inner.usage.lock().await = usage;
        self.inner
            .last_context_tokens
            .store(previous.context_tokens(), Ordering::Relaxed);
    }

    pub(crate) fn inherit_session(&mut self, previous: &Engine, session: Option<&str>) -> bool {
        // The replacement engine shares the previous engine's boundary slot, so a turn
        // still running on the old engine consumes the switch that was selected last.
        self.handoff = previous.handoff.clone();
        let Some(session) = session.filter(|s| !s.is_empty()) else { return false };
        pub(crate) fn workspace(engine: &Engine) -> Option<&Tools> {
            engine.tools.as_ref().or_else(|| engine.local.as_ref().map(|local| &local.root))
        }
        let Some((next, old)) = workspace(self).zip(workspace(previous)) else { return false };
        if next.root_path() != old.root_path() || next.extra_dirs() != old.extra_dirs()
            || self.inner.store.directory() != previous.inner.store.directory()
        {
            return false;
        }
        self.background = previous.background.clone();
        if let Some(history) = previous.inner.checkpoints.lock().unwrap().remove(session) {
            self.inner.checkpoints.lock().unwrap().insert(session.to_owned(), history);
        }
        if previous.inner.prompt_next_shell.lock().unwrap().remove(session) {
            self.prompt_next_shell(session, true);
        }
        if previous.inner.unsandboxed_sessions.lock().unwrap().contains(session) {
            self.inner.unsandboxed_sessions.lock().unwrap().insert(session.to_owned());
        }
        let grants = previous.inner.grants.lock().unwrap();
        self.inner.grants.lock().unwrap().extend(
            grants.iter().filter(|(id, _)| id == session).cloned(),
        );
        true
    }

    pub fn with_tools(&self, tools: Tools) -> Self {
        Self {
            hooks: Arc::new(self.hooks().in_workspace(tools.root_path())),
            local: None,
            approvals: None,
            questions: None,
            isolated_workspace: true,
            tools: Some(tools),
            ..self.clone()
        }
    }

    /// Replaces the workspace the file tools resolve from, keeping grants, usage, hooks and
    /// the agent; unlike a full rebuild nothing else changes.
    pub fn with_workspace(&self, tools: Tools) -> Self {
        let mut next = self.clone();
        if let Some(local) = &mut next.local {
            local.root = tools.clone();
        }
        next.tools = Some(tools);
        next
    }

    /// Replaces the tool lifecycle hooks for this engine and every clone made from it.
    pub fn with_hooks(&self, hooks: Hooks) -> Self {
        Self {
            hooks: Arc::new(hooks),
            ..self.clone()
        }
    }

    pub fn hooks(&self) -> Hooks {
        (*self.hooks).clone()
    }

    /// Selects the custom agent whose prompt and effort the model gets from now on.
    pub fn with_agent(&self, agent: Option<Agent>) -> Self {
        Self {
            agent: agent.map(Arc::new),
            ..self.clone()
        }
    }

    pub fn agent(&self) -> Option<Agent> {
        self.agent.as_ref().map(|agent| (**agent).clone())
    }

    /// The files the file tools read or wrote during `session`, sorted and deduplicated.
    pub async fn touched(&self, session: &str) -> Vec<String> {
        self.inner
            .touched
            .lock()
            .await
            .get(session)
            .map(|set| set.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Records a file the tools read or wrote for the session's `/open` list.
    pub(crate) async fn touch(&self, session: &str, path: &str) {
        self.inner
            .touched
            .lock()
            .await
            .entry(session.to_owned())
            .or_default()
            .insert(path.to_owned());
    }

    #[cfg(test)]
    pub(crate) fn workspace(&self) -> Option<&Tools> {
        self.tools.as_ref()
    }

    pub fn local(mut self, root: Tools) -> Self {
        self.local = Some(Local { root });
        self
    }

    /// Runs with these permissions from now on.
    pub fn with_permissions(self, permissions: Permissions) -> Self {
        Self {
            permissions,
            plan: permissions.mode == Mode::Plan,
            use_session_policy: false,
            ..self
        }
    }

    /// Replaces the permissions of this engine; the plan flag follows the mode.
    pub fn set_permissions(&mut self, permissions: Permissions) {
        self.plan = permissions.mode == Mode::Plan;
        self.permissions = permissions;
        self.use_session_policy = false;
    }

    /// Resolves effective permissions for `session`, ensuring session-scoped policy
    /// overrides never leak to another session or detached run.
    pub(crate) fn shell_granted(&self, session: &str) -> bool {
        self.inner.grants.lock().unwrap().contains(&(session.to_owned(), "shell".to_owned()))
    }

    /// Queues a tightening preset requested while a turn was busy: it takes effect at the
    /// next tool authorization boundary inside that turn, never between a detached child's
    /// calls, and never as a loosening one.
    pub(crate) fn queue_preset(&self, preset: crate::permissions::Preset, permissions: Permissions) {
        *self.inner.pending_preset.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some((preset, permissions));
    }

    #[cfg(test)]
    pub(crate) fn pending_preset(&self) -> Option<(crate::permissions::Preset, Permissions)> {
        *self.inner.pending_preset.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The preset applied at the last boundary, once, so the session settings catch up.
    pub(crate) fn take_applied_preset(&self) -> Option<(crate::permissions::Preset, Permissions)> {
        self.inner.applied_preset.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take()
    }

    /// Applies a queued preset before a tool is authorized. The audit row is written here,
    /// where the policy really changes.
    pub(crate) fn apply_pending_preset(&self) -> bool {
        let pending = self.inner.pending_preset.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
        let Some((preset, permissions)) = pending else { return false };
        *self.inner.midturn_override.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(permissions);
        *self.inner.applied_preset.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some((preset, permissions));
        let _ = self.inner.store.audit(&serde_json::json!({
            "time_ms": crate::log::now_ms(), "stage": "permission_change", "attempt": next_attempt(),
            "setting": "session_preset", "value": crate::label(preset), "outcome": "applied"
        }));
        true
    }

    pub(crate) fn effective_permissions(&self, session: Option<&str>) -> Permissions {
        if let Some(applied) = *self.inner.midturn_override.lock().unwrap_or_else(std::sync::PoisonError::into_inner) {
            return applied;
        }
        if !self.use_session_policy {
            return self.permissions;
        }
        let mut policy = self.inner.session_policy.lock().unwrap();
        let mut resolved = match policy.as_mut() {
            Some(SessionPolicy::Active {
                session: bound,
                override_permissions,
                base_permissions,
            }) => match session {
                Some(id) => {
                    if bound.is_none() {
                        *bound = Some(id.to_owned());
                    }
                    if bound.as_deref() == Some(id) {
                        *override_permissions
                    } else {
                        *base_permissions
                    }
                }
                None => *base_permissions,
            },
            Some(SessionPolicy::Cleared { base_permissions }) => *base_permissions,
            None => self.permissions,
        };
        if self.plan {
            resolved.mode = Mode::Plan;
        }
        resolved
    }

    pub fn with_approvals(mut self, tx: mpsc::Sender<Approval>) -> Self {
        self.approvals = Some(tx);
        self
    }

    /// Where `ask_question` reaches the user; only a live display installs it.
    pub fn with_questions(mut self, tx: mpsc::Sender<Question>) -> Self {
        self.questions = Some(tx);
        self
    }

    /// Asks the user to choose; the turn waits for the reply, which is the chosen
    /// text or, when the user cancels or the display goes away, a cancellation the
    /// model can read like any other tool result.
    pub(crate) async fn ask_user(&self, args: &str) -> Result<String> {
        let call = Call::parse(args);
        let question = call
            .text("question")
            .map(str::trim)
            .filter(|question| !question.is_empty())
            .ok_or("ask_question: question is required")?;
        let mut options = Vec::new();
        if let Some(items) = call.args["options"].as_array() {
            options.extend(
                items
                    .iter()
                    .filter_map(|item| item.as_str())
                    .map(str::trim)
                    .filter(|option| !option.is_empty()),
            );
        }
        if !(2..=9).contains(&options.len()) {
            return Err("ask_question: 2 to 9 non-empty options are required".into());
        }
        let multi = call.args["multi_select"].as_bool().unwrap_or(false);
        let Some(tx) = &self.questions else {
            return Err("ask_question is only available in a live session".into());
        };
        let key = self.inner.model.key.as_deref();
        let (reply, rx) = oneshot::channel();
        let sent = tx
            .send(Question {
                question: safe_text(&one_line(question), key),
                options: options
                    .iter()
                    .map(|option| safe_text(&one_line(option), key))
                    .collect(),
                multi,
                reply,
            })
            .await
            .is_ok();
        let answer = if sent { rx.await.ok().flatten() } else { None };
        Ok(answer.unwrap_or_else(|| CANCELLED_QUESTION.into()))
    }

    #[cfg(test)]
    pub(crate) async fn authorize(&self, session: &str, name: &str, args: &str) -> bool {
        self.check_permission(session, name, args).await.unwrap()
    }

    #[cfg(test)]
    pub(crate) async fn check_permission(&self, session: &str, name: &str, args: &str) -> Result<bool> {
        self.check_bound_permission(session, name, args, None).await
    }

    #[cfg(test)]
    pub(crate) async fn check_bound_permission(&self, session: &str, name: &str, args: &str, mcp_identity: Option<&str>) -> Result<bool> {
        Ok(matches!(self.authorize_call(session, name, args, mcp_identity, SandboxChoice::None, None).await?, Permit::Normal(_)))
    }

    pub(crate) async fn authorize_call(
        &self,
        session: &str,
        name: &str,
        args: &str,
        mcp_identity: Option<&str>,
        sandbox_choice: SandboxChoice,
        audit_id: Option<u64>,
    ) -> Result<Permit> {
        self.authorize_with(session, name, args, None, true, mcp_identity, sandbox_choice, audit_id).await
    }

    /// The dispatcher approved this exact delegation call (a writable child is authorized
    /// as a write there); the delegation consumes it instead of asking for the same
    /// capability twice.
    pub(crate) fn carry_delegation_approval(&self, name: &str, args: &str) {
        self.inner.carried_delegation_approvals.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(format!("{name}:{args}"));
    }

    pub(crate) fn take_carried_delegation_approval(&self, name: &str, args: &str) -> bool {
        self.inner.carried_delegation_approvals.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&format!("{name}:{args}"))
    }

    /// Resolve one capability a child is about to receive (`write` or `shell`) at the level
    /// the delegation cap settled on. With `prompt` the user may be asked; without it only
    /// an existing rule, grant, global approval or autosafe can let the capability through.
    pub(crate) async fn approve_delegation(
        &self,
        session: Option<&str>,
        name: &str,
        args: &str,
        class: &'static str,
        level: Level,
        prompt: bool,
    ) -> Result<Permit> {
        self.authorize_with(session.unwrap_or_default(), name, args, Some((level, class)), prompt, None, SandboxChoice::None, None).await
    }

    /// `class_override` lets `delegate`/`orchestrate` ask for the class of the child
    /// capability they are about to hand out (write or shell) at the level the
    /// delegation cap settled on, so session grants and global approvals match by class.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn authorize_with(
        &self,
        session: &str,
        name: &str,
        args: &str,
        class_override: Option<(Level, &'static str)>,
        allow_prompt: bool,
        mcp_identity: Option<&str>,
        sandbox_choice: SandboxChoice,
        audit_id: Option<u64>,
    ) -> Result<Permit> {
        self.apply_pending_preset();
        let session_id = (!session.is_empty()).then_some(session);
        let permissions = self.effective_permissions(session_id);
        // Semantic search launches a workspace-configured executable and needs workspace
        // write access, so it requires two capabilities at once: the stricter one is the
        // primary class, the other stays required through `extra` and is checked on its own.
        let (level, class, extra) = match name {
            _ if is_semantic_grep(name, args) => {
                if permissions.write >= permissions.shell {
                    (permissions.write, "write", Some((permissions.shell, "shell")))
                } else {
                    (permissions.shell, "shell", Some((permissions.write, "write")))
                }
            }
            _ if READ_TOOLS.contains(&name) => (permissions.read, "read", None),
            "recall_memory" => (permissions.read, "read", None),
            _ if WRITE_TOOLS.contains(&name) => (permissions.write, "write", None),
            "remember" | "screenshot" => (permissions.write, "write", None),
            // Read-only delegation is covered by the read level; a writable task or an
            // explicit capability is asked for through `class_override` below, so these
            // names must never fall through to the `builtin` catch-all.
            "delegate" | "orchestrate" if Call::parse(args).args["writable"] == true
                || Call::parse(args).args["tasks"].as_array().is_some_and(|tasks| tasks.iter().any(|t| t["writable"] == true)) =>
            {
                (permissions.write, "write", None)
            }
            "delegate" | "orchestrate" => (permissions.read, "read", None),
            "manage_task" if Call::parse(args).text("action").is_some_and(|a| a == "subagents" || is_mailbox_action(a)) => (permissions.read, "read", None),
            "shell" | "background_run" | "manage_task" | "desktop_windows" | "desktop_observe" | "desktop_act" | "desktop_action" | "desktop_reflex" => (permissions.shell, "shell", None),
            "web_fetch" | "web_search" | "browser" => (permissions.web, "web", None),
            _ if name.starts_with("mcp__") => (permissions.mcp, name, None),
            _ => return Ok(Permit::Normal("builtin")),
        };
        let (level, class, extra) = match class_override {
            Some((level, class)) => (level, class, None),
            None => (level, class, extra),
        };
        // Every capability the call needs faces the policy gates, not only the primary one.
        pub(crate) fn denied(level: Level, class: &str, permissions: &Permissions) -> bool {
            level == Level::Deny
                || (permissions.mode == Mode::Plan && class != "read")
                || (class == "write"
                    && permissions.effective_sandbox() == crate::sandbox::SandboxPolicy::ReadOnly)
        }
        if denied(level, class, &permissions)
            || extra.is_some_and(|(level, class)| denied(level, class, &permissions))
        {
            return Ok(Permit::PolicyDenied);
        }
        // Semantic search needs both capabilities at once, and each keeps its own level and
        // session grant: neither an `Allow` level nor a grant for the primary class covers the
        // other. When the second one still lacks consent, each capability is asked for on its
        // own named prompt, so a `Session` answer can only ever grant the capability the user
        // was actually shown, never the other one as well.
        if let Some((extra_level, extra_class)) = extra {
            let extra_granted = session_id.is_some_and(|id| {
                self.inner.grants.lock().unwrap().contains(&(id.to_owned(), extra_class.to_owned()))
            });
            if extra_level != Level::Allow && !extra_granted {
                let primary = self
                    .authorize_one(session, name, args, level, class, Some(class), allow_prompt, mcp_identity, sandbox_choice, audit_id)
                    .await?;
                if !matches!(primary, Permit::Normal(_)) {
                    return Ok(primary);
                }
                let second = self
                    .authorize_one(session, name, args, extra_level, extra_class, Some(extra_class), allow_prompt, mcp_identity, sandbox_choice, audit_id)
                    .await?;
                return Ok(if matches!(second, Permit::Normal(_)) { primary } else { second });
            }
        }
        // The remaining capability always names itself: with the other one already allowed or
        // granted, a query-only prompt would let a `Session` answer complete the privilege
        // pair without the user ever seeing which capability it granted.
        let capability_label = class_override
            .map(|(_, capability)| capability)
            .or_else(|| is_semantic_grep(name, args).then_some(class));
        self.authorize_one(session, name, args, level, class, capability_label, allow_prompt, mcp_identity, sandbox_choice, audit_id)
            .await
    }

    /// One capability, one consent: the shared authorization body. A call needing a second
    /// capability runs through here once per capability, each with its own grant and prompt.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn authorize_one(
        &self,
        session: &str,
        name: &str,
        args: &str,
        level: Level,
        class: &str,
        capability_label: Option<&str>,
        allow_prompt: bool,
        mcp_identity: Option<&str>,
        sandbox_choice: SandboxChoice,
        audit_id: Option<u64>,
    ) -> Result<Permit> {
        let session_id = (!session.is_empty()).then_some(session);
        let permissions = self.effective_permissions(session_id);
        if (WRITE_TOOLS.contains(&name) || name == "screenshot")
            && let Some(tools) = &self.tools
            && patch_paths(name, &Call::parse(args)).iter().any(|path| rules::protected(tools, path))
        {
            return Err("Permission settings can only be edited outside file tools".into());
        }
        let root = self.parent_rule_root.as_deref().or_else(|| self.tools.as_ref().map(Tools::root_path));
        let mcp = name.starts_with("mcp__");
        let bound = mcp_identity.and_then(|digest| rules::bound_mcp(name, digest));
        let target = bound.clone().or_else(|| rules::target(name, args));
        let rule_call = rules::Call::for_tools(name, args, target.clone(), self.tools.as_ref());
        let resolve = || rule_call.resolve(root);
        let grant = session_id.map(|id| (id.to_owned(), bound.as_deref().unwrap_or(class).to_owned()));
        // Parallel waves can now include exact asks. Re-evaluate after waiting for the UI.
        let mut prompt_once = false;
        let eligible = sandbox_choice != SandboxChoice::None;
        // `/permissions once` covers the next call that is not a plain read, whichever tool
        // it is: a write that global approval would let through is still the call the user
        // meant to see first. Child agents share the flag but have nobody to ask, so they
        // leave it for the terminal that set it.
        let once_covered = class != "read" && self.approvals.is_some();
        let mut slot = None;
        let shell_blocked = || {
            let current = self.effective_permissions(session_id);
            current.mode == Mode::Plan || current.shell == Level::Deny
        };
        let (tx, force_ask, allow_session) = loop {
            let policy = resolve()?;
            if policy == Some(Level::Deny) || (eligible && slot.is_some() && shell_blocked()) {
                return Ok(Permit::PolicyDenied);
            }
            if (permissions.autosafe || crate::permissions::global_auto())
                && matches!(name, "shell" | "background_run")
                && let Some(command) = Call::parse(args).text("command")
                && let Some(hit) = crate::permissions::autosafe::evaluate_danger(command)
            {
                return Err(hit.into());
            }
            if once_covered && slot.is_none() {
                prompt_once = session_id.is_some_and(|id| {
                    self.inner.prompt_next_shell.lock().unwrap().remove(id)
                });
            }
            if permissions.autosafe && !prompt_once {
                // A blocked sandbox is not an invitation to silently escape it.
                return Ok(if sandbox_choice.is_required() { Permit::PolicyDenied } else { Permit::Normal("autosafe") });
            }
            let allow_session = matches!(sandbox_choice, SandboxChoice::Required { allow_session: true })
                && policy != Some(Level::Ask)
                && !prompt_once
                && permissions.mode != Mode::Plan;
            if allow_session && session_id.is_some_and(|id| self.inner.unsandboxed_sessions.lock().unwrap().contains(id)) {
                return Ok(Permit::UnsandboxedSession("session_unsandboxed"));
            }
            if allow_session && crate::permissions::global_auto() {
                return Ok(Permit::UnsandboxedSession("global_auto_unsandboxed"));
            }
            let force_ask = sandbox_choice.is_required() || prompt_once || policy == Some(Level::Ask);
            // `accept_edits` covers file edits only: handing a child the write capability is
            // never implied by it, the user is asked (interactive) or refused (headless).
            if !force_ask
                && (level == Level::Allow || (self.accept_edits && WRITE_TOOLS.contains(&name)))
            {
                return Ok(Permit::Normal(if level == Level::Allow { "effective_policy" } else { "accept_edits" }));
            }
            if !force_ask
                && grant.as_ref().is_some_and(|g| self.inner.grants.lock().unwrap().contains(g))
            {
                return Ok(Permit::Normal("session_grant"));
            }
            let Some(tx) = self.approvals.as_ref().filter(|_| allow_prompt) else { return Ok(Permit::NoReviewer) };
            if !force_ask {
                if policy == Some(Level::Allow) { return Ok(Permit::Normal("rule")); }
                if permissions.mode != Mode::Plan && crate::permissions::global_auto() {
                    return Ok(Permit::Normal("global_auto"));
                }
            }
            if slot.is_some() { break (tx, force_ask, allow_session); }
            slot = Some(self.inner.approval_slot.lock().await);
        };
        let mut data = serde_json::from_str::<Value>(args).unwrap_or_default();
        let field = match name {
            "shell" | "background_run" => "command",
            "manage_task" => "action",
            "apply_patch" => "patch",
            "load_skill" => "name",
            "web_search" => "query",
            "web_fetch" => "url",
            "browser" => "action",
            "find_files" => "pattern",
            "grep_search" => "query",
            _ => "path",
        };
        let key = self.inner.model.key.as_deref();
        let summary = if name.starts_with("mcp__") || matches!(name, "delegate" | "orchestrate") {
            redact_arguments(&mut data);
            // A capability prompt names what the child would receive, not just the call.
            match capability_label {
                Some(capability) => format!("child {capability}: {data}"),
                None if matches!(name, "delegate" | "orchestrate") && class != "read" => format!("child {class}: {data}"),
                None => data.to_string(),
            }
        } else if name == "web_fetch" {
            // An invalid URL never reaches the prompt: the tool refuses it instead. A valid
            // one is shown as scheme, host, port and path, never its userinfo or query.
            match data["url"]
                .as_str()
                .and_then(|raw| crate::tools::web_url(raw).ok())
            {
                Some(url) => shield(&crate::tools::web_summary(&url), key),
                None => return Ok(Permit::Normal("invalid_url")),
            }
        } else {
            data[field]
                .as_str()
                .unwrap_or("?")
                .chars()
                .flat_map(char::escape_debug)
                .collect()
        };
        // Every prompt of a two-capability call names the capability it grants, even when the
        // other capability is already allowed or granted.
        let summary = match (is_semantic_grep(name, args), capability_label) {
            (true, Some(capability)) => format!("{capability}: {summary}"),
            _ => summary,
        };
        let summary = if sandbox_choice.is_required() && let Some(reason) = data["justification"].as_str() {
            format!("command: {summary} · justification: {}", reason.escape_debug())
        } else { summary };
        if sandbox_choice.is_required() && crate::progress::redact(&summary, key) != summary {
            return Err("Cannot approve a redacted command or justification".into());
        }
        if !self.hooks.is_empty() {
            let payload = json!({"class":class, "summary":shield(&one_line(&summary), key)});
            if let Some(reason) = self.hooks.run(HookEvent::PreApproval, name, &payload.to_string(), key).await {
                self.notice(&format!("pre_approval blocked {name}: {reason}"));
                return Ok(Permit::PolicyDenied);
            }
        }
        let rule = target.as_ref().filter(|s| !force_ask && (!mcp || bound.is_some()) && crate::progress::redact(s, key) == **s
            && self.routed.as_ref().is_none_or(|m| crate::progress::redact(s, m.key.as_deref()) == **s));
        let (reply, rx) = oneshot::channel();
        if tx
            .send(Approval {
                name: name.to_owned(),
                summary: crate::progress::redact(&summary, key),
                rule: rule.cloned(),
                once_only: force_ask,
                sandbox_choice: match sandbox_choice {
                    SandboxChoice::Required { .. } => SandboxChoice::Required { allow_session },
                    other => other,
                },
                reply: ApprovalReply::new(reply),
            })
            .await
            .is_err()
        {
            return Ok(Permit::NoReviewer);
        }
        let response = rx.await;
        let reviewer = response.as_ref().ok().map(|(_, origin)| *origin);
        let decision = response.map(|(decision, _)| decision);
        if let Some(attempt) = audit_id {
            self.inner.store.audit_async(json!({"time_ms":crate::log::now_ms(),"attempt":attempt,
                "stage":"review","tool":name,"reviewer_channel":reviewer,
                "session":short_prefix_hash(session),"decision":decision.as_ref().ok().map(|d|format!("{d:?}")),
                "local_only":sandbox_choice.is_required()})).await?;
        }
        crate::log::info("permission.review", json!({"session":short_prefix_hash(session),
            "operation":short_prefix_hash(args), "decision":format!("{:?}",decision.as_ref().ok()),
            "local_only":sandbox_choice.is_required()}));
        let current = resolve()?;
        if current == Some(Level::Deny) {
            return Err("A deny rule was added while awaiting approval; no approval saved".into());
        }
        if eligible && shell_blocked() {
            return Ok(Permit::PolicyDenied);
        }
        Ok(match decision {
            Ok(Decision::UnsandboxedOnce) if sandbox_choice != SandboxChoice::None => Permit::UnsandboxedOnce,
            Ok(Decision::UnsandboxedSession) if allow_session && current != Some(Level::Ask) && !session.is_empty() => {
                self.inner.unsandboxed_sessions.lock().unwrap().insert(session.to_owned());
                Permit::UnsandboxedSession("review_unsandboxed_session")
            }
            Ok(Decision::Once) if !sandbox_choice.is_required() => Permit::Normal("review_once"),
            Ok(Decision::Always) if !force_ask => {
                if current == Some(Level::Ask) {
                    return Err("An ask rule was added while awaiting approval; no approval saved".into());
                }
                let rule = rule.ok_or("Cannot persist this approval")?;
                let chinese = matches!(crate::i18n::current(), crate::i18n::Lang::ZhCn | crate::i18n::Lang::ZhTw);
                if let Err(error) = rules::remember(root, rule) {
                    self.notice(if chinese { "✗ 全局规则保存失败，本次未执行" } else { "✗ Global approval not saved; tool blocked" });
                    return Err(format!("Failed to save global approval: {error}").into());
                }
                self.notice(if chinese { "☑ 已保存全局允许规则" } else { "☑ Global approval saved" });
                Permit::Normal("review_always")
            }
            Ok(Decision::Session) if !force_ask && current != Some(Level::Ask) => {
                // Only the capability this prompt was about: every other one is asked for on
                // its own prompt.
                if let Some(grant) = grant {
                    self.inner.grants.lock().unwrap().insert(grant);
                }
                Permit::Normal("review_session")
            }
            Err(_) => Permit::NoReviewer,
            _ => Permit::Denied,
        })
    }

    pub(crate) fn model(&self) -> Model {
        let mut model = self.routed.as_deref().unwrap_or(&self.inner.model).clone();
        self.bind_limits(&mut model);
        let (effort, explicit_off) = self.agent.as_ref().and_then(|agent| agent.effort).map_or(
            (self.effort, self.explicit_off),
            |effort| (effort, effort == crate::Effort::None),
        );
        model.effort = effort;
        model.explicit_off = explicit_off;
        model
    }

    pub(crate) fn active_model(mut self, model: Model) -> Self {
        self.effort = model.effort;
        self.explicit_off = model.explicit_off;
        self.routed = Some(Arc::new(model));
        self
    }

    pub(crate) fn continuing_budget(mut self) -> Self {
        self.continue_budget = Arc::new(AtomicBool::new(true));
        self
    }

    pub(crate) fn bind_limits(&self, model: &mut Model) {
        model.admission = Some(self.requests.clone());
        model.budget = self.budget.clone();
        model.provider = Some(self.providers.lock().unwrap().entry(model.account_scope())
            .or_insert_with(|| crate::scheduler::Gate::new_provider(self.policy)).clone());
    }

    pub(crate) fn scheduled(mut self, policy: crate::scheduler::Policy) -> Self {
        self.default_requests = false;
        self.policy = policy;
        self.requests = crate::scheduler::Gate::new(policy);
        self.providers = Arc::default();
        self.agent_slots = crate::scheduler::Gate::new(policy);
        self
    }

    pub(crate) fn schedule_status(&self) -> String {
        let provider = self.providers.lock().unwrap().get(&self.inner.model.account_scope()).map_or(self.policy.provider_start(), |gate| gate.limit());
        format!("Schedule {} · agents {}/{} · HTTP {}/{} · tasks {} · requests {} · tokens {}", self.policy.mode, self.agent_slots.limit(), self.policy.ceiling, self.requests.limit().min(provider), self.policy.ceiling, self.agents, self.policy.requests, self.policy.tokens)
    }

    /// The session's settings: the levels come from `permissions`, the mode from
    /// `execution`, which `/mode` and the Tab switch change.
    pub(crate) fn options(mut self, settings: &crate::Settings) -> Self {
        // Settings were rebuilt from the session: nothing mid-turn survives that.
        *self.inner.midturn_override.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        *self.inner.pending_preset.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        self.accept_edits = settings.execution == crate::Execution::AcceptEdits;
        let cap = settings.agent.as_ref().and_then(|agent| agent.permissions.as_ref());
        let mut permissions = crate::execution_policy(settings.permissions, settings.execution);
        if let Some(cap) = cap {
            permissions = permissions.cap(cap);
        }
        if settings.session_policy {
            let mut base = crate::permissions::load(&settings.root, &settings.permission_cli)
                .unwrap_or(self.permissions);
            if let Some(cap) = cap {
                base = base.cap(cap);
            }
            *self.inner.session_policy.lock().unwrap() = Some(SessionPolicy::Active {
                session: None,
                override_permissions: permissions,
                base_permissions: base,
            });
            self.set_permissions(permissions);
            self.use_session_policy = true;
        } else {
            *self.inner.session_policy.lock().unwrap() = None;
            self.set_permissions(permissions);
        }
        self.effort = settings.effort;
        self.explicit_off = settings.model.explicit_off;
        self.thinking = settings.thinking;
        self.agents = settings.agents;
        self
    }

    pub fn planning(mut self) -> Self {
        self.set_permissions(Permissions {
            mode: Mode::Plan,
            ..self.permissions
        });
        self
    }

    pub fn reviewing(mut self) -> Self {
        self.local = None;
        self.planning()
    }

    /// Runs at `effort` whatever the session's setting says; `/boost` builds the engine
    /// of its one turn this way, and the session's own engine keeps its effort.
    pub fn effort(mut self, effort: crate::Effort) -> Self {
        self.effort = effort;
        self.explicit_off = effort == crate::Effort::None;
        self
    }

    pub async fn btw(&self, prompt: &str, tx: Events) -> Result<()> {
        let mut messages = vec![self.user_message(prompt, &[], None).0];
        let snapshot = self.request_snapshot();
        self.supervise(Box::pin(self.run_messages(&mut messages, &tx, None, None, None, snapshot)))
            .await
    }

    /// Files attached with `-f`, attached to the first turn of this engine only.
    pub fn with_files(self, files: Vec<String>) -> Self {
        *self
            .files
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = files;
        self
    }

    pub(crate) fn take_files(&self) -> Vec<String> {
        std::mem::take(
            &mut self
                .files
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    /// The user message for the model and the lighter text that is stored for it. The
    /// prompt alone, with its attachments: the workspace notes are never added here, so
    /// a new session sees nothing of the earlier ones unless the user asks for it.
    pub(crate) fn user_message(&self, prompt: &str, files: &[String], session: Option<&str>) -> (Value, String) {
        match &self.local {
            None => (json!({"role":"user","content":prompt}), prompt.to_owned()),
            Some(local) => {
                let (content, stored) = crate::context::compose_permitted(&local.root, prompt, files, self.effective_permissions(session).read == Level::Allow);
                (json!({"role":"user","content":content}), stored)
            }
        }
    }

    pub fn cancellable_job(&self) -> Self {
        Self {
            commit: Some(Arc::new(AtomicU8::new(RUNNING))),
            cancel: Arc::new(Notify::new()),
            steering: self.steering.new_inheriting(),
            running_agents: Some(Arc::default()),
            ..self.clone()
        }
    }

    pub fn steering(&self) -> &SteeringChannel {
        &self.steering
    }

    pub fn steer(
        &self,
        text: impl Into<String>,
        source: SteeringSource,
    ) -> std::result::Result<SteeringItem, &'static str> {
        self.steering.push_steer(text, source)
    }

    pub fn set_steer_mode(&self, mode: DeliveryMode) {
        self.steering.set_mode(mode);
    }

    /// Stages a model switch for the next request boundary of a running turn.
    pub(crate) fn stage_handoff(&self, model: Model) {
        let snapshot = RequestSnapshot::capture(model.clone(), model.effort, model.explicit_off);
        *self.handoff.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(snapshot);
    }

    pub(crate) fn take_handoff(&self) -> Option<RequestSnapshot> {
        self.handoff.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take()
    }

    /// Atomically selects the next request's model, effort and client without sharing a
    /// consumable slot between the primary engine and delegated clones.
    pub(crate) fn request_snapshot(&self) -> RequestSnapshot {
        let model = self.model();
        let own = RequestSnapshot::capture(model.clone(), model.effort, model.explicit_off);
        if let Some(snapshot) = self.take_handoff() {
            // A staged switch onto the model this engine already runs is consumed without
            // changing anything, so the engine's own effort (a per-turn `/boost`) applies.
            if !snapshot.same_model(&own) {
                return snapshot;
            }
        }
        own
    }

    /// Keep the live swarm row and the completion audit on the model a worker is really on.
    pub(crate) fn attribute_model(&self, name: &str) {
        if let Some(slot) = &self.active_model
            && let Ok(mut slot) = slot.lock()
        {
            *slot = Some(short_prefix_hash(name));
        }
        let (Some(registry), Some(id)) = (&self.running_agents, self.running_id) else { return };
        let key = self.routed.as_ref().and_then(|m| m.key.as_deref());
        let mut state = registry.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(a) = state.titles.get_mut(&id) {
            a.model = shield(name, key);
        }
    }

    pub(crate) fn track_agent(&self, title: &str, role: &str, model: &str) -> Option<RunningAgent<'_>> {
        let registry = self.running_agents.as_deref()?;
        let mut agents = registry.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        agents.next_id += 1;
        let id = agents.next_id;
        let stop = Arc::new(Notify::new());
        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        agents.titles.insert(
            id,
            AgentActivity {
                stop: stop.clone(),
                cancelled: cancelled.clone(),
                role: role.into(),
                model: model.into(),
                status: "running",
                tools_done: 0,
                tail: String::new(),
                title: title.to_owned(),
                started: Instant::now(),
                tools: BTreeMap::new(),
            },
        );
        Some(RunningAgent { registry, id, stop, cancelled })
    }

    pub(crate) fn update_agent_tool(&self, call: &str, tool: Option<&str>) {
        let (Some(registry), Some(id)) = (&self.running_agents, self.running_id) else { return };
        let mut agents = registry.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(agent) = agents.titles.get_mut(&id) {
            if let Some(tool) = tool {
                agent.tools.insert(call.to_owned(), tool.to_owned());
            } else {
                agent.tools_done += usize::from(agent.tools.remove(call).is_some());
            }
        }
    }

    pub(crate) fn running_agent_titles(&self) -> Vec<String> {
        let Some(registry) = &self.running_agents else {
            return Vec::new();
        };
        registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .titles
            .values()
            .map(|agent| {
                let tool = agent.tools.values().next().map(String::as_str).unwrap_or("…");
                format!("{}s {tool} · {}", agent.started.elapsed().as_secs(), agent.title)
            })
            .collect()
    }

    pub(crate) fn agent_counts(&self) -> (usize, usize) {
        self.running_agents.as_ref().map_or((0, 0), |registry| {
            let state = registry.lock().unwrap();
            (state.queued, state.completed)
        })
    }

    pub fn with_review_models(mut self, vision: Option<Model>, review: Option<Model>) -> Self {
        self.vision = vision.map(Arc::new);
        self.review = review.map(Arc::new);
        self
    }

    pub fn with_verification(mut self, quality: &str, verify: &str) -> Self {
        self.verification = verification::Config::new(quality, verify);
        self
    }

    pub(crate) fn elastic_parent(&self) -> bool {
        !self.explicit_tool_limit && self.max_tool_calls == MAX_TOOL_CALLS
            && self.agent.is_none() && self.child_budget.is_none()
    }

    pub fn with_max_tool_calls(mut self, limit: usize) -> Self {
        self.explicit_tool_limit = true;
        self.max_tool_calls = limit.clamp(1, 2000);
        self
    }

    pub fn with_cost_limit(mut self, units: u64, price_in: u64, price_out: u64) -> Self {
        self.cost_limit = units;
        self.cost_in_per_ktok = price_in;
        self.cost_out_per_ktok = price_out;
        self
    }

    pub(crate) fn inherit_hard_limits(mut self, other: &Engine) -> Self {
        self.cost_limit = other.cost_limit;
        self.cost_in_per_ktok = other.cost_in_per_ktok;
        self.cost_out_per_ktok = other.cost_out_per_ktok;
        self.turn_timeout = other.turn_timeout;
        self
    }

    pub fn with_turn_timeout(mut self, timeout: Duration) -> Self {
        self.turn_timeout = Some(timeout);
        self
    }

    /// The current per-turn tool-call limit, without changing it.
    pub(crate) fn max_tool_calls(&self) -> usize {
        self.max_tool_calls
    }

    pub fn with_status(mut self, tx: mpsc::Sender<String>) -> Self {
        self.status = Some(tx);
        self
    }

    // History units approximate quarter tokens. Leave room for tools and output,
    // respecting a smaller user threshold and the explicit zero opt-out.
    pub(crate) fn compact_limit(&self, model: &Model) -> usize {
        let window = model.context_window();
        if window == 0 { return self.compact_bytes.min(262144); }
        let safe = usize::try_from(window.saturating_mul(28) / 10).unwrap_or(usize::MAX);
        self.compact_bytes.min(safe)
    }

    pub fn configured(mut self, compact_bytes: usize, agents: usize) -> Self {
        self.compact_bytes = compact_bytes;
        self.agents = agents.min(2048);
        self
    }

    pub(crate) fn notice(&self, text: &str) {
        if let Some(tx) = &self.status {
            let safe = text.chars().filter(|c| !c.is_control()).take(240).collect();
            let _ = tx.try_send(safe);
        }
    }

    pub fn try_cancel(&self) -> bool {
        let cancelled = self.commit.as_ref().is_some_and(|gate| {
            gate.compare_exchange(RUNNING, CANCELLED, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        });
        if cancelled {
            self.cancel.notify_one();
        }
        cancelled
    }

    // Claim the single save, distinguishing a cancelled turn (tool record only)
    // from a job that already has a writer.
    pub(crate) fn begin_save(&self) -> Result<bool> {
        match self
            .commit
            .as_ref()
            .map(|gate| gate.swap(SAVING, Ordering::AcqRel))
        {
            Some(SAVING) => Err("已取消".into()),
            Some(CANCELLED) => Ok(false),
            _ => Ok(true),
        }
    }
}
