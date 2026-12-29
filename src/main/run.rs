// Part run of `main.rs`, textually included via `include!` so every item keeps its
// module, paths and visibility. Edit here; do not declare this file as a module.

fn run() -> Result<()> {
    // First operation, before the runtime or any helper threads are started.
    #[cfg(target_os = "linux")]
    let inherited_lock = unsafe { detached::take_lock_env() };
    #[cfg(windows)]
    platform::drop_backup_privileges()?;
    #[cfg(windows)]
    platform::keep_host_pipes_private()?;
    crate::i18n::set(crate::i18n::startup());
    let mut args = Args::parse();
    if args.acp {
        return run_acp_stdio(&args);
    }
    if let Some(cluster::Cluster::Install { dir, skip_voice }) = args.cluster.as_ref() {
        let dir = dir.clone().unwrap_or_else(update::default_install_dir);
        println!("{}", update::install_with_voice(&dir, *skip_voice)?);
        return Ok(());
    }
    if let Some(cluster::Cluster::Doctor { apex, json }) = args.cluster.as_ref() {
        return doctor_apex::run_cli(*apex, *json);
    }
    if args.migrate_v038 {
        return migrate_v038::cli(args.dry_run, args.json);
    }
    if let Some(archive) = args.extract_voice_archive.take() {
        let Some(into) = args.extract_voice_into.take() else {
            return Err("--extract-voice-archive 需要 --extract-voice-into".into());
        };
        voice::unpack_voice_archive(&archive, &into)?;
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    if args.list_runs {
        return detached::list();
    }
    #[cfg(target_os = "linux")]
    if let Some(id) = &args.cancel_run {
        return detached::cancel(id);
    }
    #[cfg(target_os = "linux")]
    if args.detached_turn {
        detached::adopt_lock(inherited_lock)?;
    }
    #[cfg(target_os = "linux")]
    if let Some(id) = &args.follow_run {
        return detached::follow(id);
    }
    #[cfg(target_os = "linux")]
    if args.detach || args.detached_turn {
        detached::check_policy(&args)?;
    }
    if args.prompt_stdin {
        use std::io::Read;
        let mut text = String::new();
        io::stdin().take(4 * 1024 * 1024 + 1).read_to_string(&mut text)?;
        if text.len() > 4 * 1024 * 1024 || text.trim().is_empty() {
            return Err("--prompt-stdin requires a nonempty message up to 4 MiB".into());
        }
        args.prompt = Some(text);
    }
    #[cfg(target_os = "linux")]
    if args.detach {
        return detached::launch(&args);
    }
    if args.runtime_info || args.doctor {
        args.runtime_info = true;
        return runtime_info(&args).map_err(|_| "无法读取运行配置，请检查模型、工作目录和权限设置".into());
    }
    // Pinned before any `args` field moves out; an invalid `LYON_API` fails here with
    // fixed text rather than at the first request.
    let overrides = Overrides::collect(&args)?;
    telemetry::spawn_daily_ping();
    // A `-p` run cannot type `/models`, so its quota errors name the flags instead.
    model::set_print_mode(args.prompt.is_some());
    if args.list_models {
        let json = matches!(args.output_format, Output::Json | Output::StreamJson);
        if args.vision {
            let results = runtime()?.block_on(profiles::probe_vision())?;
            if args.output_format == Output::Json {
                println!("{}", serde_json::Value::Array(results));
            } else {
                for row in results {
                    if json {
                        println!("{row}");
                    } else {
                        println!("{}\t{}\t{}\tvision: {}",
                            row["profile"].as_str().unwrap_or_default(),
                            row["model"].as_str().unwrap_or_default(),
                            row["api"].as_str().unwrap_or_default(),
                            row["vision"].as_str().unwrap_or_default());
                    }
                }
            }
            return Ok(());
        }
        if args.probe {
            let results = runtime()?.block_on(profiles::probe_profiles())?;
            let rendered = probe_output(&results, args.output_format);
            if !rendered.is_empty() {
                println!("{rendered}");
            }
            return Ok(());
        }
        let choices = profiles::picker_choices()?;
        if args.output_format != Output::Text {
            println!("{}", models_json(&choices, args.output_format));
        } else if choices.is_empty() {
            println!("(no configured profiles or cached models; run /connect to add a provider)");
        } else {
            for row in choices {
                if row.detail.is_empty() {
                    if row.host.is_empty() {
                        println!("{}\t({})", row.display, row.key);
                    } else {
                        println!("{}\t({})\t{}", row.display, row.key, row.host);
                    }
                } else {
                    println!("{}\t({})\t{}", row.display, row.key, row.detail);
                }
            }
        }
        return Ok(());
    }
    if let Some(dir) = &args.workdir {
        std::env::set_current_dir(dir)
            .map_err(|e| format!("无法切换工作目录 {}: {e}", dir.display()))?;
    }
    log::info(
        "startup",
        serde_json::json!({"version": env!("CARGO_PKG_VERSION"), "cwd": std::env::current_dir().ok().map(|p| p.display().to_string())}),
    );
    if args.dangerously_skip_permissions {
        args.allow_read = true;
        args.allow_write = true;
        args.allow_shell = true;
        args.allow_web = true;
    }
    let permission_cli = permission_cli(&args);
    if let Some(cmd) = args.cluster.take() {
        let model = if matches!(cmd, cluster::Cluster::Worker { .. }) {
            selected_model(&args)?.map(|mut model| {
                model.apply_effort(args.effort);
                model.plan = args.execution == Execution::Plan;
                model
            })
        } else {
            None
        };
        return runtime()?.block_on(cluster::run(cmd, model));
    }
    let write = args.allow_write || args.execution == Execution::AcceptEdits;
    if args.batch.is_some() && (write || args.allow_shell) && args.workspaces.is_none() {
        return Err(crate::t!("批量写入或执行命令须指定 --workspaces 新目录").into());
    }
    let tty = io::stdin().is_terminal() && io::stdout().is_terminal();
    let color = tty && std::env::var_os("NO_COLOR").is_none();
    let lookup = args.list || args.latest || args.session.is_some();
    let mode = args.mode.unwrap_or_default();
    if let Some(db) = &args.db {
        if lookup {
            return history::show(
                db,
                args.list,
                args.session.as_deref(),
                args.replay_limit,
                color,
                &mut io::stdout().lock(),
            );
        }
        if tty {
            return terminal::preview(mode, Some(db), color).map(|_| ());
        }
    }
    let mut model = if args.import.is_none()
        && !args.list
        && (args.prompt.is_some() || args.batch.is_some() || (tty && args.replay_limit.is_none()))
    {
        match selected_model(&args) {
            Err(_)
                if tty
                    && !lookup
                    && args.prompt.is_none()
                    && args.batch.is_none()
                    && args.profile.is_none()
                    && args.base_url.is_none()
                    && args.model.is_none() =>
            {
                report_error(crate::t!("默认配置不可用，请用 /models 切换或 /connect 重新接入。"));
                None
            }
            result => result?,
        }
    } else {
        None
    };
    let interactive = tty && model.is_some();
    let files = if args.file.is_empty() {
        Vec::new()
    } else {
        crate::context::check_files(&std::env::current_dir()?.canonicalize()?, &args.file)?
    };
    let mut preview_connected = false;
    if args.import.is_none()
        && !lookup
        && args.prompt.is_none()
        && args.batch.is_none()
        && !interactive
    {
        if !tty {
            println!("{}", render::banner(56, false, true, false, &directory(None).display().to_string(), "Lyon", ""));
            return Ok(());
        }
        model = terminal::preview(mode, None, color)?;
        if let Some(selected) = &mut model {
            let pinned = selected.profile.as_deref().is_some_and(profiles::pins_api);
            Overrides::collect(&args)?.apply(selected, pinned)?;
            preview_connected = true;
        }
        if model.is_none() {
            return Ok(());
        }
    }
    let runtime = runtime()?;
    let store = store::Store::open(&match args.store {
        Some(path) => path,
        None => {
            let dir = platform::data_root()?;
            std::fs::create_dir_all(&dir)?;
            dir.join("sessions.db")
        }
    })?;
    if let Some(path) = args.import {
        let count = runtime.block_on(history::import(&path, &store, args.session.as_deref()))?;
        println!("{}", crate::t!("已导入 {} 个会话", count));
        return Ok(());
    }
    if args.list {
        for (id, title) in runtime.block_on(store.list())? {
            writeln!(
                io::stdout(),
                "{}\t{}",
                clean(&id),
                clean(&title).replace(['\n', '\t'], " ")
            )?;
        }
        return Ok(());
    }
    // Read before `args.session` moves out of `args`.
    let effort_flag = args.effort;
    let id = if args.latest {
        Some(
            runtime
                .block_on(store.latest())?
                .ok_or_else(|| crate::t!("当前目录没有会话"))?,
        )
    } else {
        args.session
    };
    if let Some(id) = &id
        && args.prompt.is_none()
        && (!interactive || args.replay_limit.is_some())
    {
        let messages = runtime.block_on(store.load(id))?;
        let n = args
            .replay_limit
            .map_or(0, |n| messages.len().saturating_sub(n as usize));
        for msg in &messages[n..] {
            let prefix = match msg["role"].as_str() {
                Some("user") => "› ",
                Some("assistant") => "",
                _ => continue,
            };
            if let Some(text) = msg["content"].as_str() {
                writeln!(io::stdout(), "{prefix}{}", clean(text))?;
            }
        }
        return Ok(());
    }
    let mut model = model
        .ok_or_else(|| crate::t!("请设置 --profile 或 LYON_RUST_BASE_URL 与 LYON_RUST_MODEL"))?;
    model.apply_effort(effort_flag);
    let live = args.prompt.is_none() && args.batch.is_none();
    // An added directory is only useful to the model, so the flag brings read access along.
    let allow_read = args.allow_read || !args.add_dir.is_empty();
    let tools = if args.workspaces.is_none()
        && (live || allow_read || write || args.allow_shell || args.allow_web)
    {
        let mut tools = tools::Tools::new(
            &std::env::current_dir()?,
            write,
            args.allow_shell,
        )?
        .with_web(args.allow_web);
        for path in &args.add_dir {
            tools = tools.with_dir(path)?;
        }
        Some(tools)
    } else {
        None
    };
    // Hooks are read once per run: an invalid file stops startup with its message, and a
    // configuration directory behind a link disables them with a notice, like `mcp.json`.
    // Without HOME or XDG_CONFIG_HOME there is nowhere to configure them, so there are none.
    let hooks_path = hooks::path();
    let hooks = match hooks_path.as_deref() {
        Ok(path) => match hooks::Hooks::load_with_plugins(path) {
            Ok(hooks) => hooks,
            Err(error) if hooks::through_linked_directory(path) => {
                report_error(&crate::t!("Lyon: {error}，本次运行不启用钩子", error = error));
                hooks::Hooks::default()
            }
            Err(error) => return Err(error),
        },
        Err(_) => hooks::Hooks::default(),
    };
    let agent = selected_agent(&args.agent)?;
    let mut schedule = scheduler::Policy::load().unwrap_or_else(|error| {
        report_error(&format!("Lyon: scheduler configuration unavailable: {error}; delegation disabled"));
        scheduler::Policy { tasks: 0, ..scheduler::Policy::fixed(1) }
    });
    if let Some(n) = args.jobs {
        schedule.mode = "manual";
        schedule.ceiling = n.into();
    }
    let jobs = schedule.start();
    let root = std::env::current_dir()?.canonicalize()?;
    let permissions = permissions::load(&root, &permission_cli)?;
    #[cfg(target_os = "linux")]
    if args.detached_turn && permissions.effective_sandbox() == sandbox::SandboxPolicy::Off {
        return Err("detached runs cannot use an unsandboxed policy; local approval required".into());
    }
    let execution = if permissions.mode == permissions::Mode::Plan {
        Execution::Plan
    } else {
        args.execution
    };
    let settings = Settings {
        overrides,
        local: args.batch.is_none(),
        permissions,
        session_policy: false,
        permission_cli,
        root,
        execution,
        effort: model.effort,
        thinking: true,
        tools,
        jobs,
        schedule,
        compact_bytes: args.compact_bytes.unwrap_or(usize::MAX),
        agents: args.agents.map(usize::from).unwrap_or(if live { schedule.tasks } else { 0 }),
        files,
        model,
        agent,
        hooks,
    };
    VERIFICATION.set(Verification::resolve(
        args.vision_model.as_deref(), args.review_model.as_deref(), args.quality, args.verify, false,
    )?).map_err(|_| "验证选项已初始化")?;
    settings.apply_child_env();
    let engine = settings.engine(&store)?;
    let mut chat = Chat {
        preset: None,
        settings,
        engine,
        store,
        id,
        runtime: runtime.handle().clone(),
        envelope: Default::default(),
    };
    if let Some(limit) = args.max_tool_calls {
        chat.engine = chat.engine.with_max_tool_calls(limit.into());
    }
    if let Some(units) = args.max_cost_units {
        chat.engine = chat.engine.with_cost_limit(
            units,
            args.cost_in_per_ktok.unwrap_or(0).max(0) as u64,
            args.cost_out_per_ktok.unwrap_or(0).max(0) as u64,
        );
    }
    if let Some(timeout) = args.turn_timeout {
        chat.engine = chat.engine.with_turn_timeout(timeout);
    }
    chat.engine.max_read_calls = args.max_read_calls;
    if let Some(path) = args.batch {
        let workspace = args.workspaces.map(|root| Workspace {
            root,
            source: args.source,
            read: args.allow_read,
            write,
            shell: args.allow_shell,
            web: args.allow_web,
        });
        return runtime.block_on(batch(chat, path, jobs, workspace));
    }
    if let Some(prompt) = args.prompt {
        let mut chat = Chat {
            engine: chat.engine.cancellable_job(),
            ..chat
        };
        if prompt.trim().is_empty() {
            return Err(crate::t!("输入不能为空").into());
        }
        if chat.id.is_none() {
            chat.id = Some(runtime.block_on(
                chat.store
                    .create(&prompt.chars().take(60).collect::<String>()),
            )?);
        }
        chat.start_wakeups();
        let id = chat.id.as_deref().unwrap_or_default();
        eprintln!(
            "{}",
            crate::t!(
                "· session {id} （中断后可用 lyon -s {id} -p \"继续\" 续跑）",
                id = id
            )
        );
        let fallbacks = fallback_models(
            args.fallback_model.as_deref(),
            &chat.settings.model,
            args.base_url.as_deref(),
            &chat.settings.overrides,
            args.effort,
        )?;
        let result = runtime
            .block_on(ask_with_fallback(
                &chat,
                prompt,
                Some(args.output_format),
                fallbacks,
                args.max_tool_calls.map(usize::from),
                args.strict_verify,
                #[cfg(target_os = "linux")]
                args.detached_turn,
                #[cfg(not(target_os = "linux"))]
                false,
            ))
            .map(drop);
        #[cfg(target_os = "linux")]
        if args.detached_turn {
            let event = match &result {
                Ok(()) => serde_json::json!({"type":"run_end","ok":true}),
                Err(error) => serde_json::json!({"type":"run_end","ok":false,"message":error.to_string()}),
            };
            let mut out = io::stdout().lock();
            writeln!(out, "{event}")?;
            out.flush()?;
        }
        return result;
    }
    terminal::run_live(mode, color, chat, preview_connected && effort_flag.is_none())
}

/// `--list-models` as JSON: one array under `--output-format json`, one object per line
/// under `stream-json`. `key` is what `-m`, `--fallback-model` and `/models` take.
fn models_json(choices: &[profiles::ModelChoice], format: Output) -> String {
    let entries: Vec<serde_json::Value> = choices.iter().map(|row| {
        serde_json::json!({"model": row.model, "profile": row.profile, "key": row.key,
            "display": row.display, "detail": row.detail, "api": row.api.label(),
            "current": row.current, "default": row.default, "base_url": row.base_url})
    }).collect();
    match format {
        Output::Json => serde_json::Value::Array(entries).to_string(),
        Output::StreamJson => entries
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
        Output::Text => String::new(),
    }
}

/// `--list-models --probe` output: one JSON array under `--output-format json`, one
/// object per line under `stream-json`, the tab-separated line under `text`.
fn probe_output(results: &[profiles::ProbeResult], format: Output) -> String {
    match format {
        Output::Json => serde_json::Value::Array(
            results.iter().map(profiles::ProbeResult::to_json).collect(),
        )
        .to_string(),
        Output::StreamJson => results
            .iter()
            .map(|result| result.to_json().to_string())
            .collect::<Vec<_>>()
            .join("\n"),
        Output::Text => results
            .iter()
            .map(profiles::ProbeResult::line)
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

/// The models a `-p` turn falls back to, in order: the `--fallback-model` list when
/// given, else the `fallback` list of the main model's profile. Each takes the same
/// `--api` and `--effort` the main model took, so a bad name stops the run before any
/// request; `base_url` is the main model's own address when it came without a profile.
fn fallback_models(
    list: Option<&str>,
    primary: &model::Model,
    base_url: Option<&str>,
    overrides: &Overrides,
    effort: Option<Effort>,
) -> Result<Vec<model::Model>> {
    let resolved = match list {
        Some(list) => list
            .split(',')
            .map(str::trim)
            .filter(|spec| !spec.is_empty())
            .map(|spec| {
                // Without a profile the main model came from `--base-url`: a bare id is
                // another model on that address, under the same key and protocol.
                profiles::resolve_fallback(primary, spec, || {
                    let base = base_url.ok_or(crate::t!(
                        "请同时配置 LYON_RUST_BASE_URL 和 LYON_RUST_MODEL"
                    ))?;
                    model::Model::configure(base, primary.key.clone(), spec, false, primary.api)
                })
            })
            .collect::<Result<Vec<_>>>()?,
        // Automatic profile/environment fallback runs inside the engine's same-step loop,
        // preserving committed tool results instead of replaying a new turn.
        None => Vec::new(),
    };
    resolved
        .into_iter()
        .map(|mut model| {
            let pinned = model.profile.as_deref().is_some_and(profiles::pins_api);
            overrides.apply(&mut model, pinned)?;
            model.apply_effort(effort);
            Ok(model)
        })
        .collect()
}

#[cfg(test)]
fn fallback_vision<'a>(
    _primary: &model::Model,
    _fallbacks: &'a [model::Model],
    _options: Option<&Verification>,
    _cached: impl Fn(&model::Model) -> vision::Status,
) -> Option<&'a model::Model> {
    // Vision has its own configured model; an execution fallback must never become the
    // image reviewer (different capability, credential scope and failure domain).
    None
}

/// The session on another model, the way `/models` switches it: the model's own effort
/// comes along, the `-p` job stays cancellable and under `--max-tool-calls`, and the
/// tokens the earlier model already spent stay on the run's total instead of resetting.
async fn switched(chat: &Chat, model: model::Model, max_tool_calls: Option<usize>) -> Result<Chat> {
    let mut settings = chat.settings.clone();
    settings.effort = model.effort;
    settings.model = model.clone();
    let engine = chat.engine.clone().active_model(model).continuing_budget();
    let engine = match max_tool_calls {
        Some(limit) => engine.with_max_tool_calls(limit),
        None => engine,
    };
    let engine = engine.inherit_hard_limits(&chat.engine);
    Ok(Chat {
        settings,
        engine: engine.cancellable_job(),
        ..chat.clone()
    })
}

fn parse_timeout_value(raw: &str) -> std::result::Result<std::time::Duration, String> {
    let raw = raw.trim();
    let (number, scale) = if let Some(value) = raw.strip_suffix("ms") {
        (value, 1)
    } else if let Some(value) = raw.strip_suffix('s') {
        (value, 1_000)
    } else if let Some(value) = raw.strip_suffix('m') {
        (value, 60_000)
    } else {
        (raw, 1_000)
    };
    let amount: u64 = number
        .parse()
        .ok()
        .filter(|value| *value > 0)
        .ok_or_else(|| "--turn-timeout must be a positive duration".to_owned())?;
    let millis = amount
        .checked_mul(scale)
        .ok_or_else(|| "--turn-timeout must be a positive duration".to_owned())?;
    Ok(std::time::Duration::from_millis(millis))
}

/// Whether the session's active turn already holds the user's request; a `-f` file
/// appends lines to it. Only the latest user message counts: an earlier turn that
/// happened to ask the same short thing is history, not the pending request.
fn asks(messages: &[serde_json::Value], prompt: &str) -> bool {
    let matches = |text: &str| {
        let text = if text.starts_with("<lyon-notes>\n") {
            text.split_once("</lyon-notes>\n\n").map_or(text, |(_, body)| body)
        } else {
            text
        };
        if text == prompt {
            return true;
        }
        // Only context::annotate's explicit attachment lines may follow the prompt.
        text.strip_prefix(prompt)
            .and_then(|suffix| suffix.strip_prefix("\n\n"))
            .is_some_and(|lines| {
                !lines.is_empty() && lines.lines().all(|line| {
                    line.strip_prefix("[image: ")
                        .or_else(|| line.strip_prefix("[attached: "))
                        .and_then(|path| path.strip_suffix(']'))
                        .is_some_and(|path| !path.is_empty())
                })
            })
    };
    let cont = crate::t!("继续完成上一条任务");
    let Some(index) = messages.iter().rposition(|message| {
        message["role"] == "user"
            && message["lyon_user_turn"] != false
            && message["content"].as_str() != Some(cont)
    }) else {
        return false;
    };
    // A reply that follows the latest genuine request before any continuation turn means
    // it already committed; a stored interruption marker (failed or cancelled turn) is not a
    // reply, an assistant turn that only proposed tool calls is an intermediate step of this
    // request, and the reply to a continuation belongs to that later model.
    let committed = messages[index + 1..]
        .iter()
        .take_while(|message| !(message["role"] == "user" && message["content"].as_str() == Some(cont)))
        .any(|message| {
            message["role"] == "assistant"
                && message.get("lyon_interruption").is_none()
                && !message["tool_calls"].as_array().is_some_and(|calls| !calls.is_empty())
        });
    if committed {
        return false;
    }
    let active = &messages[index];
    match &active["content"] {
        serde_json::Value::String(text) => matches(text),
        serde_json::Value::Array(parts) => {
            parts.iter().any(|part| part["text"].as_str().is_some_and(matches))
        }
        _ => false,
    }
}

/// The prompt for the model taking over: the failed turn already stored the user's
/// request in the session, so the next model is asked to finish it rather than sent a
/// second copy.
async fn continued(chat: &Chat, prompt: &str) -> Result<String> {
    let Some(id) = &chat.id else { return Ok(prompt.to_owned()); };
    match chat.store.continuation_eligible(id).await {
        Ok(true) => {}
        Ok(false) => {
            // An uncommitted tool call or an active turn budget must be reconciled
            // before another model can continue this session.
            return Err("上一条回合尚未完成提交（存在未确认工具或进行中的回合预算），拒绝自动切换模型继续；请先恢复并核对会话".into());
        }
        Err(error) => return Err(format!("无法核对上一条回合的提交边界，拒绝自动切换模型继续: {error}").into()),
    }
    let stored = match chat.store.load(id).await {
        Ok(messages) => asks(&messages, prompt),
        Err(error) => return Err(format!("无法读取会话历史，拒绝自动切换模型继续: {error}").into()),
    };
    Ok(if stored {
        crate::t!("继续完成上一条任务").to_owned()
    } else {
        prompt.to_owned()
    })
}

/// One `-p` turn on the session's model, then on each fallback while the failure is one
/// the next model may not share (a spent quota, an endpoint that is down or overloaded).
/// Ctrl+C and SIGTERM cancel whichever model is running. A run that ends on a first
/// request refused for quota or authentication names the models a recent probe found ok.
async fn ask_with_fallback(
    chat: &Chat,
    prompt: String,
    format: Option<Output>,
    fallbacks: Vec<model::Model>,
    max_tool_calls: Option<usize>,
    strict_verify: bool,
    detached: bool,
) -> Result<(String, String)> {
    let mut terminate = crate::platform::terminate()?;
    let mut chat = chat.clone();
    let mut fallbacks = fallbacks;
    let mut prompt = prompt;
    let mut tools = ToolCounts { detached, ..Default::default() };
    // The fallbacks continue this session, so it is opened here rather than inside `ask`.
    if !fallbacks.is_empty() && chat.id.is_none() && !prompt.trim().is_empty() {
        let title = prompt.chars().take(60).collect::<String>();
        chat.id = Some(chat.store.create(&title).await?);
    }
    loop {
        chat.engine.outer_fallback = !fallbacks.is_empty();
        // Vision never inherits an execution fallback: it keeps its own configured model.
        // A failure the next model may survive is reported by the turn that ends the run.
        let mut refused = None;
        let result = {
            let turn = ask_turn(
                &chat, prompt.clone(), format, !fallbacks.is_empty(), &mut refused, &mut tools,
            );
            tokio::pin!(turn);
            'settled: {
                let reason = tokio::select! {
                    result = &mut turn => break 'settled result,
                    _ = &mut terminate => crate::t!("已终止"),
                    _ = tokio::signal::ctrl_c() => crate::t!("已取消"),
                };
                let cancelled = chat.engine.try_cancel();
                // Finished tool batches are already stored; the turn below saves what is left.
                let id = chat.id.as_deref().unwrap_or_default();
                eprintln!(
                    "{}",
                    crate::t!(
                        "· {reason}，已完成的步骤已保存，可用 lyon -s {id} -p \"继续\" 续跑",
                        reason = reason,
                        id = id
                    )
                );
                if detached && !cancelled {
                    chat.engine.clear_tasks(id);
                    return Err(reason.into());
                }
                match turn.await {
                    Err(error) if cancelled && error.to_string() == "已取消" => Err(reason.into()),
                    result => result,
                }
            }
        };
        let error = match result {
            Err(error) => error,
            Ok(_) if strict_verify && tools.verdict != "PASS" => {
                return Err(format!("--strict-verify: {}", tools.verdict).into());
            }
            result => return result,
        };
        let reason = model::switchable_error(&*error).filter(|_| !fallbacks.is_empty());
        let Some(reason) = reason else {
            // Nothing takes over, so the run ends here: a first request refused for quota
            // or authentication also names the models a recent probe found ok.
            if let Some(alternatives) = refused
                && format == Some(Output::Text)
            {
                eprintln!("[lyon] {}", startup_hint(&alternatives));
            }
            return Err(error);
        };
        let next = fallbacks.remove(0);
        let from = chat.engine.model_name();
        let to = &next.name;
        eprintln!(
            "{}",
            match reason {
                model::Switch::Quota => crate::i18n::render(
                    "· 模型 {} 配额不可用，已切换到 {}",
                    &[&from, to],
                    &[]
                ),
                model::Switch::Unavailable => crate::i18n::render(
                    "· 模型 {} 暂不可用，已切换到 {}",
                    &[&from, to],
                    &[]
                ),
            }
        );
        prompt = continued(&chat, &prompt).await?;
        chat = switched(&chat, next, max_tool_calls).await?;
    }
}

/// What `-p` prints after its first request was refused for quota or authentication.
fn startup_hint(alternatives: &[(String, String)]) -> String {
    if alternatives.is_empty() {
        crate::t!("没有最近 24 小时内探测可用的替代模型；运行 lyon --list-models --probe 刷新探测结果，再用 -m <模型> 或 --fallback-model <模型> 重试").to_owned()
    } else {
        let list = alternatives
            .iter()
            .map(|(profile, model)| format!("{profile}/{model}"))
            .collect::<Vec<_>>()
            .join(", ");
        crate::t!(
            "可用替代（最近探测为 ok）：{list}；可用 -m <模型> 或 --fallback-model <模型> 重试",
            list = list
        )
    }
}

fn clean(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect()
}

#[derive(Default)]
struct ToolCounts {
    detached: bool,
    verdict: &'static str,
    succeeded: usize,
    partial: usize,
    failed: usize,
    blocked: usize,
    unknown: usize,
}

impl ToolCounts {
    fn record(&mut self, event: &progress::Event) {
        use progress::ToolStatus;
        // A subagent end carrying an id belongs to the delegate tool's child, not a tool call.
        if let progress::Event::ToolEnd { call_id: Some(_), name, status, .. } = event
            && name != "subagent"
        {
            match status {
                ToolStatus::Succeeded => self.succeeded += 1,
                ToolStatus::Partial => self.partial += 1,
                ToolStatus::Failed => self.failed += 1,
                ToolStatus::Blocked => self.blocked += 1,
                ToolStatus::Unknown => self.unknown += 1,
            }
        }
    }

    fn to_json(&self) -> serde_json::Value {
        let mut counts = serde_json::json!({
            "succeeded": self.succeeded, "failed": self.failed,
            "blocked": self.blocked, "unknown": self.unknown,
        });
        if self.partial > 0 {
            counts["partial"] = serde_json::json!(self.partial);
        }
        counts
    }
}

fn write_background_finals(
    mut out: impl Write,
    id: &str,
    tasks: Vec<serde_json::Value>,
) -> Result<()> {
    let mut failure = None;
    for task in tasks {
        if task["status"] == "failed" || (task["status"] == "exited" && task["exit_code"] != 0) {
            failure = Some("background task did not exit successfully");
        }
        if task["audit_written"] != true {
            failure = Some("background task audit not written · 审计未写入");
        }
        writeln!(out, "{}", serde_json::json!({"type":"background_final","session":id,"task":task}))?;
        out.flush()?;
    }
    if let Some(error) = failure {
        return Err(error.into());
    }
    Ok(())
}

/// One turn on the session's model. With `can_switch`, a failure the next fallback model
/// may survive is left for the turn that ends the run to report.
async fn ask(chat: &Chat, prompt: String, format: Option<Output>, can_switch: bool) -> Result<(String, String)> {
    ask_turn(chat, prompt, format, can_switch, &mut None, &mut ToolCounts::default()).await
}

/// [`ask`] for the run that decides on a fallback: when the turn's first request is
/// refused for quota or authentication, `refused` receives the models a recent probe
/// found ok, for that run to name should it give up.
async fn ask_turn(
    chat: &Chat,
    prompt: String,
    format: Option<Output>,
    can_switch: bool,
    refused: &mut Option<Vec<(String, String)>>,
    tools: &mut ToolCounts,
) -> Result<(String, String)> {
    let started = std::time::Instant::now();
    if prompt.trim().is_empty() {
        return Err(crate::t!("输入不能为空").into());
    }
    let id = match &chat.id {
        Some(id) => id.clone(),
        None => {
            chat.store
                .create(&prompt.chars().take(60).collect::<String>())
                .await?
        }
    };
    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
    let mut engine = chat.engine.clone();
    engine.structured_tasks = format == Some(Output::StreamJson);
    // A terminal streams the answer as it arrives. Anything a `-p` run can pipe its
    // Text output to sees nothing until the turn is confirmed, so an aborted or
    // unconfirmed response leaves the pipe empty instead of leaking the text the
    // completion event then withdrew; the whole final answer is written once below.
    let live_text = format == Some(Output::Text) && io::stdout().is_terminal();
    let answer = engine.answer_with_verdict(&id, &prompt, tx);
    // False while no request of this turn has answered: a refusal then is a startup
    // failure, the one case `-p` answers with alternatives.
    let mut progressed = false;
    let mut active_text_tools: Vec<(Option<String>, String)> = Vec::new();
    let (answer, output) = tokio::join!(answer, async {
        // A single slow-start notice, not model content or proof of progress.
        let mut first = matches!(format, Some(Output::Text | Output::StreamJson));
        // Every event of this turn carries the same task id and an increasing task_seq,
        // so a piped stream-json consumer and an attached terminal replay the same trace.
        let mut envelope = progress::Envelope::default();
        let stamp0 = envelope.begin_for(&prompt);
        let task_id = stamp0.task_id.clone().unwrap_or_default();
        loop {
            let event = if first {
                first = false;
                match tokio::time::timeout(std::time::Duration::from_millis(750), rx.recv()).await {
                    Ok(event) => event,
                    Err(_) => {
                        let text = match crate::i18n::current() {
                            crate::i18n::Lang::ZhCn => "处理本轮请求：正在等待模型首次响应，收到后自动继续，无需操作。",
                            crate::i18n::Lang::ZhTw => "處理本輪請求：正在等待模型首次回應，收到後自動繼續，無需操作。",
                            _ => "Processing this request. Waiting for the model’s first response. Work will continue automatically. No action needed.",
                        };
                        if format == Some(Output::Text) {
                            // Diagnostics must never contaminate a redirected answer.
                            let elapsed = started.elapsed().as_millis();
                            let _ = writeln!(io::stderr(), "[lyon: {elapsed} ms] {text}");
                            continue;
                        }
                        let notice = serde_json::json!({
                            "type":"progress", "source":"system", "phase":"waiting",
                            "goal":"respond_to_request", "step":"first_response", "waiting_for":"model", "next":"continue_turn",
                            "elapsed_ms":started.elapsed().as_millis(), "action_required":false,
                            "session":id, "text":text, "category":"meta", "task_id":task_id, "task_seq":envelope.stamp().task_seq,
                        });
                        if let Err(error) = writeln!(io::stdout(), "{notice}") {
                            chat.engine.try_cancel();
                            return Err(error);
                        }
                        continue;
                    }
                }
            } else { rx.recv().await };
            let Some(event) = event else { break };
            tools.record(&event);
            if matches!(
                event,
                progress::Event::Delta(_)
                    | progress::Event::Thinking(_)
                    | progress::Event::Thought(_)
                    | progress::Event::ToolStart { .. }
                    | progress::Event::ToolEnd { .. }
                    | progress::Event::Steered { .. }
            ) {
                progressed = true;
            }
            let written = if format == Some(Output::Text) {
                match &event {
                    // Only a terminal is shown the deltas live; a pipe gets the
                    // confirmed final answer instead, never the unconfirmed stream.
                    progress::Event::PollWarning => writeln!(io::stderr(), "{}", progress::poll_label()),
                    progress::Event::Checking => writeln!(io::stderr(), "{}", progress::checking_label()),
                    progress::Event::Steered { text, mode, skipped_tools, .. } => {
                        let skip_note = if *skipped_tools > 0 {
                            format!(", skipped={skipped_tools}")
                        } else {
                            String::new()
                        };
                        writeln!(io::stderr(), "[lyon] steered ({mode}{skip_note}): {}", clean(text))
                    }
                    progress::Event::Delta(chunk) if live_text => {
                        let mut out = io::stdout().lock();
                        write!(out, "{}", clean(chunk)).and_then(|()| out.flush())
                    }
                    progress::Event::Delta(_) => Ok(()),
                    progress::Event::ToolStart { call_id, title, .. } => {
                        active_text_tools.push((call_id.clone(), title.clone()));
                        Ok(())
                    }
                    progress::Event::ToolEnd { call_id, summary, ok, elapsed, .. } => {
                        let pos = call_id
                            .as_deref()
                            .and_then(|id| {
                                active_text_tools
                                    .iter()
                                    .position(|(cid, _)| cid.as_deref() == Some(id))
                            })
                            .or_else(|| (!active_text_tools.is_empty()).then_some(0));
                        if let Some(idx) = pos {
                            let (_, title) = active_text_tools.remove(idx);
                            let _ = writeln!(io::stderr(), "[lyon] {title}");
                        }
                        let mark = if *ok { "ok" } else { "err" };
                        let line = format!("[lyon] {summary} ({mark} · {}ms)", elapsed.as_millis());
                        if *ok {
                            let _ = writeln!(io::stderr(), "{}", clean(&line));
                        } else {
                            report_error(&line);
                        }
                        Ok(())
                    }
                    progress::Event::Thought(dur) if dur.as_millis() >= 500 => {
                        let label = format!("[lyon] Thought {:.1}s", dur.as_secs_f64());
                        let _ = writeln!(io::stderr(), "{}", stderr_colors().thought(&label));
                        Ok(())
                    }
                    _ => continue,
                }
            } else if format == Some(Output::StreamJson) {
                writeln!(io::stdout(), "{}", event.stamped_json(&id, &envelope.stamp()))
            } else {
                continue;
            };
            if let Err(error) = written {
                chat.engine.try_cancel();
                return Err(error);
            }
        }
        // The terminal records below close the same stamped trace: the last
        // per-task sequence the stream emitted, so `task_seq` stays monotonic.
        Ok(envelope.stamp())
    });
    // The stamp of the stream's last record, for the terminal `error`/`result` payloads.
    let stamp = output.as_ref().map(|s| s.clone()).unwrap_or_default();
    let background = if tools.detached && answer.is_ok() && output.is_ok() {
        match tokio::time::timeout(std::time::Duration::from_secs(3600), chat.engine.drain_tasks(&id)).await {
            Ok(tasks) => write_background_finals(io::stdout().lock(), &id, tasks),
            Err(_) => Err("background task deadline exceeded".into()),
        }
    } else {
        Ok(())
    };
    chat.engine.clear_tasks(&id);
    output?;
    background?;
    let elapsed_ms = started.elapsed().as_millis() as u64;
    let usage = chat.engine.usage().await;
    let model_name = chat.engine.model_name();
    let (text, stop_reason) = match answer {
        Ok((t, verdict, stop_reason)) => {
            tools.verdict = verdict;
            (clean(&t), stop_reason)
        }
        Err(err) => {
            let msg = err.to_string();
            let startup = !progressed
                && matches!(
                    profiles::classify_error(&msg).0,
                    profiles::ProbeStatus::Quota | profiles::ProbeStatus::Auth
                );
            let alternatives = if startup { {
                    profiles::fresh_probe_ok(chat.settings.model.profile.as_deref().unwrap_or(""))
                } } else { Default::default() };
            let hint = startup.then(|| startup_hint(&alternatives));
            log::error(
                "turn_failed",
                serde_json::json!({"session": id, "model": model_name, "elapsed_ms": elapsed_ms, "error": msg}),
            );
            let handed_over = can_switch && model::switchable_error(&*err).is_some();
            if !handed_over && matches!(format, Some(Output::Json | Output::StreamJson)) {
                let mut payload = serde_json::json!({
                    "type": "error",
                    "session": id,
                    "ok": false,
                    "task_id": stamp.task_id.clone().unwrap_or_default(),
                    "task_seq": stamp.task_seq,
                    "tools": tools.to_json(),
                    "model": model_name,
                    "elapsed_ms": elapsed_ms,
                    "usage": usage.to_json(),
                    "message": msg,
                    "ts_ms": log::now_ms(),
                });
                if startup {
                    payload["alternatives"] = serde_json::json!(
                        alternatives
                            .iter()
                            .map(|(profile, model)| serde_json::json!({
                                "profile": profile,
                                "model": model,
                                "key": format!("{profile}/{model}"),
                            }))
                            .collect::<Vec<_>>()
                    );
                    payload["hint"] = serde_json::json!(hint);
                }
                let _ = writeln!(io::stdout(), "{}", payload);
            }
            if startup {
                *refused = Some(alternatives);
            }
            return Err(err);
        }
    };
    log::info(
        if stop_reason.is_some() { "turn_incomplete" } else { "turn_completed" },
        serde_json::json!({"session": id, "model": model_name, "elapsed_ms": elapsed_ms, "usage": usage.to_json()}),
    );
    if format == Some(Output::Text) {
        if live_text {
            writeln!(io::stdout())?;
        } else {
            // The buffered pipe: the whole answer, and only now that it is confirmed.
            writeln!(io::stdout(), "{}", text)?;
        }
    }
    if matches!(format, Some(Output::Json | Output::StreamJson)) {
        writeln!(
            io::stdout(),
            "{}",
            serde_json::json!({
                "type": "result",
                "session": id,
                "ok": stop_reason.is_none(),
                "task_id": stamp.task_id.clone().unwrap_or_default(),
                "task_seq": stamp.task_seq,
                "stop_reason": stop_reason,
                "verification": tools.verdict,
                "tools": tools.to_json(),
                "model": model_name,
                "elapsed_ms": elapsed_ms,
                "usage": usage.to_json(),
                "text": text,
                "ts_ms": log::now_ms(),
            })
        )?;
    }
    if let Some(reason) = stop_reason {
        let cause = match reason {
            "delegate_failed" => "仍有子任务失败",
            "poll_stall" | "no_progress" => "重复操作未取得进展",
            _ => "本轮预算受限",
        };
        return Err(format!("[lyon] {reason}: {cause}，任务未完成。可用 lyon -s {id} -p \"继续\" 续跑。").into());
    }
    Ok((id, text))
}

struct Workspace {
    root: PathBuf,
    source: Option<PathBuf>,
    read: bool,
    write: bool,
    shell: bool,
    web: bool,
}

impl Workspace {
    async fn task(&self, base: &Chat, line: usize) -> Result<Chat> {
        let path = self.root.join(line.to_string());
        tokio::fs::create_dir(&path).await?;
        if let Some(source) = &self.source {
            static CHECKOUTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
            let _permit = CHECKOUTS.acquire().await?;
            let status = tokio::process::Command::new("git")
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_ALLOW_PROTOCOL", "file")
                .args([
                    "clone",
                    "--quiet",
                    "--no-hardlinks",
                    "--single-branch",
                    "--no-tags",
                    "--",
                ])
                .arg(source)
                .arg(&path)
                .stdin(std::process::Stdio::null())
                .kill_on_drop(true)
                .status()
                .await?;
            if !status.success() {
                return Err(crate::t!("Git 工作副本创建失败").into());
            }
        }
        self.bind(base, &path)
    }

    fn bind(&self, base: &Chat, path: &std::path::Path) -> Result<Chat> {
        let mut chat = base.clone();
        let path = path.canonicalize()?;
        let permissions = permissions::load(&path, &base.settings.permission_cli)?;
        chat.settings.root = path.clone();
        chat.settings.set_permissions(permissions);
        chat.engine.set_permissions(execution_policy(permissions, chat.settings.execution));
        if self.read || self.write || self.shell || self.web {
            chat.engine = chat
                .engine
                .with_tools(tools::Tools::new(&path, self.write, self.shell)?.with_web(self.web));
        }
        Ok(chat)
    }
}

async fn batch(chat: Chat, path: PathBuf, jobs: usize, workspace: Option<Workspace>) -> Result<()> {
    use futures_util::{StreamExt, stream};
    use std::io::BufRead;
    let lines = io::BufReader::new(std::fs::File::open(path)?)
        .lines()
        .enumerate();
    let chat = &chat;
    let mut workspace = workspace;
    if let Some(w) = &mut workspace
        && let Some(source) = &mut w.source
    {
        *source = source.canonicalize()?;
        if !source.is_dir() {
            return Err(crate::t!("--source 需要本地 Git 目录").into());
        }
    }
    let workspace = workspace.as_ref();
    if let Some(w) = workspace {
        std::fs::create_dir(&w.root)?;
    }
    let mut tasks = stream::iter(lines)
        .map(|(n, line)| async move {
            let result = match line {
                Ok(prompt) => match workspace {
                    Some(w) => match w.task(chat, n + 1).await {
                        Ok(task) => ask(&task, prompt, None, false).await,
                        Err(e) => Err(e),
                    },
                    None => ask(chat, prompt, None, false).await,
                },
                Err(e) => Err(e.into()),
            };
            (n + 1, result)
        })
        .buffer_unordered(jobs);
    let mut failed = false;
    while let Some((line, result)) = tasks.next().await {
        let record = match result {
            Ok((id, text)) => serde_json::json!({"line":line,"session":id,"text":text}),
            Err(e) => {
                failed = true;
                serde_json::json!({"line":line,"error":e.to_string()})
            }
        };
        writeln!(io::stdout(), "{record}")?;
    }
    if failed {
        return Err(crate::t!("部分任务失败").into());
    }
    Ok(())
}

fn directory(chat: Option<&Chat>) -> PathBuf {
    let path = chat.map_or_else(
        || std::env::current_dir().unwrap_or_default(),
        |c| c.settings.root.clone(),
    );
    if let Some(home) = std::env::var_os("HOME")
        && let Ok(relative) = path.strip_prefix(home)
    {
        if relative.as_os_str().is_empty() {
            return "~".into();
        }
        return std::path::Path::new("~").join(relative);
    }
    path
}

fn ctx_percent(tokens: u64, window: u64) -> Option<u64> {
    (tokens > 0 && window > 0).then(|| (tokens.saturating_mul(100) / window).min(100))
}

fn ctx_gauge(tokens: u64, window: u64) -> Option<String> {
    let pct = ctx_percent(tokens, window)?;
    Some(format!("ctx {pct}% ({}/{})", format_tokens_short(tokens), format_tokens_short(window)))
}

fn format_tokens_short(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

fn active_model_label(chat: &Chat) -> String {
    let model = chat.engine.model();
    let spec = model::detect_effort_spec(model.effective_api(), &model.name, Some(&model.endpoint_scope()), &model.account_scope());
    if !spec.is_configurable() {
        return model.name.clone();
    }
    let effort = chat.settings.effort;
    let effective = if effort == Effort::None { effort } else { spec.clamp(effort) };
    format!("{} · {}", model.name, spec.display_label(effective))
}

fn idle_label(chat: Option<&Chat>) -> String {
    let path = directory(chat);
    let dir = path
        .file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy();
    let text = match chat {
        Some(c) => {
            let mut base = format!(
                "● {} · {dir} · {}",
                active_model_label(c),
                label(c.settings.execution)
            );
            let ctx_tokens = c.engine.context_tokens();
            let ctx_window = c.engine.model().context_window();
            if let Some(pct) = ctx_percent(ctx_tokens, ctx_window) {
                base.push_str(&format!(" · ctx {pct}%"));
            }
            base
        }
        None => crate::t!("未连接模型 · auto · none · {}", dir),
    };
    clean(&text).replace(['\n', '\t'], " ")
}

fn permissions(s: &Settings) -> String {
    let mode = label(s.execution);
    if s.tools.is_none() {
        return format!("mode: {mode} · chat only");
    }
    let levels = displayed_policy(s.permissions, s.execution);
    let mut classes = vec![("read", levels.read)];
    if s.execution != Execution::Plan {
        classes.extend([
            ("write", levels.write),
            ("shell", levels.shell),
            ("web", levels.web),
        ]);
    }
    let names: Vec<String> = classes
        .into_iter()
        .filter_map(|(name, level)| match level {
            permissions::Level::Deny => None,
            permissions::Level::Ask => Some(format!("{name}?")),
            permissions::Level::Allow => Some(name.to_owned()),
        })
        .collect();
    if names.is_empty() {
        return format!("mode: {mode} · chat only");
    }
    format!(
        "mode: {mode} · tools: {} · agents: {}",
        names.join("/"),
        s.agents
    )
}


fn run_acp_stdio(args: &Args) -> Result<()> {
    let db_path = match args.db.clone().or_else(|| args.store.clone()) {
        Some(path) => path,
        None => {
            let dir = platform::data_root()?;
            std::fs::create_dir_all(&dir)?;
            dir.join("sessions.db")
        }
    };
    let model = if args.base_url.is_some() || args.model.is_some() || args.profile.is_some() {
        selected_model(args)?
    } else {
        None
    };
    let change = permission_cli(args);
    let perms = permissions::Permissions::default().apply(&change);
    acp::run_stdio(db_path, model, perms)
}

struct DesktopdExitGuard;

impl Drop for DesktopdExitGuard {
    fn drop(&mut self) {
        p5_runtime::shutdown_p5_runtime();
        p4_runtime::shutdown_p4_runtime();
        if let Err(e) = codeintel::shutdown_global_lsp_pool() {
            eprintln!("Lyon: codeintel LSP shutdown error: {e}");
        }
        if let Err(e) = desktop::shutdown_desktopd_client() {
            eprintln!("Lyon: desktopd shutdown error: {e}");
        }
    }
}

fn main() {
    let _desktopd_guard = DesktopdExitGuard;
    if let Ok(exe) = std::env::current_exe() {
        update::cleanup(&exe);
    }
    if let Err(error) = run() {
        if error
            .downcast_ref::<io::Error>()
            .is_some_and(|e| e.kind() == io::ErrorKind::BrokenPipe)
        {
            return;
        }
        report_error(&format!("Lyon: {error}"));
        p5_runtime::shutdown_p5_runtime();
        p4_runtime::shutdown_p4_runtime();
        if let Err(e) = codeintel::shutdown_global_lsp_pool() {
            eprintln!("Lyon: codeintel LSP shutdown error: {e}");
        }
        if let Err(e) = desktop::shutdown_desktopd_client() {
            eprintln!("Lyon: desktopd shutdown error: {e}");
        }
        std::process::exit(1);
    }
}

fn stderr_colors() -> render::ColorTier {
    render::ColorTier::detect(io::stderr().is_terminal() && std::env::var_os("NO_COLOR").is_none())
}

fn report_error(message: &str) {
    let _ = writeln!(io::stderr(), "{}", stderr_colors().error(message));
}

/// Keep process-wide PATH, display, and config fixtures out of sibling tests.
/// The named child runs one test only, including when the parent suite is parallel.
#[cfg(test)]
fn run_env_fixture_in_child() -> bool {
    const KEY: &str = "LYON_TEST_ISOLATED_FIXTURE";
    let thread = std::thread::current();
    let name = thread.name().expect("named Rust test thread");
    if std::env::var(KEY).as_deref() == Ok(name) { return false; }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--test-threads=1", "--color=never"])
        .env(KEY, name)
        .output().expect("start isolated fixture");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success() && stdout.contains(&format!("test {name} ..."))
        && stdout.contains("test result: ok. 1 passed; 0 failed; 0 ignored;"),
        "isolated test {name} failed: {stdout}{}", String::from_utf8_lossy(&output.stderr));
    true
}
