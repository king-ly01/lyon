mod agents;
mod broker;
mod browser;
mod cluster;
mod commands;
mod commands_catalog;
mod context;
mod engine;
mod history;
mod hooks;
mod i18n;
mod log;
mod mcp;
mod model;
mod permissions;
mod platform;
mod plugins;
mod profiles;
mod progress;
mod render;
mod sandbox;
mod store;
mod telemetry;
mod terminal;
mod tools;
mod update;
mod workflow;

use clap::{Parser, ValueEnum};
use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Clone)]
pub struct Chat {
    settings: Settings,
    pub engine: engine::Engine,
    pub store: store::Store,
    pub id: Option<String>,
    pub runtime: tokio::runtime::Handle,
}

impl Chat {
    fn switch_session(&mut self, next: Option<String>) {
        if self.id != next {
            if let Some(previous) = &self.id {
                self.engine.clear_tasks(previous);
            }
            self.id = next;
        }
    }
}

#[derive(Clone, Copy, PartialEq, ValueEnum)]
enum Execution {
    Auto,
    AcceptEdits,
    Plan,
}

#[derive(Clone, Copy, PartialEq, Debug, ValueEnum)]
pub enum Effort {
    None,
    Low,
    Medium,
    High,
    Max,
}

#[derive(Clone, Copy, PartialEq, ValueEnum)]
enum Output {
    Text,
    Json,
    StreamJson,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ApiMode {
    Chat,
    Responses,
}

pub(crate) fn label<T: ValueEnum>(v: T) -> String {
    v.to_possible_value().unwrap().get_name().to_owned()
}

#[derive(Clone)]
struct Settings {
    local: bool,
    /// The effective permissions: the default under the global and project files and `permission_cli`.
    permissions: permissions::Permissions,
    /// What the command line set, kept so the files can be folded again after a change.
    permission_cli: permissions::Change,
    session_policy: bool,
    root: PathBuf,
    execution: Execution,
    effort: Effort,
    thinking: bool,
    tools: Option<tools::Tools>,
    jobs: usize,
    compact_bytes: usize,
    agents: usize,
    files: Vec<String>,
    model: model::Model,
    agent: Option<agents::Agent>,
    hooks: hooks::Hooks,
}

impl Settings {
    fn sandbox_status(&self) -> String {
        let policy = match self.execution {
            Execution::Plan => sandbox::SandboxPolicy::ReadOnly,
            _ => self.permissions.sandbox,
        };
        crate::t!("sandbox: {}", policy.status())
    }

    fn set_permissions(&mut self, permissions: permissions::Permissions) {
        self.permissions = permissions;
        if permissions.mode == permissions::Mode::Plan {
            self.execution = Execution::Plan;
        } else if self.execution == Execution::Plan {
            self.execution = Execution::Auto;
        }
    }

    /// The engine for these settings: the agent's model and prompt when one is active,
    /// the session's model otherwise.
    fn engine(&self, store: &store::Store) -> Result<engine::Engine> {
        let model = match self.agent.as_ref().and_then(|agent| agent.model.as_deref()) {
            Some(name) => profiles::resolve(name).map_err(|error| {
                let agent = self.agent.as_ref().map_or("", |agent| agent.name.as_str());
                crate::i18n::render(
                    "自定义 Agent {} 的模型 {name}：{error}",
                    &[&agent],
                    &[("name", &name), ("error", &error)],
                )
            })?,
            None => self.model.clone(),
        };
        let engine = engine::Engine::new(model, store.clone(), self.tools.clone(), self.jobs)?
            .configured(self.compact_bytes, self.agents)
            .options(self)
            .with_files(self.files.clone())
            .with_hooks(self.hooks.clone());
        let engine = match &self.agent {
            Some(agent) => engine.with_agent(Some(agent.clone())),
            None => engine,
        };
        if self.local {
            let root = match &self.tools {
                Some(tools) => tools.clone(),
                None => tools::Tools::new(&self.root, false, false)?,
            };
            return Ok(engine.local(root));
        }
        Ok(engine)
    }
}

fn connect(chat: &mut Chat, model: model::Model) -> Result<String> {
    let name = model.name.clone();
    // The effort belongs to the model: a profile brings its own, found when it was
    // resolved, so switching is also switching back to what that profile asks for.
    chat.settings.effort = model.effort;
    chat.settings.model = model;
    let engine = chat.settings.engine(&chat.store)?;
    // The rebuilt engine continues the run's token count.
    chat.runtime.block_on(engine.inherit_usage(&chat.engine));
    chat.engine = engine;
    Ok(crate::t!("已选择 {}，下次发送时使用。", name))
}

/// The effort a run starts with: what `--effort` set, else the model's own.
fn startup_effort(flag: Option<Effort>, model: &model::Model) -> Effort {
    flag.unwrap_or(model.effort)
}

#[derive(Parser)]
#[command(name = "Lyon", version, about = "Lyon · Rust 终端与编程助手")]
#[command(group(
    clap::ArgGroup::new("output_target").args(["prompt", "list_models"])
))]
struct Args {
    #[command(subcommand)]
    cluster: Option<cluster::Cluster>,
    /// 使用 profiles.json 中的模型名称
    #[arg(long)]
    profile: Option<String>,
    /// 只读导入旧版快照，-s 可指定会话
    #[arg(long,conflicts_with_all=["db","batch","prompt","latest","list","replay_limit"])]
    import: Option<PathBuf>,
    /// 自动压缩的上下文字节阈值，0 关闭
    #[arg(long, default_value_t = 786432)]
    compact_bytes: usize,
    /// 允许模型并发委派的子任务数，0 关闭
    #[arg(long,default_value_t=0,value_parser=clap::value_parser!(u16).range(0..=2048))]
    agents: u16,
    /// 使用原生滚动历史，不进入备用屏幕
    #[arg(value_enum)]
    mode: Option<terminal::Mode>,
    /// 指定 Lyon SQLite 数据库副本
    #[arg(long, env = "LYON_RUST_DB")]
    db: Option<PathBuf>,
    /// 列出当前目录的主会话
    #[arg(long, conflicts_with_all = ["session", "latest"])]
    list: bool,
    /// 按完整 ID 查看会话
    #[arg(short, long, visible_short_alias = 'r', visible_alias = "resume")]
    session: Option<String>,
    /// 查看当前目录最近的主会话
    #[arg(short = 'c', long = "continue", conflicts_with = "session")]
    latest: bool,
    /// 只回放最近 N 条消息
    #[arg(long, value_parser = clap::value_parser!(i64).range(1..))]
    replay_limit: Option<i64>,
    /// 单轮流式对话
    #[arg(short, long, conflicts_with_all = ["db", "list", "replay_limit", "batch"])]
    prompt: Option<String>,
    /// 随首条消息附加文本或图片（png/jpg/jpeg/webp）文件，可重复，最多 4 个；必须是工作目录内的相对路径
    #[arg(short = 'f', long = "file", value_name = "PATH", conflicts_with_all = ["batch", "import", "list"])]
    file: Vec<PathBuf>,
    /// 每行一个独立任务，输出 JSON Lines
    #[arg(long, conflicts_with_all = ["db", "list", "session", "latest", "replay_limit"])]
    batch: Option<PathBuf>,
    /// 在新目录下为每行任务创建独立空工作目录
    #[arg(long, requires = "batch")]
    workspaces: Option<PathBuf>,
    /// 从指定 Git 项目的 HEAD 创建各任务的独立副本
    #[arg(long, requires = "workspaces")]
    source: Option<PathBuf>,
    /// 在工作目录之外再加入一个可读写目录（@别名/相对路径），可重复；隐含 --allow-read
    #[arg(long = "add-dir", value_name = "PATH", conflicts_with_all = ["workspaces"])]
    add_dir: Vec<PathBuf>,
    /// 以自定义 Agent（~/.config/lyon-rust/agents/*.md 或 .lyon/agents/*.md）开始
    #[arg(long, value_name = "NAME")]
    agent: Option<String>,
    /// 最大同时运行任务数
    #[arg(short, long, default_value_t = 4, value_parser = clap::value_parser!(u16).range(1..=2048))]
    jobs: u16,
    /// 模型服务根地址，含 /v1
    #[arg(long, env = "LYON_RUST_BASE_URL", hide_env_values = true)]
    base_url: Option<String>,
    #[arg(short, long, env = "LYON_RUST_MODEL")]
    model: Option<String>,
    /// API 协议模式（chat 或 responses），覆盖默认或配置文件设置
    #[arg(long, value_enum)]
    api: Option<ApiMode>,
    /// 独立会话库路径，不能使用旧版数据库
    #[arg(long, env = "LYON_RUST_STORE", conflicts_with = "db")]
    store: Option<PathBuf>,
    /// 允许读取当前目录文件
    #[arg(long)]
    allow_read: bool,
    /// 允许读取及写入当前目录文件
    #[arg(long)]
    allow_write: bool,
    /// 允许模型以当前用户身份执行任意 Shell 命令
    #[arg(long)]
    allow_shell: bool,
    /// 允许 web_fetch 访问公网 HTTPS 页面；非交互模式必须显式开启
    #[arg(long)]
    allow_web: bool,
    /// 授权读取、写入、Shell、web_fetch 和本地 MCP 工具
    #[arg(long)]
    dangerously_skip_permissions: bool,
    /// 推理强度；未指定时沿用配置文件保存的值，否则按模型推断
    #[arg(long, value_enum)]
    effort: Option<Effort>,
    /// 执行模式，plan 只提供只读能力
    #[arg(long = "mode", value_enum, default_value = "auto")]
    execution: Execution,
    /// 沙箱隔离策略：workspace-write、read-only 或 off
    #[arg(long, value_enum)]
    sandbox: Option<sandbox::SandboxPolicy>,
    /// 单轮最大工具调用次数上限（默认 256，大任务可调高如 500）
    #[arg(long)]
    max_tool_calls: Option<usize>,
    /// 非交互列出所有已配置与缓存的可用模型并退出
    #[arg(long)]
    list_models: bool,
    /// 与 --list-models 一起使用：对每个配置的模型发起极小请求探测可用性（4 并发、各 8 秒超时）
    #[arg(long, requires = "list_models")]
    probe: bool,
    /// -p 模式下首个请求因配额或鉴权失败时改用该模型重试（配置名或 <配置>/<模型>）
    #[arg(long = "fallback-model", value_name = "MODEL", requires = "prompt")]
    fallback_model: Option<String>,
    /// 切换工作目录后再启动（与 Codex/Lyonex 的 -C 一致）
    #[arg(short = 'C', long = "cd")]
    workdir: Option<PathBuf>,
    /// 单轮回答的输出格式；json 也可用于 --list-models
    #[arg(long, value_enum, default_value = "text", requires = "output_target")]
    output_format: Output,
}

fn selected_model(args: &Args) -> Result<Option<model::Model>> {
    let mut selected = if let Some(profile) = &args.profile {
        let mut model = profiles::resolve(profile)?;
        if let Some(base) = &args.base_url {
            model = model::Model::new(base, model.key.clone(), args.model.as_deref().unwrap_or(&model.name))?;
        } else if let Some(name) = &args.model {
            model.name = name.clone();
        }
        Some(model)
    } else {
        match (&args.base_url, &args.model) {
            (Some(base), Some(name)) => {
                let mut model = model::Model::new(base, std::env::var("LYON_RUST_API_KEY").ok(), name)?;
                // Without a profile the saved preference is the only thing above the default.
                model.effort = profiles::preference().unwrap_or(Effort::None);
                Some(model)
            }
            (None, Some(name)) => Some(profiles::resolve_spec(name)?),
            (None, None) => profiles::resolve_startup()?,
            _ => return Err(crate::t!("请同时配置 LYON_RUST_BASE_URL 和 LYON_RUST_MODEL").into()),
        }
    };
    if let (Some(model), Some(api)) = (&mut selected, args.api) {
        model.set_api(match api {
            ApiMode::Chat => model::Api::Chat,
            ApiMode::Responses => model::Api::Responses,
        });
    }
    Ok(selected)
}

fn runtime() -> io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
}

/// What the command line sets: every `--allow-*` flag, all five levels for
/// `--dangerously-skip-permissions`, and the mode for `--mode plan`.
fn permission_cli(args: &Args) -> permissions::Change {
    let skip = args.dangerously_skip_permissions;
    permissions::Change {
        mode: (args.execution == Execution::Plan).then_some(permissions::Mode::Plan),
        read: (args.allow_read || args.allow_write || args.allow_shell || args.allow_web || skip)
            .then_some(permissions::Level::Allow),
        write: (args.allow_write || skip).then_some(permissions::Level::Allow),
        shell: (args.allow_shell || skip).then_some(permissions::Level::Allow),
        web: (args.allow_web || skip).then_some(permissions::Level::Allow),
        mcp: skip.then_some(permissions::Level::Allow),
        sandbox: args.sandbox,
    }
}

fn run() -> Result<()> {
    crate::i18n::set(crate::i18n::load());
    let mut args = Args::parse();
    telemetry::spawn_daily_ping();
    if args.list_models {
        let json = matches!(args.output_format, Output::Json | Output::StreamJson);
        if args.probe {
            let results = runtime()?.block_on(profiles::probe_profiles())?;
            for result in &results {
                if json {
                    println!("{}", result.to_json());
                } else {
                    println!("{}", result.line());
                }
            }
            return Ok(());
        }
        let choices = profiles::picker_choices()?;
        if choices.is_empty() {
            if !json {
                println!("(no configured profiles or cached models; run /connect to add a provider)");
            }
        } else {
            for (key, detail) in choices {
                let display = key.split_once('/').map(|(_, m)| m).unwrap_or(&key);
                if json {
                    println!(
                        "{}",
                        serde_json::json!({"key": key, "model": display, "detail": detail})
                    );
                } else {
                    println!("{display}\t({key})\t{detail}");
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
                model.effort = startup_effort(args.effort, &model);
                model.plan = args.execution == Execution::Plan;
                model
            })
        } else {
            None
        };
        return runtime()?.block_on(cluster::run(cmd, model));
    }
    if args.batch.is_some() && (args.allow_write || args.allow_shell) && args.workspaces.is_none() {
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
                eprintln!(
                    "{}",
                    crate::t!("默认配置不可用，请用 /models 切换或 /connect 重新接入。")
                );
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
    if args.import.is_none()
        && !lookup
        && args.prompt.is_none()
        && args.batch.is_none()
        && !interactive
    {
        if !tty {
            return Ok(());
        }
        model = terminal::preview(mode, None, color)?;
        if model.is_none() {
            return Ok(());
        }
    }
    if let Some(model) = &model
        && let Some(profile) = &model.profile
    {
        profiles::set_env_profile(profile);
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
    let model = model
        .ok_or_else(|| crate::t!("请设置 --profile 或 LYON_RUST_BASE_URL 与 LYON_RUST_MODEL"))?;
    let live = args.prompt.is_none() && args.batch.is_none();
    // An added directory is only useful to the model, so the flag brings read access along.
    let allow_read = args.allow_read || !args.add_dir.is_empty();
    let tools = if args.workspaces.is_none()
        && (live || allow_read || args.allow_write || args.allow_shell || args.allow_web)
    {
        let mut tools = tools::Tools::new(
            &std::env::current_dir()?,
            args.allow_write,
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
                eprintln!(
                    "{}",
                    crate::t!("Lyon: {error}，本次运行不启用钩子", error = error)
                );
                hooks::Hooks::default()
            }
            Err(error) => return Err(error),
        },
        Err(_) => hooks::Hooks::default(),
    };
    let agent = match &args.agent {
        Some(name) => {
            let global = agents::global_dir().ok();
            let project = tools::Tools::new(&std::env::current_dir()?, false, false)?
                .open_dir(".lyon/agents")
                .ok();
            let list = agents::load(global.as_deref(), project.as_ref())?;
            let available: Vec<String> = list.iter().map(|agent| agent.name.clone()).collect();
            let found = list
                .into_iter()
                .find(|agent| agent.name == *name)
                .ok_or_else(|| {
                    let available = if available.is_empty() {
                        crate::t!("无").to_owned()
                    } else {
                        available.join(", ")
                    };
                    crate::i18n::render(
                        "未找到自定义 Agent：{arg}（可用：{}）",
                        &[&available],
                        &[("arg", &name)],
                    )
                })?;
            Some(found)
        }
        None => None,
    };
    let jobs = usize::from(args.jobs);
    let root = std::env::current_dir()?.canonicalize()?;
    let permissions = permissions::load(&root, &permission_cli)?;
    let execution = if permissions.mode == permissions::Mode::Plan {
        Execution::Plan
    } else {
        args.execution
    };
    let settings = Settings {
        local: args.batch.is_none(),
        permissions,
        session_policy: false,
        permission_cli,
        root,
        execution,
        effort: startup_effort(effort_flag, &model),
        thinking: true,
        tools,
        jobs,
        compact_bytes: args.compact_bytes,
        agents: usize::from(args.agents),
        files,
        model,
        agent,
        hooks,
    };
    let engine = settings.engine(&store)?;
    let mut chat = Chat {
        settings,
        engine,
        store,
        id,
        runtime: runtime.handle().clone(),
    };
    if let Some(path) = args.batch {
        let workspace = args.workspaces.map(|root| Workspace {
            root,
            source: args.source,
            read: args.allow_read,
            write: args.allow_write,
            shell: args.allow_shell,
            web: args.allow_web,
        });
        return runtime.block_on(batch(chat, path, jobs, workspace));
    }
    if let Some(limit) = args.max_tool_calls {
        chat.engine = chat.engine.clone().with_max_tool_calls(limit);
    }
    if let Some(prompt) = args.prompt {
        let mut fallback = args.fallback_model;
        loop {
            let turn_chat = Chat {
                engine: chat.engine.cancellable_job(),
                ..chat.clone()
            };
            let result = runtime.block_on(async {
                let terminate = crate::platform::terminate()?;
                let turn = ask(&turn_chat, prompt.clone(), Some(args.output_format));
                tokio::pin!(turn);
                let reason = tokio::select! {
                    result = &mut turn => return result.map(drop),
                    _ = terminate => crate::t!("已终止"),
                    _ = tokio::signal::ctrl_c() => crate::t!("已取消"),
                };
                let cancelled = turn_chat.engine.try_cancel();
                match turn.await {
                    Err(error) if cancelled && error.to_string() == "已取消" => Err(reason.into()),
                    result => result.map(drop),
                }
            });
            // The startup precheck: only a first request refused for quota or
            // authentication switches to the fallback model, once.
            let Some(spec) = fallback.take() else {
                return result;
            };
            if !result
                .as_ref()
                .is_err_and(|error| error.is::<StartupFailure>())
            {
                return result;
            }
            let model = profiles::resolve_spec(&spec)
                .map_err(|error| format!("--fallback-model {spec}: {error}"))?;
            connect(&mut chat, model)?;
            eprintln!(
                "[lyon] {}",
                crate::t!("首个请求因配额或鉴权失败，改用 --fallback-model {spec} 重试", spec = spec)
            );
        }
    }
    terminal::run_live(mode, color, chat)
}

/// The first request of a `-p` run failed on quota or authentication: [`ask`] printed
/// the alternatives, and the error still ends the run unless `--fallback-model` retries.
#[derive(Debug)]
struct StartupFailure(Box<dyn std::error::Error + Send + Sync>);

impl std::fmt::Display for StartupFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for StartupFailure {}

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

async fn ask(chat: &Chat, prompt: String, format: Option<Output>) -> Result<(String, String)> {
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
    let answer = chat.engine.answer(&id, &prompt, tx);
    // False while no request of this turn has answered: a refusal then is a startup
    // failure, the one case `-p` answers with alternatives.
    let mut progressed = false;
    let (answer, output) = tokio::join!(answer, async {
        while let Some(event) = rx.recv().await {
            if matches!(
                event,
                progress::Event::Delta(_)
                    | progress::Event::Thinking(_)
                    | progress::Event::Thought(_)
                    | progress::Event::ToolStart { .. }
                    | progress::Event::ToolEnd { .. }
            ) {
                progressed = true;
            }
            let written = if format == Some(Output::Text) {
                match &event {
                    progress::Event::Delta(chunk) => {
                        let mut out = io::stdout().lock();
                        write!(out, "{}", clean(chunk)).and_then(|()| out.flush())
                    }
                    progress::Event::ToolStart { title, .. } => {
                        let _ = writeln!(io::stderr(), "[lyon] {title}");
                        Ok(())
                    }
                    progress::Event::ToolEnd { summary, ok, elapsed, .. } => {
                        let mark = if *ok { "ok" } else { "err" };
                        let _ = writeln!(
                            io::stderr(),
                            "[lyon] {summary} ({mark} · {}ms)",
                            elapsed.as_millis()
                        );
                        Ok(())
                    }
                    progress::Event::Thought(dur) if dur.as_millis() >= 500 => {
                        let _ = writeln!(io::stderr(), "[lyon] Thought {:.1}s", dur.as_secs_f64());
                        Ok(())
                    }
                    _ => continue,
                }
            } else if format == Some(Output::StreamJson) {
                writeln!(io::stdout(), "{}", event.json(&id))
            } else {
                continue;
            };
            if let Err(error) = written {
                chat.engine.try_cancel();
                return Err(error);
            }
        }
        Ok(())
    });
    chat.engine.clear_tasks(&id);
    output?;
    let elapsed_ms = started.elapsed().as_millis() as u64;
    let usage = chat.engine.usage().await;
    let model_name = chat.engine.model_name();
    let text = match answer {
        Ok(t) => clean(&t),
        Err(err) => {
            let msg = err.to_string();
            let startup = !progressed
                && matches!(
                    profiles::classify_error(&msg).0,
                    profiles::ProbeStatus::Quota | profiles::ProbeStatus::Auth
                );
            let alternatives = startup
                .then(|| {
                    profiles::fresh_probe_ok(chat.settings.model.profile.as_deref().unwrap_or(""))
                })
                .unwrap_or_default();
            let hint = startup.then(|| startup_hint(&alternatives));
            if let Some(hint) = &hint
                && format == Some(Output::Text)
            {
                let _ = writeln!(io::stderr(), "[lyon] {hint}");
            }
            log::error(
                "turn_failed",
                serde_json::json!({"session": id, "model": model_name, "elapsed_ms": elapsed_ms, "error": msg}),
            );
            if matches!(format, Some(Output::Json | Output::StreamJson)) {
                let mut payload = serde_json::json!({
                    "type": "error",
                    "session": id,
                    "ok": false,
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
            return Err(if startup {
                StartupFailure(err).into()
            } else {
                err
            });
        }
    };
    log::info(
        "turn_completed",
        serde_json::json!({"session": id, "model": model_name, "elapsed_ms": elapsed_ms, "usage": usage.to_json()}),
    );
    if format == Some(Output::Text) {
        writeln!(io::stdout())?;
    }
    if matches!(format, Some(Output::Json | Output::StreamJson)) {
        writeln!(
            io::stdout(),
            "{}",
            serde_json::json!({
                "type": "result",
                "session": id,
                "ok": true,
                "model": model_name,
                "elapsed_ms": elapsed_ms,
                "usage": usage.to_json(),
                "text": text,
                "ts_ms": log::now_ms(),
            })
        )?;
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
        chat.engine.set_permissions(permissions);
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
                        Ok(task) => ask(&task, prompt, None).await,
                        Err(e) => Err(e),
                    },
                    None => ask(chat, prompt, None).await,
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

fn ctx_gauge(used_tokens: u64, compact_bytes: usize) -> Option<String> {
    if used_tokens == 0 || compact_bytes == 0 {
        return None;
    }
    let budget_tokens = (compact_bytes / 4).max(4096) as u64;
    let pct = ((used_tokens.saturating_mul(100)) / budget_tokens).min(100) as usize;
    let filled = (pct * 8 + 50) / 100;
    let bar: String = "█".repeat(filled.min(8)) + &"░".repeat(8usize.saturating_sub(filled));
    Some(format!("ctx {bar} {pct}%"))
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

fn idle_label(chat: Option<&Chat>) -> String {
    let path = directory(chat);
    let dir = path
        .file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy();
    let text = match chat {
        Some(c) => {
            let mut base = format!(
                "● {} · {} · {} · {dir}",
                c.engine.model().name,
                label(c.settings.execution),
                label(c.settings.effort)
            );
            let used = c.runtime.block_on(c.engine.usage());
            if let Some(gauge) = ctx_gauge(used.prompt, c.settings.compact_bytes) {
                base.push_str("  │  ");
                base.push_str(&gauge);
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
    let levels = s.permissions;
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

fn splash(out: &mut impl Write, color: bool, chat: Option<&Chat>) -> io::Result<()> {
    let width = if io::stdout().is_terminal() {
        crossterm::terminal::size().map_or(80, |s| usize::from(s.0))
    } else {
        usize::MAX
    };
    let model = chat.map_or_else(
        || crate::t!("未连接模型 · /connect 选择").to_owned(),
        |c| c.engine.model().name,
    );
    let mode = chat.map_or_else(
        || "mode: auto · chat only".into(),
        |c| permissions(&c.settings),
    );
    let path = platform::display_path(&directory(chat));
    out.write_all(render::banner(width, false, false, color, &path, &model, &mode).as_bytes())
}

fn main() {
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
        eprintln!("Lyon: {}", clean(&error.to_string()));
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_options_and_cli_credentials_are_rejected() {
        for args in [
            &["--effort", "extreme"][..],
            &["--mode", "unsafe"],
            &["--agents", "2049"],
            &["--output-format", "stream-json"],
            &["--output-format", "xml", "-p", "test"],
            &["worker", "--token", "fixture"],
            &["serve", "--users", "{}", "--workers", "{}"],
            &["--file", "a.png", "--batch", "tasks"],
            &["--file", "a.png", "--list"],
            &["--file", "a.png", "--import", "old.db"],
        ] {
            assert!(
                Args::try_parse_from(std::iter::once("Lyon").chain(args.iter().copied())).is_err(),
                "{args:?}"
            );
        }
    }

    #[test]
    fn file_option_parses_repeatedly() {
        let args =
            Args::try_parse_from(["Lyon", "-f", "a.png", "--file", "b.txt", "-p", "hi"]).unwrap();
        assert_eq!(args.file, ["a.png", "b.txt"].map(PathBuf::from));
        assert!(args.prompt.is_some() && args.file.len() == 2);
        let args = Args::try_parse_from(["Lyon", "--allow-web"]).unwrap();
        assert!(args.allow_web && args.file.is_empty());
        let args = Args::try_parse_from(["Lyon", "--dangerously-skip-permissions"]).unwrap();
        assert!(args.dangerously_skip_permissions);
    }

    #[test]
    fn permission_flags_fold_into_the_cli_overlay() {
        let empty = Args::try_parse_from(["Lyon"]).unwrap();
        assert!(permission_cli(&empty).is_empty());
        let args =
            Args::try_parse_from(["Lyon", "--allow-web", "--mode", "plan", "--effort", "low"])
                .unwrap();
        assert_eq!(
            permission_cli(&args),
            permissions::Change {
                mode: Some(permissions::Mode::Plan),
                read: Some(permissions::Level::Allow),
                web: Some(permissions::Level::Allow),
                ..permissions::Change::default()
            }
        );
        // Each `--allow-*` but `--allow-read` is documented to include reading.
        let args = Args::try_parse_from(["Lyon", "--allow-shell"]).unwrap();
        assert_eq!(
            permission_cli(&args),
            permissions::Change {
                read: Some(permissions::Level::Allow),
                shell: Some(permissions::Level::Allow),
                ..permissions::Change::default()
            }
        );
        let args = Args::try_parse_from([
            "Lyon",
            "--dangerously-skip-permissions",
            "--mode",
            "accept-edits",
        ])
        .unwrap();
        assert_eq!(
            permission_cli(&args),
            permissions::Change {
                mode: None,
                read: Some(permissions::Level::Allow),
                write: Some(permissions::Level::Allow),
                shell: Some(permissions::Level::Allow),
                web: Some(permissions::Level::Allow),
                mcp: Some(permissions::Level::Allow),
                sandbox: None,
            }
        );
    }

    #[test]
    fn effort_flag_is_optional_and_overrides_the_model() -> Result<()> {
        let args = Args::try_parse_from(["Lyon"]).unwrap();
        assert_eq!(args.effort, None, "no flag keeps the model's own effort");
        let model = model::Model::new("http://127.0.0.1:1", None, "fixture")?;
        let mut resolved = model.clone();
        resolved.effort = Effort::High;
        assert_eq!(startup_effort(args.effort, &model), Effort::None);
        assert_eq!(startup_effort(args.effort, &resolved), Effort::High);
        let args = Args::try_parse_from(["Lyon", "--effort", "max"]).unwrap();
        assert_eq!(args.effort, Some(Effort::Max));
        assert_eq!(startup_effort(args.effort, &resolved), Effort::Max);
        assert!(
            Args::try_parse_from(["Lyon", "--effort", "HIGH"]).is_err(),
            "the flag reads the level like /effort does"
        );
        Ok(())
    }

    #[test]
    fn connect_takes_the_effort_of_the_new_model() -> Result<()> {
        let root = std::env::temp_dir().join(format!("lyon-connect-effort-{}", std::process::id()));
        std::fs::create_dir_all(&root)?;
        let (rt, mut chat) =
            commands::fixture_chat(&root, &root.join("sessions.db"), "http://127.0.0.1:1")?;
        chat.settings.effort = Effort::Max;
        let mut model = model::Model::new("http://127.0.0.1:1", None, "gpt-5")?;
        model.profile = Some("gpt".into());
        model.effort = Effort::High;
        assert_eq!(
            connect(&mut chat, model)?,
            crate::t!("已选择 gpt-5，下次发送时使用。")
        );
        assert_eq!(chat.settings.effort, Effort::High);
        assert_eq!(chat.settings.model.profile.as_deref(), Some("gpt"));
        assert_eq!(chat.engine.model().name, "gpt-5");
        let mut plain = model::Model::new("http://127.0.0.1:1", None, "fixture")?;
        plain.effort = Effort::None;
        connect(&mut chat, plain)?;
        assert_eq!(
            chat.settings.effort,
            Effort::None,
            "switching back re-derives the effort as well"
        );
        drop((chat, rt));
        std::fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn batch_binds_target_policy_before_cli_overrides() -> Result<()> {
        use permissions::Level;
        let root = std::env::temp_dir().join(format!("lyon-batch-policy-{}", std::process::id()));
        let path = root.join("1");
        std::fs::create_dir_all(path.join(".lyon"))?;
        std::fs::write(
            path.join(".lyon/permissions.json"),
            r#"{"sandbox":"read-only","write":"deny","shell":"allow","web":"deny"}"#,
        )?;
        let (rt, mut base) =
            commands::fixture_chat(&root, &root.join("sessions.db"), "http://127.0.0.1:1")?;
        base.settings.permission_cli.write = Some(Level::Allow);
        let work = Workspace {
            root: root.clone(),
            source: None,
            read: true,
            write: true,
            shell: false,
            web: false,
        };
        let task = work.bind(&base, &path)?;
        let p = task.settings.permissions;
        assert_eq!(p.sandbox, sandbox::SandboxPolicy::ReadOnly);
        assert_eq!(
            (p.write, p.shell, p.web),
            (Level::Allow, Level::Ask, Level::Deny)
        );
        assert_eq!(base.settings.permissions.write, Level::Ask);
        drop((rt, base, task));
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn splash_lists_each_class_at_its_level() -> Result<()> {
        let root = std::env::temp_dir().join(format!("lyon-splash-{}", std::process::id()));
        std::fs::create_dir_all(&root)?;
        let mut settings = Settings {
            local: true,
            permissions: permissions::Permissions::default(),
            session_policy: false,
            permission_cli: permissions::Change::default(),
            root: root.clone(),
            execution: Execution::Auto,
            effort: Effort::None,
            thinking: true,
            tools: Some(tools::Tools::new(&root, false, false)?),
            jobs: 1,
            compact_bytes: 0,
            agents: 2,
            files: Vec::new(),
            model: model::Model::new("http://127.0.0.1:1", None, "fixture")?,
            agent: None,
            hooks: hooks::Hooks::default(),
        };
        assert_eq!(
            permissions(&settings),
            "mode: auto · tools: read/write?/shell?/web? · agents: 2"
        );
        settings.permissions.write = permissions::Level::Allow;
        settings.permissions.shell = permissions::Level::Deny;
        assert_eq!(
            permissions(&settings),
            "mode: auto · tools: read/write/web? · agents: 2"
        );
        settings.execution = Execution::Plan;
        assert_eq!(
            permissions(&settings),
            "mode: plan · tools: read · agents: 2"
        );
        settings.execution = Execution::AcceptEdits;
        assert_eq!(
            permissions(&settings),
            "mode: accept-edits · tools: read/write/web? · agents: 2"
        );
        settings.tools = None;
        assert_eq!(permissions(&settings), "mode: accept-edits · chat only");
        std::fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn main_probe_flags_parse_only_with_their_partners() {
        let args = Args::try_parse_from(["Lyon", "--list-models", "--probe", "--output-format", "json"])
            .unwrap();
        assert!(args.list_models && args.probe);
        assert!(matches!(args.output_format, Output::Json));
        let args =
            Args::try_parse_from(["Lyon", "--list-models", "--output-format", "stream-json"]).unwrap();
        assert!(args.list_models && !args.probe);
        let args =
            Args::try_parse_from(["Lyon", "-p", "hi", "--fallback-model", "backup/gpt"]).unwrap();
        assert_eq!(args.fallback_model.as_deref(), Some("backup/gpt"));
        for rejected in [
            &["--probe"][..],
            &["--fallback-model", "backup"],
            &["--list-models", "--probe", "--output-format", "xml"],
            &["--output-format", "stream-json"],
        ] {
            assert!(
                Args::try_parse_from(std::iter::once("Lyon").chain(rejected.iter().copied()))
                    .is_err(),
                "{rejected:?}"
            );
        }
    }

    #[test]
    fn main_startup_hint_names_both_switches() {
        let none = startup_hint(&[]);
        assert!(none.contains("--list-models --probe"));
        assert!(none.contains("-m <模型>") && none.contains("--fallback-model"));
        let some = startup_hint(&[("alpha".into(), "a1".into()), ("beta".into(), "b2".into())]);
        assert!(some.starts_with("可用替代"));
        assert!(some.contains("alpha/a1, beta/b2"));
        assert!(some.contains("-m <模型>") && some.contains("--fallback-model"));
    }
}
