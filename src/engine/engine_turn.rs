use super::*;

/// Outcome of one Routine / Hidden-Bot turn: the assistant's final text plus the
/// token usage and tool count the real agent loop consumed.
#[derive(Debug, Clone, Default)]
pub struct TurnSummary {
    pub text: String,
    pub requests: usize,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    pub tool_calls: usize,
}

impl Engine {
    /// Registers a background caller's session row so the turn budget ledger, which is
    /// foreign-keyed to `sessions`, can be written before the first request.
    pub async fn ensure_session(&self, id: &str, title: &str) -> Result<()> {
        self.inner.store.ensure_session(id, title).await
    }

    /// Runs the real agent loop for a background caller (Routine / Hidden Bot) and
    /// reports what the turn produced; model and tool errors propagate unchanged.
    pub async fn run_turn(&self, id: &str, prompt: &str) -> Result<TurnSummary> {
        self.ensure_session(id, "Background turn").await?;
        let (tx, mut rx) = mpsc::channel(64);
        let drain = tokio::spawn(async move {
            let mut summary = TurnSummary::default();
            while let Some(event) = rx.recv().await {
                match event {
                    Event::Usage { usage, .. } => {
                        summary.requests += 1;
                        summary.prompt_tokens += usage.prompt;
                        summary.completion_tokens += usage.completion;
                        summary.total_tokens += usage.total;
                    }
                    Event::ToolEnd { .. } => summary.tool_calls += 1,
                    _ => {}
                }
            }
            summary
        });
        let outcome = self.answer(id, prompt, tx).await;
        let mut summary = drain.await.unwrap_or_default();
        summary.text = outcome?;
        if summary.total_tokens == 0 {
            summary.total_tokens = summary.prompt_tokens + summary.completion_tokens;
        }
        Ok(summary)
    }

    pub(crate) async fn session(&self, id: &str) -> Arc<Mutex<()>> {
        let mut sessions = self.inner.sessions.lock().await;
        sessions.retain(|_, lock| lock.strong_count() != 0);
        if let Some(lock) = sessions.get(id).and_then(Weak::upgrade) {
            return lock;
        }
        let lock = Arc::new(Mutex::new(()));
        sessions.insert(id.to_owned(), Arc::downgrade(&lock));
        lock
    }

    /// Stores every message the turn has finished so far, so a killed or cancelled
    /// process keeps the tool results it already paid for.
    pub(crate) async fn checkpoint(&self, id: &str, write: &mut TurnWrite, messages: &[Value]) -> Result<()> {
        let mut batch = write.batch(messages);
        crate::context::scrub_images(&mut batch, &write.images);
        write.inflight = Some(messages.len());
        let result = self.inner
            .store
            .save_more(id, &mut write.revision, &batch)
            .await;
        {
            let mut report = write.checkpoint_report.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match &result {
                Ok(()) => {
                    report.revision = Some(write.revision.clone());
                    report.durable = true;
                    report.error = None;
                }
                Err(error) => {
                    report.durable = false;
                    report.error = Some(error.to_string());
                }
            }
        }
        result?;
        write.inflight = None;
        write.persisted = messages.len();
        write.head.clear();
        Ok(())
    }

    pub async fn turn(&self, id: &str, prompt: &str, tx: Events) -> Result<()> {
        self.answer(id, prompt, tx).await.map(drop)
    }

    pub async fn answer(&self, id: &str, prompt: &str, tx: Events) -> Result<String> {
        self.answer_with_verdict(id, prompt, tx).await.map(|(text, _, _)| text)
    }

    pub async fn answer_with_verdict(
        &self,
        id: &str,
        prompt: &str,
        tx: Events,
    ) -> Result<(String, &'static str, Option<&'static str>)> {
        let mut run = self.clone();
        // Keep the original policy for shared consumers. Only the parent model can
        // earn additional requests, and its reservations use this same Spend.
        let mut policy = self.policy;
        if self.default_requests {
            policy.requests = policy.requests.max(turn_steps(self.max_tool_calls));
        }
        policy.cost = self.cost_limit;
        policy.price_in = self.cost_in_per_ktok;
        policy.price_out = self.cost_out_per_ktok;
        let deadline = self.turn_timeout.map(|timeout| Instant::now() + timeout);
        let store = self.inner.store.clone();
        let session = id.to_owned();
        // Queueing for the session lock is supervised so a waiting answer can be
        // cancelled while an earlier turn still holds the lock; the wait itself is not
        // the turn finishing, so it reports no completion notice.
        let session_lock = Arc::clone(&self.session(id).await);
        let session_guard = Arc::new(
            self.supervise_wait(async move { Ok(session_lock.lock_owned().await) })
                .await?,
        );
        let continuing = self.continue_budget.swap(false, Ordering::AcqRel);
        let loaded = store
            .load_turn_budget(&session)
            .map_err(|error| format!("turn budget ledger load failed: {error}"))?;
        if let Some(saved) = &loaded {
            if saved.version != 1 {
                return Err(format!("unsupported turn budget version {}", saved.version).into());
            }
            if !matches!(saved.state.as_str(), "reserved" | "dispatched" | "settled" | "refunded" | "recovered") {
                return Err(format!("unsupported turn budget state {}", saved.state).into());
            }
        }
        let restored = loaded.filter(|saved| {
            matches!(saved.state.as_str(), "reserved" | "dispatched" | "recovered")
                || (continuing && saved.state == "refunded")
        });
        let recovered = restored.is_some();
        let mut spend = crate::scheduler::Spend::default();
        if let Some(saved) = restored {
            if saved.request_limit > 0 {
                policy.requests = saved.request_limit;
            }
            policy.tokens = saved.token_limit;
            spend.requests = saved.requests;
            spend.tokens = saved.tokens;
            // An in-flight estimate from a crashed process never settled: refund it.
            spend.in_flight = 0;
        }
        let request_limit = policy.requests;
        let token_limit = policy.tokens;
        let sink_store = store.clone();
        let sink_session = session.clone();
        spend.persist = Some(Arc::new(move |requests, tokens, in_flight, state| {
            // A single request settling does not settle the turn; keep the row active
            // until answer_with_verdict writes the terminal state.
            let state = match state {
                "dispatched" => "dispatched",
                _ => "reserved",
            };
            sink_store.save_turn_budget(
                &sink_session, 1, state, requests, tokens, in_flight, request_limit, token_limit,
            )
        }));
        store.save_turn_budget(&session, 1, if recovered { "recovered" } else { "reserved" }, spend.requests, spend.tokens, spend.in_flight, request_limit, token_limit)
            .map_err(|error| format!("turn budget ledger initialization failed: {error}"))?;
        let budget = crate::scheduler::Budget(policy, Arc::new(std::sync::Mutex::new(spend)), Arc::default(), deadline);
        run.budget = Some(budget.clone());
        let mut result = run.drive_turn(id, prompt, tx, Arc::clone(&session_guard)).await;
        let (requests, tokens, ledger_error) = {
            let spend = budget.1.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            (spend.requests, spend.tokens, spend.ledger_error())
        };
        if let Some(error) = ledger_error
            && result.is_ok() {
                result = Err(format!("turn budget ledger failed: {error}").into());
            }
        let terminal = if result.is_ok() { "settled" } else { "refunded" };
        store.save_turn_budget(&session, 1, terminal, requests, tokens, 0, request_limit, token_limit)
            .map_err(|error| format!("turn budget ledger terminal save failed: {error}"))?;
        result
    }

    pub(crate) async fn drive_turn(
        &self,
        id: &str,
        prompt: &str,
        tx: Events,
        session_guard: Arc<tokio::sync::OwnedMutexGuard<()>>,
    ) -> Result<(String, &'static str, Option<&'static str>)> {
        let started = Instant::now();
        let sandbox_policy = self.effective_permissions(Some(id)).effective_sandbox();
        self.diag_begin(id, sandbox_policy.label(), sandbox_policy.effective_network());
        let mut diag_guard = TurnDiagGuard {
            inner: self.inner.clone(),
            session: id.to_owned(),
            started,
            done: false,
        };
        // Keep the session lock and transcript alive when supervision drops the work.
        let mut messages = Vec::new();
        let mut turn = None;
        let mut result = self
            .supervise(async {
                let _session_guard = session_guard;
                let (expected, history) = self.inner.store.snapshot(id).await?;
                let snapshot = self.request_snapshot();
                let model = snapshot.model();
                messages = history;
                let mut start = messages.len();
                // Placeholders closing a dangling tail are new messages of this turn, so they
                // follow `start`; the ones woven in before a WAL recovery note precede it.
                start += repair_dangling_calls(&mut messages);
                if expected.count == 0 {
                    let cwd = std::env::current_dir().ok().map(|p| p.display().to_string()).unwrap_or_default();
                    let payload = json!({"session_id": id, "cwd": cwd}).to_string();
                    let _ = self.hooks.run(HookEvent::SessionStart, "*", &payload, self.inner.model.key.as_deref()).await;
                }
                {
                    let payload = json!({"session_id": id, "prompt": prompt}).to_string();
                    if let Some(reason) = self.hooks.run(HookEvent::UserPromptSubmit, "*", &payload, self.inner.model.key.as_deref()).await {
                        return Err(format!("user_prompt_submit hook blocked: {reason}").into());
                    }
                }
                // Task reminders are derived from the original transcript, not the
                // summarizer's interpretation of it or a partial recent window.
                let open = crate::context::open_tasks(&latest_tasks(&messages).unwrap_or(Value::Null));
                let mut compacted = false;
                if over_budget(&messages, self.compact_limit(&model)) {
                    compacted = true;
                    let payload = json!({"session_id": id, "message_count": messages.len(), "auto": true}).to_string();
                    let _ = self.hooks.run(HookEvent::PreCompact, "*", &payload, self.inner.model.key.as_deref()).await;
                    let snapshot_for_fallback = messages.clone();
                    let mut summary = match self
                        .summary_with_session(std::mem::take(&mut messages), &tx, Some(id), Some(&model))
                        .await
                    {
                        Ok(s) => s,
                        Err(_) => {
                            self.notice(crate::t!("对话压缩完成"));
                            local_compact_fallback(&snapshot_for_fallback)
                        }
                    };
                    crate::context::scrub_images(std::slice::from_mut(&mut summary), &[]);
                    let free = self.compact_limit(&model).saturating_sub(message_units(&summary));
                    messages = vec![summary];
                    messages.extend(recent_context(&snapshot_for_fallback, free / 2));
                }
                let user = messages.len();
                // A review leaves pending -f files for the next ordinary prompt.
                let files = if self.local.is_some() {
                    self.take_files()
                } else {
                    Vec::new()
                };
                let (content, stored) = self.user_message(prompt, &files, Some(id));
                // Remind the model about open tasks without storing the reminder as user wording.
                let (content, stored) = crate::context::with_task_reminder(content, stored, &open);
                // W2-3: the RepoMap closes the model-only tail (after the task reminder). The stored
                // prompt and the frozen system prefix stay untouched, so the KV prefix hash holds.
                #[cfg(feature = "codeintel")]
                let (content, stored) = {
                    let root = self.local.as_ref().map(|local| local.root.root_path());
                    let limit = self.compact_limit(&model);
                    let tail = super::repomap_inject::tail_for(root, prompt, limit).await;
                    super::repomap_inject::attach(content, stored, tail.as_deref())
                };
                let images = crate::context::image_urls(&content);
                messages.push(content);
                // The prompt is stored in its light form from the first checkpoint on.
                // The replay tail is model-only. Never append already committed calls again.
                let mut head = if compacted { vec![messages[0].clone()] } else { messages[start..user].to_vec() };
                let mut light = messages[user].clone();
                light["content"] = json!(stored);
                light["lyon_user_turn"] = json!(true);
                head.push(light);
                let write = TurnWrite {
                    failed_delegates: Default::default(),
                    request: prompt.to_owned(),
                    verdict: "UNVERIFIED",
                    stop_reason: None,
                    defer_body: false,
                    head,
                    persisted: user + 1,
                    revision: expected,
                    inflight: None,
                    images,
                    checkpoint_report: std::sync::Mutex::new(CheckpointReport::default()),
                };
                let (write, ..) = turn.insert((write, user, compacted));
                self.begin_turn_checkpoint(id);
                Box::pin(self.run_messages(&mut messages, &tx, Some((id, write)), None, Some(id), snapshot))
                    .await
            })
            .await;
        let Some((mut write, user, compacted)) = turn else {
            let (state, reason) = turn_diag_state(&result, None);
            finish_turn_diag(&self.inner, id, state, &reason, started);
            diag_guard.done = true;
            return result.map(|_| (String::new(), "UNVERIFIED", None));
        };
        if let Err(error) = &result {
            let text = error.to_string();
            let reason = if text.contains("cost_limit") {
                Some("cost_limit")
            } else if text.contains("deadline") {
                Some("deadline")
            } else {
                None
            };
            if let Some(reason) = reason {
                write.stop_reason = Some(reason);
                messages.push(json!({
                    "role": "assistant",
                    "content": format!("[已停止：{reason}]"),
                    "lyon_interruption": reason,
                }));
                result = Ok(());
            }
        }
        if result.is_ok() && !write.failed_delegates.0.is_empty() {
            write.stop_reason.get_or_insert("delegate_failed");
            write.verdict = "FAILED";
        }
        // Cancellation may win right after the last model reply.
        if !self.begin_save()? {
            result = Err("已取消".into());
        }
        if let Some(len) = write.inflight.take() {
            // The checkpoint that was running when the turn stopped may have landed after it.
            let (fresh, _) = self.inner.store.snapshot(id).await?;
            if fresh.count == write.revision.count + write.head.len() + (len - write.persisted) {
                write.revision = fresh;
                write.persisted = len;
                write.head.clear();
            }
        }
        if let Err(ref err) = result {
            let err_text = err.to_string();
            let lower = err_text.to_ascii_lowercase();
            let is_model_err = err_text.starts_with("model HTTP ")
                || lower.contains("quota_exhausted")
                || lower.contains("rate_limit")
                || lower.contains("upstream")
                || lower.contains("timed out")
                || lower.contains("connection");
            finish_interrupted(&mut messages, user, write.persisted, is_model_err.then_some(err_text.as_str()));
            if messages.len() > user + 1 {
                messages.last_mut().unwrap()["lyon_interruption"] = json!(match err_text.as_str() {
                    "已取消" => "cancelled",
                    "tool call limit exceeded" => "tool_limit",
                    "invalid or repeated tool call" => "invalid_tool_call",
                    "model requested an unadvertised tool" => "unavailable_tool",
                    _ if is_model_err => "request_failed",
                    _ => "unknown",
                });
            }
            if messages.len() == user + 1 {
                // Keep the unanswered prompt and its interruption marker even if the
                // request used a private summary instead of the original history.
                let marker = if err_text == "已取消" {
                    json!({
                        "role": "assistant",
                        "content": "[已取消]",
                        "lyon_interruption": "cancelled"
                    })
                } else if is_model_err {
                    json!({
                        "role": "assistant",
                        "content": format!("[请求失败：{err_text}]"),
                        "lyon_interruption": "request_failed"
                    })
                } else {
                    self.discard_turn_checkpoint(id);
                    let (state, reason) = turn_diag_state(&result, write.stop_reason);
                    finish_turn_diag(&self.inner, id, state, &reason, started);
                    diag_guard.done = true;
                    return result.map(|_| (String::new(), write.verdict, write.stop_reason));
                };
                if compacted {
                    // The prompt alone is new to the store, not the summary before it: the
                    // turn that would have carried the summary there never got a reply.
                    let prompt = write.head.pop().expect("the prompt follows the summary");
                    write.head = vec![prompt];
                }
                messages.push(marker);
            }
        }
        messages.last_mut().unwrap()["lyon_elapsed_ms"] = json!(started.elapsed().as_millis());
        crate::context::scrub_images(&mut messages[user + 1..], &write.images);
        let rest = write.batch(&messages);
        self.inner.store.save(id, write.revision, &rest).await?;
        self.commit_turn_checkpoint(id);
        let stop_payload = json!({
            "session_id": id,
            "elapsed_ms": started.elapsed().as_millis(),
            "ok": result.is_ok() && write.stop_reason.is_none(),
            "stop_reason": write.stop_reason,
        })
        .to_string();
        let _ = self
            .hooks
            .run(
                HookEvent::Stop,
                "*",
                &stop_payload,
                self.inner.model.key.as_deref(),
            )
            .await;
        // Workspace notes are a write, even though they run after the turn.
        // Never ask implicitly or bypass a stricter project/session policy.
        if result.is_ok() && write.stop_reason.is_none() && crate::context::notes_on()
            && let Some(local) = &self.local
        {
            let policy = self.effective_permissions(Some(id));
            let root = local.root.root_path();
            let args = r#"{"path":".lyon/notes.md"}"#;
            if policy.mode != Mode::Plan && policy.write == Level::Allow
                && policy.effective_sandbox() != crate::sandbox::SandboxPolicy::ReadOnly
                && matches!(rules::Call::new("write_file", args, rules::target("write_file", args))
                    .resolve(Some(root)), Ok(None | Some(Level::Allow)))
                && let Some(last) = messages.last().filter(|m| m["role"] == "assistant")
                && let Some(text) = last["content"].as_str()
            {
                crate::context::save_notes(root, id, text);
            }
        }
        let (state, reason) = turn_diag_state(&result, write.stop_reason);
        finish_turn_diag(&self.inner, id, state, &reason, started);
        diag_guard.done = true;
        result?;
        let answer = messages.last().unwrap()["content"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        // Publish the same scrubbed, committed answer for every verification exit.
        if write.defer_body {
            tx.send(Event::Delta(answer.clone())).await?;
        }
        Ok((answer, write.verdict, write.stop_reason))
    }

    pub(crate) async fn supervise<T>(&self, work: impl std::future::Future<Output = Result<T>>) -> Result<T> {
        self.supervise_until(work, true).await
    }

    /// Waiting for the session lock is supervised so cancellation stays responsive, but a
    /// wait is not the turn finishing, so it emits no `Finished` notice.
    pub(crate) async fn supervise_wait<T>(&self, work: impl std::future::Future<Output = Result<T>>) -> Result<T> {
        self.supervise_until(work, false).await
    }

    pub(crate) async fn supervise_until<T>(
        &self,
        work: impl std::future::Future<Output = Result<T>>,
        finished: bool,
    ) -> Result<T> {
        let cancelled = self.cancel.notified();
        tokio::pin!(cancelled);
        if self
            .commit
            .as_ref()
            .is_some_and(|gate| gate.load(Ordering::Acquire) != RUNNING)
        {
            return Err("已取消".into());
        }
        let started = Instant::now();
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tokio::pin!(work);
        loop {
            tokio::select! {
                biased;
                _ = &mut cancelled, if self.commit.is_some() => return Err("已取消".into()),
                result = &mut work => {
                    if finished {
                        self.notice(&format!("Finished after {}s", started.elapsed().as_secs()));
                    }
                    return result;
                }
                _ = tick.tick() => self.notice(&format!("Working · {}s elapsed", started.elapsed().as_secs())),
            }
        }
    }
}
