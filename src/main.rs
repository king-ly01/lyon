// The codeintel / Phase 4 / Phase 5 modules are the only callers of a set of helpers.
// With those optional features compiled out the helpers remain reachable for feature-on
// builds but nothing calls them; dead-code checking stays on for every normal build.
#![cfg_attr(
    not(all(feature = "codeintel", feature = "memory", feature = "compiler", feature = "p5")),
    allow(dead_code)
)]

mod acp;
mod agents;
mod agent_routing;
mod scheduler;
mod broker;
mod browser;
mod cluster;
mod commands;
mod commands_catalog;
mod context;
#[cfg(feature = "codeintel")]
mod codeintel;
#[cfg(not(feature = "codeintel"))]
#[path = "codeintel_off.rs"]
mod codeintel;
#[cfg(all(feature = "compiler", feature = "memory"))]
mod p4_runtime;
#[cfg(not(all(feature = "compiler", feature = "memory")))]
#[path = "p4_runtime_off.rs"]
mod p4_runtime;
#[cfg(all(feature = "p5", feature = "memory"))]
mod p5_runtime;
#[cfg(not(all(feature = "p5", feature = "memory")))]
#[path = "p5_runtime_off.rs"]
mod p5_runtime;
mod desktop;
#[cfg(target_os = "linux")]
mod detached;
mod doctor;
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
mod voice;
mod voice_daemon;
mod workflow;

use clap::{Parser, ValueEnum};
use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Clone)]
pub struct Chat {
    preset: Option<commands::SessionPreset>,
    settings: Settings,
    pub engine: engine::Engine,
    pub store: store::Store,
    pub id: Option<String>,
    pub runtime: tokio::runtime::Handle,
    /// Per-turn identity shared by the submit side and the job that runs the prompt,
    /// so the prompt row and the job's first event are ordered rows of one task.
    pub(crate) envelope: std::sync::Arc<std::sync::Mutex<crate::progress::Envelope>>,
}

impl Chat {
    /// Opens the turn for a prompt about to be queued: the stamp names the task the
    /// prompt row is journaled under, and the job continues the same envelope.
    pub(crate) fn open_turn(&self, prompt: &str) -> crate::progress::Stamp {
        self.envelope.lock().unwrap_or_else(std::sync::PoisonError::into_inner).open_turn(prompt)
    }

    fn switch_session(&mut self, next: Option<String>) {
        self.switch_after_park(next, false);
    }

    fn switch_after_park(&mut self, next: Option<String>, parked: bool) {
        if self.id != next {
            self.engine.reset_context_tokens();
            self.preset = None;
            if let Some(previous) = &self.id {
                if parked {
                    self.engine.clear_session_access(previous);
                } else {
                    self.engine.clear_tasks(previous);
                }
            }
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
            self.id = next;
            self.start_wakeups();
        }
    }

    /// Starts the wakeup ticker of the session now current (AGY-GAP-07): leaving the
    /// previous session already stopped its own ticker through `clear_session_access`
    /// or `clear_tasks`.
    pub(crate) fn start_wakeups(&self) {
        if let Some(id) = &self.id {
            let _runtime = self.runtime.enter();
            let _ = self.engine.start_wakeup_loop(id);
        }
    }
}

#[derive(Clone, Copy, PartialEq, ValueEnum)]
enum Execution {
    Auto,
    AcceptEdits,
    Plan,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, ValueEnum)]
pub enum Effort {
    None,
    Minimal,
    Low,
    Medium,
    High,
    #[value(name = "xhigh")]
    XHigh,
    Max,
}

impl Effort {
    /// Flexible interactive/config parser accepting canonical names, common vendor
    /// aliases (`off`/`default`/`min`/`med`/`on`/`xhigh`/`max`), and any ASCII case.
    pub(crate) fn parse_flexible(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "none" | "off" | "default" | "false" | "0" => Some(Self::None),
            "minimal" | "min" => Some(Self::Minimal),
            "low" => Some(Self::Low),
            "medium" | "med" => Some(Self::Medium),
            "high" | "on" | "true" | "1" => Some(Self::High),
            "xhigh" | "extra-high" | "extra_high" => Some(Self::XHigh),
            "max" => Some(Self::Max),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, ValueEnum)]
enum Output {
    Text,
    Json,
    StreamJson,
}

/// The `--api` / `LYON_API` selector: the eight protocols, plus `auto`, which detects
/// from the endpoint and model and bypasses every lower selector.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum ApiMode {
    Chat,
    Responses,
    Anthropic,
    Gemini,
    Azure,
    AzureResponses,
    Ollama,
    Bedrock,
    Auto,
}

impl ApiMode {
    /// The protocol this selector pins; `None` for `auto`.
    fn api(self) -> Option<model::Api> {
        match self {
            Self::Chat => Some(model::Api::Chat),
            Self::Responses => Some(model::Api::Responses),
            Self::Anthropic => Some(model::Api::Anthropic),
            Self::Gemini => Some(model::Api::Gemini),
            Self::Azure => Some(model::Api::Azure),
            Self::AzureResponses => Some(model::Api::AzureResponses),
            Self::Ollama => Some(model::Api::Ollama),
            Self::Bedrock => Some(model::Api::Bedrock),
            Self::Auto => None,
        }
    }

    /// `LYON_API`: unset or blank means absent; anything else is one of the labels.
    fn from_env() -> Result<Option<Self>> {
        let Ok(raw) = std::env::var("LYON_API") else {
            return Ok(None);
        };
        let text = raw.trim().to_ascii_lowercase();
        if text.is_empty() {
            return Ok(None);
        }
        for mode in Self::value_variants() {
            if mode
                .to_possible_value()
                .is_some_and(|value| value.get_name() == text)
            {
                return Ok(Some(*mode));
            }
        }
        Err(API_LABELS_ENV.into())
    }
}

/// The fixed text an invalid protocol selector fails with; never the input.
const API_LABELS_ENV: &str = "--api and LYON_API must be chat, responses, anthropic, gemini, azure, azure-responses, ollama, bedrock or auto";

/// What the command line and the `LYON_*` environment pin for the main model. The
/// selectors apply to the startup selection, to every later switch and to
/// same-profile fallbacks; the review and vision models keep their own settings.
#[derive(Clone, Default)]
pub(crate) struct Overrides {
    api: Option<ApiMode>,
    api_version: Option<String>,
    aws_region: Option<String>,
    env_api: Option<ApiMode>,
    env_version: Option<String>,
    env_region: Option<String>,
}

impl Overrides {
    fn collect(args: &Args) -> Result<Self> {
        let present = |value: String| (!value.trim().is_empty()).then_some(value);
        Ok(Self {
            api: args.api,
            api_version: args.api_version.clone(),
            aws_region: args.aws_region.clone(),
            env_api: ApiMode::from_env()?,
            env_version: std::env::var("LYON_API_VERSION").ok().and_then(present),
            env_region: ["LYON_AWS_REGION", "AWS_REGION", "AWS_DEFAULT_REGION"]
                .iter()
                .find_map(|name| std::env::var(name).ok().and_then(present)),
        })
    }

    /// The native protocol the selectors pin, for direct mode without a profile.
    fn native(&self) -> Option<model::Api> {
        match self.api.or(self.env_api) {
            Some(mode) if !matches!(mode, ApiMode::Chat | ApiMode::Responses | ApiMode::Auto) => {
                mode.api()
            }
            _ => None,
        }
    }

    /// Applies the selectors to `model`: the protocol first (`--api` over `LYON_API`
    /// over a profile's own pin, `auto` re-detecting over anything unpinned), then the
    /// version and region the resulting protocol takes. Ambient values only apply to
    /// the protocols that use them; an explicit flag on any other protocol is refused.
    fn apply(&self, model: &mut model::Model, pinned: bool) -> Result<()> {
        let selected = match self.api {
            Some(mode) => Some(mode),
            None if pinned => None,
            None => self.env_api,
        };
        let api = match selected {
            Some(ApiMode::Auto) => model.auto_api(),
            Some(mode) => mode.api().expect("auto handled above"),
            None => model.api,
        };
        let mut options = model.options().clone();
        if let Some(version) = &self.api_version {
            options = options.override_version(api, Some(version.clone()))?;
        } else if matches!(api, model::Api::Azure | model::Api::AzureResponses)
            && let Some(version) = &self.env_version
        {
            options.api_version = Some(version.clone());
        }
        if let Some(region) = &self.aws_region {
            options = options.override_region(api, Some(region.clone()))?;
        } else if api == model::Api::Bedrock
            && options.region.is_none()
            && let Some(region) = &self.env_region
        {
            options.region = Some(region.clone());
        }
        options.validate()?;
        *model = model.reconfigure(api, options)?;
        Ok(())
    }
}

pub(crate) fn label<T: ValueEnum>(v: T) -> String {
    v.to_possible_value().unwrap().get_name().to_owned()
}

#[derive(Clone)]
struct Settings {
    overrides: Overrides,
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

    fn apply_child_env(&self) {
        let allow_tmp = self.execution != Execution::Plan
            && self.permissions.mode != permissions::Mode::Plan
            && self.permissions.effective_sandbox() != sandbox::SandboxPolicy::ReadOnly
            && self.permissions.write != permissions::Level::Deny;
        profiles::set_env_profile(self.model.profile.as_deref(), &self.root, allow_tmp);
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
        let mut engine = engine::Engine::new(model, store.clone(), self.tools.clone(), self.jobs)?
            .scheduled(self.schedule)
            .configured(self.compact_bytes, self.agents)
            .options(self)
            .with_files(self.files.clone())
            .with_hooks(self.hooks.clone());
        // A saved scheduler policy is binding even if it explicitly requests 512.
        engine.default_requests = self.schedule.requests == scheduler::Policy::default().requests
            && platform::config_root().and_then(|root| platform::open_config(&root.join("scheduler")))
                .is_ok_and(|file| file.is_none());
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
    let pinned = model.profile.as_deref().is_some_and(profiles::pins_api);
    chat.settings.overrides.apply(&mut model, pinned)?;
    let name = model.name.clone();
    // The effort belongs to the model: a profile brings its own, found when it was
    // resolved, so switching is also switching back to what that profile asks for.
    let mut next = chat.settings.clone();
    next.effort = model.effort;
    next.model = model;
    let mut engine = next.engine(&chat.store)?;
    engine.inherit_session(&chat.engine, chat.id.as_deref());
    chat.engine.stage_handoff(engine.model());
    next.apply_child_env();
    chat.settings = next;
    // The rebuilt engine continues the run's token count.
    chat.runtime.block_on(engine.inherit_usage(&chat.engine));
    chat.engine = engine;
    Ok(crate::t!("已选择 {}，下次发送时使用。", name))
}

// `exclusive` would also reject configuration supplied by the environment.
#[derive(clap::Args)]
#[command(
    name = "Lyon",
    version,
    about = "Lyon · Rust 终端与编程助手",
    group = clap::ArgGroup::new("single_prompt").args(["prompt", "prompt_stdin"]).conflicts_with_all(["mode"]),
    group = clap::ArgGroup::new("output_target").args(["prompt", "prompt_stdin", "list_models", "runtime_info", "doctor"]).multiple(true),
    group = clap::ArgGroup::new("standalone")
        .args(["list", "import", "batch", "runtime_info", "doctor", "list_models"])
        .conflicts_with_all(["prompt", "prompt_stdin", "latest", "file", "mode"])
)]
#[cfg_attr(
    target_os = "linux",
    command(
        group = clap::ArgGroup::new("detached")
            .args(["detach", "detached_turn"])
            .conflicts_with_all(["list", "import", "batch", "runtime_info", "doctor", "list_models", "mode"]),
        group = clap::ArgGroup::new("run_control")
            .args(["list_runs", "cancel_run", "follow_run"])
            .conflicts_with_all([
                "detach", "detached_turn", "prompt", "prompt_stdin", "session", "latest", "list", "import", "batch",
                "runtime_info", "doctor", "list_models", "file", "output_format", "mode"
            ])
    )
)]
struct Args {
    // Legacy flag: all copy modes now use the same layout.
    #[arg(long, hide = true, value_parser = ["classic", "clean", "on", "off"])]
    copy_mode: Option<String>,
    /// 安装脚本专用：用内置解压器解开离线语音包
    #[arg(long, hide = true, value_name = "ARCHIVE", requires = "extract_voice_into")]
    extract_voice_archive: Option<PathBuf>,
    /// --extract-voice-archive 的空目标目录
    #[arg(long, hide = true, value_name = "DIR")]
    extract_voice_into: Option<PathBuf>,
    /// Linux：作为首个参数，脱离终端运行单轮请求，返回运行编号
    #[cfg(target_os = "linux")]
    #[arg(long, requires = "single_prompt", conflicts_with = "output_format")]
    detach: bool,
    #[cfg(target_os = "linux")]
    #[arg(long, hide = true, requires = "single_prompt")]
    detached_turn: bool,
    /// Linux：列出独立运行的状态和启动时间
    #[cfg(target_os = "linux")]
    #[arg(long)]
    list_runs: bool,
    /// Linux：取消指定的独立运行
    #[cfg(target_os = "linux")]
    #[arg(long, value_name = "ID")]
    cancel_run: Option<String>,
    /// Linux：回放并跟随独立运行的 JSONL 事件
    #[cfg(target_os = "linux")]
    #[arg(long, value_name = "ID")]
    follow_run: Option<String>,
    #[command(subcommand)]
    cluster: Option<cluster::Cluster>,
    /// 使用 profiles.json 中的模型名称
    #[arg(long)]
    profile: Option<String>,
    /// 只读导入旧版快照，-s 可指定会话
    #[arg(long, conflicts_with_all = ["db", "replay_limit"])]
    import: Option<PathBuf>,
    /// 自动压缩阈值（默认模型上下文的 70%；可指定更小的字节上限，0 关闭）
    #[arg(long)]
    compact_bytes: Option<usize>,
    /// 允许模型并发委派的子任务数，0 关闭
    #[arg(long,value_parser=clap::value_parser!(u16).range(0..=2048))]
    agents: Option<u16>,
    /// 默认 inline（原生滚动条/滚轮翻页/Ctrl+滚轮缩放）；传 alternate 进入备用全屏
    #[arg(value_enum)]
    mode: Option<terminal::Mode>,
    /// 指定 Lyon SQLite 数据库副本
    #[arg(long, env = "LYON_RUST_DB")]
    db: Option<PathBuf>,
    /// 启动无头 ACP / JSON-RPC 2.0 stdio 服务网关
    #[arg(long)]
    acp: bool,
    /// 列出当前目录的主会话
    #[arg(long, conflicts_with_all = ["session", "latest"])]
    list: bool,
    /// 按完整 ID 查看会话
    #[arg(short, long, visible_short_alias = 'r', visible_alias = "resume", conflicts_with_all = ["latest", "list", "batch", "runtime_info", "doctor", "list_models"])]
    session: Option<String>,
    /// 查看当前目录最近的主会话
    #[arg(short = 'c', long = "continue", conflicts_with = "session")]
    latest: bool,
    /// 只回放最近 N 条消息
    #[arg(long, value_parser = clap::value_parser!(i64).range(1..))]
    replay_limit: Option<i64>,
    /// 单轮流式对话
    #[arg(short, long, conflicts_with_all = ["db", "replay_limit"])]
    prompt: Option<String>,
    /// 从标准输入读取单轮 UTF-8 消息（最多 4 MiB），避免把聊天内容放进命令行
    #[arg(long, conflicts_with_all = ["db", "replay_limit"])]
    prompt_stdin: bool,
    /// 随首条消息附加文本或图片（png/jpg/jpeg/webp）文件，可重复，最多 4 个；必须是工作目录内的相对路径
    #[arg(short = 'f', long = "file", value_name = "PATH")]
    file: Vec<PathBuf>,
    /// 每行一个独立任务，输出 JSON Lines
    #[arg(long, conflicts_with_all = ["db", "replay_limit", "session"])]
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
    #[arg(long, requires = "single_prompt", conflicts_with = "list_models")]
    strict_verify: bool,
    /// API 协议：chat、responses、anthropic、gemini、azure、azure-responses、ollama、bedrock，或 auto 按端点与模型检测；覆盖配置文件与 LYON_API
    #[arg(long, value_enum)]
    api: Option<ApiMode>,
    /// Azure API 版本（YYYY-MM-DD，可带 -preview），仅限 azure / azure-responses；覆盖 LYON_API_VERSION 与配置文件
    #[arg(long)]
    api_version: Option<String>,
    /// AWS 区域（如 us-east-1），仅限 bedrock；覆盖配置文件与 AWS_REGION
    #[arg(long)]
    aws_region: Option<String>,
    /// 独立会话库路径，不能使用旧版数据库
    #[arg(long, env = "LYON_RUST_STORE")]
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
    /// 单轮工具调用硬上限（1–2000，显式设置即固定）。默认主控最多 5000 次，连续重复会提前停止；预算拦截不扣执行次数。
    #[arg(long, value_parser = clap::value_parser!(u16).range(1..=2000))]
    max_tool_calls: Option<u16>,
    /// 单轮费用硬上限（正整数费用单位）；未指定不限制
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    max_cost_units: Option<u64>,
    /// 每千输入 token 的费用单位（需配合 --max-cost-units）
    #[arg(long, allow_hyphen_values = true)]
    cost_in_per_ktok: Option<i64>,
    /// 每千输出 token 的费用单位（需配合 --max-cost-units）
    #[arg(long, allow_hyphen_values = true)]
    cost_out_per_ktok: Option<i64>,
    /// 单轮截止时间，例如 30s、2m、500ms；未指定不限制
    #[arg(long, value_parser = parse_timeout_value)]
    turn_timeout: Option<std::time::Duration>,
    /// 生成优先：限制每轮只读探索次数，0 表示直接写入（仍需授权）
    #[arg(long, requires = "single_prompt")]
    max_read_calls: Option<usize>,
    /// 离线显示版本、模型、协议、执行器、权限和视觉实测状态，不发送请求
    #[arg(long)]
    runtime_info: bool,
    /// 离线检查工作区、沙箱、权限、审计存储、模型与桌面环境；有 FAIL 时在完整输出报告后以退出码 1 结束
    #[arg(long)]
    doctor: bool,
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
    #[arg(long, value_name = "MODEL[,MODEL…]", requires = "single_prompt", conflicts_with = "batch")]
    fallback_model: Option<String>,
    /// 切换工作目录后再启动（与 Codex/Lyonex 的 -C 一致）
    #[arg(short = 'C', long = "cd")]
    workdir: Option<PathBuf>,
    /// 单轮回答、--list-models 或 --runtime-info 的输出格式
    #[arg(long, value_enum, default_value = "text", requires = "output_target")]
    output_format: Output,
}

impl clap::CommandFactory for Args {
    fn command() -> clap::Command {
        <Self as clap::Args>::augment_args(clap::Command::new("Lyon"))
    }

    fn command_for_update() -> clap::Command {
        <Self as clap::Args>::augment_args_for_update(clap::Command::new("Lyon"))
    }
}

impl clap::Parser for Args {
    fn parse() -> Self {
        Self::try_parse().unwrap_or_else(|error| error.exit())
    }

    fn try_parse() -> std::result::Result<Self, clap::Error> {
        Self::try_parse_from(std::env::args_os())
    }

    fn parse_from<I, T>(itr: I) -> Self
    where
        I: IntoIterator<Item = T>,
        T: Into<std::ffi::OsString> + Clone,
    {
        Self::try_parse_from(itr).unwrap_or_else(|error| error.exit())
    }

    fn try_parse_from<I, T>(itr: I) -> std::result::Result<Self, clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<std::ffi::OsString> + Clone,
    {
        use clap::error::ErrorKind::ArgumentConflict;
        let mut command = <Self as clap::CommandFactory>::command();
        let mut matches = command
            .try_get_matches_from_mut(itr)
            .map_err(|error| fixed_selector_error(error, &mut command))?;
        #[cfg(target_os = "linux")]
        let run_control = matches.contains_id("run_control");
        #[cfg(not(target_os = "linux"))]
        let run_control = false;
        // Run management never opens either store, even when both paths are exported.
        if !run_control && matches.contains_id("db") && matches.contains_id("store") {
            return Err(command.error(ArgumentConflict, "--store cannot be used with --db"));
        }
        // args_conflicts_with_subcommands would also reject options like -m MODEL worker.
        if let Some(name) = matches.subcommand_name()
            && (run_control || ["single_prompt", "standalone", "session", "latest", "mode"]
                .iter().any(|id| matches.value_source(id) == Some(clap::parser::ValueSource::CommandLine)))
            {
                return Err(command.error(ArgumentConflict, format!("the subcommand '{name}' cannot be combined with another action")));
            }
        <Self as clap::FromArgMatches>::from_arg_matches_mut(&mut matches)
            .map_err(|error| fixed_selector_error(error, &mut command))
            .map_err(|error| error.format(&mut command))
    }
}

/// clap's own invalid-value text quotes the input; a protocol selector fails with
/// fixed text instead.
fn fixed_selector_error(error: clap::Error, command: &mut clap::Command) -> clap::Error {
    use clap::error::ContextKind::InvalidArg;
    use clap::error::ContextValue::String;
    if error.kind() == clap::error::ErrorKind::InvalidValue
        && matches!(error.get(InvalidArg), Some(String(arg)) if arg == "--api")
    {
        return clap::Error::raw(clap::error::ErrorKind::InvalidValue, API_LABELS_ENV)
            .with_cmd(command);
    }
    error
}

fn selected_model(args: &Args) -> Result<Option<model::Model>> {
    let overrides = Overrides::collect(args)?;
    let mut selected = if let Some(profile) = &args.profile {
        let mut model = profiles::selection(args.runtime_info)?.selected(profile, args.model.as_deref())?;
        if let Some(base) = &args.base_url {
            model = model.override_base(base)?;
        }
        Some(model)
    } else {
        match (&args.base_url, &args.model) {
            (Some(base), Some(name)) => {
                let native = overrides.native();
                let key = direct_key(native, base, args.runtime_info);
                // Without a pinned native protocol, direct mode stays the legacy Chat
                // default whatever the model is called; `auto` detects below.
                let mut model = match native {
                    Some(api) => model::Model::configure(base, key, name, false, api)?,
                    None => model::Model::new(base, key, name)?,
                };
                // Without a profile the saved preference is the only thing above the default.
                model.apply_effort(profiles::preference());
                Some(model)
            }
            // A native protocol without an address or a profile of that name: the
            // preset root where one is defined.
            (None, Some(name)) if overrides.native().is_some() && !profiles::is_profile(name) => {
                let api = overrides.native().expect("checked above");
                let (base, key) = native_direct(api, &overrides, args.runtime_info)?;
                let mut model = model::Model::configure(&base, key, name, false, api)?;
                model.apply_effort(profiles::preference());
                Some(model)
            }
            (None, Some(name)) => Some(profiles::selection(args.runtime_info)?.spec(name)?),
            (None, None) => profiles::selection(args.runtime_info)?.startup()?,
            _ => return Err(crate::t!("请同时配置 LYON_RUST_BASE_URL 和 LYON_RUST_MODEL").into()),
        }
    };
    if let Some(model) = &mut selected {
        let pinned = model.profile.as_deref().is_some_and(profiles::pins_api);
        overrides.apply(model, pinned)?;
    }
    Ok(selected)
}

/// The key of a direct selection: the product variable, else the native preset's own
/// variable, and only when the address is that preset's own origin.
fn direct_key(api: Option<model::Api>, base: &str, runtime_info: bool) -> Option<String> {
    if runtime_info {
        return None;
    }
    let present = |key: String| (!key.is_empty()).then_some(key);
    if let Some(key) = std::env::var("LYON_RUST_API_KEY").ok().and_then(present) {
        return Some(key);
    }
    let host = |url: &str| {
        reqwest::Url::parse(url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_owned))
    };
    let preset = profiles::provider(api?)?;
    if host(preset.base_url).is_some() && host(preset.base_url) == host(base) {
        return preset
            .key_env
            .iter()
            .find_map(|name| std::env::var(name).ok().and_then(present));
    }
    None
}

/// The root of a native direct selection that named no address: the preset root, or
/// the regional runtime Bedrock derives from the region.
fn native_direct(
    api: model::Api,
    overrides: &Overrides,
    runtime_info: bool,
) -> Result<(String, Option<String>)> {
    if api == model::Api::Bedrock {
        let region = overrides
            .aws_region
            .as_deref()
            .or(overrides.env_region.as_deref())
            .ok_or("--aws-region (or AWS_REGION) is required for the bedrock protocol without --base-url")?;
        return Ok((model::wire::bedrock_root(region), None));
    }
    let preset = profiles::provider(api)
        .filter(|preset| !preset.base_url.is_empty())
        .ok_or("--base-url is required for the azure and azure-responses protocols")?;
    Ok((
        preset.base_url.to_owned(),
        direct_key(Some(api), preset.base_url, runtime_info),
    ))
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
    let selection = selected_model(args);
    let model_error = selection.is_err().then(|| "profile or endpoint invalid".to_owned());
    let mut primary = selection.unwrap_or_default();
    if let Some(name) = selected_agent(&args.agent)?.and_then(|agent| agent.model) {
        primary = Some(profiles::selection(true)?.named(&name)?);
    }
    let options = Verification::resolve(
        args.vision_model.as_deref(), args.review_model.as_deref(),
        args.quality.clone(), args.verify.clone(), true,
    )?;
    let vision_model = options.vision.as_ref().or(primary.as_ref());
    let status = vision_model.map(vision::cached).unwrap_or(vision::Status::Unknown);
    let mut info = runtime_json(primary.as_ref(), &options, permissions, args.execution, status, Origin { cli: overlay, session: None });
    let root = std::env::current_dir()?.canonicalize()?;
    let store_dir = match &args.store {
        Some(path) => root.join(path).parent().map(std::path::Path::to_owned),
        None => platform::data_root().ok(),
    };
    let checks = doctor::inspect(&doctor::Subject {
        root: &root, policy: displayed_policy(permissions, args.execution), execution: args.execution,
        preset: None, store_dir: store_dir.as_deref(), model: primary.as_ref(), model_error,
    });
    info["checks"] = serde_json::to_value(&checks)?;
    if args.output_format == Output::Text && args.doctor {
        println!("{}", doctor::text(&checks));
    } else if args.output_format == Output::Text {
        println!("{}", serde_json::to_string_pretty(&info)?);
    } else {
        println!("{info}");
    }
    // `--doctor` grades the report it has just printed in full: one failing check exits 1,
    // a warning does not. `--runtime-info` only reports, and exits 0 whatever it found.
    if args.doctor && doctor::failed(&checks) {
        std::process::exit(1);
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

/// What [`execution_report`] may take for granted about where a policy came from,
/// beyond what the files under the configuration root and in the workspace say.
#[derive(Clone, Copy, Default)]
pub(crate) struct Origin {
    /// What the command line set.
    pub cli: permissions::Change,
    /// A session that replaced the policy, naming its preset when one is active;
    /// `None` when only the files and the command line are in play.
    pub session: Option<&'static str>,
}

/// A field of [`permissions::Permissions`] a source is reported for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Field {
    Mode,
    Sandbox,
    Read,
    Write,
    Shell,
    Web,
    Mcp,
}

impl Field {
    const ALL: [Self; 7] = [Self::Mode, Self::Sandbox, Self::Read, Self::Write, Self::Shell, Self::Web, Self::Mcp];

    fn name(self) -> &'static str {
        ["mode", "sandbox", "read", "write", "shell", "web", "mcp"][self as usize]
    }
}

/// The layer that set each field of a displayed policy, by [`Field`]: `builtin`, `global`
/// (permissions.json under the configuration root), `project` (the workspace's
/// `.lyon/permissions.json`), `cli`, `plan-mode`, `read-only-sandbox`, `accept-edits`,
/// `session`, or `unknown` where nothing can be said.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Sources([&'static str; 7]);

impl Sources {
    fn get(self, field: Field) -> &'static str {
        self.0[field as usize]
    }
}

/// How `/doctor` names a source.
pub(crate) fn source_label(source: &str) -> &'static str {
    match source {
        "builtin" => "内置默认",
        "global" => "全局 permissions.json",
        "project" => "项目 .lyon/permissions.json",
        "cli" => "命令行参数",
        "plan-mode" => "plan 模式",
        "read-only-sandbox" => "read-only 沙箱",
        "accept-edits" => "accept-edits 模式",
        "session" => "本会话",
        "global-auto-approve" => "全局自动审批",
        _ => "未知",
    }
}

/// The global and project overlays and whether the workspace is trusted, as they read
/// now; `None` when one of them exists but cannot be read, which leaves the sources
/// unknown rather than guessed.
fn layers(root: &std::path::Path) -> Option<(permissions::Change, permissions::Change, bool)> {
    let global = permissions::global_path()
        .ok()
        .map(|path| permissions::read(&path))
        .transpose()
        .ok()?
        .unwrap_or_default();
    let project = permissions::read(&permissions::project_path(root)).ok()?;
    let trusted = permissions::trusted(root).ok()?;
    Some((global, project, trusted))
}

/// The source of one value: what the mode forces, else the command line, else a session
/// whose value differs from what the files and the command line resolve to, else the
/// file whose value this is, else the fallback (accept-edits), else the builtin default.
/// Nothing is guessed: files that cannot be read leave the rest unknown.
#[allow(clippy::too_many_arguments)]
fn source<T: PartialEq + Copy>(
    value: T,
    forced: Option<&'static str>,
    cli: Option<T>,
    shown: Option<T>,
    session: &'static str,
    files: Option<(permissions::Change, permissions::Change)>,
    set: impl Fn(&permissions::Change) -> Option<T>,
    fallback: Option<&'static str>,
) -> &'static str {
    forced
        .or_else(|| shown.is_some_and(|shown| shown != value).then_some(session))
        .or_else(|| (cli == Some(value)).then_some("cli"))
        .or_else(|| files.filter(|(_, project)| set(project) == Some(value)).map(|_| "project"))
        .or_else(|| files.filter(|(global, _)| set(global) == Some(value)).map(|_| "global"))
        .or(fallback)
        .unwrap_or(if files.is_some() { "builtin" } else { "unknown" })
}

/// Where each field of the displayed `policy` comes from. The files are resolved by
/// [`permissions::resolve_layers`] and never again here; a field the session changed is
/// `session`, plan mode, a read-only sandbox and accept-edits are named where they
/// decide a level, and a file is named only when its value is the displayed one.
fn sources(policy: permissions::Permissions, root: &std::path::Path, execution: Execution, origin: &Origin) -> Sources {
    use permissions::{Level, Mode};
    // What the files and the command line display; without them only a forced reason or
    // the command line can be named.
    let (files, shown) = match layers(root) {
        Some((global, project, trusted)) => {
            let loaded = permissions::resolve_layers(global, project, trusted, &origin.cli);
            (Some((global, project)), Some(displayed_policy(loaded, execution)))
        }
        None => (None, None),
    };
    let plan = policy.mode == Mode::Plan;
    let read_only = plan || policy.effective_sandbox() == sandbox::SandboxPolicy::ReadOnly;
    let session = origin.session.map_or("unknown", |_| "session");
    let (cli, shown) = (&origin.cli, shown.as_ref());
    Sources([
        source(policy.mode, None, cli.mode, shown.map(|s| s.mode), session, files, |c| c.mode, None),
        source(policy.effective_sandbox(), plan.then_some("plan-mode"), cli.sandbox, shown.map(|s| s.effective_sandbox()), session, files, |c| c.sandbox, None),
        source(policy.read, None, cli.read, shown.map(|s| s.read), session, files, |c| c.read, None),
        source(
            policy.write,
            if plan { Some("plan-mode") } else if read_only { Some("read-only-sandbox") } else { None },
            cli.write,
            shown.map(|s| s.write),
            session,
            files,
            |c| c.write,
            (execution == Execution::AcceptEdits && policy.write == Level::Allow).then_some("accept-edits"),
        ),
        source(policy.shell, plan.then_some("plan-mode"), cli.shell, shown.map(|s| s.shell), session, files, |c| c.shell, None),
        source(policy.web, plan.then_some("plan-mode"), cli.web, shown.map(|s| s.web), session, files, |c| c.web, None),
        source(policy.mcp, plan.then_some("plan-mode"), cli.mcp, shown.map(|s| s.mcp), session, files, |c| c.mcp, None),
    ])
}

/// `(uid, euid)` of this process on Unix; Windows has no such ids to report.
#[cfg(unix)]
fn process_ids() -> Option<(u32, u32)> {
    // SAFETY: both calls only read the credentials of this process.
    Some(unsafe { (libc::getuid(), libc::geteuid()) })
}

#[cfg(not(unix))]
fn process_ids() -> Option<(u32, u32)> {
    None
}

/// Whether this process itself carries `NoNewPrivs`, from `/proc/self/status`: a process
/// that has it hands it to every child, whatever Lyon's sandbox is set to.
#[cfg(target_os = "linux")]
fn parent_no_new_privs() -> Option<bool> {
    parse_no_new_privs(&std::fs::read_to_string("/proc/self/status").ok()?)
}

#[cfg(not(target_os = "linux"))]
fn parent_no_new_privs() -> Option<bool> {
    None
}

fn parse_no_new_privs(status: &str) -> Option<bool> {
    status
        .lines()
        .find_map(|line| line.strip_prefix("NoNewPrivs:")?.trim().parse::<u32>().ok())
        .map(|value| value != 0)
}

/// Whether a shell command's process will carry `NoNewPrivs` on Linux, and why: a parent
/// that has it passes it on; the Landlock backend and the seccomp filter of
/// `LYON_SHELL_NETWORK=deny` both require it, the latter under `sandbox: off` too.
/// `None` when nothing here forces it and the answer is not Lyon's to give: bubblewrap
/// decides for its own children, and an unreadable parent flag is not a `false`.
#[cfg(target_os = "linux")]
fn child_no_new_privs(parent: Option<bool>, backend: &str, network: &str) -> (Option<bool>, Vec<&'static str>) {
    let mut sources = Vec::new();
    if parent == Some(true) {
        sources.push("inherited");
    }
    if backend == "landlock" {
        sources.push("landlock");
    }
    if network == "deny" {
        sources.push("network-deny");
    }
    match (sources.is_empty(), backend) {
        (true, "bwrap") => (None, sources),
        (true, _) if parent.is_none() => (None, sources),
        (true, _) => (Some(false), sources),
        (false, _) => (Some(true), sources),
    }
}

#[cfg(not(target_os = "linux"))]
fn child_no_new_privs(_: Option<bool>, _: &str, _: &str) -> (Option<bool>, Vec<&'static str>) {
    (None, Vec::new())
}

fn execution_report(policy: permissions::Permissions, root: &std::path::Path, execution: Execution, origin: Origin) -> serde_json::Value {
    use permissions::Level;
    let auto = permissions::global_auto();
    let sandbox = policy.effective_sandbox();
    let backend = sandbox.backend();
    let network = sandbox.effective_network();
    let sources = sources(policy, root, execution, &origin);
    let mut approvals = serde_json::Map::new();
    for (name, field, level) in [
        ("read", Field::Read, policy.read),
        ("write", Field::Write, policy.write),
        ("shell", Field::Shell, policy.shell),
        ("web", Field::Web, policy.web),
        ("mcp", Field::Mcp, policy.mcp),
    ] {
        let source = sources.get(field);
        let (interactive, interactive_source) = if auto && level == Level::Ask && policy.mode != permissions::Mode::Plan {
            ("auto-approve", "global-auto-approve")
        } else {
            (level.label(), source)
        };
        approvals.insert(
            name.into(),
            serde_json::json!({"policy":level.label(),"interactive":interactive,"source":source,"interactive_source":interactive_source}),
        );
    }
    let home = platform::home().and_then(|p| p.canonicalize().ok());
    let display = |key| std::env::var_os(key).is_some_and(|v| !v.is_empty());
    let (uid, euid) = process_ids().unzip();
    let parent = parent_no_new_privs();
    let (child, child_sources) = child_no_new_privs(parent, backend, network);
    serde_json::json!({
        "workspace_is_home":home.as_deref()==Some(root),
        "background_group_guard": cfg!(target_os = "linux").then_some(serde_json::json!({
            "requires_no_new_privs":true, "blocked_syscalls":["setsid"], "cleanup":"subreaper"
        })),
        "global_auto_approve":auto,"approval_defaults":approvals,
        "sources":Field::ALL.iter().map(|field| (field.name(), sources.get(*field))).collect::<std::collections::BTreeMap<_,_>>(),
        "scope":"interactive defaults only; deny, mandatory ask, session grants and per-command checks still apply",
        "source_legend":"the last layer that set each value: builtin, global (permissions.json under the configuration root), project (.lyon/permissions.json), cli, plan-mode, read-only-sandbox, accept-edits, session, or global-auto-approve for interactive; unknown when a file cannot be read or a session changed a value without a named reason",
        "session_preset":origin.session.filter(|name| !name.is_empty()),
        "sandbox":sandbox.label(),"backend":backend,"network":network,
        "backend_error":sandbox.backend_error(),
        "shell_preflight":sandbox.preflight().unwrap_or("no known backend blocker"),
        "fixed_tmp_paths_may_be_blocked":backend=="landlock",
        "process": {
            "uid":uid, "euid":euid, "root":euid.map(|euid| euid == 0),
            "parent_no_new_privs":parent, "child_no_new_privs":child, "child_no_new_privs_sources":child_sources,
        },
        "display_env_present":display("DISPLAY") || display("WAYLAND_DISPLAY"),
    })
}

fn runtime_json(
    primary: Option<&model::Model>,
    options: &Verification,
    mut policy: permissions::Permissions,
    execution: Execution,
    status: vision::Status,
    origin: Origin,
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
    // What the route asks for and how it authenticates; none of it is secret.
    let api_version = primary.and_then(model::Model::api_version);
    let region = primary.and_then(model::Model::region);
    let auth = primary.map(model::Model::auth_mode);
    let mutable = |level: permissions::Level| if plan { "deny" } else { level.label() };
    let vision_model = options.vision.as_ref().or(primary);
    #[cfg(unix)]
    let shell = if platform::shell_is_bash() { "bash" } else { "sh" };
    #[cfg(windows)]
    let shell = "cmd.exe";
    serde_json::json!({
        "version": env!("CARGO_PKG_VERSION"),
        "model": primary.map(model::Model::diagnostic_name),
        "capabilities": primary.map(model::Model::capabilities),
        "api": api,
        "protocol": api,
        "api_version": api_version,
        "region": region,
        "auth": auth,
        "runtime": env!("CARGO_PKG_NAME"),
        "executor": env!("CARGO_PKG_NAME"),
        "shell": shell,
        "mode": label(mode),
        "sandbox": sandbox.label(),
        "sandbox_backend": sandbox_backend,
        "sandbox_assurance": sandbox_assurance,
        "execution_report": execution_report(policy, &std::env::current_dir().and_then(|p| p.canonicalize()).unwrap_or_default(), execution, origin),
        "shell_network_policy": sandbox.effective_network(),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn run_controls_accept_configuration_but_reject_other_actions() {
        for control in ["--list-runs", "--cancel-run=id", "--follow-run=id"] {
            Args::try_parse_from(["lyon", control, "--model=test", "--store=a", "--db=b"]).unwrap();
            for other in ["-ptest", "--detach", "--doctor", "serve", "worker", "--list-runs", "--cancel-run=id", "--follow-run=id"] {
                assert!(Args::try_parse_from(["lyon", control, other]).is_err(), "{control} {other}");
            }
        }
        assert!(Args::try_parse_from(["lyon", "--store=a", "--db=b"]).is_err());
        Args::try_parse_from(["lyon", "-m", "test", "worker"]).unwrap();
    }

    #[test]
    fn detached_finals_propagate_output_and_audit_errors() {
        let task = serde_json::json!({"status":"killed","audit_written":false});
        let mut full = [0u8; 0];
        let error = write_background_finals(&mut full[..], "session", vec![task.clone()]).unwrap_err();
        assert_eq!(error.downcast_ref::<io::Error>().unwrap().kind(), io::ErrorKind::WriteZero);
        let error = write_background_finals(io::sink(), "session", vec![task]).unwrap_err();
        assert!(error.to_string().contains("审计未写入"));
    }

    #[test]
    fn detached_background_distinguishes_intentional_stop_from_failure() {
        for (status, code, ok) in [
            ("killed", None, true),
            ("exited", Some(0), true),
            ("exited", Some(1), false),
            ("exited", None, false),
            ("failed", None, false),
        ] {
            let task = serde_json::json!({"status":status,"exit_code":code,"audit_written":true});
            let mut out = Vec::new();
            let result = write_background_finals(&mut out, "session", vec![task]);
            assert_eq!(result.is_ok(), ok, "{status} {code:?}: {result:?}");
            let event: serde_json::Value = serde_json::from_slice(&out).unwrap();
            assert_eq!(event["type"], "background_final");
            assert_eq!(event["task"]["status"], status);
        }
    }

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

    fn tri42_end(id: Option<&str>, name: &str, status: progress::ToolStatus) -> progress::Event {
        progress::Event::ToolEnd {
            call_id: id.map(str::to_owned),
            name: name.into(),
            status,
            ok: status == progress::ToolStatus::Succeeded,
            summary: String::new(),
            elapsed: std::time::Duration::ZERO,
            preview: vec![],
        }
    }

    #[test]
    fn tri42_tool_counts_skip_subagent_ends_with_ids() {
        use progress::ToolStatus;
        use serde_json::json;
        let zero = json!({"succeeded":0,"failed":0,"blocked":0,"unknown":0});

        let mut counts = ToolCounts::default();
        let subagent = tri42_end(Some("sub-1"), "subagent", ToolStatus::Succeeded);
        counts.record(&subagent);
        assert_eq!(counts.to_json(), zero);
        assert!(matches!(
            &subagent,
            progress::Event::ToolEnd { call_id: Some(id), .. } if id == "sub-1"
        ));
        counts.record(&tri42_end(Some("call-1"), "delegate", ToolStatus::Succeeded));
        assert_eq!(
            counts.to_json(),
            json!({"succeeded":1,"failed":0,"blocked":0,"unknown":0})
        );

        for status in [
            ToolStatus::Succeeded,
            ToolStatus::Partial,
            ToolStatus::Failed,
            ToolStatus::Blocked,
            ToolStatus::Unknown,
        ] {
            let mut counts = ToolCounts::default();
            counts.record(&tri42_end(Some("sub-2"), "subagent", status));
            assert_eq!(counts.to_json(), zero);
            assert_eq!(counts.partial, 0);
        }

        let mut counts = ToolCounts::default();
        counts.record(&tri42_end(Some("a"), "shell", ToolStatus::Succeeded));
        counts.record(&tri42_end(Some("b"), "shell", ToolStatus::Partial));
        counts.record(&tri42_end(Some("c"), "shell", ToolStatus::Failed));
        counts.record(&tri42_end(Some("d"), "shell", ToolStatus::Blocked));
        counts.record(&tri42_end(Some("e"), "shell", ToolStatus::Unknown));
        counts.record(&tri42_end(None, "shell", ToolStatus::Succeeded));
        counts.record(&tri42_end(None, "subagent", ToolStatus::Succeeded));
        assert_eq!(
            counts.to_json(),
            json!({"succeeded":1,"failed":1,"blocked":1,"unknown":1,"partial":1})
        );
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

    /// CTR-07: `--list-models --probe --output-format json` with multiple providers is
    /// one JSON array, not one object per line; `stream-json` keeps one object per line
    /// and the text format keeps its tab-separated lines.
    #[test]
    fn ctr07_probe_output_is_one_json_array() -> Result<()> {
        let listing = br#"{"data":[{"id":"model-a"},{"id":"model-b"}]}"#.to_vec();
        let (base, requests, handle) =
            serve(vec![("200 OK", listing.clone()), ("200 OK", listing)]);
        let root = std::env::temp_dir().join(format!("lyon-ctr07-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let home = root.join("home");
        let xdg = root.join("xdg");
        let data = root.join("data");
        let dir = xdg.join("lyon-rust");
        std::fs::create_dir_all(&home)?;
        std::fs::create_dir_all(&dir)?;
        std::fs::create_dir_all(&data)?;
        let config = serde_json::json!({
            "profiles": {
                "alpha": {"base_url": base.clone(), "model": "model-a", "no_proxy": true},
                "beta": {"base_url": base.clone(), "model": "model-b", "no_proxy": true},
            }
        });
        std::fs::write(dir.join("profiles.json"), serde_json::to_vec(&config)?)?;
        let output = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", "tests::ctr07_probe_output_child", "--nocapture"])
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &xdg)
            .env("XDG_DATA_HOME", &data)
            .env("APPDATA", &xdg)
            .env("LOCALAPPDATA", &data)
            .env("LYON_CTR07_PROBE_BASE", &base)
            .env_remove("LYON_API")
            .output()?;
        assert!(
            output.status.success(),
            "child failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        handle.join().expect("loopback server thread");
        let mut seen = Vec::new();
        while let Ok(request) = requests.try_recv() {
            seen.push(request);
        }
        assert_eq!(seen.len(), 2, "one model-list request per configured profile");
        assert!(
            seen.iter().all(|request| request.starts_with("GET ") && request.contains("/models")),
            "{seen:?}"
        );
        std::fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn ctr07_probe_output_child() {
        if std::env::var_os("LYON_CTR07_PROBE_BASE").is_none() {
            return;
        }
        let results = runtime()
            .expect("runtime")
            .block_on(profiles::probe_profiles())
            .expect("probe profiles");
        let names: Vec<&str> = results.iter().map(|result| result.profile.as_str()).collect();
        assert_eq!(names, ["alpha", "beta"]);
        assert!(
            results.iter().all(|result| result.status == profiles::ProbeStatus::Ok),
            "{:?}",
            results.iter().map(|result| result.line()).collect::<Vec<_>>()
        );

        let json = probe_output(&results, Output::Json);
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap_or_else(|error| {
            panic!(
                "--output-format json must be one valid JSON document with multiple profiles: {error}: {json:?}"
            )
        });
        let rows = parsed.as_array().unwrap_or_else(|| {
            panic!("--output-format json must print one JSON array: {json}")
        });
        assert_eq!(
            rows.iter().map(|row| row["profile"].as_str().unwrap()).collect::<Vec<_>>(),
            ["alpha", "beta"]
        );
        assert!(rows.iter().all(|row| row["status"] == "ok"), "{rows:?}");

        let stream = probe_output(&results, Output::StreamJson);
        let stream_rows: Vec<serde_json::Value> = stream
            .lines()
            .map(|line| serde_json::from_str(line).expect("one JSON object per stream-json line"))
            .collect();
        assert_eq!(stream_rows.len(), 2);
        assert!(stream_rows.iter().all(serde_json::Value::is_object));

        let text = probe_output(&results, Output::Text);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with("alpha\tmodel-a\t"), "{:?}", lines[0]);
        assert!(lines[1].starts_with("beta\tmodel-b\t"), "{:?}", lines[1]);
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
    fn print_vision_never_inherits_execution_fallbacks() -> Result<()> {
        use vision::Status;
        let base = "https://example.org/v1";
        let mut primary = model::Model::new(base, None, "main")?;
        primary.profile = Some("local".into());
        let mut backup = primary.clone();
        backup.name = "backup".into();
        let chain = [backup];
        let cached = |_model: &model::Model| Status::Mismatch;
        assert!(fallback_vision(&primary, &chain, None, cached).is_none());
        let options = Verification {
            vision: None,
            review: Some(primary.clone()),
            quality: String::new(),
            verify: String::new(),
        };
        assert!(fallback_vision(&primary, &chain, Some(&options), |_| Status::Verified).is_none());
        let explicit = Verification {
            vision: Some(primary.clone()),
            review: Some(primary.clone()),
            quality: String::new(),
            verify: String::new(),
        };
        assert!(fallback_vision(&primary, &chain, Some(&explicit), |_| Status::Verified).is_none());
        Ok(())
    }

    /// FS-P2-G3-C05.1: a model switch mid-run keeps the tokens the previous model
    /// already spent; the rebuilt engine continues the run's total instead of
    /// starting over at zero (which silently dropped the usage of the first model).
    #[test]
    fn fs_p2_g3_c05_1_fallback_preserves_usage() -> Result<()> {
        let used = |completion: u64| {
            let delta = serde_json::json!({"choices":[{"index":0,"delta":{"content":"first part"},"finish_reason":"stop"}]});
            let usage = serde_json::json!({"choices":[],"usage":{"prompt_tokens":11,"completion_tokens":completion,"total_tokens":11 + completion}});
            format!("data: {delta}\r\n\r\ndata: {usage}\r\n\r\ndata: [DONE]\r\n\r\n").into_bytes()
        };
        let (base, requests, handle) = serve(vec![("200 OK", used(4)), ("200 OK", used(6))]);
        let (rt, chat, root) = print_chat(&base, "usage-carry")?;
        let before = rt.block_on(chat.engine.usage());
        assert_eq!(before, model::Usage::default());
        let (_, text) = rt.block_on(ask(&chat, "count tokens".into(), None, false))?;
        assert_eq!(text, "first part");
        let spent = rt.block_on(chat.engine.usage());
        assert_eq!((spent.prompt, spent.completion), (11, 4), "the first model reports its usage");

        // The fallback takes over the session the way `ask_with_fallback` switches it.
        let fallback = model::Model::new(&base, None, "backup")?;
        let switched = rt.block_on(switched(&chat, fallback, None))?;
        assert_eq!(rt.block_on(switched.engine.usage()), spent, "usage must survive the switch");
        assert_eq!(switched.engine.model_name(), "backup");
        // And the next model's spend adds to it rather than replacing it.
        let (_, text) = rt.block_on(ask(&switched, "count more".into(), None, false))?;
        assert_eq!(text, "first part");
        let total = rt.block_on(switched.engine.usage());
        assert_eq!((total.prompt, total.completion), (22, 10), "{total:?}");

        let first = requests.recv().unwrap();
        let second = requests.recv().unwrap();
        assert!(first.contains(r#""model":"fixture""#), "{first}");
        assert!(second.contains(r#""model":"backup""#), "{second}");
        assert!(second.contains(r#""stream_options":{"include_usage":true}"#), "{second}");
        assert!(requests.try_recv().is_err(), "no third request");
        drop((switched, chat, rt));
        std::fs::remove_dir_all(&root)?;
        handle.join().unwrap();
        Ok(())
    }

    #[test]
    fn fs_p2_g3_c05_2_asks_ignores_historical_duplicate() {
        use serde_json::json;
        let user = |content: serde_json::Value| json!({"role":"user", "content":content});
        // An earlier turn asked the same short thing; the active turn is different.
        let history = [
            user(json!("fix")),
            json!({"role":"assistant","content":"done"}),
            user(json!("now refactor the parser")),
        ];
        assert!(!asks(&history, "fix"), "the historical duplicate must not count");
        assert!(asks(&history, "now refactor the parser"), "the latest prompt counts");
        // The same with the latest request stored as content parts, in either order.
        let parts = [
            user(json!([{"type":"text","text":"fix"}])),
            json!({"role":"assistant","content":"done"}),
            user(json!([{"type":"text","text":"now refactor the parser"}])),
        ];
        assert!(!asks(&parts, "fix"));
        assert!(asks(&parts, "now refactor the parser"));
        // Only the last user message is active even when no assistant message follows it.
        assert!(!asks(&[user(json!("a")), user(json!("b"))], "a"));
        assert!(asks(&[user(json!("a")), user(json!("b"))], "b"));
        // A trailing non-user message (a stored notice) does not hide the active prompt.
        assert!(asks(&[user(json!("fix")), json!({"role":"system","content":"note"})], "fix"));
        // No user message at all: nothing is asked.
        assert!(!asks(&[json!({"role":"assistant","content":"fix"})], "fix"));
        // Persisted synthetic user messages (steering/notices) are not genuine requests.
        let synthetic = |content: serde_json::Value| {
            json!({"role":"user", "content":content, "lyon_user_turn":false})
        };
        assert!(!asks(&[synthetic(json!("fix"))], "fix"));
        assert!(!asks(
            &[
                user(json!("fix")),
                json!({"role":"assistant","content":"done"}),
                synthetic(json!("fix")),
            ],
            "fix"
        ));
        assert!(asks(
            &[user(json!("fix")), synthetic(json!("a stored notice"))],
            "fix"
        ));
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
        let mut fallback = model::Model::new(&base, None, "backup")?;
        fallback.effort = crate::Effort::High;
        let (id, text) = rt.block_on(ask_with_fallback(
            &chat,
            "summarize the repo".into(),
            None,
            vec![fallback],
            None,
            false,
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
        assert!(second.contains(r#""reasoning_effort":"high""#), "fallback keeps its configured effort: {second}");
        let budget = chat.store.load_turn_budget(&id)?.expect("shared fallback budget");
        assert_eq!((budget.requests, budget.state.as_str()), (2, "settled"), "terminal refund must not reset fallback accounting");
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
    fn continued_refuses_uncommitted_tool_calls_and_active_budget() -> Result<()> {
        use serde_json::json;
        let (base, _requests, _handle) = serve(vec![]);
        let (rt, mut chat, root) = print_chat(&base, "continued")?;
        let id = rt.block_on(chat.store.create("continued-check"))?;
        chat.id = Some(id.clone());
        assert_eq!(rt.block_on(continued(&chat, "summarize"))?, "summarize");
        rt.block_on(chat.store.append(&id, 0, &[json!({"role":"user","content":"summarize"})]))?;
        let prompt = rt.block_on(continued(&chat, "summarize"))?;
        assert!(prompt.contains("继续完成上一条任务"), "{prompt}");
        rt.block_on(chat.store.append(&id, 1, &[json!({
            "role":"assistant","content":"","tool_calls":[{"id":"call-1","type":"function","function":{"name":"read_file","arguments":"{}"}}]
        })]))?;
        let error = rt.block_on(continued(&chat, "summarize")).unwrap_err().to_string();
        assert!(error.contains("尚未完成提交"), "{error}");

        let active = rt.block_on(chat.store.create("continued-budget"))?;
        rt.block_on(chat.store.append(&active, 0, &[json!({"role":"user","content":"finish"})]))?;
        chat.store.save_turn_budget(&active, 1, "reserved", 1, 10, 10, 10, 100)?;
        chat.id = Some(active);
        let error = rt.block_on(continued(&chat, "finish")).unwrap_err().to_string();
        assert!(error.contains("尚未完成提交"), "{error}");
        drop((chat, rt));
        std::fs::remove_dir_all(&root)?;
        Ok(())
    }

    /// A checkpointed tool exchange followed by an interruption left the request open: the
    /// intermediate assistant record proposed tools, it did not answer the user, so the
    /// fallback must continue the work instead of resubmitting the original prompt.
    #[test]
    fn continued_continues_after_a_checkpointed_tool_exchange_and_interruption() -> Result<()> {
        use serde_json::json;
        let (base, _requests, _handle) = serve(vec![]);
        let (rt, mut chat, root) = print_chat(&base, "tool-continued")?;
        let id = rt.block_on(chat.store.create("tool-exchange"))?;
        chat.id = Some(id.clone());
        rt.block_on(chat.store.append(&id, 0, &[json!({"role":"user","content":"refactor the parser"})]))?;
        rt.block_on(chat.store.append(&id, 1, &[json!({
            "role":"assistant",
            "content":"",
            "tool_calls":[{"id":"call-1","type":"function","function":{"name":"read_file","arguments":"{}"}}]
        })]))?;
        rt.block_on(chat.store.append(&id, 2, &[json!({"role":"tool","tool_call_id":"call-1","content":"fn main() {}"})]))?;
        rt.block_on(chat.store.append(&id, 3, &[json!({
            "role":"assistant","content":"工具执行后回合中止。","lyon_interruption":"cancelled"
        })]))?;
        let prompt = rt.block_on(continued(&chat, "refactor the parser"))?;
        assert!(prompt.contains("继续完成上一条任务"), "the interrupted tool turn is unfinished: {prompt}");
        rt.block_on(chat.store.append(&id, 4, &[json!({"role":"assistant","content":"done"})]))?;
        assert_eq!(rt.block_on(continued(&chat, "refactor the parser"))?, "refactor the parser");
        drop((chat, rt));
        std::fs::remove_dir_all(&root)?;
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

    /// A piped `-p --output-format text` turn prints the confirmed final answer only:
    /// the deltas a terminal would stream are held back, so a response whose completion
    /// withdraws the output (deltas, then `response.completed` with `output: []`) leaves
    /// the pipe empty instead of leaking the unconfirmed text — the compare-24 candidate
    /// leak. Both cases run exactly once, against a real loopback server.
    #[cfg(unix)]
    #[test]
    fn piped_text_prints_the_confirmed_answer_only() -> Result<()> {
        const UNCONFIRMED: &str = "LYON_UNCONFIRMED_DELTA";
        const ANSWER: &str = "LYON_CONFIRMED_FINAL";

        /// The Responses SSE bytes for one text answer: the streamed delta, then a
        /// completion whose output either confirms the message or is empty.
        fn stream(text: &str, confirm: bool) -> Vec<u8> {
            use serde_json::json;
            let part = json!({"type":"output_text","text":text,"annotations":[]});
            let message = json!({"id":"m","type":"message","role":"assistant",
                "status":"completed","content":[part]});
            let output = if confirm { json!([message]) } else { json!([]) };
            let events = [
                json!({"type":"response.output_item.added","output_index":0,
                    "item":{"id":"m","type":"message","role":"assistant",
                        "status":"in_progress","content":[]}}),
                json!({"type":"response.output_text.delta","output_index":0,
                    "content_index":0,"delta":text}),
                json!({"type":"response.completed","response":
                    {"id":"r","status":"completed","output":output}}),
            ];
            events.iter().map(|event| format!("data: {event}\n\n")).collect::<String>().into_bytes()
        }

        /// Runs `f` with the process stdout attached to a fresh pipe, and returns its
        /// result plus the bytes written to that pipe. The suite runs in parallel, so a
        /// line another test writes to raw stdout may land here too; assertions use
        /// unique markers rather than exact bytes.
        fn piped<T>(f: impl FnOnce() -> T) -> (T, Vec<u8>) {
            let mut fds = [0; 2];
            assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0, "pipe");
            let saved = unsafe { libc::dup(1) };
            assert!(saved >= 0, "dup: {}", io::Error::last_os_error());
            io::stdout().flush().expect("flush before capture");
            assert_eq!(unsafe { libc::dup2(fds[1], 1) }, 1, "redirect stdout");
            let result = f();
            let _ = io::stdout().flush();
            assert_eq!(unsafe { libc::dup2(saved, 1) }, 1, "restore stdout");
            unsafe { libc::close(saved) };
            unsafe { libc::close(fds[1]) };
            // Every byte this run wrote is already in the buffer; the drain is
            // non-blocking so a process spawned elsewhere during the window, holding
            // the write end, cannot hang the read.
            unsafe { libc::fcntl(fds[0], libc::F_SETFL, libc::O_NONBLOCK) };
            let mut captured = Vec::new();
            let mut chunk = [0u8; 4096];
            let mut quiet = 0;
            while quiet < 5 {
                let read =
                    unsafe { libc::read(fds[0], chunk.as_mut_ptr().cast(), chunk.len()) };
                if read > 0 {
                    captured.extend_from_slice(&chunk[..read as usize]);
                    quiet = 0;
                } else {
                    quiet += 1;
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
            }
            unsafe { libc::close(fds[0]) };
            (result, captured)
        }

        /// One piped Text turn per payload: the loopback server, the Responses-API
        /// fixture chat, and the stdout the turn wrote, with exactly one request.
        fn turn(payload: Vec<u8>, tag: &'static str) -> (Result<(String, String)>, Vec<u8>) {
            let (base, requests, handle) = serve(vec![("200 OK", payload)]);
            let (rt, chat, root) = print_chat(&base, tag).expect("fixture chat");
            let mut responses = chat.settings.model.clone();
            responses.set_api(model::Api::Responses).expect("responses api");
            let engine = chat
                .settings
                .engine_for(responses.clone(), &chat.store)
                .expect("responses engine")
                .cancellable_job();
            let mut chat = Chat { engine, ..chat };
            chat.settings.model = responses;
            let (answer, stdout) = piped(|| {
                rt.block_on(ask_turn(
                    &chat,
                    "reply exactly".into(),
                    Some(Output::Text),
                    false,
                    &mut None,
                    &mut ToolCounts::default(),
                ))
            });
            drop((chat, rt));
            handle.join().expect("loopback server thread");
            let request = requests.recv().expect("one request per turn");
            assert!(
                request.starts_with("POST /v1/responses "),
                "the turn did not use the Responses endpoint: {request}"
            );
            assert!(requests.try_recv().is_err(), "exactly one request per turn");
            let _ = std::fs::remove_dir_all(&root);
            (answer, stdout)
        }

        let leaked = |stdout: &[u8], marker: &str| {
            stdout.windows(marker.len()).any(|window| window == marker.as_bytes())
        };

        // Unconfirmed: the delta streams, but the completion carries no output, so
        // the turn fails and the pipe must not carry the delta the model withdrew.
        let (answer, stdout) = turn(stream(UNCONFIRMED, false), "unconfirmed-text");
        let error = answer.expect_err("the unconfirmed turn fails").to_string();
        assert!(error.contains("unconfirmed response text"), "{error}");
        assert!(
            !leaked(&stdout, UNCONFIRMED),
            "the unconfirmed delta leaked to the pipe: {:?}",
            String::from_utf8_lossy(&stdout)
        );

        // Confirmed: the pipe carries the final answer the turn resolved to.
        let (answer, stdout) = turn(stream(ANSWER, true), "confirmed-text");
        let (_, text) = answer.expect("the confirmed turn succeeds");
        assert_eq!(text, ANSWER);
        assert!(
            leaked(&stdout, ANSWER),
            "the confirmed final answer is missing from the pipe: {:?}",
            String::from_utf8_lossy(&stdout)
        );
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
        let info = runtime_json(None, &opts, policy, Execution::Plan, vision::Status::Unknown, Origin::default());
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
        let info = runtime_json(Some(&model), &options, permissions::Permissions::default(), Execution::Auto, vision::Status::Unknown, Origin::default());
        assert_eq!(info["model"], "vision-pro");
        assert_eq!(info["capabilities"]["context_window"], 128_000);
        assert_eq!(info["capabilities"]["supports_vision"], false);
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
            runtime_json(None, &options, policy, execution, vision::Status::Unknown, Origin::default())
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

    #[cfg(target_os = "linux")]
    #[test]
    fn readonly_report_uses_effective_network_denial() -> Result<()> {
        let marker = "LYON_TEST_READONLY_NETWORK_CHILD";
        if std::env::var_os(marker).is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "tests::readonly_report_uses_effective_network_denial"])
                .env("LYON_SHELL_NETWORK", "allow")
                .env(marker, "1")
                .status()
                .unwrap();
            assert!(status.success());
            return Ok(());
        }
        assert_eq!(sandbox::SandboxPolicy::network_policy(), "allow");
        let options = Verification::resolve(None, None, "standard".into(), "auto".into(), true)?;
        let read_only = permissions::Permissions {
            sandbox: sandbox::SandboxPolicy::ReadOnly,
            ..permissions::Permissions::default()
        };
        let report = execution_report(read_only, std::path::Path::new("/"), Execution::Auto, Origin::default());
        assert_eq!(report["network"], "deny");
        let info = runtime_json(None, &options, read_only, Execution::Auto, vision::Status::Unknown, Origin::default());
        assert_eq!(info["shell_network_policy"], "deny");
        assert_eq!(info["execution_report"]["network"], "deny");
        let off = permissions::Permissions {
            sandbox: sandbox::SandboxPolicy::Off,
            ..permissions::Permissions::default()
        };
        assert_eq!(
            execution_report(off, std::path::Path::new("/"), Execution::Auto, Origin::default())["network"],
            "allow"
        );
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn child_no_new_privs_follows_the_parent_the_backend_and_the_network_policy() {
        use sandbox::SandboxPolicy;
        // `sandbox: off` with the network denied still forces it: the seccomp filter needs it.
        assert_eq!(child_no_new_privs(Some(false), "off", "deny"), (Some(true), vec!["network-deny"]));
        // A parent that carries it hands it to every child, sandbox or not.
        assert_eq!(child_no_new_privs(Some(true), "off", "default"), (Some(true), vec!["inherited"]));
        assert_eq!(child_no_new_privs(Some(false), "landlock", "default"), (Some(true), vec!["landlock"]));
        assert_eq!(
            child_no_new_privs(Some(true), "landlock", "deny"),
            (Some(true), vec!["inherited", "landlock", "network-deny"])
        );
        // Nothing forces it under `off`: sudo is not Lyon's to allow or refuse.
        assert_eq!(child_no_new_privs(Some(false), "off", "default"), (Some(false), vec![]));
        assert_eq!(child_no_new_privs(Some(false), "off", "allow"), (Some(false), vec![]));
        // Bubblewrap decides for its own children, and an unreadable parent flag is not a `false`.
        assert_eq!(child_no_new_privs(Some(false), "bwrap", "default"), (None, vec![]));
        assert_eq!(child_no_new_privs(None, "off", "default"), (None, vec![]));
        assert_eq!(child_no_new_privs(None, "bwrap", "deny"), (Some(true), vec!["network-deny"]));
        // The report says of this process what these say.
        let off = permissions::Permissions { sandbox: SandboxPolicy::Off, ..permissions::Permissions::default() };
        let report = execution_report(off, std::path::Path::new("/"), Execution::Auto, Origin::default());
        let (child, sources) = child_no_new_privs(parent_no_new_privs(), "off", SandboxPolicy::network_policy());
        assert_eq!(report["process"]["child_no_new_privs"], serde_json::json!(child));
        assert_eq!(report["process"]["child_no_new_privs_sources"], serde_json::json!(sources));
        assert_eq!(report["process"]["parent_no_new_privs"], serde_json::json!(parent_no_new_privs()));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn report_reads_this_process_privileges() {
        // SAFETY: PR_GET_NO_NEW_PRIVS only reads the flag of this process.
        let flag = unsafe { libc::prctl(libc::PR_GET_NO_NEW_PRIVS, 0usize, 0usize, 0usize, 0usize) };
        assert_eq!(parent_no_new_privs(), Some(flag == 1), "/proc/self/status and prctl agree");
        assert_eq!(parse_no_new_privs("Name:\tlyon\nNoNewPrivs:\t1\n"), Some(true));
        assert_eq!(parse_no_new_privs("NoNewPrivs:\t0\n"), Some(false));
        assert_eq!(parse_no_new_privs("Name:\tlyon\n"), None);
        let report = execution_report(permissions::Permissions::default(), std::path::Path::new("/"), Execution::Auto, Origin::default());
        // SAFETY: getuid and geteuid only read the credentials of this process.
        let (uid, euid) = unsafe { (libc::getuid(), libc::geteuid()) };
        assert_eq!(report["process"]["uid"], uid as u64);
        assert_eq!(report["process"]["euid"], euid as u64);
        assert_eq!(report["process"]["root"], euid == 0);
        assert_eq!(report["process"]["parent_no_new_privs"], flag == 1);
        // Nothing is claimed about administrator privileges beyond these facts.
        assert!(report.get("landlock_no_new_privs").is_none());
        assert_eq!(report["process"].as_object().map(|o| o.len()), Some(6));
    }

    #[test]
    fn sources_name_the_layer_that_set_each_default() -> Result<()> {
        use permissions::{Change, Level, Permissions};
        let root = std::env::temp_dir().join(format!("lyon-sources-{}", std::process::id()));
        std::fs::create_dir_all(root.join(".lyon"))?;
        std::fs::write(
            permissions::project_path(&root),
            r#"{"write":"deny","web":"allow","sandbox":"read-only"}"#,
        )?;
        let cli = Change { shell: Some(Level::Allow), ..Change::default() };
        // Only the files and the command line: what the command line sets is `cli`, what no
        // file sets is the default, and an untrusted project counts only where it tightens.
        let shown = displayed_policy(permissions::load(&root, &cli)?, Execution::Auto);
        let defaults = sources(shown, &root, Execution::Auto, &Origin { cli, session: None });
        assert_eq!(defaults.get(Field::Shell), "cli");
        assert_eq!(defaults.get(Field::Read), "builtin");
        assert_eq!(defaults.get(Field::Write), "read-only-sandbox");
        assert_eq!(defaults.get(Field::Web), "builtin");
        assert_eq!(defaults.get(Field::Sandbox), "project");
        assert_eq!(defaults.get(Field::Mode), "builtin");
        // Plan mode decides everything it denies, whatever the files and the command line say.
        let plan = displayed_policy(permissions::load(&root, &cli)?, Execution::Plan);
        let planned = sources(plan, &root, Execution::Plan, &Origin { cli, session: None });
        for field in [Field::Shell, Field::Web, Field::Mcp, Field::Write, Field::Sandbox] {
            assert_eq!(planned.get(field), "plan-mode", "{field:?}");
        }
        // Accept-edits is named only where it is what allows the write.
        std::fs::remove_file(permissions::project_path(&root))?;
        let auto = displayed_policy(Permissions::default(), Execution::AcceptEdits);
        let origin = Origin::default();
        assert_eq!(sources(auto, &root, Execution::AcceptEdits, &origin).get(Field::Write), "accept-edits");
        assert_eq!(sources(auto, &root, Execution::Auto, &origin).get(Field::Write), "unknown");
        // A session that replaced the policy is named for what it changed, and nothing else.
        let session = Permissions { write: Level::Allow, web: Level::Allow, sandbox: sandbox::SandboxPolicy::Off, ..Permissions::default() };
        let origin = Origin { cli, session: Some("full-access") };
        let sources = sources(session, &root, Execution::Auto, &origin);
        assert_eq!(sources.get(Field::Write), "session");
        assert_eq!(sources.get(Field::Web), "session");
        assert_eq!(sources.get(Field::Sandbox), "session");
        assert_eq!(sources.get(Field::Shell), "session");
        assert_eq!(sources.get(Field::Read), "builtin");
        // The report carries the sources next to the levels they explain.
        let report = execution_report(session, &root, Execution::Auto, origin);
        assert_eq!(report["sources"]["sandbox"], "session");
        assert_eq!(report["session_preset"], "full-access");
        assert_eq!(report["approval_defaults"]["write"]["source"], "session");
        assert_eq!(report["approval_defaults"]["write"]["interactive_source"], "session");
        assert_eq!(report["approval_defaults"]["read"]["source"], "builtin");
        assert_eq!(report["approval_defaults"]["shell"]["policy"], "ask");
        std::fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn permission_flags_fold_into_the_cli_overlay() {
        let empty = Args::try_parse_from(["Lyon"]).unwrap();
        assert_eq!(empty.compact_bytes, None);
        assert_eq!(Args::try_parse_from(["Lyon", "--compact-bytes=262144"]).unwrap().compact_bytes, Some(262144));
        assert_eq!(Args::try_parse_from(["Lyon", "--compact-bytes=0"]).unwrap().compact_bytes, Some(0));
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
        assert_eq!((model.effort, model.explicit_off), (Effort::None, false));
        resolved.apply_effort(args.effort);
        assert_eq!(resolved.effort, Effort::High);
        let args = Args::try_parse_from(["Lyon", "--effort", "max"]).unwrap();
        assert_eq!(args.effort, Some(Effort::Max));
        resolved.apply_effort(args.effort);
        assert_eq!(resolved.effort, Effort::Max);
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
        assert!(idle_label(Some(&chat)).contains("gpt-5 · high"));
        connect(&mut chat, model::Model::new("http://127.0.0.1:1", None, "gpt-4o")?)?;
        let status = idle_label(Some(&chat));
        assert!(status.contains("gpt-4o") && !status.contains(" · none · "), "{status}");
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
            overrides: crate::Overrides::default(),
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

    fn overrides(api: Option<ApiMode>, env_api: Option<ApiMode>) -> Overrides {
        Overrides {
            api,
            api_version: None,
            aws_region: None,
            env_api,
            env_version: None,
            env_region: None,
        }
    }

    fn protocol_model(base: &str, name: &str, api: model::Api) -> Result<model::Model> {
        model::Model::configure_with(
            base,
            Some("k-fixture".to_owned()),
            name,
            true,
            api,
            model::wire::Options::default(),
        )
    }

    /// R48 §2 (Erratum 1): `--api` over a profile's own pin over `LYON_API`; a profile
    /// that stays auto speaks what its address and model say; `auto` re-detects over
    /// every lower selector, and a model name never selects a native protocol.
    #[test]
    fn r48_api_selectors_follow_the_precedence_chain() -> Result<()> {
        let generic = "https://example.invalid/v1";
        // `--api` over the pin and the environment.
        let mut m = protocol_model(generic, "claude-sonnet-4-5", model::Api::Anthropic)?;
        overrides(Some(ApiMode::Gemini), Some(ApiMode::Ollama)).apply(&mut m, true)?;
        assert_eq!(m.api, model::Api::Gemini);
        // The pin over the environment.
        let mut m = protocol_model(generic, "claude-sonnet-4-5", model::Api::Anthropic)?;
        overrides(None, Some(ApiMode::Ollama)).apply(&mut m, true)?;
        assert_eq!(m.api, model::Api::Anthropic);
        // An unpinned profile: the environment over what detection decided.
        let mut m = protocol_model(generic, "gpt-5", model::Api::Responses)?;
        overrides(None, Some(ApiMode::Ollama)).apply(&mut m, false)?;
        assert_eq!(m.api, model::Api::Ollama);
        // Nothing set: the detection made at profile resolution stands.
        let mut m = protocol_model(generic, "gpt-5", model::Api::Responses)?;
        overrides(None, None).apply(&mut m, false)?;
        assert_eq!(m.api, model::Api::Responses);
        // `auto` re-detects from the address first, whatever is pinned or set.
        let mut m = protocol_model("https://api.anthropic.com/v1", "gpt-5", model::Api::Gemini)?;
        overrides(Some(ApiMode::Auto), Some(ApiMode::Ollama)).apply(&mut m, true)?;
        assert_eq!(m.api, model::Api::Anthropic);
        let mut m = protocol_model("http://127.0.0.1:11434", "gpt-5", model::Api::Chat)?;
        overrides(Some(ApiMode::Auto), None).apply(&mut m, false)?;
        assert_eq!(m.api, model::Api::Ollama);
        // Then the model family; never a native protocol by name.
        let mut m = protocol_model(generic, "gpt-5", model::Api::Anthropic)?;
        overrides(Some(ApiMode::Auto), None).apply(&mut m, true)?;
        assert_eq!(m.api, model::Api::Responses);
        let mut m = protocol_model(generic, "claude-sonnet-4-5", model::Api::Gemini)?;
        overrides(Some(ApiMode::Auto), Some(ApiMode::Anthropic)).apply(&mut m, true)?;
        assert_eq!(m.api, model::Api::Chat);
        // An explicit key keeps the ambient Bedrock-origin rule out of this check.
        let mut m = model::Model::configure_with(
            generic,
            Some("sk-test".to_string()),
            "gemini-2.5-pro",
            true,
            model::Api::Bedrock,
            model::wire::Options::default(),
        )?;
        overrides(Some(ApiMode::Auto), None).apply(&mut m, true)?;
        assert_eq!(m.api, model::Api::Chat);
        Ok(())
    }

    /// R48 §2: `--api-version` and `--aws-region` apply only to their protocols; the
    /// ambient values fill in only what the selected protocol uses.
    #[test]
    fn r48_version_and_region_selectors_apply_only_to_their_protocols() -> Result<()> {
        let azure = "https://res.openai.azure.com";
        let generic = "https://example.invalid/v1";
        let bedrock = model::wire::bedrock_root("us-east-1");
        let with = |api: Option<ApiMode>,
                    version: Option<&str>,
                    env_version: Option<&str>,
                    region: Option<&str>,
                    env_region: Option<&str>| Overrides {
            api_version: version.map(str::to_owned),
            aws_region: region.map(str::to_owned),
            env_version: env_version.map(str::to_owned),
            env_region: env_region.map(str::to_owned),
            ..overrides(api, None)
        };
        // Azure: the flag over the environment, else the default resolved on the route.
        let mut m = protocol_model(azure, "gpt-4o", model::Api::Azure)?;
        with(None, Some("2025-01-01"), Some("2024-12-01"), None, None).apply(&mut m, false)?;
        assert_eq!(m.api_version().as_deref(), Some("2025-01-01"));
        let mut m = protocol_model(azure, "gpt-5", model::Api::AzureResponses)?;
        with(None, None, Some("2024-12-01"), None, None).apply(&mut m, false)?;
        assert_eq!(m.api_version().as_deref(), Some("2024-12-01"));
        let mut m = protocol_model(azure, "gpt-4o", model::Api::Azure)?;
        overrides(None, None).apply(&mut m, false)?;
        assert_eq!(m.api_version(), None);
        let mut m = protocol_model(azure, "gpt-4o", model::Api::Azure)?;
        let error = with(None, Some("2024-02-30"), None, None, None)
            .apply(&mut m, false)
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "api_version must be a date like 2024-10-21, optionally -preview"
        );
        // The flag on another protocol is refused; the ambient value is ignored there.
        let mut m = protocol_model(generic, "gpt-4o", model::Api::Chat)?;
        let error = with(None, Some("2024-10-21"), None, None, None)
            .apply(&mut m, false)
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "--api-version applies to the azure and azure-responses protocols only"
        );
        let mut m = protocol_model(generic, "claude-sonnet-4-5", model::Api::Anthropic)?;
        with(None, None, Some("2024-10-21"), None, None).apply(&mut m, false)?;
        assert_eq!(m.api_version(), None);
        // Bedrock: the region from the flag over the environment; SigV4 takes no key.
        let bedrock_model = || {
            model::Model::configure_with(
                &bedrock,
                None,
                "anthropic.claude-3-5-sonnet-20240620-v1:0",
                true,
                model::Api::Bedrock,
                model::wire::Options::default(),
            )
        };
        let mut m = bedrock_model()?;
        with(None, None, None, Some("eu-west-1"), Some("ap-south-1")).apply(&mut m, false)?;
        assert_eq!(m.region().as_deref(), Some("eu-west-1"));
        let mut m = bedrock_model()?;
        with(None, None, None, None, Some("ap-south-1")).apply(&mut m, false)?;
        assert_eq!(m.region().as_deref(), Some("ap-south-1"));
        let mut m = bedrock_model()?;
        let error = with(None, None, None, Some("us east 1"), None)
            .apply(&mut m, false)
            .unwrap_err();
        assert_eq!(error.to_string(), "region must look like us-east-1");
        let mut m = protocol_model(generic, "gpt-4o", model::Api::Chat)?;
        let error = with(None, None, None, Some("us-east-1"), None)
            .apply(&mut m, false)
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "--aws-region applies to the bedrock protocol only"
        );
        let mut m = protocol_model(generic, "gpt-4o", model::Api::Chat)?;
        with(None, None, None, None, Some("us-east-1")).apply(&mut m, false)?;
        assert_eq!(m.region(), None);
        // The flags parse to their labels; anything else is refused with the fixed text.
        for (flag, good, bad) in [
            ("--api", "azure-responses", "claude"),
            ("--api-version", "2024-10-21", "v1"),
            ("--aws-region", "us-east-1", "us east 1"),
        ] {
            let args = Args::try_parse_from(["Lyon", flag, good, "--list-models"]).unwrap();
            match flag {
                "--api" => assert_eq!(args.api, Some(ApiMode::AzureResponses)),
                "--api-version" => assert_eq!(args.api_version.as_deref(), Some(good)),
                _ => assert_eq!(args.aws_region.as_deref(), Some(good)),
            }
            assert!(
                Args::try_parse_from(["Lyon", "--api", bad, "--list-models"]).is_err(),
                "{bad}"
            );
        }
        Ok(())
    }

    /// R48 §8: a native direct selection without an address takes the preset root, or
    /// the regional runtime Bedrock derives from the region; Azure needs no key prompt
    /// in runtime-info mode and Bedrock needs a region.
    #[test]
    fn r48_native_direct_roots_come_from_the_region_or_the_preset() {
        let region = overrides(None, None);
        let error = native_direct(model::Api::Bedrock, &region, false)
            .expect_err("no region");
        assert_eq!(
            error.to_string(),
            "--aws-region (or AWS_REGION) is required for the bedrock protocol without --base-url"
        );
        let eu = Overrides {
            aws_region: Some("eu-west-1".into()),
            ..overrides(None, None)
        };
        assert_eq!(
            native_direct(model::Api::Bedrock, &eu, false).unwrap(),
            (model::wire::bedrock_root("eu-west-1"), None)
        );
        let cn = Overrides {
            env_region: Some("cn-north-1".into()),
            ..overrides(None, None)
        };
        assert_eq!(
            native_direct(model::Api::Bedrock, &cn, true).unwrap(),
            (
                "https://bedrock-runtime.cn-north-1.amazonaws.com.cn".to_owned(),
                None
            )
        );
        let (base, key) = native_direct(model::Api::Anthropic, &region, true).unwrap();
        assert_eq!(base, "https://api.anthropic.com/v1");
        assert_eq!(key, None, "runtime-info mode prompts for nothing");
        assert_eq!(
            native_direct(model::Api::Azure, &region, true)
                .err()
                .unwrap()
                .to_string(),
            "--base-url is required for the azure and azure-responses protocols"
        );
    }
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

#[cfg(test)]
mod contract52;
