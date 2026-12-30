// Part pool of `lsp.rs`, textually included via `include!` so every item keeps its
// module, paths and visibility. Edit here; do not declare this file as a module.

impl LspPool {
    /// Creates an empty lazy pool with ZERO startup I/O or subprocesses.
    pub fn new(config: LspPoolConfig) -> Self {
        Self {
            config,
            slots: Mutex::new(HashMap::new()),
            spawn_count: AtomicU64::new(0),
        }
    }

    pub fn config(&self) -> &LspPoolConfig {
        &self.config
    }

    /// Total number of LSP server spawns performed by this pool so far (0 until first query).
    pub fn total_spawns(&self) -> u64 {
        self.spawn_count.load(Ordering::Acquire)
    }

    /// Count of currently active (running) LSP server slots.
    pub async fn active_server_count(&self) -> usize {
        let slots: Vec<Arc<Mutex<ServerSlot>>> = self.slots.lock().await.values().cloned().collect();
        let mut active = 0usize;
        for slot in slots {
            let guard = slot.lock().await;
            if guard.initialized && guard.client.as_ref().is_some_and(|c| !c.is_closed()) {
                active += 1;
            }
        }
        active
    }

    /// Returns PID of an active LSP server for `(workspace_root, lang)` if spawned.
    pub async fn server_pid(&self, workspace_root: &Path, lang: SourceLang) -> Option<u32> {
        let canon = std::fs::canonicalize(workspace_root).ok()?;
        let key = SlotKey {
            workspace_root: canon,
            lang: lang.lsp_language_id(),
        };
        let slot = self.slots.lock().await.get(&key).cloned()?;
        let guard = slot.lock().await;
        guard.child.as_ref().and_then(|c| c.id())
    }

    /// Reaps any LSP servers that have been idle longer than `config.idle_timeout`.
    pub async fn reap_idle(&self) -> usize {
        let slots: Vec<Arc<Mutex<ServerSlot>>> = self.slots.lock().await.values().cloned().collect();
        let now = Instant::now();
        let mut reaped = 0usize;
        for slot in slots {
            let mut guard = slot.lock().await;
            if guard.client.is_some()
                && now.saturating_duration_since(guard.last_used) >= self.config.idle_timeout
                && guard.cleanup(None).await.is_ok() {
                    reaped += 1;
                }
        }
        reaped
    }

    /// Cleanly shuts down and reaps all managed LSP server processes. Safe to retry.
    pub async fn shutdown(&self) -> io::Result<()> {
        let slots: Vec<Arc<Mutex<ServerSlot>>> = self.slots.lock().await.values().cloned().collect();
        let mut errs = Vec::new();
        for slot in slots {
            let mut guard = slot.lock().await;
            if let Err(e) = guard.cleanup(None).await {
                errs.push(e.to_string());
            }
        }
        if errs.is_empty() {
            Ok(())
        } else {
            Err(io::Error::other(errs.join("; ")))
        }
    }

    async fn get_or_spawn_client(
        &self,
        workspace_root: &Path,
        lang: SourceLang,
        abs_deadline: Option<Instant>,
    ) -> io::Result<Arc<LspClient>> {
        let rem_or_timeout = |dl: Option<Instant>, stage: &str| -> io::Result<Duration> {
            match dl {
                Some(d) => {
                    let rem = d.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            format!("LSP budget exhausted before {stage}"),
                        ))
                    } else {
                        Ok(rem)
                    }
                }
                None => Ok(self.config.initialize_timeout),
            }
        };

        let _ = rem_or_timeout(abs_deadline, "slot lookup")?;
        let canon_root = std::fs::canonicalize(workspace_root)?;
        let key = SlotKey {
            workspace_root: canon_root.clone(),
            lang: lang.lsp_language_id(),
        };
        let slot_arc = {
            let mut map = if let Some(dl) = abs_deadline {
                let _ = rem_or_timeout(Some(dl), "slots map lock")?;
                timeout_at(tokio::time::Instant::from_std(dl), self.slots.lock())
                    .await
                    .map_err(|_| {
                        io::Error::new(
                            io::ErrorKind::TimedOut,
                            "LSP budget exhausted waiting for pool lock",
                        )
                    })?
            } else {
                self.slots.lock().await
            };
            map.entry(key)
                .or_insert_with(|| Arc::new(Mutex::new(ServerSlot::default())))
                .clone()
        };

        let mut slot = if let Some(dl) = abs_deadline {
            let _ = rem_or_timeout(Some(dl), "slot lock")?;
            timeout_at(tokio::time::Instant::from_std(dl), slot_arc.lock())
                .await
                .map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::TimedOut,
                        "LSP budget exhausted waiting for language slot lock",
                    )
                })?
        } else {
            slot_arc.lock().await
        };

        if slot.initialized
            && let Some(client) = slot.client.as_ref().cloned()
                && !client.is_closed() {
                    slot.last_used = Instant::now();
                    return Ok(client);
                }
        // Automatically complete cleanup for any crashed, cancelled-init, or pending-cleanup slot
        // before permitting a fresh spawn — strictly bounded by `timeout_at(dl, ...)` when set!
        if slot.client.is_some() || slot.has_unreaped_process() {
            if let Some(dl) = abs_deadline {
                let _ = rem_or_timeout(Some(dl), "pending cleanup")?;
                let res =
                    timeout_at(tokio::time::Instant::from_std(dl), slot.cleanup(Some(dl))).await;
                if !matches!(res, Ok(Ok(()))) {
                    let dying_gen = slot.generation;
                    slot.cleanup_pending = true;
                    drop(slot);
                    let bg = Arc::clone(&slot_arc);
                    tokio::spawn(async move {
                        let mut g = bg.lock().await;
                        let _ = g.cleanup_if_generation(dying_gen, None).await;
                    });
                    return match res {
                        Ok(Err(e)) => Err(e),
                        _ => Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "LSP budget exhausted during pending slot cleanup",
                        )),
                    };
                }
            } else {
                slot.cleanup(None).await?;
            }
        }
        if slot.has_unreaped_process() {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "LSP server slot still has unreaped process after cleanup",
            ));
        }
        let _ = rem_or_timeout(abs_deadline, "spawn")?;

        let spec = self.config.spec_for_lang(lang);
        let bin = validate_lsp_binary(&spec.program)?;

        let mut cmd = Command::new(&bin);
        cmd.args(&spec.args)
            .current_dir(&canon_root)
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        for key in ENV_ALLOWLIST {
            if let Ok(val) = std::env::var(key) {
                cmd.env(key, val);
            }
        }
        #[cfg(unix)]
        {
            cmd.process_group(0);
        }
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            const CREATE_SUSPENDED: u32 = 0x0000_0004;
            cmd.creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED);
        }

        let mut child = cmd.spawn()?;
        #[cfg(unix)]
        let spawned_pid = child.id().unwrap_or(0);

        #[cfg(windows)]
        let win_job = {
            let attach_res: io::Result<WinJobGuard> = match child.id() {
                Some(pid) => match WinJobGuard::attach(&child) {
                    Ok(job) => match WinJobGuard::resume_process_threads(pid) {
                        Ok(()) => Ok(job),
                        Err(e) => {
                            slot.job = Some(job);
                            Err(e)
                        }
                    },
                    Err(e) => Err(e),
                },
                None => Err(io::Error::new(io::ErrorKind::Other, "missing Windows LSP pid")),
            };
            match attach_res {
                Ok(job) => job,
                Err(e) => {
                    slot.generation = slot.generation.wrapping_add(1);
                    slot.child = Some(child);
                    if let Some(dl) = abs_deadline {
                        let tok_dl = tokio::time::Instant::from_std(dl);
                        if Instant::now() >= dl
                            || !matches!(
                                timeout_at(tok_dl, slot.cleanup(Some(dl))).await,
                                Ok(Ok(()))
                            )
                        {
                            let dying_gen = slot.generation;
                            slot.cleanup_pending = true;
                            drop(slot);
                            let bg = Arc::clone(&slot_arc);
                            tokio::spawn(async move {
                                let mut g = bg.lock().await;
                                let _ = g.cleanup_if_generation(dying_gen, None).await;
                            });
                            return Err(e);
                        }
                        return Err(e);
                    }
                    if let Err(ce) = slot.cleanup(None).await {
                        return Err(io::Error::new(
                            e.kind(),
                            format!("{e}; Windows LSP cleanup failed: {ce}"),
                        ));
                    }
                    return Err(e);
                }
            }
        };

        let stdin = child.stdin.take().ok_or_else(|| {
            io::Error::new(io::ErrorKind::BrokenPipe, "missing LSP child stdin")
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            io::Error::new(io::ErrorKind::BrokenPipe, "missing LSP child stdout")
        })?;

        slot.generation = slot.generation.wrapping_add(1);
        slot.child = Some(child);
        #[cfg(unix)]
        slot.pgid.store(spawned_pid, Ordering::Release);
        #[cfg(windows)]
        {
            slot.job = Some(win_job);
        }
        self.spawn_count.fetch_add(1, Ordering::AcqRel);

        let client = LspClient::start(stdin, stdout);
        // Register client with `initialized = false` BEFORE awaiting so even an external future
        // cancellation leaves cleanup fully equipped to abort reader + reap child on next entry.
        slot.client = Some(Arc::clone(&client));
        slot.initialized = false;

        let max_init_deadline = Instant::now() + self.config.initialize_timeout;
        let init_deadline = match abs_deadline {
            Some(dl) => dl.min(max_init_deadline),
            None => max_init_deadline,
        };
        let root_uri = path_to_file_uri(&canon_root)?;
        let init_params = json!({
            "processId": std::process::id(),
            "rootUri": root_uri,
            "workspaceFolders": [{ "uri": root_uri, "name": canon_root.file_name().and_then(|s| s.to_str()).unwrap_or("workspace") }],
            "capabilities": {
                "textDocument": {
                    "synchronization": { "didSave": true },
                    "publishDiagnostics": { "relatedInformation": true },
                    "diagnostic": { "dynamicRegistration": false },
                    "hover": { "contentFormat": ["markdown", "plaintext"] },
                    "definition": { "linkSupport": true },
                    "references": {},
                    "documentSymbol": { "hierarchicalDocumentSymbolSupport": true }
                }
            }
        });

        match client
            .request_until("initialize", init_params, init_deadline)
            .await
        {
            Ok(_) => {
                if let Err(e) = client
                    .notify_until("initialized", json!({}), init_deadline)
                    .await
                {
                    if let Some(dl) = abs_deadline {
                        let tok_dl = tokio::time::Instant::from_std(dl);
                        if Instant::now() >= dl
                            || !matches!(
                                timeout_at(tok_dl, slot.cleanup(Some(dl))).await,
                                Ok(Ok(()))
                            )
                        {
                            let dying_gen = slot.generation;
                            slot.cleanup_pending = true;
                            drop(slot);
                            let bg = Arc::clone(&slot_arc);
                            tokio::spawn(async move {
                                let mut g = bg.lock().await;
                                let _ = g.cleanup_if_generation(dying_gen, None).await;
                            });
                            return Err(e);
                        }
                    } else if let Err(ce) = slot.cleanup(None).await {
                        return Err(io::Error::new(
                            e.kind(),
                            format!("{e}; LSP cleanup failed: {ce}"),
                        ));
                    }
                    return Err(e);
                }
                slot.initialized = true;
                slot.last_used = Instant::now();
                Ok(client)
            }
            Err(e) => {
                if let Some(dl) = abs_deadline {
                    let tok_dl = tokio::time::Instant::from_std(dl);
                    if Instant::now() >= dl {
                        let dying_gen = slot.generation;
                        slot.cleanup_pending = true;
                        drop(slot);
                        let bg = Arc::clone(&slot_arc);
                        tokio::spawn(async move {
                            let mut g = bg.lock().await;
                            let _ = g.cleanup_if_generation(dying_gen, None).await;
                        });
                        return Err(e);
                    }
                    let res = timeout_at(tok_dl, slot.cleanup(Some(dl))).await;
                    if !matches!(res, Ok(Ok(()))) {
                        let dying_gen = slot.generation;
                        slot.cleanup_pending = true;
                        drop(slot);
                        let bg = Arc::clone(&slot_arc);
                        tokio::spawn(async move {
                            let mut g = bg.lock().await;
                            let _ = g.cleanup_if_generation(dying_gen, None).await;
                        });
                    }
                    match res {
                        Ok(Err(ce)) => Err(io::Error::new(
                            e.kind(),
                            format!("{e}; LSP cleanup failed: {ce}"),
                        )),
                        _ => Err(e),
                    }
                } else {
                    let cleanup_res = slot.cleanup(None).await;
                    if let Err(ce) = cleanup_res {
                        Err(io::Error::new(
                            e.kind(),
                            format!("{e}; LSP cleanup failed: {ce}"),
                        ))
                    } else {
                        Err(e)
                    }
                }
            }
        }
    }

    /// Executes a contract-validated `CodeIntelRequest` (`definition`, `references`, `symbols`,
    /// `hover`, `diagnostics`) against the lazy LSP pool and returns a validated `CodeIntelResponse`.
    pub async fn execute(
        &self,
        workspace_root: &Path,
        req: &CodeIntelRequest,
    ) -> io::Result<CodeIntelResponse> {
        validate_ci::request(req).map_err(|e| {
            io::Error::new(io::ErrorKind::InvalidInput, format!("invalid CodeIntelRequest: {e}"))
        })?;

        let started = Instant::now();
        let budget_ms = req
            .diagnostics_budget_ms
            .unwrap_or(self.config.default_diagnostics_budget_ms)
            .clamp(1, MAX_DIAGNOSTICS_BUDGET_MS);

        let file_path = match resolve_confined_path(workspace_root, &req.location.uri) {
            Ok(p) => p,
            Err(e) => {
                return validated_error_response(req.action, started, budget_ms, e.to_string());
            }
        };
        let Some(lang) = SourceLang::from_path(&file_path) else {
            return validated_error_response(
                req.action,
                started,
                budget_ms,
                format!("unsupported source language for {}", file_path.display()),
            );
        };
        let canonical_uri = path_to_file_uri(&file_path)?;

        let diag_deadline = (req.action == CodeIntelAction::Diagnostics)
            .then(|| started + Duration::from_millis(u64::from(budget_ms)));
        let client = match self
            .get_or_spawn_client(workspace_root, lang, diag_deadline)
            .await
        {
            Ok(c) => c,
            Err(e) => {
                return validated_error_response(req.action, started, budget_ms, e.to_string());
            }
        };

        // Ensure current disk content is read via directory-handle confinement (`O_NOFOLLOW`) and synced.
        let content = match read_confined_file_bytes(workspace_root, &req.location.uri, 2 * 1024 * 1024)
            .and_then(|(b, _)| {
                String::from_utf8(b)
                    .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "file is not UTF-8"))
            }) {
            Ok(s) => s,
            Err(e) => {
                return validated_error_response(req.action, started, budget_ms, e.to_string());
            }
        };
        let sync_deadline = diag_deadline.unwrap_or_else(|| Instant::now() + self.config.request_timeout);
        let (prev_gen, doc_ver) = match client
            .sync_document_until(&canonical_uri, lang.lsp_language_id(), &content, sync_deadline)
            .await
        {
            Ok(v) => v,
            Err(e) => {
                return validated_error_response(req.action, started, budget_ms, e.to_string());
            }
        };

        let pos = json!({
            "line": req.location.range.start.line,
            "character": req.location.range.start.character,
        });
        let doc = json!({ "uri": canonical_uri });

        let resp = match req.action {
            CodeIntelAction::Definition => {
                match client
                    .request(
                        "textDocument/definition",
                        json!({ "textDocument": doc, "position": pos }),
                        self.config.request_timeout,
                    )
                    .await
                {
                    Ok(val) => CodeIntelResponse {
                        action: req.action,
                        ok: true,
                        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
                        diagnostics_budget_ms: budget_ms,
                        locations: Some(parse_locations_value(&val)),
                        symbols: None,
                        hover_markdown: None,
                        diagnostics: None,
                        error: None,
                    },
                    Err(e) => return validated_error_response(req.action, started, budget_ms, e.to_string()),
                }
            }
            CodeIntelAction::References => {
                let include_decl = req.include_declarations.unwrap_or(true);
                match client
                    .request(
                        "textDocument/references",
                        json!({
                            "textDocument": doc,
                            "position": pos,
                            "context": { "includeDeclaration": include_decl }
                        }),
                        self.config.request_timeout,
                    )
                    .await
                {
                    Ok(val) => CodeIntelResponse {
                        action: req.action,
                        ok: true,
                        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
                        diagnostics_budget_ms: budget_ms,
                        locations: Some(parse_locations_value(&val)),
                        symbols: None,
                        hover_markdown: None,
                        diagnostics: None,
                        error: None,
                    },
                    Err(e) => return validated_error_response(req.action, started, budget_ms, e.to_string()),
                }
            }
            CodeIntelAction::Symbols => {
                let (method, params) = if let Some(q) = &req.query {
                    ("workspace/symbol", json!({ "query": q }))
                } else {
                    ("textDocument/documentSymbol", json!({ "textDocument": doc }))
                };
                match client.request(method, params, self.config.request_timeout).await {
                    Ok(val) => CodeIntelResponse {
                        action: req.action,
                        ok: true,
                        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
                        diagnostics_budget_ms: budget_ms,
                        locations: None,
                        symbols: Some(parse_symbols_value(&val, &canonical_uri)),
                        hover_markdown: None,
                        diagnostics: None,
                        error: None,
                    },
                    Err(e) => return validated_error_response(req.action, started, budget_ms, e.to_string()),
                }
            }
            CodeIntelAction::Hover => {
                match client
                    .request(
                        "textDocument/hover",
                        json!({ "textDocument": doc, "position": pos }),
                        self.config.request_timeout,
                    )
                    .await
                {
                    Ok(val) => CodeIntelResponse {
                        action: req.action,
                        ok: true,
                        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
                        diagnostics_budget_ms: budget_ms,
                        locations: None,
                        symbols: None,
                        hover_markdown: parse_hover_markdown(&val),
                        diagnostics: None,
                        error: None,
                    },
                    Err(e) => return validated_error_response(req.action, started, budget_ms, e.to_string()),
                }
            }
            CodeIntelAction::Diagnostics => {
                let dl = diag_deadline.unwrap_or_else(|| started + Duration::from_millis(u64::from(budget_ms)));
                let diags = if Instant::now() >= dl {
                    Vec::new()
                } else {
                    client
                        .wait_for_diagnostics_until(&canonical_uri, prev_gen, doc_ver, dl)
                        .await
                };
                CodeIntelResponse {
                    action: req.action,
                    ok: true,
                    elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
                    diagnostics_budget_ms: budget_ms,
                    locations: None,
                    symbols: None,
                    hover_markdown: None,
                    diagnostics: Some(diags),
                    error: None,
                }
            }
        };

        validate_ci::response(&resp)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        Ok(resp)
    }

    /// Syncs an edited file with its lazy LSP server and collects Error/Warning diagnostics
    /// strictly within `budget_ms.clamp(1, 300)` ms.
    pub async fn post_edit_diagnostics(
        &self,
        workspace_root: &Path,
        file_path: &Path,
        content: &str,
        budget_ms: u32,
    ) -> io::Result<CodeIntelResponse> {
        let clamped = budget_ms.clamp(1, MAX_DIAGNOSTICS_BUDGET_MS);
        let deadline = Instant::now() + Duration::from_millis(u64::from(clamped));
        self.post_edit_diagnostics_until(workspace_root, file_path, content, clamped, deadline)
            .await
    }

    /// Syncs an edited file and collects Error/Warning diagnostics strictly bounded by a single
    /// caller-supplied absolute `deadline` across slot lock, cleanup, init, sync, and wait.
    pub async fn post_edit_diagnostics_until(
        &self,
        workspace_root: &Path,
        file_path: &Path,
        content: &str,
        budget_ms: u32,
        deadline: Instant,
    ) -> io::Result<CodeIntelResponse> {
        let started = Instant::now();
        let clamped_budget = budget_ms.clamp(1, MAX_DIAGNOSTICS_BUDGET_MS);
        let effective_deadline =
            deadline.min(started + Duration::from_millis(u64::from(clamped_budget)));
        if Instant::now() >= effective_deadline {
            return validated_error_response(
                CodeIntelAction::Diagnostics,
                started,
                clamped_budget,
                format!("post-edit diagnostics deadline ({clamped_budget}ms) already exhausted"),
            );
        }
        let canon = resolve_confined_path(workspace_root, &file_path.to_string_lossy())?;
        let Some(lang) = SourceLang::from_path(&canon) else {
            return validated_error_response(
                CodeIntelAction::Diagnostics,
                started,
                clamped_budget,
                format!("unsupported source language for {}", canon.display()),
            );
        };
        let uri = path_to_file_uri(&canon)?;
        let deadline = effective_deadline;
        let client = match self
            .get_or_spawn_client(workspace_root, lang, Some(deadline))
            .await
        {
            Ok(c) => c,
            Err(e) => {
                return validated_error_response(
                    CodeIntelAction::Diagnostics,
                    started,
                    clamped_budget,
                    e.to_string(),
                );
            }
        };
        if Instant::now() >= deadline {
            return validated_error_response(
                CodeIntelAction::Diagnostics,
                started,
                clamped_budget,
                format!("post-edit diagnostics exceeded {clamped_budget}ms budget before sync"),
            );
        }
        let (prev_gen, doc_ver) = match client
            .sync_document_until(&uri, lang.lsp_language_id(), content, deadline)
            .await
        {
            Ok(v) => v,
            Err(e) => {
                return validated_error_response(
                    CodeIntelAction::Diagnostics,
                    started,
                    clamped_budget,
                    e.to_string(),
                );
            }
        };

        let mut diags = if Instant::now() >= deadline {
            Vec::new()
        } else {
            client
                .wait_for_diagnostics_until(&uri, prev_gen, doc_ver, deadline)
                .await
        };
        // Keep Error (1) and Warning (2) diagnostics for concise post-edit feedback.
        diags.retain(|d| (1..=2).contains(&d.severity));

        let resp = CodeIntelResponse {
            action: CodeIntelAction::Diagnostics,
            ok: true,
            elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
            diagnostics_budget_ms: clamped_budget,
            locations: None,
            symbols: None,
            hover_markdown: None,
            diagnostics: Some(diags),
            error: None,
        };
        validate_ci::response(&resp)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        Ok(resp)
    }
}

fn validated_error_response(
    action: CodeIntelAction,
    started: Instant,
    budget_ms: u32,
    err_msg: String,
) -> io::Result<CodeIntelResponse> {
    let msg = if err_msg.trim().is_empty() {
        "codeintel operation failed".to_owned()
    } else {
        err_msg
    };
    let resp = CodeIntelResponse {
        action,
        ok: false,
        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
        diagnostics_budget_ms: budget_ms.clamp(1, MAX_DIAGNOSTICS_BUDGET_MS),
        locations: None,
        symbols: None,
        hover_markdown: None,
        diagnostics: None,
        error: Some(msg),
    };
    validate_ci::response(&resp)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    Ok(resp)
}

// ===========================================================================
// LSP Payload Parsers -> Contract Types
// ===========================================================================

fn parse_position(v: &Value) -> Option<LspPosition> {
    Some(LspPosition {
        line: v.get("line")?.as_u64()? as u32,
        character: v.get("character")?.as_u64()? as u32,
    })
}

fn parse_range(v: &Value) -> Option<LspRange> {
    let start = parse_position(v.get("start")?)?;
    let end = parse_position(v.get("end")?)?;
    if (start.line, start.character) > (end.line, end.character) {
        return None;
    }
    Some(LspRange { start, end })
}

fn parse_location(v: &Value) -> Option<LspLocation> {
    // Support both LSP Location (`uri`, `range`) and LocationLink (`targetUri`, `targetRange`).
    let uri = v
        .get("uri")
        .or_else(|| v.get("targetUri"))
        .and_then(Value::as_str)?;
    if !uri.starts_with("file://") {
        return None;
    }
    let range = parse_range(
        v.get("range")
            .or_else(|| v.get("targetSelectionRange"))
            .or_else(|| v.get("targetRange"))?,
    )?;
    Some(LspLocation {
        uri: uri.to_owned(),
        range,
    })
}

fn parse_locations_value(v: &Value) -> Vec<LspLocation> {
    if let Some(arr) = v.as_array() {
        arr.iter().filter_map(parse_location).collect()
    } else if let Some(loc) = parse_location(v) {
        vec![loc]
    } else {
        Vec::new()
    }
}

fn parse_diagnostics_array(v: Option<&Value>, uri: Option<&str>) -> Vec<LspDiagnostic> {
    let Some(arr) = v.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in arr {
        let Some(range) = item.get("range").and_then(parse_range) else {
            continue;
        };
        let severity = item
            .get("severity")
            .and_then(Value::as_i64)
            .map(|s| s as i32)
            .unwrap_or(1)
            .clamp(1, 4);
        let message = item
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if message.is_empty() {
            continue;
        }
        let code = item.get("code").cloned().unwrap_or(Value::Null);
        let source = item
            .get("source")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned);
        let code_description_href = item
            .get("codeDescription")
            .and_then(|cd| cd.get("href"))
            .and_then(Value::as_str)
            .filter(|u| u.starts_with("file://"))
            .map(str::to_owned);
        out.push(LspDiagnostic {
            range,
            severity,
            code,
            code_description_href,
            message: message.to_owned(),
            source,
            uri: uri.filter(|u| u.starts_with("file://")).map(str::to_owned),
        });
    }
    out
}

fn parse_symbols_value(v: &Value, default_uri: &str) -> Vec<SymbolInfo> {
    let mut out = Vec::new();
    fn visit(item: &Value, default_uri: &str, container: Option<&str>, out: &mut Vec<SymbolInfo>) {
        let Some(name) = item.get("name").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) else {
            return;
        };
        let kind = item
            .get("kind")
            .and_then(Value::as_u64)
            .unwrap_or(12)
            .clamp(1, 26) as u32;
        let location = if let Some(loc) = item.get("location").and_then(parse_location) {
            loc
        } else if let Some(range) = item
            .get("selectionRange")
            .or_else(|| item.get("range"))
            .and_then(parse_range)
        {
            LspLocation {
                uri: default_uri.to_owned(),
                range,
            }
        } else {
            return;
        };
        let detail = item
            .get("detail")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned);
        let container_name = item
            .get("containerName")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned)
            .or_else(|| container.map(str::to_owned));
        out.push(SymbolInfo {
            name: name.to_owned(),
            kind,
            detail,
            location,
            container_name,
            signature: None,
        });
        if let Some(children) = item.get("children").and_then(Value::as_array) {
            for child in children {
                visit(child, default_uri, Some(name), out);
            }
        }
    }
    if let Some(arr) = v.as_array() {
        for item in arr {
            visit(item, default_uri, None, &mut out);
        }
    }
    out
}

fn parse_hover_markdown(v: &Value) -> Option<String> {
    let contents = v.get("contents")?;
    if let Some(s) = contents.as_str() {
        return (!s.trim().is_empty()).then(|| s.to_owned());
    }
    if let Some(val) = contents.get("value").and_then(Value::as_str) {
        return (!val.trim().is_empty()).then(|| val.to_owned());
    }
    if let Some(arr) = contents.as_array() {
        let mut parts = Vec::new();
        for item in arr {
            if let Some(s) = item.as_str() {
                if !s.trim().is_empty() {
                    parts.push(s.to_owned());
                }
            } else if let Some(s) = item.get("value").and_then(Value::as_str)
                && !s.trim().is_empty() {
                    parts.push(s.to_owned());
                }
        }
        if !parts.is_empty() {
            return Some(parts.join("\n\n"));
        }
    }
    None
}
