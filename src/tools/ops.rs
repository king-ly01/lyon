use super::*;

impl Tools {
    pub(crate) fn for_agent(root: &Path, shell: bool) -> crate::Result<Self> {
        Ok(Self {
            linked_agent: true,
            ..Self::new(root, true, shell)?
        })
    }
    /// A verifier-style child: read plus a permitted shell, never write, web or MCP.
    /// The engine only builds this once the parent approved the child's shell, so the
    /// session's own `--allow-shell` flag must not silently take it away again.
    pub(crate) fn with_read_and_shell(&self) -> Self {
        Self {
            linked_agent: true,
            write: false,
            shell: true,
            web: false,
            ..self.clone()
        }
    }
    pub(crate) fn authorized(&self) -> Self {
        Self {
            write: true,
            shell: true,
            web: true,
            ..self.clone()
        }
    }

    pub fn new(root: &Path, write: bool, shell: bool) -> crate::Result<Self> {
        let root_path = root.canonicalize()?;
        Self::from_absolute(root_path, write, shell)
    }

    pub(crate) fn from_absolute(root_path: PathBuf, write: bool, shell: bool) -> crate::Result<Self> {
        let dir = Dir::open_absolute(&root_path)?;
        let skills_roots = open_skills_roots(crate::context::global_skill_dirs());
        let session = format!("p{}-{}", std::process::id(), platform::serial());
        Ok(Self {
            #[cfg(unix)]
            pool: Arc::default(),
            spill_capture: false,
            session_tmp: Arc::default(),
            #[cfg(test)]
            shell_path: None,
            root: Arc::new(dir),
            root_path,
            extra: Vec::new(),
            skills_roots,
            linked_agent: false,
            write,
            shell,
            sandbox: SandboxPolicy::default(),
            web: false,
            browser: Arc::new(crate::browser::Browser::new()),
            session,
            approvals: None,
        })
    }

    /// Routes sensitive desktop actions (`RiskLevel::Confirm`) to the host approval
    /// gate. Without a gate nothing sensitive can run; the model cannot approve it.
    pub(crate) fn with_approvals(mut self, approvals: mpsc::Sender<crate::engine::Approval>) -> Self {
        self.approvals = Some(approvals);
        self
    }

    /// The gate's decision for one desktop call: `Ok(true)` runs it as approved,
    /// `Ok(false)` returns the not-executed notice (the classifier reports it as
    /// sensitive and the host allowed it only in the reflex path), and `Err` refuses.
    pub(crate) async fn desktop_gate(&self, name: &str, args: &Value) -> crate::Result<bool> {
        let (action, target) = match name {
            "desktop_act" | "desktop_action" => (
                args["action"].as_str().unwrap_or(""),
                args["target"].as_str().unwrap_or(""),
            ),
            "desktop_reflex" => ("", args["command"].as_str().unwrap_or("")),
            _ => return Ok(false),
        };
        let Some((action, target)) =
            crate::desktop::sensitive_desktop_action(name, action, target)
        else {
            return Ok(false);
        };
        let Some(approvals) = &self.approvals else {
            return Err(DESKTOP_NO_REVIEWER.into());
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        let class = "desktop";
        let summary = format!("desktop {action}: {target}");
        approvals
            .send(crate::engine::Approval::desktop(tx, name, &args.to_string(), class, summary))
            .await
            .map_err(|_| DESKTOP_NO_REVIEWER.to_owned())?;
        match rx.await {
            Ok((crate::engine::Decision::Once, _)) => Ok(true),
            Ok(_) => Err(DESKTOP_DENIED.into()),
            Err(_) => Err(DESKTOP_CANCELLED.into()),
        }
    }

    /// Names the session the temporary directory below the workspace is for, so the
    /// engine can remove it with `platform::cleanup_session_tmp` at the end of a run.
    /// Call before the first shell command.
    pub fn with_session(mut self, session: &str) -> Self {
        self.session = session.to_owned();
        self.spill_capture = true;
        self.session_tmp = Arc::default();
        self
    }

    pub(crate) fn session_tmp(&self) -> Option<PathBuf> {
        self.session_tmp.get()?.as_ref().map(SessionTmp::dir)
    }

    #[cfg(test)]
    pub(crate) fn with_skills_roots(mut self, roots: Vec<PathBuf>) -> Self {
        self.skills_roots = open_skills_roots(roots);
        self
    }

    /// The scripts the real executor ran since the last `clear_shell_transcript`, in order.
    #[cfg(test)]
    pub(crate) fn shell_transcript() -> &'static std::sync::Mutex<Vec<String>> {
        static TRANSCRIPT: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
        &TRANSCRIPT
    }

    #[cfg(test)]
    pub(crate) fn clear_shell_transcript() {
        Self::shell_transcript().lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
    }

    /// Puts `stub` in front of the executor's `PATH`: the instrumented executor. Whatever
    /// executable a test names, only a stub planted in this directory can run.
    #[cfg(test)]
    pub(crate) fn with_shell_path(mut self, stub: PathBuf) -> Self {
        self.shell_path = Some(stub);
        self
    }

    /// Adds a directory the file tools may reach as `@alias/...` or by absolute path. The
    /// path is taken relative to the process cwd; its last component must be a real directory
    /// (never a symlink), and the descriptor is opened through a `NOFOLLOW` chain from `/`.
    pub fn with_dir(mut self, path: &Path) -> crate::Result<Self> {
        let meta =
            std::fs::symlink_metadata(path).map_err(|_| "附加目录不存在或不是目录".to_owned())?;
        if meta.file_type().is_symlink() {
            return Err("附加目录不能是符号链接".into());
        }
        if !meta.is_dir() {
            return Err("附加目录不存在或不是目录".into());
        }
        let path = path
            .canonicalize()
            .map_err(|_| "附加目录不存在或不是目录".to_owned())?;
        let alias = path
            .file_name()
            .and_then(OsStr::to_str)
            .filter(|name| !name.is_empty())
            .ok_or("附加目录名无效")?;
        if self.root_path == path || self.extra.iter().any(|extra| extra.path == path) {
            return Err("目录已在工作区中".into());
        }
        if self.extra.iter().any(|extra| extra.alias == alias) {
            return Err(format!("工作区别名冲突：@{alias}").into());
        }
        let dir = Arc::new(platform::open_absolute_dir(&path)?);
        self.extra.push(ExtraDir {
            alias: alias.to_owned(),
            path,
            dir,
        });
        Ok(self)
    }

    pub(crate) fn without_extra(mut self, alias: Option<&str>) -> crate::Result<Self> {
        if let Some(alias) = alias {
            let index = self.extra.iter().position(|dir| dir.alias == alias)
                .ok_or("未找到附加目录别名")?;
            self.extra.remove(index);
        } else {
            self.extra.clear();
        }
        Ok(self)
    }

    /// The added directories as `(alias, canonical path)`, in the order they were added.
    pub fn extra_dirs(&self) -> Vec<(String, PathBuf)> {
        self.extra
            .iter()
            .map(|extra| (extra.alias.clone(), extra.path.clone()))
            .collect()
    }

    pub fn root_path(&self) -> &Path {
        &self.root_path
    }

    /// The entries of the workspace root by name, each with whether it is a directory
    /// itself (a link to one is not), read through the root's descriptor in directory
    /// order.
    pub(crate) fn root_entries(&self) -> std::io::Result<Vec<(String, bool)>> {
        let mut entries = Vec::new();
        for name in self.root.entry_names()? {
            #[cfg(unix)]
            let is_dir = self.root.child_os(&name).is_ok();
            #[cfg(windows)]
            let is_dir = self.root.child(&name.to_string_lossy()).is_ok();
            entries.push((platform::printable_name(&name), is_dir));
        }
        Ok(entries)
    }

    pub fn with_sandbox(mut self, policy: SandboxPolicy) -> Self {
        self.sandbox = policy;
        self
    }

    /// The policy every shell built by this `Tools` runs under, including a one-shot
    /// unsandboxed grant. A caller that starts a process from it must confine the
    /// process to this policy and never to one recomputed from the session.
    pub(crate) fn sandbox(&self) -> SandboxPolicy {
        self.sandbox
    }

    pub fn with_web(mut self, web: bool) -> Self {
        self.web = web;
        self
    }

    pub fn can_write(&self) -> bool {
        self.write
    }

    pub fn can_shell(&self) -> bool {
        self.shell
    }

    pub fn can_web(&self) -> bool {
        self.web
    }

    pub fn definitions(&self) -> Vec<Value> {
        let mut specs = vec![
            (
                "read_file",
                if self.spill_capture {
                    "Read Office/ODF, XLSX (sheet_index, visible_cells A1:D20, content_layers data/formulas; formulas read back with their cached value or an explicit uncached marker), PDF (page_text/page_image), media (frames 1-6, bounded start_seconds/end_seconds clipping), or a UTF-8 file within the opted-in root, optionally by inclusive 1-based start_line/end_line or full=true. Lines are numbered N: content. Large results include anchors and a read_tool_output reference when available. Local PNG/JPEG/WebP/GIF images up to 4 MiB are attached directly."
                } else {
                    "Read Office/ODF, XLSX (sheet_index, visible_cells A1:D20, content_layers data/formulas), PDF (page_text/page_image), media (frames 1-6), or a UTF-8 text file within the opted-in root (256 KiB maximum, optional 1-based inclusive start_line/end_line), or view a local image (.png/.jpg/.jpeg/.webp/.gif, up to 4 MiB) directly. Text is returned as `line_number: content`, one line per line, so edit targets and follow-up ranges can quote the same numbers. Without a range, a file longer than 400 lines answers with an outline instead of the full text: the total line count, the first 60 lines and up to 200 declaration or heading lines (fn, struct, impl, class, function, def, export, ## ...) with their numbers. Then read just the part you need with start_line/end_line; pass full=true for the whole file."
                },
                json!({"path":{"type":"string"},"start_line":{"type":"integer","minimum":1},"end_line":{"type":"integer","minimum":1},"full":{"type":"boolean"},"sheet_index":{"type":"integer","minimum":1},"visible_cells":{"type":"string"},"start_page":{"type":"integer","minimum":1},"end_page":{"type":"integer","minimum":1},"start_seconds":{"type":"integer","minimum":0,"maximum":21600},"end_seconds":{"type":"integer","minimum":0,"maximum":21600},"frames":{"type":"integer","minimum":1,"maximum":6},"content_layers":{"type":"array","items":{"type":"string","enum":["data","formulas","page_text","page_image","frames"]}}}),
                json!(["path"]),
            ),
            (
                "view_image",
                "Inspect a local PNG, JPEG, WebP or GIF image (up to 4 MiB) within the opted-in root. Use for rendered screenshots, not text files.",
                json!({"path":{"type":"string"}}),
                json!(["path"]),
            ),
            (
                "list_dir",
                "List a directory within the opted-in root. Use '.' for the root.",
                json!({"path":{"type":"string"}}),
                json!(["path"]),
            ),
            (
                "find_files",
                "List files within the root that match pattern, sorted. A pattern containing * or ? is a glob where * and ? stay within one name and ** spans directories; any other pattern is a substring. A pattern with / is matched against the root-relative path, otherwise against the file name. Skips .git, target, node_modules and links.",
                json!({"pattern":{"type":"string"}}),
                json!(["pattern"]),
            ),
            (
                "grep_search",
                "Search file contents within the root for query and return matching lines as path:line: content. The query is a regular expression when it compiles as one, otherwise it is matched literally; regex: false forces a literal search. symbol: true treats query as a single identifier and lists likely declarations before references (40 each, lexical). semantic: true opts into a workspace-authorized .lyon/lsp.json provider and verifies locations against source, explicitly labeling lexical fallback when unavailable. Optional path limits the search to a directory or file; case_insensitive defaults to false. Skips .git, target, node_modules, links and binary files.",
                json!({"query":{"type":"string"},"path":{"type":"string"},"case_insensitive":{"type":"boolean"},"regex":{"type":"boolean"},"symbol":{"type":"boolean"},"semantic":{"type":"boolean"}}),
                json!(["query"]),
            ),
        ];
        specs.push((
            "load_skill",
            "Read a complete SKILL.md by skill name.",
            json!({"name":{"type":"string"}}),
            json!(["name"]),
        ));
        specs.push(("code_definition", "Go to symbol definition via lazy LSP (0-based line/character).", json!({"path":{"type":"string"},"line":{"type":"integer","minimum":0},"character":{"type":"integer","minimum":0}}), json!(["path"])));
        specs.push(("code_references", "Find symbol references via lazy LSP (0-based line/character).", json!({"path":{"type":"string"},"line":{"type":"integer","minimum":0},"character":{"type":"integer","minimum":0},"include_declarations":{"type":"boolean"}}), json!(["path"])));
        specs.push(("code_symbols", "List document or workspace symbols via lazy LSP.", json!({"path":{"type":"string"},"query":{"type":"string"}}), json!(["path"])));
        specs.push(("code_hover", "Get symbol hover type/docs via lazy LSP (0-based line/character).", json!({"path":{"type":"string"},"line":{"type":"integer","minimum":0},"character":{"type":"integer","minimum":0}}), json!(["path"])));
        specs.push(("code_diagnostics", "Fetch LSP diagnostics for a file within <=300ms budget.", json!({"path":{"type":"string"},"diagnostics_budget_ms":{"type":"integer","minimum":1,"maximum":300}}), json!(["path"])));
        specs.push(("repo_map", "Generate PageRank RepoMap (tail-injected, KV-cache safe).", json!({"token_budget":{"type":"integer","minimum":64,"maximum":8192},"focus_paths":{"type":"array","items":{"type":"string"}},"exclude_globs":{"type":"array","items":{"type":"string"}}}), json!([])));
        if self.web {
            specs.push(("web_search", "Search the public web. For official sources use site:domain plus keywords; checks same-host homepage links first.",json!({"query":{"type":"string"},"max_results":{"type":"integer","minimum":1,"maximum":10,"default":5}}),json!(["query"])));
            specs.push((
                "web_fetch",
                "Fetch a public HTTPS page and return its visible text; HTML is stripped to text. Intranet, loopback, private and link-local addresses are refused. Optional max_chars from 1000 to 32768 (default 8000).",
                json!({"url":{"type":"string"},"max_chars":{"type":"integer","minimum":1000,"maximum":32768,"default":WEB_DEFAULT_CHARS}}),
                json!(["url"]),
            ));
            specs.push((
                "browser",
                "Control a stateful headless Chromium browser via CDP. Actions: navigate (url), text (optional selector), click (selector), type (selector, text), eval (js), screenshot (optional path, default screenshot.png).",
                json!({
                    "action": {"type": "string", "enum": ["navigate", "text", "click", "type", "eval", "screenshot"]},
                    "url": {"type": "string"},
                    "selector": {"type": "string"},
                    "text": {"type": "string"},
                    "js": {"type": "string"},
                    "path": {"type": "string"}
                }),
                json!(["action"]),
            ));
        }
        if self.write {
            specs.push(("apply_patch", "Apply a workspace patch enclosed in *** Begin Patch and *** End Patch. Use *** Add File:, *** Update File: with @@ hunks, or *** Delete File: and relative paths. Prefix lines with +, - or space. Each resulting file is limited to 1 MiB.",json!({"patch":{"type":"string"}}),json!(["patch"])));
            specs.push(("office_create", "Write native Office: docx title, sections [{type: heading|paragraph|callout,text,level?},{type:bullets,items},{type:table,headers,rows}]; xlsx sheets [{name,rows}] (strings starting with = are formulas); pptx slides [{title,subtitle?,bullets?,table?:{headers,rows},notes?}].",
                json!({"path":{"type":"string"},"format":{"type":"string","enum":["docx","xlsx","pptx"]},"title":{"type":"string"},"sections":{"type":"array","items":{"type":"object","properties":{"type":{"type":"string","enum":["heading","paragraph","callout","bullets","table"]},"text":{"type":"string"},"level":{"type":"integer"},"items":{"type":"array","items":{"type":"string"}},"headers":{"type":"array","items":{"type":"string"}},"rows":{"type":"array","items":{"type":"array","items":{"anyOf":[{"type":"string"},{"type":"number"},{"type":"boolean"}]}}}},"required":["type"],"additionalProperties":false}},"sheets":{"type":"array","items":{"type":"object","properties":{"name":{"type":"string"},"rows":{"type":"array","items":{"type":"array","items":{"anyOf":[{"type":"string"},{"type":"number"},{"type":"boolean"}]}}}},"required":["name","rows"],"additionalProperties":false}},"slides":{"type":"array","items":{"type":"object","properties":{"title":{"type":"string"},"subtitle":{"type":"string"},"bullets":{"type":"array","items":{"type":"string"}},"table":{"type":"object","properties":{"headers":{"type":"array","items":{"type":"string"}},"rows":{"type":"array","items":{"type":"array","items":{"anyOf":[{"type":"string"},{"type":"number"},{"type":"boolean"}]}}}},"required":["headers","rows"],"additionalProperties":false},"notes":{"type":"string"}},"required":["title"],"additionalProperties":false}}}),json!(["path","format"])));
            specs.push((
                "write_file",
                "Atomically write a UTF-8 file within the root (1 MiB maximum). Missing directories along the path are created. A .ps1 with non-ASCII text gets a UTF-8 BOM so Windows PowerShell 5.1 reads it correctly.",
                json!({"path":{"type":"string"},"content":{"type":"string"}}),
                json!(["path","content"]),
            ));
            specs.push((
                "edit_file",
                "Replace text in an existing UTF-8 file within the root. Give either target and replacement, or edits, an array of {target, replacement} objects. Targets are matched exactly, applied in order, and each must occur exactly once; nothing is written unless every edit succeeds. A target that is unique once whitespace is normalized is applied anyway and the result says so; otherwise the error quotes the closest passages with line numbers and what differs. Optional start_line/end_line (1-based, inclusive; end_line defaults to start_line) replace those whole lines with replacement instead of searching, so target may be left out; with target, the range must hold exactly that text. A line range cannot be combined with edits. Permissions are kept. The resulting file is limited to 1 MiB.",
                json!({"path":{"type":"string"},"target":{"type":"string"},"replacement":{"type":"string"},"edits":{"type":"array","items":{"type":"object","properties":{"target":{"type":"string"},"replacement":{"type":"string"}},"required":["target","replacement"],"additionalProperties":false}},"start_line":{"type":"integer","minimum":1},"end_line":{"type":"integer","minimum":1}}),
                json!(["path"]),
            ));
            specs.push((
                "ast_edit",
                "Symbol-level atomic edit (op: replace|remove|insert_before|insert_after|rename) with 0-based UTF-16 range and post-edit diagnostics.",
                json!({"path":{"type":"string"},"op":{"type":"string","enum":["replace","remove","insert_before","insert_after","rename"]},"start_line":{"type":"integer","minimum":0},"start_character":{"type":"integer","minimum":0},"end_line":{"type":"integer","minimum":0},"end_character":{"type":"integer","minimum":0},"new_text":{"type":"string"},"new_name":{"type":"string"},"node_kind":{"type":"string"},"expected_text":{"type":"string"}}),
                json!(["path","op"]),
            ));
        }
        let shell_description = format!(
            "Run a shell command with root as working directory. No inherited environment. Optional timeout_secs from 1 to 300; the default is 30 for a short command and 120 for builds, test suites, renders, installs and containers (cargo, npm/pnpm, pytest, go test, docker, ffmpeg, blender, git clone, pip, make, ...). Bounded output. Set background=true to start it as a managed background task.{}",
            platform::shell_note()
        );
        if self.shell {
            specs.push((
                "shell",
                &shell_description,
                json!({"command":{"type":"string"},"timeout_secs":{"type":"integer","minimum":1,"maximum":300,"default":30},"background":{"type":"boolean","default":false,"description":"Start the command as a managed background task (same as background_run)."},"shell_type":{"type":"string","enum":["auto","cmd","pwsh","powershell","git_bash"],"default":"auto","description":"Windows only: which shell runs the command. auto and cmd use cmd.exe, pwsh PowerShell 7, powershell Windows PowerShell, git_bash Git for Windows' bash. A command spanning several lines runs from a temporary script instead of being joined with `&`. Ignored on Unix."}}),
                json!(["command"]),
            ));
            specs.push((
                "desktop_windows",
                "List visible desktop windows (index, process, title, active state) across Windows/macOS/Linux.",
                json!({}),
                json!([]),
            ));
            specs.push((
                "desktop_observe",
                "Observe current desktop state with change-gated SHA-256 frame hashing (active window, visible windows, UI summary, optional screenshot path).",
                json!({"include_image":{"type":"boolean","default":false}}),
                json!([]),
            ));
            specs.push((
                "desktop_act",
                "Execute a desktop reflex/control action through Lyon AutoSafe risk gate. Safe actions (page_down, page_up, zoom_in, zoom_out, reload, next_tab, prev_tab, back, find, focus, open_app, save_note) run immediately; sensitive actions (click, type, key_raw, unknown) are held for the host approval gate, which decides allow / deny / cancel — the model cannot approve them.",
                json!({
                    "action": {"type": "string"},
                    "target": {"type": "string"}
                }),
                json!(["action"]),
            ));
            specs.push((
                "desktop_reflex",
                "Execute a natural-language desktop reflex command (e.g. '下一页', '切到 Chrome', '记一下 ...', '看看屏幕') through Lyon AutoSafe risk gate. Matched safe reflexes run immediately; anything else is held for the host approval gate.",
                json!({
                    "command": {"type": "string"}
                }),
                json!(["command"]),
            ));
        }
        specs.into_iter().map(|(name, description, properties, required)| {
            json!({"type":"function", "function":{"name":name,"description":description,"parameters":{"type":"object","properties":properties,"required":required,"additionalProperties":false}}})
        }).collect()
    }

    pub async fn call(&self, name: &str, args: &str) -> crate::Result<String> {
        self.call_recording(name, args).await.map(|(out, _)| out)
    }

    pub async fn call_recording(
        &self,
        name: &str,
        args: &str,
    ) -> crate::Result<(String, Vec<FileChange>)> {
        let allowed = match name {
            "read_file" | "view_image" | "list_dir" | "find_files" | "grep_search" | "load_skill"
            | "code_definition" | "code_references" | "code_symbols" | "code_hover"
            | "code_diagnostics" | "repo_map" => true,
            "office_create" | "write_file" | "edit_file" | "apply_patch" | "ast_edit" => self.write,
            "shell" | "desktop_windows" | "desktop_observe" | "desktop_act" | "desktop_action" | "desktop_reflex" => self.shell,
            "web_fetch" | "web_search" | "browser" => self.web,
            _ => return Err("unknown tool".into()),
        };
        if !allowed {
            return Err("tool permission denied".into());
        }
        let mut args: Value = serde_json::from_str(args)?;
        crate::tools::files::normalize_call_path(self.root_path(), &mut args);
        let object = args.as_object().ok_or("arguments must be an object")?;
        validate(name, object)?;
        if name == "web_search" {
            return Ok((self.web_search(&args).await?, Vec::new()));
        }
        if name == "web_fetch" {
            return Ok((self.web_fetch(&args).await?, Vec::new()));
        }
        if name == "browser" {
            return Ok((self.browser_call(&args).await?, Vec::new()));
        }
        if matches!(
            name,
            "code_definition"
                | "code_references"
                | "code_symbols"
                | "code_hover"
                | "code_diagnostics"
                | "repo_map"
                | "ast_edit"
        ) {
            return crate::codeintel::run_codeintel_tool(self.root_path(), name, &args).await;
        }
        if matches!(
            name,
            "desktop_windows" | "desktop_observe" | "desktop_act" | "desktop_action" | "desktop_reflex"
        ) {
            let name = name.to_owned();
            let args = args.clone();
            // The risk is settled by the classifier and, for sensitive actions, by the
            // host. A `confirmed` argument from the model is not a parameter of either
            // tool and so never reaches this point.
            let approved = self.desktop_gate(name.as_str(), &args).await?;
            let out = run_desktop_blocking(move |cancel| -> crate::Result<String> {
                match name.as_str() {
                    "desktop_windows" => {
                        cancel.check()?;
                        let wins = crate::desktop::list_windows_cancellable(&cancel);
                        cancel.check()?;
                        Ok(serde_json::to_string_pretty(&wins)?)
                    }
                    "desktop_observe" => {
                        let include_img = args["include_image"].as_bool().unwrap_or(false);
                        let obs = crate::desktop::observe_screen_cancellable(include_img, &cancel);
                        cancel.check()?;
                        Ok(serde_json::to_string_pretty(&obs)?)
                    }
                    "desktop_act" | "desktop_action" => {
                        let action = args["action"].as_str().unwrap_or("");
                        let target = args["target"].as_str().unwrap_or("");
                        let out = crate::desktop::run_tool_action_cancellable(
                            action, target, approved, &cancel,
                        )?;
                        Ok(serde_json::to_string_pretty(&out)?)
                    }
                    "desktop_reflex" => {
                        let command = args["command"].as_str().unwrap_or("");
                        let out = crate::desktop::run_reflex_command_cancellable(
                            command, approved, &cancel,
                        )?;
                        Ok(serde_json::to_string_pretty(&out)?)
                    }
                    _ => unreachable!(),
                }
            })
            .await?;
            return Ok((out, Vec::new()));
        }
        if name == "shell" {
            let _permit = SHELL_SLOTS.acquire().await?;
            let command = args["command"].as_str().unwrap_or("");
            let shell_type = platform::ShellType::parse(args["shell_type"].as_str().unwrap_or(""))?;
            let timeout = shell_timeout_for(command, args["timeout_secs"].as_u64());
            return Ok((self.run_shell_with(command, timeout, shell_type).await?, Vec::new()));
        }
        let permit = FILE_SLOTS.acquire().await?;
        let is_edit = matches!(name, "write_file" | "edit_file" | "apply_patch");
        let (mut out, changes) = if matches!(
            name,
            "office_create" | "write_file" | "edit_file" | "apply_patch"
        ) && tokio::runtime::Handle::current().runtime_flavor()
            == tokio::runtime::RuntimeFlavor::MultiThread
        {
            tokio::task::block_in_place(|| self.file_call_recording(name, &args))?
        } else {
            let this = self.clone();
            let name_owned = name.to_owned();
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                this.file_call_recording(&name_owned, &args)
            })
            .await??
        };
        if is_edit
            && let Some(diag_note) =
                crate::codeintel::post_edit_diagnostics_note(self.root_path(), &changes).await
            {
                out.push_str(&diag_note);
            }
        Ok((out, changes))
    }

    pub(crate) fn normalize_path(&self, path: &str) -> crate::Result<String> {
        let (_, parts, prefix) = self.locate(path, false)?;
        let joined = parts.join("/");
        Ok(format!("{prefix}{joined}"))
    }

    // Undo and redo only own bytes observed at the checkpoint. Compare under
    // the same directory lock used for replacement, including on partial retry.
    pub(crate) fn restore_file_state(
        &self, path: &str, expected: Option<&[u8]>, target: Option<&[u8]>, retry_absent: bool,
    ) -> crate::Result<()> {
        let (dir, name) = match self.parent(path, target.is_some() && (expected.is_none() || retry_absent), false) {
            Ok(pair) => pair,
            Err(e) if target.is_none() && platform::refusal(e.as_ref()) == Some(platform::Refusal::Missing) => return Ok(()),
            Err(e) => return Err(e),
        };
        let _lock = dir.lock()?;
        let mut mode = None;
        let current = if let Some((file, old_mode)) = dir.open_file(&name)? {
            mode = Some(old_mode);
            let limit = expected.map_or(0, |x| x.len()).max(target.map_or(0, |x| x.len()));
            let mut data = Vec::new();
            file.take(limit as u64 + 1).read_to_end(&mut data)?;
            Some(data)
        } else {
            None
        };
        if current.as_deref() == target { return Ok(()); }
        if current.as_deref() != expected && !(retry_absent && current.is_none()) {
            return Err(format!("文件已在外部修改，未覆盖：{path}").into());
        }
        match target {
            Some(bytes) => dir.write(&name, bytes, default_workspace_file_mode(mode))?,
            None => dir.remove(&name)?,
        }
        Ok(())
    }

    pub(crate) fn parts(path: &str) -> crate::Result<Vec<&str>> {
        let mut parts = Vec::new();
        for component in Path::new(path).components() {
            match component {
                Component::Normal(part) => parts.push(part.to_str().ok_or("path must be UTF-8")?),
                Component::CurDir => (),
                _ => return Err("path must be relative and cannot traverse parents".into()),
            }
        }
        Ok(parts)
    }

    /// The directory descriptor a tool path resolves from, its validated components, and the
    /// prefix that spells the same location in a tool call: an added directory for
    /// `@alias/rest`, the added directory an absolute path lies under, or the main root for
    /// anything else. Absolute paths under the main root stay refused.
    /// Names of the configured `@alias` roots, for scoring a read of `@alias/rest`
    /// as a read of the location the alias names rather than of a different file.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn aliases(&self) -> Vec<String> {
        self.extra.iter().map(|extra| extra.alias.clone()).collect()
    }

    pub(crate) fn locate<'a>(
        &self,
        path: &'a str,
        allow_readonly: bool,
    ) -> crate::Result<(Dir, Vec<&'a str>, String)> {
        if self.linked_agent
            && !allow_readonly
            && Self::parts(path)?.iter().any(|s| {
                s.trim_end_matches([' ', '.']).eq_ignore_ascii_case(".git") || s.contains(':')
            })
        {
            return Err("cannot modify worktree metadata".into());
        }
        if let Some(rest) = path.strip_prefix('@') {
            let (alias, rest) = rest.split_once('/').unwrap_or((rest, "."));
            let extra = self
                .extra
                .iter()
                .find(|extra| extra.alias == alias)
                .ok_or("未知工作区别名")?;
            let dir = extra.dir.reopen()?;
            return Ok((dir, Self::parts(rest)?, format!("@{alias}/")));
        }
        if Path::new(path).is_absolute() {
            for extra in &self.extra {
                if let Ok(rest) = Path::new(path).strip_prefix(&extra.path) {
                    let dir = extra.dir.reopen()?;
                    return Ok((
                        dir,
                        Self::parts(rest.to_str().ok_or("path must be UTF-8")?)?,
                        format!("{}/", extra.path.display()),
                    ));
                }
            }
            if allow_readonly {
                for (skills_path, skills_dir) in &self.skills_roots {
                    if let Some(rest) = strip_skills_prefix(Path::new(path), skills_path) {
                        let dir = skills_dir.reopen()?;
                        return Ok((
                            dir,
                            Self::parts(rest.to_str().ok_or("path must be UTF-8")?)?,
                            format!("{}/", platform::display_path(skills_path)),
                        ));
                    }
                }
            }
            return Err("path must be relative and cannot traverse parents".into());
        }
        let dir = self.root.reopen()?;
        Ok((dir, Self::parts(path)?, String::new()))
    }

    pub(crate) fn parent(
        &self,
        path: &str,
        create: bool,
        allow_readonly: bool,
    ) -> crate::Result<(Dir, String)> {
        let (root, mut parts, _) = self.locate(path, allow_readonly)?;
        let name = parts.pop().unwrap_or(".").to_owned();
        Ok((platform::descend(root, &parts, create)?, name))
    }

    pub(crate) fn open(&self, path: &str) -> crate::Result<Option<File>> {
        let (dir, name) = self.parent(path, false, true)?;
        Ok(dir.open_file(&name)?.map(|(file, _)| file))
    }

    pub(crate) fn agent_subdir(&self, path: &str) -> crate::Result<Self> {
        let relative = self.normalize_path(path)?;
        if relative.is_empty() || path.starts_with('@') || Path::new(path).is_absolute() {
            return Err("invalid agent workspace".into());
        }
        let mut tools = self.clone();
        tools.root = Arc::new(self.open_dir(&relative)?);
        tools.root_path.push(relative);
        tools.extra.clear();
        tools.skills_roots.clear();
        Ok(tools)
    }

    pub(crate) fn open_dir(&self, path: &str) -> crate::Result<Dir> {
        let (dir, name) = self.parent(path, false, true)?;
        dir.child(&name)
    }

    pub fn completions(&self, query: &str) -> Vec<String> {
        let query: Vec<char> = query
            .strip_prefix('@')
            .unwrap_or(query)
            .chars()
            .filter(|c| !c.is_control())
            .take(COMPLETION_QUERY)
            .collect();
        let sensitive = query.iter().any(|c| c.is_uppercase());
        let mut matches: Vec<(i64, String)> = Vec::new();
        let _ = walk(
            &self.root,
            "",
            0,
            &mut Budget::default(),
            &mut |_, path, _| {
                if path.len() <= COMPLETION_PATH
                    && !path.chars().any(|c| c.is_control() || c.is_whitespace())
                    && let Some(score) = fuzzy(&query, path, sensitive)
                {
                    matches.push((score, path.to_owned()));
                    if matches.len() >= COMPLETIONS * 2 {
                        rank(&mut matches);
                        matches.truncate(COMPLETIONS);
                    }
                }
                Ok(())
            },
        );
        rank(&mut matches);
        matches.truncate(COMPLETIONS);
        matches.into_iter().map(|(_, path)| path).collect()
    }

    pub(crate) fn file_call_recording(
        &self,
        tool: &str,
        args: &Value,
    ) -> crate::Result<(String, Vec<FileChange>)> {
        let text = |key: &str| args[key].as_str().unwrap();
        match tool {
            "apply_patch" => return self.apply_patch_recording(crate::tools::files::patch_argument(args)?),
            "load_skill" => return Ok((crate::context::load_skill(self, text("name"))?, Vec::new())),
            "find_files" => return Ok((self.find_files(text("pattern"), args["path"].as_str())?, Vec::new())),
            "grep_search" => {
                return Ok((
                    self.grep_search(
                        text("query"),
                        args["path"].as_str(),
                        args["case_insensitive"].as_bool().unwrap_or(false),
                        args["regex"].as_bool().unwrap_or(true),
                        args["symbol"].as_bool().unwrap_or(false),
                        args["semantic"].as_bool().unwrap_or(false),
                    )?,
                    Vec::new(),
                ));
            }
            "write_file" | "office_create" => {
                let raw_path = text("path");
                let norm = self.normalize_path(raw_path)?;
                let content = if tool == "office_create" {
                    office_write::create(args)?
                } else {
                    let content = text("content");
                    // Windows PowerShell 5.1 needs a BOM for non-ASCII scripts.
                    if raw_path.to_ascii_lowercase().ends_with(".ps1")
                        && !content.starts_with('\u{feff}') && !content.is_ascii()
                    {
                        format!("\u{feff}{content}").into_bytes()
                    } else {
                        content.as_bytes().to_vec()
                    }
                };
                if content.len() > WRITE_LIMIT {
                    return Err("file exceeds write limit".into());
                }
                let (dir, name) = self.parent(raw_path, true, false)?;
                let _lock = dir.lock()?;
                let (before, mode) = match dir.open_file(&name)? {
                    Some((file, mode)) => {
                        let (bytes, over) = read_up_to(&file, WRITE_LIMIT)?;
                        // An existing file too large to capture cannot be undone: refusing
                        // keeps it, where overwriting with no preimage would make undo delete it.
                        if over {
                            return Err(format!(
                                "refusing to overwrite existing file larger than {} MiB without undo preimage",
                                WRITE_LIMIT / (1024 * 1024)
                            )
                            .into());
                        }
                        (Some(bytes), Some(mode))
                    }
                    None => (None, None),
                };
                dir.write(&name, &content, default_workspace_file_mode(mode))?;
                return Ok((
                    "File written.".into(),
                    vec![FileChange {
                        path: norm,
                        before,
                        after: Some(content),
                    }],
                ));
            }
            _ => (),
        }
        let raw_path = text("path");
        if matches!(tool, "read_file" | "view_image")
            && let Some((summary, _)) = self.media_call(tool, args)?
        {
            return Ok((summary, Vec::new()));
        }
        let (dir, name) = self.parent(raw_path, false, tool != "edit_file")?;
        match tool {
            "edit_file" => {
                let norm = self.normalize_path(raw_path)?;
                let _lock = dir.lock()?;
                let (msg, before, after) = self.edit(&dir, &name, args)?;
                Ok((
                    msg,
                    vec![FileChange {
                        path: norm,
                        before: Some(before),
                        after: Some(after),
                    }],
                ))
            }
            "list_dir" => {
                let dir = dir.child(&name)?;
                let mut names = Vec::new();
                let mut bytes = 2;
                for name in dir.entry_names()? {
                    #[cfg(unix)]
                    let name = platform::printable_name(&name);
                    #[cfg(windows)]
                    let name = name.to_string_lossy().into_owned();
                    bytes += serde_json::to_string(&name)?.len() + 1;
                    if bytes > OUTPUT_LIMIT {
                        return Err("listing exceeds output limit".into());
                    }
                    names.push(name);
                }
                Ok((json_list(&mut names)?, Vec::new()))
            }
            "read_file" => {
                let Some((file, _)) = dir.open_file(&name)? else {
                    return Err("file does not exist".into());
                };
                let start = args["start_line"].as_u64();
                let end = args["end_line"].as_u64();
                // Every text read is numbered `1: ...`, so an edit or a follow-up range
                // can quote the same line numbers the model already saw.
                let whole = start.is_none()
                    && end.is_none()
                    && !args["full"].as_bool().unwrap_or(false);
                // Mid-turn the whole read is numbered like a range, so the spilled
                // output can be paged with `read_tool_output`; elsewhere it is an outline.
                let text = if whole && !self.spill_capture { read_whole(file)? } else {
                    numbered_lines(file, start.unwrap_or(1), end.unwrap_or(u64::MAX), self.spill_capture)?
                };
                Ok((text, Vec::new()))
            }
            _ => Err("unknown tool".into()),
        }
    }

    pub(crate) fn media_call(
        &self,
        tool: &str,
        args: &Value,
    ) -> crate::Result<Option<(String, Vec<String>)>> {
        validate(tool, args.as_object().ok_or("arguments must be an object")?)?;
        multimodal::read(self, tool, args)
    }

    pub(crate) fn edit(&self, dir: &Dir, name: &str, args: &Value) -> crate::Result<(String, Vec<u8>, Vec<u8>)> {
        let edits: Vec<(&str, &str)> = match args.get("edits") {
            Some(Value::Array(edits)) => edits
                .iter()
                .map(|edit| {
                    (
                        edit["target"].as_str().unwrap(),
                        edit["replacement"].as_str().unwrap(),
                    )
                })
                .collect(),
            // A line range needs no target to search for.
            _ if args.get("start_line").is_some() => Vec::new(),
            _ => vec![(
                args["target"].as_str().unwrap(),
                args["replacement"].as_str().unwrap(),
            )],
        };
        let Some((file, mode)) = dir.open_file(name)? else {
            return Err("file does not exist".into());
        };
        let (bytes, over) = read_up_to(&file, WRITE_LIMIT)?;
        if over {
            return Err("file exceeds edit limit".into());
        }
        let before = bytes.clone();
        let mut content = String::from_utf8(bytes)?;
        // A UTF-8 BOM belongs to the file, not to line 1: match and edit the body,
        // then put the same BOM back before writing.
        let bom = content.starts_with('\u{feff}');
        if bom {
            content.remove(0);
        }
        let message = match args.get("start_line").and_then(Value::as_u64) {
            // A line range replaces those lines outright; `target`, when given, only verifies them.
            Some(start) => {
                let end = args.get("end_line").and_then(Value::as_u64).unwrap_or(start);
                let at_start = start == 1;
                let target = args
                    .get("target")
                    .and_then(Value::as_str)
                    .map(|text| without_copied_bom(text, bom, at_start));
                let replacement = without_copied_bom(
                    args["replacement"].as_str().unwrap(),
                    bom,
                    at_start,
                );
                edit_lines(&mut content, start, end, target, replacement)?
            }
            None => {
                let mut notes = Vec::new();
                for (index, &(original_target, original_replacement)) in edits.iter().enumerate() {
                    // Restrict a copied-BOM reading to byte zero before considering
                    // uniqueness: the marker belongs to the first line only.
                    let stripped = match bom {
                        true => original_target
                            .strip_prefix('\u{feff}')
                            .filter(|text| !text.is_empty()),
                        false => None,
                    };
                    let literal_first = content.find(original_target);
                    let copied_exact = stripped.filter(|text| content.starts_with(text));
                    let copied_tolerant = match stripped {
                        Some(text) if copied_exact.is_none() => {
                            patch::whitespace_tolerant_match_first_line(
                                &content,
                                text,
                                original_replacement,
                            )
                        }
                        _ => None,
                    };
                    let literal_tolerant = match literal_first {
                        None => patch::whitespace_tolerant_match(
                            &content,
                            original_target,
                            original_replacement,
                        ),
                        Some(_) => None,
                    };
                    let literal = literal_first.is_some()
                        || patch::whitespace_tolerant_match_exists(&content, original_target);
                    let copied = copied_exact.is_some() || copied_tolerant.is_some();
                    if literal && copied {
                        return Err(ambiguous_bom(index, original_target).into());
                    }
                    let exact = match copied_exact {
                        Some(text) => Some(0..text.len()),
                        None => match literal_first {
                            Some(offset) if offset == content.rfind(original_target).unwrap() => {
                                Some(offset..offset + original_target.len())
                            }
                            Some(_) => {
                                return Err(no_match(
                                    &content,
                                    index,
                                    original_target,
                                    literal_first,
                                )
                                .into());
                            }
                            None => None,
                        },
                    };
                    match exact {
                        Some(span) => {
                            let replacement = without_copied_bom(
                                original_replacement,
                                bom,
                                span.start == 0,
                            );
                            // A CRLF file keeps its line endings: the replacement's newlines
                            // are the file's, as the tolerant and line-range paths already do.
                            let replacement = with_file_newlines(&content, replacement);
                            content.replace_range(span, &replacement);
                        }
                        None => match literal_tolerant {
                            Some((start, end, adjusted)) => {
                                let adjusted = match bom && start == 0 {
                                    true => adjusted
                                        .strip_prefix('\u{feff}')
                                        .unwrap_or(&adjusted)
                                        .to_owned(),
                                    false => adjusted,
                                };
                                content.replace_range(start..end, &adjusted);
                                notes.push(format!(
                                    "edit {} 已按空白容错匹配 (matched after whitespace normalization)",
                                    index + 1
                                ));
                            }
                            None => match copied_tolerant {
                                Some((start, end, adjusted)) => {
                                    let adjusted = match bom && start == 0 {
                                        true => adjusted
                                            .strip_prefix('\u{feff}')
                                            .unwrap_or(&adjusted)
                                            .to_owned(),
                                        false => adjusted,
                                    };
                                    content.replace_range(start..end, &adjusted);
                                    notes.push(format!(
                                        "edit {} 已按空白容错匹配 (matched after whitespace normalization)",
                                        index + 1
                                    ));
                                }
                                None => {
                                    return Err(
                                        no_match(&content, index, original_target, literal_first)
                                            .into(),
                                    );
                                }
                            },
                        },
                    }
                    if content.len() > WRITE_LIMIT {
                        return Err("file exceeds write limit".into());
                    }
                }
                match notes.is_empty() {
                    true => "File edited.".into(),
                    false => format!("File edited. {}.", notes.join("; ")),
                }
            }
        };
        if bom {
            content.insert(0, '\u{feff}');
        }
        if content.len() > WRITE_LIMIT {
            return Err("file exceeds write limit".into());
        }
        dir.write(name, content.as_bytes(), Some(mode))?;
        Ok((message, before, content.into_bytes()))
    }

    pub(crate) fn find_files(&self, pattern: &str, path: Option<&str>) -> crate::Result<String> {
        let scope = crate::tools::files::find_scope(path)?;
        // Keep the JSON list intact through the engine's history clipping step.
        const LIMIT: usize = crate::engine::TOOL_BYTES;
        if pattern.len() > 4096 {
            return Err("pattern too long".into());
        }
        let pattern = Pattern::new(pattern);
        let mut paths = Vec::new();
        let mut budget = Budget::default();
        walk(
            &self.root.reopen()?,
            "",
            0,
            &mut budget,
            &mut |budget, path, _| {
                let relative = match &scope {
                    Some(prefix) => match path.strip_prefix(prefix.as_str()) { Some(rest) => rest, None => return Ok(()) },
                    None => path,
                };
                if pattern.matches(relative) {
                    let size = serde_json::to_string(path)?.len() + 1;
                    if budget.bytes + size + 2 > LIMIT {
                        budget.list_full = true;
                    } else {
                        budget.bytes += size;
                        paths.push(path.to_owned());
                    }
                }
                Ok(())
            },
        )?;
        let mut notes = budget.notes("use list_dir to look inside one directory");
        if !notes.is_empty() && budget.bytes + 3 + notes.len() > LIMIT {
            budget.list_full = true;
            notes = budget.notes("use list_dir to look inside one directory");
            while budget.bytes + 3 + notes.len() > LIMIT {
                let Some(path) = paths.pop() else { break };
                budget.bytes -= serde_json::to_string(&path)?.len() + 1;
            }
        }
        let mut list = json_list(&mut paths)?;
        if !notes.is_empty() {
            list.push('\n');
            list.push_str(&notes);
        }
        Ok(list)
    }

    pub(crate) fn grep_search(
        &self,
        query: &str,
        path: Option<&str>,
        case_insensitive: bool,
        regex_enabled: bool,
        symbol: bool,
        semantic: bool,
    ) -> crate::Result<String> {
        let mut declarations = Vec::new();
        let mut references = Vec::new();
        let mut omitted = 0usize;
        let (matcher, declaration) = if symbol {
            if query.len() > 256 || !query.chars().all(|c| c == '_' || c.is_alphanumeric()) {
                return Err("grep_search: symbol requires one identifier (up to 256 bytes)".into());
            }
            if path.is_none()
                && let Some(output) = symbol_index::search(self, query, case_insensitive)? {
                    return Ok(output);
                }
            let name = regex::escape(query);
            let pattern = format!(r"\b{name}\b");
            let decl = format!(
                r"^\s*(?:(?:pub(?:\([^)]*\))?|async|unsafe|export|default|static|abstract)\s+)*(?:fn|def|func(?:\s+\([^)]*\))?|class|struct|trait|interface|enum|type|function|const|let|var|mod)\s+{pattern}"
            );
            let re = regex::RegexBuilder::new(&decl).case_insensitive(case_insensitive).build()?;
            (Matcher::new(&pattern, true, case_insensitive), Some(re))
        } else {
            (Matcher::new(query, regex_enabled, case_insensitive), None)
        };
        // Entries are (path, matches in that file, kept lines).
        let mut results: Vec<(String, usize, Vec<String>)> = Vec::new();
        let mut total = 0usize;
        let mut kept_lines = 0usize;
        let mut kept_bytes = 0usize;
        let mut bytes_full = false;
        let mut skipped = 0usize;
        let mut budget = Budget::default();
        let mut visit = |budget: &mut Budget, path: &str, file: &File| -> crate::Result<()> {
            let (bytes, over) = read_up_to(file, WRITE_LIMIT)?;
            if over {
                skipped += 1;
                return Ok(());
            }
            if bytes.contains(&0) {
                return Ok(());
            }
            let Ok(text) = std::str::from_utf8(&bytes) else {
                return Ok(());
            };
            let mut found = Vec::new();
            let mut count = 0usize;
            let keep = !bytes_full && (self.spill_capture || results.len() < GREP_MAX_FILES);
            for (index, line) in text.lines().enumerate() {
                if !matcher.is_match(line) {
                    continue;
                }
                if let Some(re) = &declaration {
                    let hits = if re.is_match(line) { &mut declarations } else { &mut references };
                    if bytes_full || (!self.spill_capture && hits.len() == 40) {
                        omitted += 1;
                        continue;
                    }
                    let end = if self.spill_capture { line.len() } else { line.floor_char_boundary(line.len().min(320)) };
                    let excerpt = &line[..end];
                    let suffix = if end < line.len() { "…" } else { "" };
                    let hit = format!("{path}:{}: {excerpt}{suffix}", index + 1);
                    if !self.spill_capture && budget.bytes + hit.len() + 1 > OUTPUT_LIMIT - GREP_FOOTER_RESERVE {
                        omitted += 1;
                        continue;
                    }
                    budget.bytes += hit.len() + 1;
                    bytes_full |= self.spill_capture && budget.bytes > SPILL_LIMIT;
                    hits.push(hit);
                    continue;
                }
                total += 1;
                count += 1;
                if !keep || bytes_full || (!self.spill_capture && kept_lines >= GREP_MAX_LINES) {
                    continue;
                }
                // `end` is the byte offset right after 300 characters, so the cut keeps whole chars.
                let end = if self.spill_capture { line.len() } else { line.char_indices().nth(GREP_LINE_CHARS).map_or(line.len(), |(i, _)| i) };
                let suffix = if end < line.len() { "…" } else { "" };
                let hit = format!("{path}:{}: {}{suffix}", index + 1, &line[..end]);
                if !self.spill_capture && kept_bytes + hit.len() + 1 > OUTPUT_LIMIT - GREP_FOOTER_RESERVE {
                    bytes_full = true;
                    continue;
                }
                kept_bytes += hit.len() + 1;
                bytes_full |= self.spill_capture && kept_bytes > SPILL_LIMIT;
                kept_lines += 1;
                found.push(hit);
            }
            if count > 0 {
                results.push((path.to_owned(), count, found));
            }
            Ok(())
        };
        match path {
            None => walk(&self.root.reopen()?, "", 0, &mut budget, &mut visit)?,
            Some(path) => {
                let (_, parts, prefix) = self.locate(path, true)?;
                if let Some(skipped) = parts
                    .iter()
                    .copied()
                    .find(|part| SKIPPED_NAMES.contains(part))
                {
                    // Policy, not a miss: say so, rather than report a search that found
                    // nothing when nothing was searched.
                    let end = path
                        .char_indices()
                        .nth(GREP_PATH_BYTES)
                        .map_or(path.len(), |(i, _)| i);
                    let suffix = if end < path.len() { "…" } else { "" };
                    return Ok(format!(
                        "Not searching \"{}{suffix}\": the search never enters {skipped}.",
                        &path[..end]
                    ));
                }
                let (dir, name) = self.parent(path, false, true)?;
                let relative = parts.join("/");
                let full = format!("{prefix}{relative}");
                let folder = if relative.is_empty() {
                    prefix
                } else {
                    format!("{full}/")
                };
                match dir.child(&name) {
                    Ok(dir) => walk(&dir, &folder, 0, &mut budget, &mut visit)?,
                    Err(error) if platform::not_directory(error.as_ref()) => {
                        let Some((file, _)) = dir.open_file(&name)? else {
                            return Err("file does not exist".into());
                        };
                        visit(&mut budget, &full, &file)?;
                    }
                    Err(error) => return Err(error),
                }
            }
        }
        results.sort_by(|a, b| a.0.cmp(&b.0));
        let mut output = String::new();
        for (_, _, lines) in &results {
            for line in lines {
                output.push_str(line);
                output.push('\n');
            }
        }
        if symbol {
            for (label, mut hits) in [("Likely declarations", declarations), ("References", references)] {
                if !hits.is_empty() {
                    hits.sort();
                    output.push_str(&format!("{label}:\n{}\n", hits.join("\n")));
                }
            }
            if omitted > 0 {
                output.push_str(&format!("[{omitted} more matches; narrow path]\n"));
            }
        } else if total > kept_lines {
            output.push_str(&format!(
                "[showing {kept_lines} of {total} matches; {} omitted]\n",
                total - kept_lines
            ));
            let mut counts: Vec<(&str, usize)> =
                results.iter().map(|(path, count, _)| (path.as_str(), *count)).collect();
            counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
            output.push_str("Matches per file:\n");
            for (path, count) in counts.iter().take(GREP_FILE_SUMMARY) {
                let end = path.floor_char_boundary(path.len().min(GREP_PATH_BYTES));
                let snip = if end < path.len() { "…" } else { "" };
                output.push_str(&format!("  {}{snip}: {count}\n", &path[..end]));
            }
            output.push_str(
                "Narrow the search: pass \"path\" (a subdirectory or one file), use a more specific regex, or pick files with find_files (glob) and grep them by path.\n",
            );
        }
        if skipped > 0 {
            output.push_str(&format!(
                "[skipped {skipped} files larger than {} MiB]\n",
                WRITE_LIMIT / (1024 * 1024)
            ));
        }
        // What the walk could not see is said here too, so "No matches." means the whole
        // tree was searched.
        output.push_str(&budget.notes("pass \"path\" to search one directory"));
        let result = if output.is_empty() {
            "No matches.".to_owned()
        } else if self.spill_capture {
            output
        } else {
            fit_output(output)
        };
        if semantic {
            return match semantic::search(self, query, path)? {
                semantic::Semantic::Hits(text) => Ok(text),
                semantic::Semantic::Unavailable(reason) => {
                    Ok(format!("Search: lexical fallback (semantic provider unavailable: {reason})\n{result}"))
                }
            };
        }
        Ok(result)
    }

    pub(crate) fn shell_command(&self, command: &str) -> crate::Result<tokio::process::Command> {
        self.shell_command_typed(command, platform::ShellType::Auto)
    }

    pub(crate) fn shell_command_typed(
        &self,
        command: &str,
        shell_type: platform::ShellType,
    ) -> crate::Result<tokio::process::Command> {
        Ok(self.shell_std(command, shell_type)?.into())
    }

    /// A sandbox-confined shell process for internal helpers that need direct stdio.
    pub(crate) fn shell_std(
        &self,
        command: &str,
        shell_type: platform::ShellType,
    ) -> crate::Result<std::process::Command> {
        let configured = crate::profiles::extra_env();
        let custom = configured.iter().find(|(name, _)| name == "TMPDIR");
        // Workspace-write under bubblewrap writes temporary files into a private
        // tmpfs mounted at /tmp, so no .lyon-tmp directory is created in the workspace.
        let private_tmp = self.sandbox.private_tmp_namespace();
        let tmp_root = if self.sandbox == SandboxPolicy::WorkspaceWrite && let Some((_, value)) = custom {
            let path = PathBuf::from(value);
            let dir = platform::open_absolute_dir(&path)?;
            Some((path, dir))
        } else {
            None
        };
        let mut cmd = self.sandbox.shell(
            command,
            (&self.root_path, &self.root),
            self.extra
                .iter()
                .map(|d| (d.path.as_path(), d.dir.as_ref()))
                .chain(tmp_root.as_ref().map(|(p, d)| (p.as_path(), d))),
            shell_type,
        )?;
        cmd.env_clear();
        if custom.is_none() && !private_tmp && (self.sandbox == SandboxPolicy::WorkspaceWrite
            || (matches!(self.sandbox, SandboxPolicy::Off | SandboxPolicy::DevRestricted) && !SessionTmp::system_takes_files())) {
            self.session_tmp.get_or_init(|| {
                SessionTmp::create(&self.root_path, &self.session).or_else(|_| {
                    SessionTmp::create(&self.root_path, &format!("p{}-{}", std::process::id(), platform::serial()))
                }).ok()
            }).as_ref().ok_or("cannot create a private workspace temporary directory")?;
        }
        #[cfg(windows)]
        {
            platform::keep_basics_std(&mut cmd);
            cmd.env("PATH", build_shell_path());
        }
        #[cfg(unix)]
        {
            // HOME, USER, LANG, PATH and TMPDIR: the workspace's own directory when
            // the system takes no files. The profile's own `env` and `tmpdir` follow.
            platform::keep_basics_std(&mut cmd, self.session_tmp().as_deref());
        }
        // The test-only executor: a stub directory in front of `PATH`, so a test that
        // names a real destructive tool runs only the stub it planted there.
        #[cfg(test)]
        if let Some(stub) = &self.shell_path {
            let inherited = cmd.get_envs()
                .find(|(k, _)| *k == std::ffi::OsStr::new("PATH"))
                .and_then(|(_, v)| v)
                .map(std::env::split_paths)
                .into_iter()
                .flatten();
            let joined = std::env::join_paths(std::iter::once(stub.clone()).chain(inherited))
                .unwrap_or_else(|_| std::ffi::OsString::from(stub));
            cmd.env("PATH", joined);
        }
        // LYON-PSTACK-144: the nested-dispatch marker is the one variable beyond the
        // basics that a shell child inherits, always as the constant `1`, so a
        // nested dispatcher's guard (`if os.getenv('LYON_PSTACK_CHILD')`) sees it
        // through `shell`, `background_run` and the warm pool worker alike.
        if let Some(marker) = nested_marker(std::env::var_os("LYON_PSTACK_CHILD").as_deref()) {
            cmd.env("LYON_PSTACK_CHILD", marker);
        }
        if private_tmp {
            // Default to the namespace /tmp; an explicit profile setting stays.
            for key in ["TMPDIR", "TEMP", "TMP"] {
                if !configured.iter().any(|(name, _)| name.eq_ignore_ascii_case(key)) { cmd.env(key, "/tmp"); }
            }
        } else if custom.is_none() && let Some(tmp_path) = self.session_tmp() {
            for key in ["TMPDIR", "TEMP", "TMP"] { cmd.env(key, &tmp_path); }
        }
        // Ruling 2: a sandboxed shell's build caches live in the session temp directory.
        if let Some(tmp) = self.session_tmp().filter(|_| self.sandbox != SandboxPolicy::Off && custom.is_none()) {
            for (name, value) in platform::session_cache_env(&tmp) { cmd.env(name, value); }
        }
        Ok(cmd)
    }

    #[cfg(test)]
    pub(crate) async fn run_shell(&self, command: &str, timeout: Duration) -> crate::Result<String> {
        self.run_shell_with(command, timeout, platform::ShellType::Auto)
            .await
    }

    pub(crate) async fn run_shell_with(&self, command: &str, timeout: Duration, shell_type: platform::ShellType) -> crate::Result<String> {
        // WIN-P0-10: the executor's own transcript. Every script that reaches a shell is
        // recorded before it runs, so a test can prove a refusal or a cancelled approval
        // left nothing at the executor at all, without trusting the absence of side effects.
        #[cfg(test)]
        Self::shell_transcript().lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(command.to_owned());
        let limit = if self.spill_capture { SPILL_LIMIT + 1 } else { OUTPUT_LIMIT };
        #[cfg(unix)]
        if self.pools_shell() && shell_pool::eligible(command) {
            let (out, err, code) = tokio::time::timeout(timeout, shell_pool::run(self, command, limit))
                .await.map_err(|_| ShellTimeout)??;
            return self.shell_result(limit, out, err, Some(code));
        }
        self.run_cold_shell_with(command, timeout, limit, shell_type)
            .await
    }

    /// Whether a command may run in the warm shell pool. A delegated child's shell runs
    /// unsandboxed but is followed by the per-command descendant cleanup of the cold path
    /// (`run_cold_shell`), and a pooled worker outlives the command, so it must never
    /// serve one: the child's background processes would escape that cleanup.
    #[cfg(unix)]
    pub(crate) fn pools_shell(&self) -> bool {
        let eligible = !self.linked_agent && self.sandbox == SandboxPolicy::Off;
        // A warm worker was started with its own `PATH`; the instrumented executor must
        // spawn a fresh shell per command so the stub directory is in front.
        #[cfg(test)]
        let eligible = eligible && self.shell_path.is_none();
        eligible
    }

    #[cfg(test)]
    pub(crate) async fn run_cold_shell(&self, command: &str, timeout: Duration, limit: usize) -> crate::Result<String> {
        self.run_cold_shell_with(command, timeout, limit, platform::ShellType::Auto)
            .await
    }

    pub(crate) async fn run_cold_shell_with(&self, command: &str, timeout: Duration, limit: usize, shell_type: platform::ShellType) -> crate::Result<String> {
        use std::process::Stdio;
        #[cfg(unix)]
        struct Cutoff<R> {
            inner: R,
            exit: Option<std::pin::Pin<Box<tokio::sync::oneshot::Receiver<()>>>>,
            grace: Option<std::pin::Pin<Box<tokio::time::Sleep>>>,
        }
        #[cfg(unix)]
        impl<R: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for Cutoff<R> {
            fn poll_read(
                self: std::pin::Pin<&mut Self>,
                cx: &mut std::task::Context<'_>,
                buf: &mut tokio::io::ReadBuf<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                use std::future::Future;
                use std::task::Poll;
                let this = self.get_mut();
                let mut exit_now = false;
                if let Some(exit) = this.exit.as_mut() {
                    exit_now = exit.as_mut().poll(cx).is_ready();
                }
                if exit_now {
                    this.exit = None;
                    this.grace = Some(Box::pin(tokio::time::sleep(Duration::from_millis(200))));
                }
                if let Some(grace) = this.grace.as_mut()
                    && grace.as_mut().poll(cx).is_ready()
                {
                    return Poll::Ready(Ok(()));
                }
                tokio::io::AsyncRead::poll_read(std::pin::Pin::new(&mut this.inner), cx, buf)
            }
        }
        let mut command = self.shell_command_typed(command, shell_type)?;
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        platform::own_group(&mut command);
        command.kill_on_drop(true);
        let mut child = command.spawn()?;
        let mut group = contain_child(&mut child, platform::Group::of).await?;
        let stdout = child.stdout.take().ok_or("missing stdout")?;
        let stderr = child.stderr.take().ok_or("missing stderr")?;
        #[cfg(unix)]
        let (exit_out, exit_out_rx) = tokio::sync::oneshot::channel::<()>();
        #[cfg(unix)]
        let (exit_err, exit_err_rx) = tokio::sync::oneshot::channel::<()>();
        #[cfg(windows)]
        let (exited, exit) = tokio::sync::watch::channel(());
        let (stdout, stderr, status) = {
            let wait = async {
                let status = tokio::time::timeout(timeout, child.wait())
                    .await
                    .map_err(|_| ShellTimeout)??;
                #[cfg(windows)]
                {
                    if !status.success() {
                        group.kill();
                    }
                    drop(exited);
                }
                #[cfg(unix)]
                {
                    let _ = exit_out.send(());
                    let _ = exit_err.send(());
                }
                Ok::<_, Box<dyn std::error::Error + Send + Sync>>(status)
            };
            #[cfg(windows)]
            let pipes = (
                drain_bounded_read(limit, File::from(stdout.into_owned_handle()?), exit.clone()),
                drain_bounded_read(limit, File::from(stderr.into_owned_handle()?), exit),
            );
            #[cfg(unix)]
            let pipes = {
                let stdout = Cutoff { inner: stdout, exit: Some(Box::pin(exit_out_rx)), grace: None };
                let stderr = Cutoff { inner: stderr, exit: Some(Box::pin(exit_err_rx)), grace: None };
                (
                    drain_bounded_read(limit, stdout, None),
                    drain_bounded_read(limit, stderr, None),
                )
            };
            tokio::try_join!(pipes.0, pipes.1, wait)?
        };
        if status.success() && !self.linked_agent {
            // Interactive use lets detached GUI apps outlive the command. A delegated worker
            // is short-lived itself: its guard stays armed so no descendant outlives it.
            group.disarm()?;
        }
        self.shell_result(limit, stdout, stderr, status.code())
    }

    pub(crate) fn shell_result(&self, limit: usize, stdout: PipeCapture, stderr: PipeCapture, code: Option<i32>) -> crate::Result<String> {
        let mut value = json!({"status": code, "stdout": stdout.text, "stderr": stderr.text});
        if self.spill_capture && (stdout.bytes > limit || stderr.bytes > limit) {
            let sep = stdout.bytes > 0 && !stdout.newline && stderr.bytes > 0;
            value["capture_bytes"] = json!(stdout.bytes + stderr.bytes + usize::from(sep));
            value["capture_lines"] = json!(stdout.lines + stderr.lines);
        }
        Ok(value.to_string())
    }
}
