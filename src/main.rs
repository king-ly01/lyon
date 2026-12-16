mod agents;
mod cluster;
mod commands;
mod commands_catalog;
mod context;
mod engine;
mod history;
mod hooks;
mod mcp;
mod model;
mod profiles;
mod progress;
mod render;
mod store;
mod terminal;
mod tools;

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

pub(crate) fn label<T: ValueEnum>(v: T) -> String {
    v.to_possible_value().unwrap().get_name().to_owned()
}

#[derive(Clone)]
struct Settings {
    local: bool,
    skip_permissions: bool,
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
    /// The engine for these settings: the agent's model and prompt when one is active,
    /// the session's model otherwise.
    fn engine(&self, store: &store::Store) -> Result<engine::Engine> {
        let model = match self.agent.as_ref().and_then(|agent| agent.model.as_deref()) {
            Some(name) => profiles::resolve(name).map_err(|error| {
                format!(
                    "自定义 Agent {} 的模型 {name}：{error}",
                    self.agent.as_ref().map_or("", |agent| agent.name.as_str())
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
            return Ok(engine.local(root, self.skip_permissions));
        }
        Ok(engine)
    }
}

fn connect(chat: &mut Chat, model: model::Model) -> Result<String> {
    let name = model.profile.clone().unwrap_or_else(|| model.name.clone());
    chat.settings.model = model;
    let engine = chat.settings.engine(&chat.store)?;
    // The rebuilt engine continues the run's token count.
    chat.runtime.block_on(engine.inherit_usage(&chat.engine));
    chat.engine = engine;
    Ok(format!("已选择 {name}，下次发送时使用。"))
}

#[derive(Parser)]
#[command(name = "Lyon", version, about = "Lyon · Rust 终端与编程助手")]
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
    #[arg(long, default_value_t = 196608)]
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
    /// 独立会话库路径，不能使用旧版数据库
    #[arg(long, env = "LYON_RUST_STORE", conflicts_with = "db")]
    store: Option<PathBuf>,
    /// 允许读取当前目录文件
    #[arg(long)]
    allow_read: bool,
    /// 允许读取及写入当前目录文件
    #[arg(long)]
    allow_write: bool,
    /// 允许模型以当前用户身份执行任意 Shell 命令（无沙箱）
    #[arg(long)]
    allow_shell: bool,
    /// 允许 web_fetch 访问公网 HTTPS 页面；非交互模式必须显式开启
    #[arg(long)]
    allow_web: bool,
    /// 授权读取、写入、无沙箱 Shell、web_fetch 和本地 MCP 工具
    #[arg(long)]
    dangerously_skip_permissions: bool,
    /// 推理强度，none 不发送 reasoning_effort
    #[arg(long, value_enum, default_value = "none")]
    effort: Effort,
    /// 执行模式，plan 只提供只读能力
    #[arg(long = "mode", value_enum, default_value = "auto")]
    execution: Execution,
    /// 单轮回答的输出格式
    #[arg(long, value_enum, default_value = "text", requires = "prompt")]
    output_format: Output,
}

fn selected_model(args: &Args) -> Result<Option<model::Model>> {
    if let Some(profile) = &args.profile {
        return profiles::resolve(profile).map(Some);
    }
    match (&args.base_url, &args.model) {
        (Some(base), Some(name)) => Ok(Some(model::Model::new(
            base,
            std::env::var("LYON_RUST_API_KEY").ok(),
            name,
        )?)),
        (None, None) => profiles::default_name()?
            .map(|name| profiles::resolve(&name))
            .transpose(),
        _ => Err("请同时配置 LYON_RUST_BASE_URL 和 LYON_RUST_MODEL".into()),
    }
}

fn runtime() -> io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
}

fn run() -> Result<()> {
    let mut args = Args::parse();
    if args.dangerously_skip_permissions {
        args.allow_read = true;
        args.allow_write = true;
        args.allow_shell = true;
        args.allow_web = true;
    }
    if let Some(cmd) = args.cluster.take() {
        let model = if matches!(cmd, cluster::Cluster::Worker { .. }) {
            selected_model(&args)?.map(|mut model| {
                model.effort = args.effort;
                model.plan = args.execution == Execution::Plan;
                model
            })
        } else {
            None
        };
        return runtime()?.block_on(cluster::run(cmd, model));
    }
    if args.batch.is_some() && (args.allow_write || args.allow_shell) && args.workspaces.is_none() {
        return Err("批量写入或执行命令须指定 --workspaces 新目录".into());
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
                eprintln!("默认配置不可用，请用 /models 切换或 /connect 重新接入。");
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
            return Ok(splash(&mut io::stdout().lock(), color, None)?);
        }
        model = terminal::preview(mode, None, color)?;
        if model.is_none() {
            return Ok(());
        }
    }
    let runtime = runtime()?;
    let store = store::Store::open(&match args.store {
        Some(path) => path,
        None => {
            let home = std::env::var_os("XDG_DATA_HOME")
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .or_else(|| std::env::var_os("HOME").map(|s| PathBuf::from(s).join(".local/share")))
                .ok_or("请指定 --store")?;
            let dir = home.join("lyon-rust");
            std::fs::create_dir_all(&dir)?;
            dir.join("sessions.db")
        }
    })?;
    if let Some(path) = args.import {
        let count = runtime.block_on(history::import(&path, &store, args.session.as_deref()))?;
        println!("已导入 {count} 个会话");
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
    let id = if args.latest {
        Some(
            runtime
                .block_on(store.list())?
                .into_iter()
                .next()
                .ok_or("当前目录没有会话")?
                .0,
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
    let model = model.ok_or("请设置 --profile 或 LYON_RUST_BASE_URL 与 LYON_RUST_MODEL")?;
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
        Ok(path) => match hooks::Hooks::load(path) {
            Ok(hooks) => hooks,
            Err(error) if hooks::through_linked_directory(path) => {
                eprintln!("Lyon: {error}，本次运行不启用钩子");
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
                        "无".to_owned()
                    } else {
                        available.join(", ")
                    };
                    format!("未找到自定义 Agent：{name}（可用：{available}）")
                })?;
            Some(found)
        }
        None => None,
    };
    let jobs = usize::from(args.jobs);
    let settings = Settings {
        local: args.batch.is_none(),
        skip_permissions: args.dangerously_skip_permissions,
        root: std::env::current_dir()?.canonicalize()?,
        execution: args.execution,
        effort: args.effort,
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
    let chat = Chat {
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
    if let Some(prompt) = args.prompt {
        let chat = Chat {
            engine: chat.engine.cancellable_job(),
            ..chat
        };
        return runtime.block_on(async {
            let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
            let turn=ask(&chat,prompt,Some(args.output_format));
            tokio::pin!(turn);
            tokio::select! {
                result = &mut turn => result.map(|_|()),
                _ = terminate.recv() => if chat.engine.try_cancel(){Err("已终止".into())}else{turn.await.map(|_|())},
                _ = tokio::signal::ctrl_c() => if chat.engine.try_cancel(){Err("已取消".into())}else{turn.await.map(|_|())},
            }
        });
    }
    terminal::run_live(mode, color, chat)
}

fn clean(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect()
}

async fn ask(chat: &Chat, prompt: String, format: Option<Output>) -> Result<(String, String)> {
    if prompt.trim().is_empty() {
        return Err("输入不能为空".into());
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
    let (answer, ()) = tokio::try_join!(async { Ok::<_, io::Error>(answer.await) }, async {
        while let Some(event) = rx.recv().await {
            if format == Some(Output::Text)
                && let progress::Event::Delta(chunk) = &event
            {
                let mut out = io::stdout().lock();
                write!(out, "{}", clean(chunk))?;
                out.flush()?;
            } else if format == Some(Output::StreamJson) {
                writeln!(io::stdout(), "{}", event.json(&id))?;
            }
        }
        Ok::<_, io::Error>(())
    })?;
    let text = clean(&answer?);
    if format == Some(Output::Text) {
        writeln!(io::stdout())?;
    }
    if matches!(format, Some(Output::Json | Output::StreamJson)) {
        writeln!(
            io::stdout(),
            "{}",
            serde_json::json!({"type":"result","session":id,"text":text})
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
                return Err("Git 工作副本创建失败".into());
            }
        }
        let mut chat = base.clone();
        if self.read || self.write || self.shell || self.web {
            chat.engine = base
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
            return Err("--source 需要本地 Git 目录".into());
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
        return Err("部分任务失败".into());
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

fn idle_label(chat: Option<&Chat>) -> String {
    let path = directory(chat);
    let dir = path
        .file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy();
    let text = match chat {
        Some(c) => format!(
            "{} · {} · {} · {dir}",
            c.engine.model().name,
            label(c.settings.execution),
            label(c.settings.effort)
        ),
        None => format!("未连接模型 · auto · none · {dir}"),
    };
    clean(&text).replace(['\n', '\t'], " ")
}

fn permissions(s: &Settings) -> String {
    let mode = label(s.execution);
    let Some(tools) = s.tools.as_ref() else {
        return format!("mode: {mode} · chat only");
    };
    let mut names = vec!["read"];
    if s.execution != Execution::Plan {
        if tools.can_write() {
            names.push("write");
        } else {
            names.push("write?");
        }
        if tools.can_shell() {
            names.push("shell");
        } else {
            names.push("shell?");
        }
        if tools.can_web() {
            names.push("web");
        } else {
            names.push("web?");
        }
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
        || "未连接模型 · /connect 选择".into(),
        |c| c.engine.model().name,
    );
    let mode = chat.map_or_else(
        || "mode: auto · chat only".into(),
        |c| permissions(&c.settings),
    );
    let path = directory(chat);
    for (i, (pixel, rgb, label)) in [
        (
            "███   ▄██▀",
            "255;121;95",
            concat!("Lyon ", env!("CARGO_PKG_VERSION")),
        ),
        ("███ ▄██▀  ", "255;174;66", &model),
        ("██████    ", "255;220;101", &path.to_string_lossy()),
        ("███ ▀██▄  ", "83;227;173", &mode),
        (
            "███   ▀██▄",
            "82;138;253",
            "/ 命令 · Ctrl+R 历史 · F6 复制 · Ctrl+C 中断",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let label = clean(label).replace(['\t', '\n'], " ");
        let label = render::clip(&label, width.saturating_sub(14));
        if width < 14 {
            writeln!(out, "{}", pixel.chars().take(width).collect::<String>())?;
            continue;
        }
        if color {
            let style = if i == 0 { "1;97" } else { "2" };
            writeln!(
                out,
                "  \x1b[38;2;{rgb}m{pixel}\x1b[0m  \x1b[{style}m{label}\x1b[0m"
            )?;
        } else {
            writeln!(out, "  {pixel}  {label}")?;
        }
    }
    Ok(())
}

fn main() {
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
}
