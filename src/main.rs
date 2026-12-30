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
#[cfg(all(feature = "compiler", feature = "memory"))]
mod ui_skill;
#[cfg(all(feature = "p5", feature = "memory"))]
mod p5_runtime;
#[cfg(not(all(feature = "p5", feature = "memory")))]
#[path = "p5_runtime_off.rs"]
mod p5_runtime;
mod desktop;
#[cfg(target_os = "linux")]
mod detached;
mod doctor;
mod doctor_apex;
mod engine;
mod history;
mod hooks;
mod i18n;
mod live_host;
mod log;
mod mcp;
mod migrate_v038;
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
        .args(["list", "import", "batch", "runtime_info", "doctor", "list_models", "migrate_v038"])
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
    /// 将 v0.38.x 配置（profiles/权限/会话）先备份再无损迁移到 Apex v2 架构
    #[arg(long, conflicts_with_all = ["list_models", "runtime_info", "doctor"])]
    migrate_v038: bool,
    /// 与 --migrate-v038 搭配：只打印迁移计划，不写入任何文件
    #[arg(long, requires = "migrate_v038")]
    dry_run: bool,
    /// 与 --migrate-v038 搭配：以 JSON 输出迁移报告
    #[arg(long, requires = "migrate_v038")]
    json: bool,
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
include!("main/run.rs");

#[cfg(test)]
#[path = "main/tests/mod.rs"]
mod tests;
#[cfg(test)]
mod contract52;
