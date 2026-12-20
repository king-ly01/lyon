mod agents;
mod agent_routing;
mod scheduler;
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
mod vision;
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
                if self.settings.session_policy {
                    let base = permissions::load(&self.settings.root, &self.settings.permission_cli)
                        .unwrap_or_else(|_| permissions::Permissions {
                            mode: permissions::Mode::Plan,
                            read: permissions::Level::Deny,
                            ..Default::default()
                        });
                    self.settings.session_policy = false;
                    self.settings.set_permissions(base);
                    self.engine = self.engine.clone().options(&self.settings);
                }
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

impl From<ApiMode> for model::Api {
    fn from(mode: ApiMode) -> Self {
        match mode {
            ApiMode::Chat => Self::Chat,
            ApiMode::Responses => Self::Responses,
        }
    }
}

pub(crate) fn label<T: ValueEnum>(v: T) -> String {
    v.to_possible_value().unwrap().get_name().to_owned()
}

#[derive(Clone)]
struct Settings {
    api_override: Option<model::Api>,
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
    schedule: scheduler::Policy,
    compact_bytes: usize,
    agents: usize,
    files: Vec<String>,
    model: model::Model,
    agent: Option<agents::Agent>,
    hooks: hooks::Hooks,
}

impl Settings {
    fn select_execution(&mut self, requested: Execution) {
        self.execution = if self.permissions.mode == permissions::Mode::Plan {
            Execution::Plan
        } else {
            requested
        };
    }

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
        self.engine_for(model, store)
    }

    /// The engine for `model` under these settings, the agent's prompt included.
    fn engine_for(&self, model: model::Model, store: &store::Store) -> Result<engine::Engine> {
        let engine = engine::Engine::new(model, store.clone(), self.tools.clone(), self.jobs)?
            .scheduled(self.schedule)
            .configured(self.compact_bytes, self.agents)
            .options(self)
            .with_files(self.files.clone())
            .with_hooks(self.hooks.clone());
        let engine = if let Some(options) = VERIFICATION.get() {
            engine
                .with_review_models(options.vision.clone(), options.review.clone())
                .with_verification(&options.quality, &options.verify)
        } else {
            engine
        };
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

fn connect(chat: &mut Chat, mut model: model::Model) -> Result<String> {
    if let Some(api) = chat.settings.api_override {
        model.set_api(api);
    }
    let name = model.name.clone();
    // The effort belongs to the model: a profile brings its own, found when it was
    // resolved, so switching is also switching back to what that profile asks for.
    let mut next = chat.settings.clone();
    next.effort = model.effort;
    next.model = model;
    let mut engine = next.engine(&chat.store)?;
    engine.inherit_session(&chat.engine, chat.id.as_deref());
    profiles::set_env_profile(next.model.profile.as_deref(), &next.root);
    chat.settings = next;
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
#[command(
    name = "Lyon",
    version,
    about = "Lyon · Rust 终端与编程助手",
    group = clap::ArgGroup::new("output_target").args(["prompt", "list_models", "runtime_info"]).multiple(true)
)]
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
    #[arg(long,value_parser=clap::value_parser!(u16).range(0..=2048))]
    agents: Option<u16>,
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
    #[arg(short, long, value_parser = clap::value_parser!(u16).range(1..=2048))]
    jobs: Option<u16>,
    /// 模型服务根地址，含 /v1
    #[arg(long, env = "LYON_RUST_BASE_URL", hide_env_values = true)]
    base_url: Option<String>,
    #[arg(short, long, env = "LYON_RUST_MODEL")]
    model: Option<String>,
    /// 视觉复核模型，按 profiles.json 解析 NAME 或 NAME/MODEL
    #[arg(long, value_name = "MODEL")]
    vision_model: Option<String>,
    /// 独立审查模型，按 profiles.json 解析 NAME 或 NAME/MODEL
    #[arg(long, value_name = "MODEL")]
    review_model: Option<String>,
    /// 验证深度
    #[arg(long, default_value = "standard", value_parser = ["fast", "standard", "thorough"])]
    quality: String,
    /// 验证类型
    #[arg(long, default_value = "auto", value_parser = ["auto", "game", "visual", "e2e", "code"])]
    verify: String,
    /// 仅限 -p：引擎验证结果不是 PASS 时以状态码 1 退出
    #[arg(long, requires = "prompt", conflicts_with = "list_models")]
    strict_verify: bool,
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
    /// 仅本进程跳过读写、Shell、web_fetch 和本地 MCP 审批；不关闭沙箱，plan 仍为只读
    #[arg(long, visible_alias = "yolo")]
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
    /// 单轮最大工具调用次数上限（1–2000，默认 256，预算拦截不扣执行次数）
    #[arg(long, value_parser = clap::value_parser!(u16).range(1..=2000))]
    max_tool_calls: Option<u16>,
    /// 生成优先：限制每轮只读探索次数，0 表示直接写入（仍需授权）
    #[arg(long, requires = "prompt")]
    max_read_calls: Option<usize>,
    /// 离线显示版本、模型、协议、执行器、权限和视觉实测状态，不发送请求
    #[arg(long, conflicts_with_all = ["prompt", "batch", "list_models", "import", "list", "file"])]
    runtime_info: bool,
    /// 非交互列出所有已配置与缓存的可用模型并退出；--output-format json 输出 JSON 数组，stream-json 每行一个对象
    #[arg(long)]
    list_models: bool,
    /// 与 --list-models 一起使用：探测各配置的模型列表，或配合 --vision 实测识图
    #[arg(long, requires = "list_models")]
    probe: bool,
    /// 与 --list-models --probe 一起使用，向各配置发送随机测试图片（可能计费）
    #[arg(long, requires = "probe")]
    vision: bool,
    /// -p 模式下主模型配额不可用或无法连接时依次改用的模型，逗号分隔；每项为 profiles.json 中的名称、`<profile>/<model_id>` 或主模型所属配置下的 model_id
    #[arg(long, value_name = "MODEL[,MODEL…]", requires = "prompt", conflicts_with = "batch")]
    fallback_model: Option<String>,
    /// 切换工作目录后再启动（与 Codex/Lyonex 的 -C 一致）
    #[arg(short = 'C', long = "cd")]
    workdir: Option<PathBuf>,
    /// 单轮回答、--list-models 或 --runtime-info 的输出格式
    #[arg(long, value_enum, default_value = "text", requires = "output_target")]
    output_format: Output,
}

fn selected_model(args: &Args) -> Result<Option<model::Model>> {
    let mut selected = if let Some(profile) = &args.profile {
        let mut model = profiles::selection(args.runtime_info)?.selected(profile, args.model.as_deref())?;
        if let Some(base) = &args.base_url {
            model = model.override_base(base)?;
        }
        Some(model)
    } else {
        match (&args.base_url, &args.model) {
            (Some(base), Some(name)) => {
                let key = if args.runtime_info { None } else { std::env::var("LYON_RUST_API_KEY").ok() };
                let mut model = model::Model::new(base, key, name)?;
                // Without a profile the saved preference is the only thing above the default.
                model.effort = profiles::preference().unwrap_or(Effort::None);
                Some(model)
            }
            (None, Some(name)) => Some(profiles::selection(args.runtime_info)?.spec(name)?),
            (None, None) => profiles::selection(args.runtime_info)?.startup()?,
            _ => return Err(crate::t!("请同时配置 LYON_RUST_BASE_URL 和 LYON_RUST_MODEL").into()),
        }
    };
    if let (Some(model), Some(api)) = (&mut selected, args.api) {
        model.set_api(api.into());
    }
    Ok(selected)
}

fn selected_agent(name: &Option<String>) -> Result<Option<agents::Agent>> {
    Ok(match name {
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
    })
}

// One invocation can rebuild the engine on model, agent, workspace or fallback changes.
static VERIFICATION: std::sync::OnceLock<Verification> = std::sync::OnceLock::new();

struct Verification {
    vision: Option<model::Model>,
    review: Option<model::Model>,
    quality: String,
    verify: String,
}

impl Verification {
    fn resolve(vision: Option<&str>, review: Option<&str>, quality: String, verify: String, metadata_only: bool) -> Result<Self> {
        let (vision, review) = if vision.is_some() || review.is_some() {
            let config = profiles::selection(metadata_only)?;
            (vision.map(|s| config.spec(s)).transpose()?, review.map(|s| config.spec(s)).transpose()?)
        } else {
            (None, None)
        };
        Ok(Self {
            vision,
            review,
            quality,
            verify,
        })
    }
}

fn runtime_info(args: &Args) -> Result<()> {
    if let Some(dir) = &args.workdir {
        std::env::set_current_dir(dir)?;
    }
    let mut overlay = permission_cli(args);
    if !args.add_dir.is_empty() {
        overlay.read = Some(permissions::Level::Allow);
    }
    let permissions = permissions::load(&std::env::current_dir()?.canonicalize()?, &overlay)?;
    let mut primary = selected_model(args)?;
    if let Some(name) = selected_agent(&args.agent)?.and_then(|agent| agent.model) {
        primary = Some(profiles::selection(true)?.named(&name)?);
    }
    let options = Verification::resolve(
        args.vision_model.as_deref(), args.review_model.as_deref(),
        args.quality.clone(), args.verify.clone(), true,
    )?;
    let vision_model = options.vision.as_ref().or(primary.as_ref());
    let status = vision_model.map(vision::cached).unwrap_or(vision::Status::Unknown);
    let info = runtime_json(primary.as_ref(), &options, permissions, args.execution, status);
    if args.output_format == Output::Text {
        println!("{}", serde_json::to_string_pretty(&info)?);
    } else {
        println!("{info}");
    }
    Ok(())
}

fn execution_policy(mut policy: permissions::Permissions, execution: Execution) -> permissions::Permissions {
    if execution == Execution::Plan {
        policy.mode = permissions::Mode::Plan;
    }
    if policy.mode == permissions::Mode::Plan {
        policy.shell = permissions::Level::Deny;
        policy.web = permissions::Level::Deny;
        policy.mcp = permissions::Level::Deny;
    }
    if policy.effective_sandbox() == sandbox::SandboxPolicy::ReadOnly {
        policy.write = permissions::Level::Deny;
    }
    policy
}

fn displayed_policy(policy: permissions::Permissions, execution: Execution) -> permissions::Permissions {
    let mut policy = execution_policy(policy, execution);
    if execution == Execution::AcceptEdits && policy.write == permissions::Level::Ask {
        policy.write = permissions::Level::Allow;
    }
    policy
}

fn runtime_json(
    primary: Option<&model::Model>,
    options: &Verification,
    mut policy: permissions::Permissions,
    execution: Execution,
    status: vision::Status,
) -> serde_json::Value {
    policy = displayed_policy(policy, execution);
    let plan = policy.mode == permissions::Mode::Plan;
    let mode = if plan { Execution::Plan } else { execution };
    let sandbox = policy.effective_sandbox();
    let sandbox_backend = sandbox.backend();
    let sandbox_assurance = match sandbox_backend {
        "off" => "DISABLED",
        "unavailable" => "UNAVAILABLE",
        _ => "PARTIAL",
    };
    let api = primary.map(|m| m.api.label());
    let mutable = |level: permissions::Level| if plan { "deny" } else { level.label() };
    let vision_model = options.vision.as_ref().or(primary);
    #[cfg(unix)]
    let shell = if platform::shell_is_bash() { "bash" } else { "sh" };
    #[cfg(windows)]
    let shell = "cmd.exe";
    serde_json::json!({
        "version": env!("CARGO_PKG_VERSION"),
        "model": primary.map(model::Model::diagnostic_name),
        "api": api,
        "protocol": api,
        "runtime": env!("CARGO_PKG_NAME"),
        "executor": env!("CARGO_PKG_NAME"),
        "shell": shell,
        "mode": label(mode),
        "sandbox": sandbox.label(),
        "sandbox_backend": sandbox_backend,
        "sandbox_assurance": sandbox_assurance,
        "permissions": {
            "read": policy.read.label(), "write": policy.write.label(),
            "shell": mutable(policy.shell), "web": mutable(policy.web), "mcp": mutable(policy.mcp),
        },
        "quality": options.quality,
        "verify": options.verify,
        "vision_model": vision_model.map(model::Model::diagnostic_name),
        "vision_api": vision_model.map(|m| m.api.label()),
        "review_model": options.review.as_ref().map(model::Model::diagnostic_name),
        "review_api": options.review.as_ref().map(|m| m.api.label()),
        "vision": status.label(),
        "vision_tested": status.tested(),
        "vision_verified": status == vision::Status::Verified,
    })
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
    if args.runtime_info {
        return runtime_info(&args).map_err(|_| "无法读取运行配置，请检查模型、工作目录和权限设置".into());
    }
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
        if args.output_format != Output::Text {
            println!("{}", models_json(&choices, args.output_format));
        } else if choices.is_empty() {
            println!("(no configured profiles or cached models; run /connect to add a provider)");
        } else {
            for row in choices {
                println!("{}\t({})\t{}", row.display, row.key, row.detail);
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
            println!("{}", render::banner(56, false, true, false, &directory(None).display().to_string(), "Lyon", ""));
            return Ok(());
        }
        model = terminal::preview(mode, None, color)?;
        if let (Some(selected), Some(api)) = (&mut model, args.api) {
            selected.set_api(api.into());
        }
        if model.is_none() {
            return Ok(());
        }
    }
    if let Some(model) = &model
        && let Some(profile) = &model.profile
    {
        profiles::set_env_profile(Some(profile), &std::env::current_dir()?);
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
    let agent = selected_agent(&args.agent)?;
    let mut schedule = scheduler::Policy::load().unwrap_or_else(|error| {
        eprintln!("Lyon: scheduler configuration unavailable: {error}; delegation disabled");
        scheduler::Policy { tasks: 0, ..scheduler::Policy::fixed(1) }
    });
    if let Some(n) = args.jobs {
        schedule.mode = "manual";
        schedule.ceiling = n.into();
    }
    let jobs = schedule.start();
    let root = std::env::current_dir()?.canonicalize()?;
    let permissions = permissions::load(&root, &permission_cli)?;
    let execution = if permissions.mode == permissions::Mode::Plan {
        Execution::Plan
    } else {
        args.execution
    };
    let settings = Settings {
        api_override: args.api.map(Into::into),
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
        schedule,
        compact_bytes: args.compact_bytes,
        agents: args.agents.map(usize::from).unwrap_or(if live { schedule.tasks } else { 0 }),
        files,
        model,
        agent,
        hooks,
    };
    VERIFICATION.set(Verification::resolve(
        args.vision_model.as_deref(), args.review_model.as_deref(), args.quality, args.verify, false,
    )?).map_err(|_| "验证选项已初始化")?;
    let engine = settings.engine(&store)?;
    let mut chat = Chat {
        settings,
        engine,
        store,
        id,
        runtime: runtime.handle().clone(),
    };
    if let Some(limit) = args.max_tool_calls {
        chat.engine = chat.engine.with_max_tool_calls(limit.into());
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
        // Name the session before any work starts, so an interrupted run can be resumed.
        if prompt.trim().is_empty() {
            return Err(crate::t!("输入不能为空").into());
        }
        if chat.id.is_none() {
            chat.id = Some(runtime.block_on(
                chat.store
                    .create(&prompt.chars().take(60).collect::<String>()),
            )?);
        }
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
            args.api,
            args.effort,
        )?;
        return runtime
            .block_on(ask_with_fallback(
                &chat,
                prompt,
                Some(args.output_format),
                fallbacks,
                args.max_tool_calls.map(usize::from),
                args.strict_verify,
            ))
            .map(drop);
    }
    terminal::run_live(mode, color, chat)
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

/// The models a `-p` turn falls back to, in order: the `--fallback-model` list when
/// given, else the `fallback` list of the main model's profile. Each takes the same
/// `--api` and `--effort` the main model took, so a bad name stops the run before any
/// request; `base_url` is the main model's own address when it came without a profile.
fn fallback_models(
    list: Option<&str>,
    primary: &model::Model,
    base_url: Option<&str>,
    api: Option<ApiMode>,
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
                    let base = base_url.ok_or(crate::t!("请同时配置 LYON_RUST_BASE_URL 和 LYON_RUST_MODEL"))?;
                    let mut model = model::Model::new(base, primary.key.clone(), spec)?;
                    model.set_api(primary.api);
                    Ok(model)
                })
            })
            .collect::<Result<Vec<_>>>()?,
        None => match primary.profile.as_deref() {
            Some(profile) => profiles::fallbacks(profile)?,
            None => Vec::new(),
        },
    };
    Ok(resolved
        .into_iter()
        .map(|mut model| {
            if let Some(api) = api {
                model.set_api(api.into());
            }
            model.effort = startup_effort(effort, &model);
            model
        })
        .collect())
}

fn fallback_vision<'a>(
    primary: &model::Model,
    fallbacks: &'a [model::Model],
    options: Option<&Verification>,
    cached: impl Fn(&model::Model) -> vision::Status,
) -> Option<&'a model::Model> {
    if fallbacks.is_empty()
        || options.is_some_and(|options| options.vision.is_some())
        || cached(primary) != vision::Status::Mismatch
    {
        return None;
    }
    fallbacks.iter().find(|candidate| {
        candidate.profile == primary.profile
            && candidate.same_endpoint(primary)
            && candidate.name != primary.name
            && cached(candidate) == vision::Status::Verified
    })
}

/// The session on another model, the way `/models` switches it: the model's own effort
/// comes along, and the `-p` job stays cancellable and under `--max-tool-calls`.
fn switched(chat: &Chat, model: model::Model, max_tool_calls: Option<usize>) -> Result<Chat> {
    let mut settings = chat.settings.clone();
    settings.effort = model.effort;
    settings.model = model.clone();
    let mut engine = settings.engine_for(model, &chat.store)?;
    engine.max_read_calls = chat.engine.max_read_calls;
    let engine = match max_tool_calls {
        Some(limit) => engine.with_max_tool_calls(limit),
        None => engine,
    };
    Ok(Chat {
        settings,
        engine: engine.cancellable_job(),
        ..chat.clone()
    })
}

/// Whether the session already holds the user's request; a `-f` file appends lines to it.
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
    messages.iter().any(|message| {
        message["role"] == "user"
            && match &message["content"] {
                serde_json::Value::String(text) => matches(text),
                serde_json::Value::Array(parts) => parts
                    .iter()
                    .any(|part| part["text"].as_str().is_some_and(matches)),
                _ => false,
            }
    })
}

/// The prompt for the model taking over: the failed turn already stored the user's
/// request in the session, so the next model is asked to finish it rather than sent a
/// second copy.
async fn continued(chat: &Chat, prompt: &str) -> String {
    let stored = match &chat.id {
        Some(id) => chat.store.load(id).await.is_ok_and(|messages| asks(&messages, prompt)),
        None => false,
    };
    if stored {
        crate::t!("继续完成上一条任务").to_owned()
    } else {
        prompt.to_owned()
    }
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
) -> Result<(String, String)> {
    let mut terminate = crate::platform::terminate()?;
    let mut chat = chat.clone();
    let mut fallbacks = fallbacks;
    let mut prompt = prompt;
    let mut tools = ToolCounts::default();
    // The fallbacks continue this session, so it is opened here rather than inside `ask`.
    if !fallbacks.is_empty() && chat.id.is_none() && !prompt.trim().is_empty() {
        let title = prompt.chars().take(60).collect::<String>();
        chat.id = Some(chat.store.create(&title).await?);
    }
    loop {
        // A switch builds a fresh engine. Only the remaining chain can supply its image reviewer.
        let options = VERIFICATION.get();
        if let Some(vision) = fallback_vision(&chat.engine.model(), &fallbacks, options, vision::cached) {
            let review = options.and_then(|options| options.review.clone());
            chat.engine = chat.engine.with_review_models(Some(vision.clone()), review);
        }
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
        let reason = model::switchable(&error.to_string()).filter(|_| !fallbacks.is_empty());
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
        prompt = continued(&chat, &prompt).await;
        chat = switched(&chat, next, max_tool_calls)?;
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
    verdict: &'static str,
    succeeded: usize,
    failed: usize,
    blocked: usize,
    unknown: usize,
}

impl ToolCounts {
    fn record(&mut self, event: &progress::Event) {
        use progress::ToolStatus;
        if let progress::Event::ToolEnd { call_id: Some(_), status, .. } = event {
            match status {
                ToolStatus::Succeeded => self.succeeded += 1,
                ToolStatus::Failed => self.failed += 1,
                ToolStatus::Blocked => self.blocked += 1,
                ToolStatus::Unknown => self.unknown += 1,
            }
        }
    }

    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "succeeded": self.succeeded, "failed": self.failed,
            "blocked": self.blocked, "unknown": self.unknown,
        })
    }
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
    let answer = chat.engine.answer_with_verdict(&id, &prompt, tx);
    // False while no request of this turn has answered: a refusal then is a startup
    // failure, the one case `-p` answers with alternatives.
    let mut progressed = false;
    let (answer, output) = tokio::join!(answer, async {
        while let Some(event) = rx.recv().await {
            tools.record(&event);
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
            let alternatives = startup
                .then(|| {
                    profiles::fresh_probe_ok(chat.settings.model.profile.as_deref().unwrap_or(""))
                })
                .unwrap_or_default();
            let hint = startup.then(|| startup_hint(&alternatives));
            log::error(
                "turn_failed",
                serde_json::json!({"session": id, "model": model_name, "elapsed_ms": elapsed_ms, "error": msg}),
            );
            let handed_over = can_switch && model::switchable(&msg).is_some();
            if !handed_over && matches!(format, Some(Output::Json | Output::StreamJson)) {
                let mut payload = serde_json::json!({
                    "type": "error",
                    "session": id,
                    "ok": false,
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
        writeln!(io::stdout())?;
    }
    if matches!(format, Some(Output::Json | Output::StreamJson)) {
        writeln!(
            io::stdout(),
            "{}",
            serde_json::json!({
                "type": "result",
                "session": id,
                "ok": stop_reason.is_none(),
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
        return Err(format!("[lyon] {reason}: 本轮预算受限，任务未完成。可用 lyon -s {id} -p \"继续\" 续跑。").into());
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
    fn tool_counts_accumulate_real_ends_only() {
        use progress::{Event, ToolStatus};
        use serde_json::json;
        let mut counts = ToolCounts::default();
        assert_eq!(counts.to_json(), json!({"succeeded":0,"failed":0,"blocked":0,"unknown":0}));
        let end = |id: Option<&str>, status| Event::ToolEnd {
            call_id: id.map(str::to_owned),
            name: if id.is_some() { "shell" } else { "subagent" }.into(),
            status,
            ok: status == ToolStatus::Succeeded,
            summary: String::new(),
            elapsed: std::time::Duration::ZERO,
            preview: vec![],
        };
        counts.record(&end(None, ToolStatus::Succeeded));
        counts.record(&end(Some("a"), ToolStatus::Failed));
        counts.record(&Event::Retry { attempt: 1, max: 2, reason: "retry".into() });
        counts.record(&end(Some("b"), ToolStatus::Blocked));
        counts.record(&end(Some("c"), ToolStatus::Unknown));
        counts.record(&end(Some("d"), ToolStatus::Succeeded));
        assert_eq!(counts.to_json(), json!({"succeeded":1,"failed":1,"blocked":1,"unknown":1}));
    }

    #[test]
    fn invalid_options_and_cli_credentials_are_rejected() {
        for args in [
            &["--effort", "extreme"][..],
            &["--mode", "unsafe"],
            &["--agents", "2049"],
            &["--output-format", "stream-json"],
            &["--output-format", "xml", "-p", "test"],
            &["--fallback-model", "a,b"],
            &["--fallback-model", "a,b", "--batch", "tasks"],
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
    fn list_models_takes_the_output_format_and_the_fallback_flag_a_prompt() {
        for format in ["json", "stream-json"] {
            let args =
                Args::try_parse_from(["Lyon", "--list-models", "--output-format", format])
                    .unwrap();
            assert!(args.output_format != Output::Text, "{format}");
        }
        let args = Args::try_parse_from(["Lyon", "-p", "hi", "--fallback-model", "a, b"]).unwrap();
        assert_eq!(args.fallback_model.as_deref(), Some("a, b"));
        let choices = [
            profiles::ModelChoice { key: "openai/gpt-4o".into(), profile: "openai".into(), model: "gpt-4o".into(), display: "gpt-4o".into(), detail: "api.openai.com".into(), ..Default::default() },
            profiles::ModelChoice { key: "local".into(), profile: "local".into(), model: "vendor/id".into(), display: "local".into(), detail: "Ollama 本地 · [默认]".into(), ..Default::default() },
        ];
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&models_json(&choices, Output::Json))
                .unwrap(),
            serde_json::json!([
                {"api":"chat","current":false,"default":false,"base_url":"","model": "gpt-4o", "display": "gpt-4o", "profile": "openai", "key": "openai/gpt-4o", "detail": "api.openai.com"},
                {"api":"chat","current":false,"default":false,"base_url":"","model": "vendor/id", "display": "local", "profile": "local", "key": "local", "detail": "Ollama 本地 · [默认]"},
            ])
        );
        let lines = models_json(&choices, Output::StreamJson)
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            lines.iter().map(|entry| entry["key"].as_str().unwrap()).collect::<Vec<_>>(),
            ["openai/gpt-4o", "local"]
        );
        assert_eq!(models_json(&choices, Output::Text), "");
    }

    /// Serves one connection per reply, in order, and returns every request it read.
    fn serve(
        replies: Vec<(&'static str, Vec<u8>)>,
    ) -> (
        String,
        std::sync::mpsc::Receiver<String>,
        std::thread::JoinHandle<()>,
    ) {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            for (status, body) in replies {
                let Ok((mut socket, _)) = listener.accept() else {
                    return;
                };
                socket
                    .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                    .unwrap();
                let mut request = Vec::new();
                let mut byte = [0u8];
                while !request.ends_with(b"\r\n\r\n") {
                    if socket.read_exact(&mut byte).is_err() {
                        return;
                    }
                    request.push(byte[0]);
                }
                let length: usize = String::from_utf8_lossy(&request)
                    .lines()
                    .find_map(|line| {
                        let (key, value) = line.split_once(':')?;
                        key.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse().unwrap())
                    })
                    .unwrap_or(0);
                let mut data = vec![0; length];
                if socket.read_exact(&mut data).is_err() {
                    return;
                }
                request.extend_from_slice(&data);
                let _ = tx.send(String::from_utf8(request).unwrap());
                let _ = write!(
                    socket,
                    "HTTP/1.1 {status}\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(&body);
            }
        });
        (base, rx, handle)
    }

    fn recovered() -> Vec<u8> {
        let delta = serde_json::json!({"choices":[{"index":0,"delta":{"content":"recovered"},"finish_reason":"stop"}]});
        format!("data: {delta}\r\n\r\ndata: [DONE]\n\n").into_bytes()
    }

    fn print_chat(base: &str, tag: &str) -> Result<(tokio::runtime::Runtime, Chat, std::path::PathBuf)> {
        let root = std::env::temp_dir().join(format!("lyon-fallback-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&root)?;
        let (rt, chat) = commands::fixture_chat(&root, &root.join("sessions.db"), base)?;
        let chat = Chat {
            engine: chat.engine.cancellable_job(),
            ..chat
        };
        Ok((rt, chat, root))
    }

    #[test]
    fn print_vision_uses_only_verified_models_on_the_current_service_in_order() -> Result<()> {
        use vision::Status;
        let base = "https://example.org/v1";
        let mut primary = model::Model::new(base, None, "main")?;
        primary.profile = Some("local".into());
        let named = |name: &str| {
            let mut model = primary.clone();
            model.name = name.into();
            model
        };
        let mut other_profile = named("other-profile");
        other_profile.profile = Some("remote".into());
        let mut other_path = model::Model::new("https://example.org/v2", None, "other-path")?;
        other_path.profile = primary.profile.clone();
        let mut responses = named("responses");
        responses.set_api(model::Api::Responses);
        let chain = [
            other_profile, other_path, responses, named("unknown"), named("backup"),
            named("first"), named("second"),
        ];
        let cached = |model: &model::Model| match model.name.as_str() {
            "main" | "backup" => Status::Mismatch,
            "unknown" => Status::Unknown,
            _ => Status::Verified,
        };
        let selected = fallback_vision(&primary, &chain, None, cached).unwrap();
        assert_eq!(selected.name, "first");
        assert!(fallback_vision(&chain[0], &chain[1..], None, cached).is_none());
        let selected = fallback_vision(&chain[4], &chain[5..], None, cached).unwrap();
        assert_eq!(selected.name, "first");
        Ok(())
    }

    #[test]
    fn print_vision_requires_a_mismatch_and_never_overrides_explicit_vision() -> Result<()> {
        use vision::Status;
        let primary = model::Model::new("https://example.org/v1", None, "main")?;
        let chain = fallback_models(Some("backup"), &primary, Some("https://example.org/v1"), None, None)?;
        for status in [Status::Unknown, Status::Verified, Status::Timeout, Status::Error] {
            assert!(fallback_vision(&primary, &chain, None, |model| {
                if model.name == "main" { status } else { Status::Verified }
            }).is_none());
        }
        let mut options = Verification {
            vision: None,
            review: Some(primary.clone()),
            quality: String::new(),
            verify: String::new(),
        };
        let cached = |model: &model::Model| {
            if model.name == "main" { Status::Mismatch } else { Status::Verified }
        };
        let selected = fallback_vision(&primary, &chain, Some(&options), cached).unwrap();
        assert_eq!(selected.name, "backup");
        options.vision = Some(primary.clone());
        assert!(fallback_vision(&primary, &chain, Some(&options), |_| panic!("unexpected cache read")).is_none());
        Ok(())
    }

    #[test]
    fn fallback_matches_only_the_stored_prompt_and_attachment_markers() {
        use serde_json::json;
        let user = |content: serde_json::Value| json!({"role":"user", "content":content});
        for text in ["fix it", "fix\nmore", "fix\n\n[image: x]\nmore", "fix\n\n[other: x]"] {
            assert!(!asks(&[user(json!(text))], "fix"));
        }
        assert!(!asks(&[json!({"role":"assistant","content":"fix"})], "fix"));
        assert!(asks(&[user(json!("fix"))], "fix"));
        let stored = "<lyon-notes>\nold\n</lyon-notes>\n\nfix\n\n[image: x]\n[attached: y]\n";
        assert!(asks(&[user(json!([{"type":"text","text":stored}]))], "fix"));
    }

    #[test]
    fn print_turn_moves_to_the_fallback_model_on_a_quota_error() -> Result<()> {
        let (base, requests, handle) = serve(vec![
            (
                "503 Service Unavailable",
                br#"{"error":{"message":"The quota pool for this model is used up","code":"quota_pool_exhausted"}}"#.to_vec(),
            ),
            ("200 OK", recovered()),
        ]);
        let (rt, chat, root) = print_chat(&base, "quota")?;
        let fallback = model::Model::new(&base, None, "backup")?;
        let (id, text) = rt.block_on(ask_with_fallback(
            &chat,
            "summarize the repo".into(),
            None,
            vec![fallback],
            None,
            false,
        ))?;
        assert_eq!(text, "recovered");
        let first = requests.recv().unwrap();
        let second = requests.recv().unwrap();
        assert!(first.contains(r#""model":"fixture""#), "{first}");
        assert!(
            second.contains(r#""model":"backup""#) && second.contains("继续完成上一条任务"),
            "the fallback is asked to finish the stored request: {second}"
        );
        assert!(requests.try_recv().is_err(), "no third request");
        let messages = rt.block_on(chat.store.load(&id))?;
        assert!(asks(&messages, "summarize the repo"));
        assert!(!asks(&messages, "nothing here"));
        drop((chat, rt));
        std::fs::remove_dir_all(&root)?;
        handle.join().unwrap();
        Ok(())
    }

    #[test]
    fn print_turn_keeps_a_request_error_for_the_main_model() -> Result<()> {
        let (base, requests, handle) = serve(vec![(
            "400 Bad Request",
            br#"{"error":{"message":"Invalid schema for function 'lookup': insufficient parameters","code":"invalid_request_error"}}"#.to_vec(),
        )]);
        let (rt, chat, root) = print_chat(&base, "schema")?;
        let fallback = model::Model::new(&base, None, "backup")?;
        let error = rt
            .block_on(ask_with_fallback(
                &chat,
                "summarize the repo".into(),
                None,
                vec![fallback],
                None,
                false,
            ))
            .err()
            .unwrap()
            .to_string();
        assert!(
            error.starts_with("model HTTP 400: Invalid schema for function 'lookup'"),
            "{error}"
        );
        assert!(requests.recv().unwrap().contains(r#""model":"fixture""#));
        assert!(requests.try_recv().is_err(), "no fallback request for a 400");
        drop((chat, rt));
        std::fs::remove_dir_all(&root)?;
        handle.join().unwrap();
        Ok(())
    }

    #[test]
    fn yolo_is_visible_and_keeps_plan_read_only() {
        let help = Args::try_parse_from(["Lyon", "--help"]).err().unwrap().to_string();
        assert!(help.contains("--yolo") && help.contains("仅本进程") && help.contains("不关闭沙箱"));
        let parse = |flag| Args::try_parse_from(["Lyon", flag, "--mode", "plan"]).unwrap();
        let overlay = permission_cli(&parse("--yolo"));
        assert_eq!(overlay, permission_cli(&parse("--dangerously-skip-permissions")));
        assert_eq!(overlay.sandbox, None);
        let policy = permissions::Permissions::default().apply(&overlay);
        assert_eq!(policy.mode, permissions::Mode::Plan);
        assert_eq!(policy.effective_sandbox(), sandbox::SandboxPolicy::ReadOnly);
        let opts = Verification::resolve(None, None, "standard".into(), "auto".into(), true).unwrap();
        let info = runtime_json(None, &opts, policy, Execution::Plan, vision::Status::Unknown);
        assert_eq!(info["permissions"]["read"], "allow");
        for tool in ["shell", "write", "web", "mcp"] {
            assert_eq!(info["permissions"][tool], "deny");
        }
    }

    #[test]
    fn runtime_info_reports_configuration_not_secrets_or_assumed_vision() -> Result<()> {
        let args = Args::try_parse_from(["Lyon", "--runtime-info", "--output-format", "json"])?;
        assert!(args.runtime_info && args.output_format == Output::Json);
        assert_eq!((&*args.quality, &*args.verify), ("standard", "auto"));
        let options = Verification::resolve(None, None, args.quality, args.verify, true)?;
        let model = model::Model::without_proxy("https://example.org/private", Some("fixture-value".into()), "vision-pro")?;
        let info = runtime_json(Some(&model), &options, permissions::Permissions::default(), Execution::Auto, vision::Status::Unknown);
        assert_eq!(info["model"], "vision-pro");
        assert_eq!(info["runtime"], "lyon-rust");
        assert_eq!(info["executor"], env!("CARGO_PKG_NAME"));
        assert_eq!(info["api"], "chat");
        assert_eq!(info["protocol"], info["api"]);
        assert_eq!(info["vision_verified"], false);
        assert_eq!(info["vision_tested"], false);
        assert!(!info.to_string().contains("example.org"));
        assert!(!info.to_string().contains("fixture-value"));
        Ok(())
    }

    #[test]
    fn runtime_info_distinguishes_read_only_shell_from_plan() -> Result<()> {
        let options = Verification::resolve(None, None, "standard".into(), "auto".into(), true)?;
        let policy = permissions::Permissions {
            write: permissions::Level::Allow,
            shell: permissions::Level::Allow,
            ..permissions::Permissions::default()
        };
        let report = |policy, execution| {
            runtime_json(None, &options, policy, execution, vision::Status::Unknown)
        };
        let info = report(policy, Execution::Auto);
        assert_eq!(info.get("protocol"), Some(&serde_json::Value::Null));
        assert_eq!(info["permissions"]["write"], "allow");

        let read_only = permissions::Permissions {
            sandbox: sandbox::SandboxPolicy::ReadOnly,
            ..policy
        };
        let info = report(read_only, Execution::Auto);
        assert_eq!(info["sandbox"], "read-only");
        assert_eq!(info["permissions"]["write"], "deny");
        assert_eq!(info["permissions"]["shell"], "allow");

        let off = permissions::Permissions { sandbox: sandbox::SandboxPolicy::Off, ..policy };
        let info = report(off, Execution::Auto);
        assert_eq!(info["sandbox"], "off");
        assert_eq!(info["sandbox_backend"], "off");
        assert_eq!(info["sandbox_assurance"], "DISABLED");

        let info = report(off, Execution::Plan);
        assert_eq!(info["sandbox"], "read-only");
        let backend = sandbox::SandboxPolicy::ReadOnly.backend();
        assert_eq!(info["sandbox_backend"], backend);
        assert_eq!(info["sandbox_assurance"], if backend == "unavailable" { "UNAVAILABLE" } else { "PARTIAL" });
        assert_eq!(info["permissions"]["write"], "deny");
        assert_eq!(info["permissions"]["shell"], "deny");
        Ok(())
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
            api_override: None,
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
            schedule: scheduler::Policy::fixed(1),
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
        assert!(args.list_models && args.probe && !args.vision);
        assert!(Args::try_parse_from(["Lyon", "--list-models", "--probe", "--vision"]).unwrap().vision);
        assert!(matches!(args.output_format, Output::Json));
        let args =
            Args::try_parse_from(["Lyon", "--list-models", "--output-format", "stream-json"]).unwrap();
        assert!(args.list_models && !args.probe);
        let args =
            Args::try_parse_from(["Lyon", "-p", "hi", "--fallback-model", "backup/gpt",
                "--quality", "thorough", "--verify", "visual", "--vision-model", "a/img", "--review-model", "b"]).unwrap();
        assert_eq!((&*args.quality, &*args.verify), ("thorough", "visual"));
        assert_eq!(args.vision_model.as_deref(), Some("a/img"));
        assert_eq!(args.review_model.as_deref(), Some("b"));
        assert_eq!(args.fallback_model.as_deref(), Some("backup/gpt"));
        for rejected in [
            &["--probe"][..],
            &["--list-models", "--vision"],
            &["--vision", "--probe"],
            &["--quality", "high"],
            &["--verify", "none"],
            &["--runtime-info", "-p", "hi"],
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
