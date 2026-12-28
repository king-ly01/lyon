mod activity;
mod board;
mod picker;
use picker::*;
mod mcp_panel;
use mcp_panel::*;
mod permission_panel;
use permission_panel::*;
mod reply;
use reply::*;
mod tty;
use tty::*;
mod editor;
use editor::*;
mod layout;
use layout::*;
mod input;
use input::*;
mod lists;
use lists::*;
mod connect;
mod rule_book;
#[cfg(any(windows, test))]
mod windows_input;

use crate::engine::SandboxChoice;
use crate::commands_catalog::{Catalog, CustomCommand};
use crate::progress::Event as Update;

use crate::render::{ColorTier, Density, Markdown, clip, styled};
use crate::{Result, clean as safe, history};
use connect::{Connect, Outcome, Polled};
#[cfg(not(windows))]
use crossterm::event;
use crossterm::{
    cursor,
    event::{
        DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
    },
    execute, queue,
    terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen},
};
use std::{
    borrow::Cow,
    io::{self, Write},
    path::Path,
};
use unicode_width::UnicodeWidthStr;
use unicode_segmentation::UnicodeSegmentation;

#[derive(Clone, Copy, Default, PartialEq, clap::ValueEnum)]
pub enum Mode {
    Alternate,
    #[default]
    Inline,
}

const DEFAULT_HELP_COUNT: usize = 18;

// Fold alternate spellings only in the unfiltered launcher. Search and /help / retain them.
const ALIASES: &[(&str, &[&str])] = &[
    ("/exit", &["/quit", "/q"]), ("/list", &["/sessions"]),
    ("/models", &["/model"]), ("/agents", &["/agent"]),
    ("/effort", &["/variants"]), ("/skills", &["/skill"]),
    ("/mcps", &["/mcp"]), ("/stats", &["/usage", "/cost"]),
    ("/themes", &["/theme"]), ("/hooks", &["/hook"]),
    ("/project", &["/projects"]), ("/plugins", &["/plugin"]),
    ("/language", &["/lang"]),
];

fn primary(name: &str) -> bool { !ALIASES.iter().any(|(_, aliases)| aliases.contains(&name)) }

fn command_description(name: &str, original: &'static str) -> &'static str {
    use rule_book::local;
    match name {
        "/permissions" => local("审批下一条工具调用 once · mode autosafe · global on/off/status", "Prompt next tool call: once · mode autosafe · global on/off/status"),
        "/settings" => local("查看当前模型和生效权限", "Show current model and effective permissions"),
        "/cost" => local("查看用量统计，不计算金额", "Show usage statistics, not a billing estimate"),
        "/read" => local("本地预览文件：/read 路径", "Preview a local file: /read PATH"),
        "/workflow" => local("工作流：list · run 文件 · resume · approve", "Workflows: list · run FILE · resume · approve"),
        "/plugins" => local("插件与扩展中心：search · info · list · install · update · remove · verify · reload", "Plugins & Extensions: search · info · list · install · update · remove · verify · reload"),
        "/plugin" => local("插件与扩展中心（/plugins 别名）", "Plugins & Extensions (alias of /plugins)"),
        _ => crate::i18n::text(original),
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Command {
    Help,
    Exit,
    Clear,
    List,
    New,
    Resume,
    Continue,
    History,
    Compact,
    Copy,
    CopyMode,
    Connect,
    Models,
    Status,
    Timeline,
    Plan,
    Goal,
    Swarm,
    Review,
    Btw,
    Queue,
    Themes,
    Title,
    Worktrees,
    Editor,
    Terminal,
    Init,
    Handoff,
    Boost,
    Schedule,
    Local(&'static str),
}

/// Every slash command in menu order. An alias carries the command it stands for, so each
/// dispatch arm and `/help` entry names the alias by its own row.
pub(crate) const COMMANDS: &[(Command, &str, &str)] = &[
    (Command::Help, "/help", "本地命令帮助；/help 关键词 筛选"),
    (Command::Exit, "/exit", "退出"),
    (Command::Clear, "/clear", "清理当前界面（inline 保留历史）"),
    (Command::Connect, "/connect", "接入供应商：/connect NAME 切换；default NAME 设默认；remove NAME 移除"),
    (Command::List, "/list", "列出当前目录会话"),
    (Command::New, "/new", "创建新会话；/new 标题"),
    (Command::Resume, "/resume", "选择并恢复会话；/resume ID 指定会话"),
    (Command::History, "/history", "搜索历史输入（Ctrl+R）"),
    (Command::Copy, "/copy", "复制原文：/copy [last|code|thinking|all|N|file [N]]"),
    (Command::CopyMode, "/copy-mode", "完整复制排版：/copy-mode [on|off|status]"),
    (Command::Compact, "/compact", "排队压缩当前会话（不显示摘要）"),
    (Command::List, "/sessions", "列出会话，用 /resume ID 恢复"),
    (Command::Models, "/models", "/models NAME 切换，同 /connect NAME；/models refresh 刷新列表"),
    (Command::Status, "/status", "查看会话、队列和模型设置"),
    (Command::Local("/agents"), "/agents", "自定义 Agent 与并发：/agents NAME 激活，off 重置，N 调整上限"),
    (Command::Timeline, "/timeline", "查看当前会话的消息记录"),
    (Command::Continue, "/continue", "继续最近会话"),
    (Command::Exit, "/quit", "退出 Lyon"),
    (Command::Local("/rename"), "/rename", "重命名当前会话：/rename 标题"),
    (Command::Local("/fork"), "/fork", "从当前会话分出新会话；/fork 标题"),
    (Command::Local("/undo"), "/undo", "撤销当前会话最后一轮"),
    (Command::Local("/redo"), "/redo", "恢复已撤销的一轮"),
    (Command::Local("/export"), "/export", "导出当前会话；/export 路径 写入文件"),
    (Command::Local("/effort"), "/effort", "查看或设置当前模型自适应思考强度"),
    (Command::Local("/thinking"), "/thinking", "查看或设置思考显示 on|off"),
    (Command::Local("/mode"), "/mode", "查看或设置执行模式 auto|accept-edits|plan"),
    (Command::Local("/tasks"), "/tasks", "查看当前任务清单"),
    (Command::Local("/cd"), "/cd", "查看或切换工作目录"),
    (Command::Local("/diff"), "/diff", "查看工作区改动"),
    (Command::Local("/context"), "/context", "查看上下文占用"),
    (Command::Local("/read"), "/read", "读取文件内容到会话：/read 路径"),
    (Command::Local("/memory"), "/memory", "查看记忆；/memory 关键词 检索"),
    (Command::Local("/remember"), "/remember", "记住一条偏好：/remember 内容"),
    (Command::Local("/forget"), "/forget", "删除记忆：/forget 关键词"),
    (Command::Local("/skills"), "/skills", "列出可用技能"),
    (Command::Local("/skills"), "/skill", "列出可用技能（/skills 别名）"),
    (Command::Local("/voice"), "/voice", "语音配置与录音（Alt+V / F8 按已就绪配置录音，Alt+L 连续对话）：/voice [live|model|lang|speak|reflex|daemon|音频路径]"),
    (Command::Local("/desktop"), "/desktop", "Lyonfall 原生桌面反射与屏幕感知：/desktop [windows|observe|reflex <指令>|note <内容>]"),
    (Command::Local("/mcps"), "/mcps", "查看 MCP 服务；/mcps add NAME 命令 添加，/mcps remove NAME 移除"),
    (Command::Local("/mcp"), "/mcp", "查看 MCP 服务（/mcps 别名，add/remove 同 /mcps）"),
    (Command::Local("/mcp"), "/mcp doctor", "检查连接和工具"),
    (Command::Local("/permissions"), "/permissions mode autosafe", "启用安全自动审批"),
    (Command::Local("/verbose"), "/verbose", "切换工具详情 (Ctrl+O)"),
    (Command::Local("/stats"), "/stats", "查看会话统计"),
    (Command::Local("/usage"), "/usage", "查看用量"),
    (Command::Local("/cost"), "/cost", "查看费用"),
    (Command::Local("/settings"), "/settings", "查看或修改设置"),
    (Command::Local("/permissions"), "/permissions", "查看或修改权限"),
    (Command::Local("/update"), "/update", "检查并更新 Lyon；/update check 只检查"),
    (Command::Local("/trust"), "/trust", "查看或修改工作区信任状态"),
    (Command::Local("/doctor"), "/doctor", "诊断审批、沙箱、工作目录和桌面环境"),
    (Command::Local("/pwd"), "/pwd", "显示当前工作目录"),
    (Command::Local("/pin"), "/pin", "置顶当前或指定会话"),
    (Command::Local("/unpin"), "/unpin", "取消置顶"),
    (Command::Editor, "/editor", "在 $EDITOR 中编辑当前草稿"),
    (Command::Terminal, "/terminal", "打开 $SHELL，退出后返回"),
    (Command::Plan, "/plan", "排队规划任务：/plan 任务"),
    (Command::Goal, "/goal", "排队目标提示：/goal 目标"),
    (Command::Swarm, "/swarm", "多代理协作：/swarm [任务]"),
    (Command::Review, "/review", "排队审查当前改动"),
    (Command::Btw, "/btw", "排队独立旁问，不写入会话：/btw 问题"),
    (Command::Queue, "/queue", "查看排队；/queue clear 清空"),
    (Command::Local("/density"), "/density", "normal | verbose | rich | compact | plain · /verbose (Ctrl+O)"),
    (Command::Themes, "/themes", "主题 edge|sigil|default|ocean|mono"),
    (Command::Local("/add-dir"), "/add-dir", "附加工作目录：/add-dir 路径；无参数列出"),
    (Command::Local("/hooks"), "/hooks", "查看工具钩子（pre_tool / post_tool）"),
    (Command::Local("/hooks"), "/hook", "查看工具钩子（/hooks 别名）"),
    (Command::Local("/open"), "/open", "打开项目目录；无参数列出本会话工具读写过的文件"),
    (Command::Local("/project"), "/project", "选择或打开近期项目"),
    (Command::Local("/projects"), "/projects", "选择或打开近期项目"),
    (Command::Local("/debug"), "/debug", "查看本地诊断（不含凭据）"),
    (Command::Local("/variants"), "/variants", "查看或选择 Lyon 推理档位"),
    (Command::Local("/plugins"), "/plugins", "查看或重载 Lyon 原生扩展"),
    (Command::Local("/plugin"), "/plugin", "查看或重载 Lyon 原生扩展（/plugins 别名）"),
    (Command::Local("/workflow"), "/workflow", "运行或恢复持久化 DAG 工作流：list · run <json> · resume <id>"),
    (Command::Worktrees, "/worktrees", "管理工作树：list · add <分支> [路径]"),
    (Command::Local("/reload"), "/reload", "重新读取模型、技能、Agent、自定义命令与钩子配置"),
    (Command::Init, "/init", "分析仓库并生成或更新 LYON.md"),
    (Command::Handoff, "/handoff", "写交接记录到 docs/handoff/HANDOFF.md"),
    (Command::Boost, "/boost", "仅推进一次；缓存安全时默认 high，否则保留当前强度；可用 --effort 指定，固定 Agent 优先"),
    (Command::Schedule, "/schedule", "定时发送：<秒数|Nm> <提示词> · list · cancel <编号>"),
    (Command::Title, "/title", "终端标题（OSC 0）：/title on|off，默认 off"),
    (Command::Local("/language"), "/language", "切换界面语言；/language 代码 直接切换"),
    (Command::Local("/language"), "/lang", "切换界面语言（/language 别名）"),
    (Command::Models, "/model", "搜索并切换模型"),
    (Command::Themes, "/theme", "选择终端主题"),
    (Command::Local("/agents"), "/agent", "自定义 Agent（/agents 别名）"),
    (Command::Exit, "/q", "退出（/exit 别名）"),
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct TaskStep {
    pub(super) text: String,
    pub(super) status: String,
}

#[derive(Default)]
struct State {
    update: StartupUpdate,
    draft: String,
    paste_overflow: bool,
    selected: usize,
    menu_navigated: bool,
    live: bool,
    snapshot: bool,
    menu_rows: u16,
    last_dock_panel_rows: u16,
    prompt_top: Option<u16>,
    completed: bool,
    dismissed: bool,
    cursor: usize,
    history: Vec<String>,
    history_at: Option<usize>,
    saved_draft: String,
    status: String,
    checklist: String,
    task_steps: Vec<TaskStep>,
    turn_active: bool,
    board: board::Board,
    activity: activity::ActivityMarquee,
    running_agent_titles: Vec<String>,
    agent_counts: (usize, usize),
    idle: String,
    search: Option<Search>,
    picker: Option<Picker>,
    pick_effort_after_model: bool,
    mcp: Option<McpPanel>,
    permissions: Option<PermissionPanel>,
    connect: Option<Connect>,
    theme: Theme,
    /// Where `/help` was last closed: its open tab and highlighted row. The
    /// next `/help` reopens there; the renderer clamps the row to what the
    /// current width wraps the tab into.
    help_tab: HelpTab,
    help_row: usize,
    tools: Option<crate::tools::Tools>,
    mentions: Option<(String, Vec<(String, String)>)>,
    approval: Option<crate::engine::Approval>,
    approval_page: usize,
    approval_selected: usize,
    approval_opened_at: Option<std::time::Instant>,
    /// The question the model asked, with the highlighted row over its options, the
    /// custom answers added in multi mode and the custom-input row (last); the
    /// boxes of its options, the header page and the text being typed once the
    /// custom row is opened.
    question: Option<crate::engine::Question>,
    question_selected: usize,
    question_checked: Vec<bool>,
    question_page: usize,
    question_input: Option<String>,
    /// Custom answers of a multi question, each checked, shown after the options.
    question_extras: Vec<(String, bool)>,
    scrollable: bool,
    scroll: Option<usize>,
    scroll_anchor: Option<TextAnchor>,
    selection: Option<Selection>,
    title: bool,
    title_text: String,
    last_esc_at: Option<std::time::Instant>,
    last_ctrl_c_at: Option<std::time::Instant>,
    ephemeral_hint: Option<(String, std::time::Instant)>,
    /// The custom commands and skills `/` resolves to besides the table above.
    catalog: Catalog,
}

#[derive(Debug, PartialEq)]
enum Menu {
    Slash,
    Mention { at: usize, query: String },
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Theme {
    #[default]
    Default,
    Ocean,
    Mono,
    Edge,
    Sigil,
}

impl Theme {
    fn parse(name: &str) -> Option<Self> {
        match name.trim().to_lowercase().as_str() {
            "default" => Some(Self::Default),
            "ocean" => Some(Self::Ocean),
            "mono" => Some(Self::Mono),
            "edge"=>Some(Self::Edge), "sigil"=>Some(Self::Sigil),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Ocean => "ocean",
            Self::Mono => "mono", Self::Edge=>"edge",Self::Sigil=>"sigil",
        }
    }

    fn prompt(self, color: bool) -> Option<&'static str> {
        if !color { return None; }
        match self {
            Self::Default | Self::Edge | Self::Sigil => Some("\x1b[94m"),
            Self::Ocean => Some("\x1b[38;5;39m"),
            Self::Mono => None,
        }
    }

    fn highlight(self, color: bool) -> Option<&'static str> {
        if !color { return None; }
        match self {
            Self::Default | Self::Edge | Self::Sigil => Some("\x1b[1;36m"),
            Self::Ocean => Some("\x1b[1;38;5;51m"),
            Self::Mono => None,
        }
    }
}

#[derive(Default)]
struct Search {
    query: String,
    index: usize,
    prompts: Vec<String>,
}

impl Search {
    fn matches(&self) -> impl Iterator<Item = &String> {
        self.prompts.iter().rev().filter(|s| s.contains(&self.query))
    }

    fn hint(&self) -> String {
        let text = self.matches().nth(self.index).map_or(crate::i18n::text("无匹配"), String::as_str);
        crate::t!("搜索历史 [{}] ↑↓ 选择 · Enter 填入 · Esc 返回", self.query) + "  " + &text.replace(['\n', '\t'], " ")
    }
}

#[derive(Default)]
enum StartupUpdate {
    #[default]
    Done,
    Checking(tokio::task::JoinHandle<Option<crate::update::UpdateNotice>>),
    ManualChecking(tokio::task::JoinHandle<Result<String>>),
    Pending(crate::update::UpdateNotice),
    Prompt {
        notice: crate::update::UpdateNotice,
        selected: usize,
        page: usize,
    },
    Installing(tokio::task::JoinHandle<Result<String>>),
}

impl StartupUpdate {
    fn poll(&mut self, runtime: &tokio::runtime::Handle) -> Option<Result<String>> {
        match self {
            Self::Checking(task) if task.is_finished() => {
                *self = runtime.block_on(task).ok().flatten().map_or(Self::Done, Self::Pending);
                None
            }
            Self::ManualChecking(task) | Self::Installing(task) if task.is_finished() => {
                let result = runtime.block_on(task).unwrap_or_else(|error| Err(error.into()));
                *self = Self::Done;
                Some(result)
            }
            _ => None,
        }
    }

    fn prompting(&self) -> bool { matches!(self, Self::Prompt { .. }) }

    fn key(&mut self, key: KeyEvent) -> Action {
        let Self::Prompt { notice, selected, page } = self else {
            return Action::None;
        };
        if key.kind != KeyEventKind::Press || key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) {
            return Action::None;
        }
        let choice = match key.code {
            KeyCode::Up => {
                *selected = (*selected + 2) % 3;
                return Action::None;
            }
            KeyCode::Down => {
                *selected = (*selected + 1) % 3;
                return Action::None;
            }
            KeyCode::PageUp => {
                *page = page.saturating_sub(1);
                return Action::None;
            }
            KeyCode::PageDown => {
                *page = page.saturating_add(1);
                return Action::None;
            }
            KeyCode::Enter => *selected,
            KeyCode::Char('1') => 0,
            KeyCode::Char('2') | KeyCode::Esc => 1,
            KeyCode::Char('3') => 2,
            _ => return Action::None,
        };
        let action = match choice {
            0 => Action::InstallUpdate,
            2 => Action::IgnoreUpdate(notice.latest_version.clone()),
            _ => Action::None,
        };
        *self = Self::Done;
        action
    }
}

enum Action {
    InstallUpdate,
    IgnoreUpdate(String),
    None,
    Preview(String),
    Run(Command),
    Connect,
    Approve(crate::engine::Decision),
    /// The answer to the model's question: the chosen text, or `None` when cancelled.
    Answer(Option<String>),
    Scroll(i32),
    CycleMode,
    /// The permissions now in force and the line the transcript shows for them.
    Permissions(crate::permissions::Permissions, String, bool),
    CheatSheet,
}

/// Shortcut cheat sheet printed by `?` on an empty draft: key, description.
const CHEAT_SHEET: &[(&str, &str)] = &[
    ("Shift+Tab", "切换执行模式 auto → accept-edits → plan"),
    ("Alt+V / F8", "按已就绪的语音配置开始录音（Enter 结束 · Esc 取消；未就绪时提示配置）"),
    ("Alt+L", "开启/关闭免提连续实时语音对话（/voice live）"),
    ("Ctrl+R", "搜索历史输入"),
    ("F6", "复制最近回复（/copy N 复制倒数第 N 条）"),
    ("Tab", "补全命令或 @ 文件引用"),
    ("PgUp/PgDn", "菜单翻页 · 空闲时回看输出"),
    ("Ctrl+C", "取消当前任务；空闲时退出"),
    ("@", "引用工作目录内的文件"),
    ("/", "打开命令菜单；/help 关键词 筛选"),
];

fn cheat_sheet() -> Vec<String> {
    std::iter::once(crate::t!("快捷键").to_owned())
        .chain(CHEAT_SHEET.iter().map(|(keys, text)| format!("{keys}  {}", crate::i18n::text(text))))
        .collect()
}

/// Programs that take the clipboard text on stdin, tried in order by `/copy`.
#[cfg(all(unix, not(target_os = "macos")))]
const CLIPBOARD_PROGRAMS: &[&[&str]] =
    &[&["wl-copy"], &["xclip", "-selection", "clipboard"], &["xsel", "--clipboard", "--input"]];
#[cfg(target_os = "macos")]
const CLIPBOARD_PROGRAMS: &[&[&str]] = &[&["pbcopy"]];
#[cfg(windows)]
fn copy_reply(text: &str) -> bool {
    let Some(root) = std::env::var_os("SystemRoot") else { return false };
    let exe = std::path::PathBuf::from(root).join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    let Some(path) = exe.to_str().filter(|_| exe.is_absolute()) else { return false };
    let script = "$ErrorActionPreference='Stop'; Add-Type -AssemblyName System.Windows.Forms; $r=[IO.StreamReader]::new([Console]::OpenStandardInput(),[Text.UTF8Encoding]::new($false,$true)); $s=$r.ReadToEnd(); [Windows.Forms.Clipboard]::SetText($s); if ([Windows.Forms.Clipboard]::GetText() -cne $s) {exit 1}";
    matches!(copy_with(&[path, "-NoProfile", "-NonInteractive", "-STA", "-Command", script], text), Clip::Exited(true))
}

#[cfg(unix)]
fn copy_reply(text: &str) -> bool { local_copy(text, CLIPBOARD_PROGRAMS) }

/// How long `/copy` waits for a clipboard program to accept the text.
const CLIPBOARD_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// The first whitespace-separated word of a line, and the rest of it trimmed.
fn split(text: &str) -> (&str, &str) {
    let text = text.trim();
    let (name, argument) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
    (name, argument.trim())
}

fn parse<'a>(text: &'a str, table: &'static [(Command, &'static str, &'static str)]) -> Option<(Command, &'a str)> {
    let (name, argument) = split(text);
    table.iter().find(|(_, candidate, _)| *candidate == name).map(|(command, _, _)| (*command, argument))
}

const SKILL_REF_PREFIX: &str = "/@skill/";

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn hex_decode(text: &str) -> Option<String> {
    if text.is_empty() || text.len() % 2 != 0 { return None; }
    let bytes = (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok())
        .collect::<Option<Vec<u8>>>()?;
    String::from_utf8(bytes).ok()
}

fn skill_ref(location: &str) -> String {
    format!("{SKILL_REF_PREFIX}{}", hex_encode(location.as_bytes()))
}

/// What a line resolves to: a built-in command, a custom command from the catalog, a
/// skill addressed by its directory name, or nothing.
enum Resolved<'c, 'a> {
    Builtin(Command, &'a str),
    Custom(&'c CustomCommand, &'a str),
    Skill(&'c crate::context::Skill, &'a str),
    Unknown(&'a str),
}

/// Level-2 subcommand completions shown when the user types `/cmd <prefix>`.
const SUBCOMMANDS: &[(&str, &[(&str, &str)])] = &[
    ("/plugins", &[
        ("search", "跨全部插件/技能/MCP/代理模糊搜索：/plugins search <关键词>"),
        ("info", "查看指定插件或技能详情：/plugins info <名称>"),
        ("list", "列出已安装插件与全部扩展摘要"),
        ("install", "从本地路径或 Git 仓库安装插件：/plugins install <来源>"),
        ("update", "更新已锁定插件：/plugins update <名称>"),
        ("remove", "卸载插件并更新锁文件：/plugins remove <名称>"),
        ("verify", "校验全部锁定插件 SHA-256 完整性"),
        ("reload", "重新加载本地 Hooks / Agents / 扩展"),
    ]),
    ("/plugin", &[
        ("search", "跨全部插件/技能/MCP/代理模糊搜索：/plugin search <关键词>"),
        ("info", "查看指定插件或技能详情：/plugin info <名称>"),
        ("install", "安装插件：/plugin install <来源>"),
        ("update", "更新已锁定插件：/plugin update <名称>"),
        ("remove", "卸载插件：/plugin remove <名称>"),
        ("verify", "校验全部锁定插件 SHA-256 完整性"),
        ("list", "列出已安装插件与全部扩展摘要"),
        ("reload", "重新加载本地 Hooks / Agents / 扩展"),
    ]),
    ("/voice", &[
        ("live", "开启/关闭免提连续实时语音对话（Alt+L）"),
        ("model", "切换本地原生小模型或 /connect 外部语音模型"),
        ("lang", "设置语音识别语种（auto/zh/en/ja/ko/...）"),
        ("speak", "开关回复精简语音播报（on|off|stop）"),
        ("reflex", "开关 Lyonfall 毫秒本地口语反射（on|off）"),
        ("subtitles", "开关边说边出实时字幕（on|off）"),
        ("daemon", "管理常驻热语音引擎（status|start|stop|restart）"),
        ("autosend", "开关识别后自动发送（on|off）"),
        ("polish", "开关二阶段代码术语精校（on|off）"),
        ("vad", "调整静音自动断句阈值（on|off|<ms>）"),
        ("glossary", "管理自定义语音热词表（list|add|clear）"),
        ("config", "诊断语音采集、常驻引擎与当前配置"),
    ]),
    ("/desktop", &[
        ("observe", "变化门控观察当前桌面窗口与画面（可加 image 截屏）"),
        ("windows", "列出当前可见桌面窗口"),
        ("reflex", "直接测试毫秒本地口语反射指令：/desktop reflex <指令>"),
        ("note", "毫秒级保存本地笔记：/desktop note <内容>"),
    ]),
    ("/mcps", &[
        ("doctor", "检查所有 MCP 服务连接与工具健康"),
        ("add", "添加新 MCP 服务：/mcps add <名称> <命令>"),
        ("remove", "移除 MCP 服务：/mcps remove <名称>"),
    ]),
    ("/mcp", &[
        ("doctor", "检查所有 MCP 服务连接与工具健康"),
        ("add", "添加新 MCP 服务：/mcp add <名称> <命令>"),
        ("remove", "移除 MCP 服务：/mcp remove <名称>"),
    ]),
    ("/permissions", &[
        ("mode autosafe", "启用 AutoSafe 安全零弹窗审批模式"),
        ("mode auto", "切换自动模式"),
        ("mode plan", "切换只读规划模式"),
        ("mode read-only", "切换只读沙箱"),
        ("mode full-access", "申请本会话完全访问（需确认）"),
        ("mode reset", "重置会话权限预设"),
        ("once cancel", "取消下一次强制审批"),
        ("check shell ", "预检命令权限，不执行"),
        ("check background_run ", "预检后台命令权限，不执行"),
        ("global status", "查看全局自动批准状态"),
        #[cfg(windows)]
        ("trial ", "试运行沙箱命令"),
        #[cfg(windows)]
        ("export ", "导出沙箱变更"),
        #[cfg(windows)]
        ("apply ", "确认并应用沙箱变更"),
        ("once", "下一条工具调用强制人工审核"),
        ("global on", "开启全局自动批准"),
        ("global off", "关闭全局自动批准"),
    ]),
    ("/skills", &[
        ("external on", "显示第三方目录（.codex/.claude/.cursor）技能"),
        ("external off", "仅显示 Lyon 项目与内置技能（默认）"),
    ]),
    ("/effort", &[
        ("off", "关闭推理思考"),
        ("minimal", "极低思考强度（模型支持时生效）"),
        ("low", "低思考强度（极速响应）"),
        ("medium", "中思考强度（均衡）"),
        ("high", "高思考强度（深度推理）"),
        ("xhigh", "极高思考强度（模型支持时生效）"),
        ("max", "最高思考强度（模型支持时生效）"),
    ]),
    ("/update", &[
        ("check", "仅检查是否有新版本，不执行安装"),
    ]),
];

/// One row of the `/` menu: a built-in command, a custom command, a skill, or a Level-2 subcommand.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Entry {
    Builtin(usize),
    Custom(usize),
    Skill(usize),
    Subcommand(usize, usize),
}

/// Where each candidate ranks: exact, prefix, contains, subsequence fuzzy, description, or typo-tolerant edit distance.
#[derive(Default)]
struct Ranks {
    exact: Vec<Entry>,
    prefix: Vec<Entry>,
    contains: Vec<Entry>,
    fuzzy: Vec<(i32, Entry)>,
    description: Vec<Entry>,
    typo: Vec<(i32, Entry)>,
}

/// Optimal String Alignment (Damerau-Levenshtein) edit distance supporting substitutions,
/// insertions, deletions, and adjacent transpositions (e.g. `plub`->`plug`, `vioce`->`voice`).
fn damerau_levenshtein(a: &str, b: &str) -> usize {
    let ac: Vec<char> = a.chars().collect();
    let bc: Vec<char> = b.chars().collect();
    let (m, n) = (ac.len(), bc.len());
    if m == 0 { return n; }
    if n == 0 { return m; }
    let mut dp = vec![vec![0usize; n + 1]; m + 1];
    for (i, row) in dp.iter_mut().enumerate() { row[0] = i; }
    for j in 0..=n { dp[0][j] = j; }
    for i in 1..=m {
        for j in 1..=n {
            let cost = usize::from(ac[i - 1] != bc[j - 1]);
            let mut best = (dp[i - 1][j] + 1)
                .min(dp[i][j - 1] + 1)
                .min(dp[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && ac[i - 1] == bc[j - 2] && ac[i - 2] == bc[j - 1] {
                best = best.min(dp[i - 2][j - 2] + 1);
            }
            dp[i][j] = best;
        }
    }
    dp[m][n]
}

/// Scores typo similarity against both the full command name and its matching-length prefix
/// so `/plub` (distance 1 from `plug` in `plugins`) ranks `/plugins` #1 immediately!
fn typo_score(query: &str, candidate: &str) -> Option<i32> {
    let qlen = query.chars().count();
    let clen = candidate.chars().count();
    if qlen < 3 || clen < 2 || !query.is_ascii() {
        return None;
    }
    let max_dist = if qlen <= 4 { 1 } else { 2 };
    let full_d = damerau_levenshtein(query, candidate);
    let pref_len = qlen.min(clen);
    let cand_pref: String = candidate.chars().take(pref_len).collect();
    let pref_d = damerau_levenshtein(query, &cand_pref);
    let best_d = full_d.min(pref_d);
    if best_d > max_dist {
        return None;
    }
    if qlen <= 4 && query.chars().next() != candidate.chars().next() {
        return None;
    }
    let prefix_bonus = if pref_d <= 1 && clen >= qlen { 15 } else { 0 };
    Some(100 - (best_d as i32) * 30 + prefix_bonus - (clen.abs_diff(qlen) as i32))
}

fn subsequence_score(query: &str, candidate: &str) -> Option<i32> {
    if query.is_empty() { return None; }
    let mut score = 0i32;
    let mut prev_pos: Option<usize> = None;
    let mut prev_char: Option<char> = None;
    let mut cand_iter = candidate.chars().enumerate();
    for qc in query.chars() {
        let mut matched = None;
        for (pos, cc) in cand_iter.by_ref() {
            if cc == qc {
                matched = Some((pos, cc));
                break;
            }
            prev_char = Some(cc);
        }
        let (pos, cc) = matched?;
        score += 10;
        if pos == 0 || matches!(prev_char, Some('-' | '_' | '/')) { score += 8; }
        if prev_pos.is_some_and(|p| pos == p + 1) {
            score += 6;
        } else if let Some(p) = prev_pos { score -= (pos - p - 1) as i32; }
        prev_pos = Some(pos);
        prev_char = Some(cc);
    }
    score -= candidate.chars().count() as i32;
    Some(score)
}

impl Ranks {
    fn push(&mut self, query: &str, short: &str, description: &str, entry: Entry) {
        if short == query {
            self.exact.push(entry);
        } else if short.starts_with(query) {
            self.prefix.push(entry);
        } else if short.contains(query) {
            self.contains.push(entry);
        } else if let Some(score) = subsequence_score(query, short) {
            self.fuzzy.push((score, entry));
        } else if description.to_lowercase().contains(query) {
            self.description.push(entry);
        } else if let Some(mut score) = typo_score(query, short) {
            if description.contains("别名") || description.to_ascii_lowercase().contains("alias") {
                score -= 3;
            }
            self.typo.push((score, entry));
        }
    }

    fn is_named(&self) -> bool {
        self.exact.is_empty() && self.prefix.is_empty() && self.contains.is_empty() && self.fuzzy.is_empty()
    }
}

impl State {
    fn show_update(&mut self, busy: bool) -> bool {
        if !matches!(self.update, StartupUpdate::Pending(_))
            || busy
            || !self.draft.is_empty()
            || self.history_at.is_some()
            || self.scroll.is_some()
            || self.approval.is_some()
            || self.question.is_some()
            || self.search.is_some()
            || self.picker.is_some()
            || self.connect.is_some()
            || self.mcp.is_some()
            || self.permissions.is_some()
        {
            return false;
        }
        let StartupUpdate::Pending(notice) = std::mem::take(&mut self.update) else { unreachable!() };
        self.update = StartupUpdate::Prompt { notice, selected: 0, page: 0 };
        true
    }

    fn parse<'a>(&self, text: &'a str) -> Option<(Command, &'a str)> { parse(text, self.commands()) }

    /// The one resolver behind every `/` dispatch: the built-in table with its aliases
    /// first, then the catalog's custom commands by name, then its skills by directory
    /// name or by the `name` in their frontmatter. A snapshot offers its five built-ins only.
    fn resolve<'c, 'a>(&'c self, text: &'a str) -> Resolved<'c, 'a> {
        if let Some((command, argument)) = self.parse(text) {
            return Resolved::Builtin(command, argument);
        }
        let (name, argument) = split(text);
        if !self.snapshot
            && let Some(stem) = name.strip_prefix('/')
        {
            if let Some(encoded) = stem.strip_prefix("@skill/")
                && let Some(location) = hex_decode(encoded)
                && let Some(skill) = self.catalog.skills.iter().find(|skill| skill.location == location)
            {
                return Resolved::Skill(skill, argument);
            }
            if let Some(custom) = self.catalog.custom.iter().find(|custom| custom.name == stem) {
                return Resolved::Custom(custom, argument);
            }
            if let Some(skill) = self.catalog.skill(stem) {
                return Resolved::Skill(skill, argument);
            }
        }
        Resolved::Unknown(name)
    }

    /// The soft reply to a name that resolved to nothing.
    fn unknown(&self, name: &str) -> String { unknown(name, self.commands(), &self.catalog) }

    /// Rereads the commands and skills of `root`, so a skill installed while the session
    /// runs answers without `/reload`. Only a submitted line or the opening of the `/`
    /// menu reaches this, never a keystroke; a snapshot stays as it is.
    fn reread(&mut self, root: &Path, tools: Option<&crate::tools::Tools>) {
        if !self.snapshot {
            self.catalog = Catalog::load(root, tools);
        }
    }

    /// Rereads when `text` is a `/name` nothing knows.
    fn reread_if_unknown(&mut self, text: &str, root: &Path, tools: Option<&crate::tools::Tools>) {
        if matches!(self.resolve(text), Resolved::Unknown(_)) {
            self.reread(root, tools);
        }
    }

    /// Rereads when the draft just became a `/` line, which is what opens the `/` menu:
    /// a `/` typed, pasted, recalled from history, or filled in by a picker. Once per
    /// opening, so the menu lists a skill installed since the last reread and no
    /// keystroke reads the disk.
    fn reread_on_slash_open(&mut self, was_slash: bool, root: &Path, tools: Option<&crate::tools::Tools>) {
        if !was_slash && self.draft.starts_with('/') {
            self.reread(root, tools);
        }
    }

    fn commands(&self) -> &'static [(Command, &'static str, &'static str)] {
        if self.snapshot { &COMMANDS[..5] } else { COMMANDS }
    }

    /// The skills the `/` menu may list, each with the one word that reaches it, in
    /// catalog order: project skills first. A snapshot lists none.
    fn skill_entries(&self) -> impl Iterator<Item = (usize, &'_ str)> {
        (0..self.catalog.skills.len()).filter_map(|index| Some((index, self.skill_word(index)?)))
    }

    /// The word `/word` that reaches skill `index`: its frontmatter `name`, the one the
    /// `/skills` picker lists, or else its directory when the name has whitespace in it or
    /// belongs to a built-in command, a custom command, or another skill's directory.
    /// None when neither reaches this skill, which then stays out of the menu rather than
    /// taking over a command. A snapshot offers its five built-ins only.
    fn skill_word(&self, index: usize) -> Option<&str> {
        let skill = self.catalog.skills.get(index)?;
        if self.snapshot { return None; }
        let free = |word: &str| {
            !word.is_empty()
                && !word.chars().any(char::is_whitespace)
                && !self.commands().iter().any(|(_, name, _)| &name[1..] == word)
                && !self.catalog.custom.iter().any(|custom| custom.name == word)
        };
        [skill.name.as_str(), skill.dir.as_str()].into_iter().find(|&word| {
            free(word)
                // The word must resolve back to this exact skill, not a directory owner
                // or another skill that happens to share the name.
                && self.catalog.skill(word).is_some_and(|found| std::ptr::eq(found, skill))
        })
    }

    fn candidates(&self) -> Vec<Entry> {
        if self.search.is_some()
            || self.picker.is_some()
            || self.mcp.is_some()
            || self.permissions.is_some()
            || self.connect.is_some()
            || !self.draft.starts_with('/')
        {
            return Vec::new();
        }
        let query = self.draft[1..].to_lowercase();
        if query.contains(char::is_whitespace) {
            let mut parts = query.splitn(2, char::is_whitespace);
            let head = format!("/{}", parts.next().unwrap_or(""));
            let sub_q = parts.next().unwrap_or("").trim_start();
            if !sub_q.contains(char::is_whitespace)
                && let Some((tbl_idx, (_, subs))) = SUBCOMMANDS
                    .iter()
                    .enumerate()
                    .find(|(_, (cmd, _))| *cmd == head)
            {
                let mut ranks = Ranks::default();
                for (sub_idx, (sub_name, sub_desc)) in subs.iter().enumerate() {
                    if sub_q.is_empty() {
                        ranks.prefix.push(Entry::Subcommand(tbl_idx, sub_idx));
                    } else {
                        ranks.push(sub_q, &sub_name.to_lowercase(), sub_desc, Entry::Subcommand(tbl_idx, sub_idx));
                    }
                }
                let mut found = ranks.exact;
                found.extend(ranks.prefix);
                found.extend(ranks.contains);
                if !ranks.fuzzy.is_empty() {
                    ranks.fuzzy.sort_by_key(|b| std::cmp::Reverse(b.0));
                    found.extend(ranks.fuzzy.into_iter().map(|(_, e)| e));
                }
                found.extend(ranks.description);
                if found.is_empty() && !ranks.typo.is_empty() {
                    ranks.typo.sort_by_key(|b| std::cmp::Reverse(b.0));
                    found.extend(ranks.typo.into_iter().take(4).map(|(_, e)| e));
                }
                if !found.is_empty() {
                    return found;
                }
            }
            if !self.commands().iter().any(|(_, name, _)| name.contains(' ') && name[1..].starts_with(&query)) {
                return Vec::new();
            }
        }
        let commands = self.commands();
        let visible = |i: usize| !commands.iter().any(|(_, name, _)| name[1..] == self.catalog.custom[i].name);
        if query.is_empty() {
            let mut found: Vec<Entry> =
                (0..commands.len()).filter(|&i| primary(commands[i].1)).map(Entry::Builtin).collect();
            if !self.snapshot {
                found.extend((0..self.catalog.custom.len()).filter(|&i| visible(i)).map(Entry::Custom));
                found.extend(self.skill_entries().map(|(index, _)| Entry::Skill(index)));
            }
            return found;
        }
        let mut ranks = Ranks::default();
        for (index, (_, name, description)) in commands.iter().enumerate() {
            ranks.push(&query, &name[1..].to_lowercase(), command_description(name, description), Entry::Builtin(index));
        }
        if !self.snapshot {
            for (index, custom) in self.catalog.custom.iter().enumerate() {
                if !visible(index) { continue; }
                ranks.push(&query, &custom.name.to_lowercase(), &custom.description, Entry::Custom(index));
            }
            for (index, word) in self.skill_entries() {
                let skill = &self.catalog.skills[index];
                ranks.push(&query, &word.to_lowercase(), &skill.description, Entry::Skill(index));
                // The directory stays a way to find a skill listed under another name.
                if word != skill.dir {
                    ranks.push(&query, &skill.dir.to_lowercase(), &skill.description, Entry::Skill(index));
                }
            }
        }
        let include_desc = !query.is_ascii() || query.len() >= 3 || ranks.is_named();
        let mut found = ranks.exact;
        found.extend(ranks.prefix);
        found.extend(ranks.contains);
        if !ranks.fuzzy.is_empty() {
            ranks.fuzzy.sort_by_key(|b| std::cmp::Reverse(b.0));
            found.extend(ranks.fuzzy.into_iter().map(|(_, entry)| entry));
        }
        if include_desc { found.extend(ranks.description); }
        if found.is_empty() && !ranks.typo.is_empty() {
            ranks.typo.sort_by_key(|b| std::cmp::Reverse(b.0));
            found.extend(ranks.typo.into_iter().take(5).map(|(_, entry)| entry));
        }
        // A skill matched by its name and its directory keeps its best place only.
        let mut seen = std::collections::HashSet::new();
        found.retain(|entry| seen.insert(*entry));
        found
    }

    /// The slash name a candidate completes to.
    fn name(&self, entry: Entry) -> String {
        match entry {
            Entry::Builtin(index) => self.commands()[index].1.to_owned(),
            Entry::Custom(index) => format!("/{}", self.catalog.custom[index].name),
            Entry::Skill(index) => format!(
                "/{}",
                self.skill_word(index).unwrap_or_else(|| self.catalog.skills[index].dir.as_str())
            ),
            Entry::Subcommand(t, s) => format!("{} {}", SUBCOMMANDS[t].0, SUBCOMMANDS[t].1[s].0),
        }
    }

    fn menu(&self) -> Option<Menu> {
        if self.connect.is_some() || self.mcp.is_some() || self.permissions.is_some() || self.history_at.is_some() {
            return None;
        }
        if !self.dismissed && !self.candidates().is_empty() { return Some(Menu::Slash); }
        if !self.dismissed
            && let Some((at, query)) = self.mention()
        {
            return Some(Menu::Mention { at, query });
        }
        None
    }

    fn shown(&self) -> Option<Menu> { self.menu().filter(|_| !self.completed) }

    fn count(&mut self, menu: &Option<Menu>) -> usize {
        match menu {
            Some(Menu::Slash) => self.candidates().len(),
            Some(Menu::Mention { query, .. }) => self.mentions(query).len(),
            None => 0,
        }
    }

    fn mention(&self) -> Option<(usize, String)> {
        self.tools.as_ref()?;
        let word = self.draft[..self.cursor].rsplit(char::is_whitespace).next()?;
        let at = self.cursor - word.len() + crate::context::mention_start(word)?;
        if self.draft[at + 1..self.cursor].starts_with('@') { return None; }
        Some((at, self.draft[at + 1..self.cursor].to_owned()))
    }

    fn mentions(&mut self, query: &str) -> Vec<(String, String)> {
        if self.mentions.as_ref().is_none_or(|(cached, _)| cached != query) {
            let entries = self
                .tools
                .as_ref()
                .unwrap()
                .completions(query)
                .into_iter()
                .map(|path| (format!("@{path}"), String::new()))
                .collect();
            self.mentions = Some((query.to_owned(), entries));
        }
        self.mentions.as_ref().map_or_else(Vec::new, |(_, entries)| entries.clone())
    }

    fn entries(&mut self) -> Vec<(String, String)> {
        if let Some(panel) = &self.mcp { return panel.entries(); }
        if let Some(panel) = &self.permissions { return panel.entries(); }
        let picker = self.picker.as_ref().or_else(|| self.connect.as_ref().and_then(Connect::picker));
        if let Some(picker) = picker { return picker.entries(); }
        match self.shown() {
            Some(Menu::Slash) => self
                .candidates()
                .iter()
                .map(|&entry| match entry {
                    Entry::Builtin(index) => {
                        let (command, name, description) = self.commands()[index];
                        let mut text = command_description(name, description).to_owned();
                        if !self.live && !self.snapshot && !matches!(command,
                            Command::Exit | Command::Clear | Command::Help | Command::CopyMode | Command::Connect |
                            Command::Models | Command::Themes | Command::List | Command::Status |
                            Command::Worktrees | Command::Editor | Command::Terminal |
                            Command::Local("/update" | "/density" | "/verbose" | "/language" | "/skills" | "/voice" | "/desktop" | "/plugins" | "/plugin")) {
                            text.insert_str(0, rule_book::local("[需连接] ", "[live] "));
                        }
                        if self.draft == "/" && !self.snapshot
                            && let Some((_, aliases)) = ALIASES.iter().find(|(main, _)| *main == name)
                        {
                            text = format!("({})  {text}", aliases.join(", "));
                        }
                        (name.to_owned(), text)
                    }
                    Entry::Custom(index) => {
                        let custom = &self.catalog.custom[index];
                        (format!("/{}", custom.name), custom.description.clone())
                    }
                    Entry::Skill(index) => {
                        let skill = &self.catalog.skills[index];
                        let word = self.skill_word(index).unwrap_or_else(|| skill.dir.as_str());
                        (format!("/{word}"), skill.description.clone())
                    }
                    Entry::Subcommand(t, s) => {
                        let (cmd, subs) = SUBCOMMANDS[t];
                        let (sub, desc) = subs[s];
                        (format!("{cmd} {sub}"), desc.to_owned())
                    }
                })
                .collect(),
            Some(Menu::Mention { query, .. }) => self.mentions(&query),
            None => Vec::new(),
        }
    }

    /// Puts `text` in the draft with the cursor at its end, ready to edit and send.
    fn fill_draft(&mut self, text: String) {
        self.draft = text;
        self.cursor = self.draft.len();
        self.selected = 0;
        self.history_at = None;
    }
}

fn pop_grapheme(text: &mut String) {
    if let Some((start, _)) = text.grapheme_indices(true).next_back() {
        text.truncate(start);
    }
}

/// Strips ANSI escape sequences, normalizes `\r\n` and standalone `\r` to `\n`,
/// and filters control characters. In `multiline` mode, `\n` and `\t` are preserved.
pub(super) fn sanitize_paste(text: &str, multiline: bool) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            i += 1;
            if i >= bytes.len() { break; }
            match bytes[i] {
                // CSI sequence: ESC [ <params 0x30-0x3F>* <intermediates 0x20-0x2F>* <final 0x40-0x7E>
                b'[' => {
                    i += 1;
                    while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) { i += 1; }
                    if i < bytes.len() { i += 1; }
                }
                // OSC sequence: ESC ] ... (BEL or ST)
                b']' => {
                    i += 1;
                    while i < bytes.len() {
                        if bytes[i] == 0x07 {
                            i += 1;
                            break;
                        }
                        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                }
                // Escape with intermediates: ESC <0x20-0x2F>* then one final 0x30-0x7E,
                // as ESC ( B selects a character set. Only that final byte is taken, so
                // a cut-off sequence swallows neither the text nor the newline after it.
                0x20..=0x2f => {
                    while i < bytes.len() && (0x20..=0x2f).contains(&bytes[i]) { i += 1; }
                    if i < bytes.len() && (0x30..=0x7e).contains(&bytes[i]) { i += 1; }
                }
                // 2-byte escape sequence
                0x30..=0x7e => { i += 1; }
                _ => {}
            }
            continue;
        }
        if bytes[i] == b'\r' {
            i += 1;
            if i < bytes.len() && bytes[i] == b'\n' { i += 1; }
            if multiline { out.push('\n'); }
            continue;
        }
        let ch = text[i..].chars().next().unwrap();
        i += ch.len_utf8();
        if ch == '\n' || ch == '\t' {
            if multiline { out.push(ch); }
        } else if !ch.is_control() { out.push(ch); }
    }
    out
}

fn paste_warning() -> &'static str {
    rule_book::local("粘贴后将超过 64 KiB，未插入。请分段粘贴。", "Paste would exceed 64 KiB. Nothing inserted; split the text.")
}

fn command_requires_arg(command: Command) -> bool {
    matches!(
        command,
        Command::Plan
            | Command::Goal
            | Command::Btw
            | Command::Boost
            | Command::Local("/rename" | "/read" | "/remember" | "/forget")
    )
}

fn command_takes_arg(command: Command) -> bool {
    matches!(
        command,
        Command::Help
            | Command::Connect
            | Command::New
            | Command::Resume
            | Command::Continue
            | Command::History
            | Command::Copy
            | Command::CopyMode
            | Command::Models
            | Command::Plan
            | Command::Goal
            | Command::Swarm
            | Command::Btw
            | Command::Queue
            | Command::Themes
            | Command::Title
            | Command::Worktrees
            | Command::Handoff
            | Command::Boost
            | Command::Schedule
            | Command::Local(
                "/agents"
                    | "/rename"
                    | "/fork"
                    | "/export"
                    | "/mode"
                    | "/cd"
                    | "/read"
                    | "/memory"
                    | "/remember"
                    | "/forget"
                    | "/mcps"
                    | "/mcp"
                    | "/effort"
                    | "/thinking"
                    | "/permissions"
                    | "/skills"
                    | "/voice"
                    | "/desktop"
                    | "/plugins"
                    | "/plugin"
                    | "/workflow"
                    | "/update"
                    | "/trust"
                    | "/pin"
                    | "/unpin"
                    | "/density"
                    | "/verbose"
                    | "/add-dir"
                    | "/open"
                    | "/project"
                    | "/projects"
                    | "/variants"
                    | "/language"
                    | "/lang"
            )
    )
}

const APPROVAL_GRACE: std::time::Duration = std::time::Duration::from_millis(400);

impl State {
    fn clear_question(&mut self) -> Option<crate::engine::Question> {
        self.question_selected = 0;
        self.question_checked.clear();
        self.question_page = 0;
        self.question_input = None;
        self.question_extras.clear();
        self.question.take()
    }

    fn clear_approval(&mut self) -> Option<crate::engine::Approval> {
        self.approval_page = 0;
        self.approval_selected = 0;
        self.approval_opened_at = None;
        self.approval.take()
    }

    fn open_approval(&mut self, approval: crate::engine::Approval) {
        self.approval_page = 0;
        let interrupted = !self.draft.is_empty()
            || self.picker.is_some()
            || self.permissions.is_some()
            || self.mcp.is_some()
            || self.connect.is_some()
            || self.search.is_some();
        let guarded = interrupted || approval.sandbox_choice.is_required();
        self.approval_selected = if guarded {
            approval_decisions(approval.once_only, approval.rule.as_deref(), approval.sandbox_choice)
                .iter()
                .position(|decision| *decision == crate::engine::Decision::Deny)
                .unwrap_or(0)
        } else {
            0
        };
        self.approval_opened_at = guarded.then(std::time::Instant::now);
        self.approval = Some(approval);
    }

    fn approval_in_grace(&self) -> bool {
        self.approval_opened_at.is_some_and(|at| at.elapsed() < APPROVAL_GRACE)
    }

    fn insert(&mut self, text: &str) {
        if self.question.is_some()
            && let Some(input) = &mut self.question_input
        {
            // A paste lands in the custom answer being typed.
            let clean = sanitize_paste(text, false);
            let room = QUESTION_INPUT_CHARS.saturating_sub(input.chars().count());
            input.extend(clean.chars().take(room));
            return;
        }
        if self.approval.is_some() || self.question.is_some() || self.update.prompting() { return; }
        self.completed = false;
        self.dismissed = false;
        if let Some(connect) = &mut self.connect {
            connect.insert(text, &mut self.selected);
            return;
        }
        if let Some(panel) = &mut self.mcp {
            let clean = sanitize_paste(text, false);
            panel.insert(&clean);
            self.selected = 0;
            return;
        }
        if let Some(panel) = &mut self.permissions {
            if let Some(book) = &mut panel.book { book.insert(text); }
            return;
        }
        if let Some(search) = &mut self.search {
            let clean = sanitize_paste(text, false);
            search.query.extend(clean.chars().take(256usize.saturating_sub(search.query.chars().count())));
            search.index = 0;
            return;
        }
        if let Some(picker) = &mut self.picker {
            if picker.filters_typing() {
                let clean = sanitize_paste(text, false);
                picker.insert(&clean);
                self.selected = 0;
            }
            return;
        }
        self.history_at = None;
        let clean = sanitize_paste(text, true);
        let budget = 65_536usize.saturating_sub(self.draft.len());
        self.paste_overflow = clean.len() > budget;
        if self.paste_overflow { return; }
        self.draft.insert_str(self.cursor, &clean);
        self.cursor += clean.len();
        self.selected = 0;
    }

    /// Appends asynchronous dictation to the draft. An open picker keeps its
    /// selection and query untouched instead of receiving the transcript.
    fn insert_voice_completion(&mut self, text: &str) {
        if self.picker.is_none() {
            self.insert(text);
            return;
        }
        self.completed = false;
        self.dismissed = false;
        self.history_at = None;
        let clean = sanitize_paste(text, true);
        let budget = 65_536usize.saturating_sub(self.draft.len());
        self.paste_overflow = clean.len() > budget;
        if self.paste_overflow { return; }
        self.draft.insert_str(self.cursor, &clean);
        self.cursor += clean.len();
    }

    /// Drops a closed picker. The help panel leaves its tab and highlighted row
    /// for the next `/help`, whether Esc or Ctrl+C closed it.
    fn close_picker(&mut self, picker: Picker) {
        if let Pick::Help { tab, .. } = picker.kind {
            self.help_tab = tab;
            self.help_row = self.selected;
        }
        self.selected = 0;
    }

    fn prompt(&self) -> (Cow<'_, str>, usize) {
        if let Some(panel) = &self.mcp {
            return (Cow::Borrowed(panel.query.as_str()), panel.query.len());
        }
        self.connect.as_ref().map_or((Cow::Borrowed(self.draft.as_str()), self.cursor), Connect::prompt)
    }

    /// The theme to paint with: while the theme picker is open, the highlighted
    /// candidate is previewed transiently; `theme` itself only changes on Enter.
    fn display_theme(&self) -> Theme {
        self.picker
            .as_ref()
            .filter(|picker| matches!(picker.kind, Pick::Setting("/themes", _)))
            .and_then(|picker| picker.chosen(self.selected))
            .and_then(|choice| Theme::parse(&choice.key))
            .unwrap_or(self.theme)
    }

    fn has_modal_or_menu(&self) -> bool {
        self.board.open
            || self.update.prompting()
            || self.approval.is_some()
            || self.question.is_some()
            || self.picker.is_some()
            || self.connect.is_some()
            || self.mcp.is_some()
            || self.permissions.is_some()
            || self.search.is_some()
            || self.shown().is_some()
    }

    fn active_ephemeral_hint(&self) -> Option<&str> {
        let (msg, at) = self.ephemeral_hint.as_ref()?;
        (at.elapsed() <= std::time::Duration::from_millis(2000)).then_some(msg.as_str())
    }

    fn handle_ctrl_c_idle(&mut self) -> Action {
        self.last_esc_at = None;
        if !self.draft.is_empty() {
            self.remember();
            self.draft.clear();
            self.cursor = 0;
            self.selected = 0;
            self.completed = false;
            self.dismissed = false;
            self.last_ctrl_c_at = None;
            self.ephemeral_hint = Some((crate::t!("已清空输入框（已存入输入历史）").to_owned(), std::time::Instant::now()));
            return Action::None;
        }
        let now = std::time::Instant::now();
        if self
            .last_ctrl_c_at
            .is_some_and(|prev| now.saturating_duration_since(prev) <= std::time::Duration::from_millis(1500))
        {
            self.last_ctrl_c_at = None;
            self.ephemeral_hint = None;
            Action::Run(Command::Exit)
        } else {
            self.last_ctrl_c_at = Some(now);
            self.ephemeral_hint = Some((crate::t!("再按一次 Ctrl+C 退出").to_owned(), now));
            Action::None
        }
    }

    fn remember(&mut self) {
        if !self.draft.is_empty() && self.history.last() != Some(&self.draft) {
            self.history.push(self.draft.clone());
            let mut bytes = 0;
            let keep = self.history.iter().rev().take(256).take_while(|entry| {
                bytes += entry.len();
                bytes <= 2 * 1024 * 1024
            }).count().max(1);
            self.history.drain(..self.history.len() - keep);
        }
        self.history_at = None;
        self.cursor = 0;
    }

    /// Records a command chosen from a picker in input history without replacing
    /// or clearing the draft or moving its cursor.
    fn remember_command(&mut self, command: &str) {
        if !command.is_empty() && self.history.last().map(String::as_str) != Some(command) {
            self.history.push(command.to_owned());
            let mut bytes = 0;
            let keep = self.history.iter().rev().take(256).take_while(|entry| {
                bytes += entry.len();
                bytes <= 2 * 1024 * 1024
            }).count().max(1);
            self.history.drain(..self.history.len() - keep);
        }
        self.history_at = None;
    }

    fn complete(&mut self, position: usize) { self.complete_slash(position, true); }

    fn complete_slash(&mut self, position: usize, append_space: bool) {
        match self.menu() {
            Some(Menu::Slash) => {
                if let Some(&entry) = self.candidates().get(position) {
                    let mut draft = self.name(entry);
                    if append_space
                        && let Entry::Builtin(index) = entry
                        && command_takes_arg(self.commands()[index].0)
                    {
                        draft.push(' ');
                    }
                    // A skill takes a task, the way `/skills` fills the line with room for one.
                    if matches!(entry, Entry::Skill(_)) {
                        draft.push(' ');
                    }
                    self.draft = draft;
                    self.completed = true;
                    self.cursor = self.draft.len();
                    self.selected = 0;
                }
            }
            Some(Menu::Mention { at, query }) => {
                let entries = self.entries();
                if let Some((label, _)) = entries.get(position)
                    && let Some(path) = label.strip_prefix('@')
                {
                    let mut end = at + 1 + query.len();
                    if path != query {
                        if let Some(suffix) = path.strip_prefix(&query)
                            && self.draft[end..].starts_with(suffix)
                        {
                            end += suffix.len();
                        }
                        self.draft.replace_range(at + 1..end, path);
                    }
                    self.cursor = at + 1 + path.len();
                    if self.draft[self.cursor..].chars().next().is_none_or(char::is_alphanumeric) {
                        self.draft.insert(self.cursor, ' ');
                        self.cursor += 1;
                    }
                }
                self.selected = 0;
            }
            None => (),
        }
    }

    fn approve(&mut self, key: KeyEvent) -> Action {
        use crate::engine::Decision;
        if key.kind == KeyEventKind::Repeat || key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) {
            return Action::None;
        }
        let approval = self.approval.as_ref().unwrap();
        let sandbox = approval.sandbox_choice;
        let once_only = approval.once_only;
        let rows = approval_decisions(once_only, approval.rule.as_deref(), sandbox);
        let grace = self.approval_in_grace();
        let editing = self.permissions.is_some() || self.picker.is_some()
            || self.connect.is_some() || self.mcp.is_some() || self.search.is_some();
        let decision = match key.code {
            KeyCode::PageDown => {
                self.approval_page = self.approval_page.saturating_add(1);
                return Action::None;
            }
            KeyCode::PageUp => {
                self.approval_page = self.approval_page.saturating_sub(1);
                return Action::None;
            }
            KeyCode::Up | KeyCode::Down => {
                if sandbox == SandboxChoice::None { self.approval_opened_at = None; }
                let step = if key.code == KeyCode::Down { 1 } else { rows.len() - 1 };
                self.approval_selected = (self.approval_selected + step) % rows.len();
                return Action::None;
            }
            KeyCode::Enter => rows[self.approval_selected],
            KeyCode::Char('3' | 'n' | 'N') | KeyCode::Esc => return Action::Approve(Decision::Deny),
            KeyCode::Char('5') => Decision::UnsandboxedOnce,
            KeyCode::Char('6') => Decision::UnsandboxedSession,
            KeyCode::Char('4') => Decision::Always,
            KeyCode::Char('1' | 'y' | 'Y') => Decision::Once,
            KeyCode::Char('2') if !grace => Decision::Session,
            KeyCode::Char('2' | 'a' | 'A') if rows.contains(&Decision::Session) => {
                if !grace || key.code == KeyCode::Char('2') {
                    self.approval_selected = 1;
                    if sandbox == SandboxChoice::None { self.approval_opened_at = None; }
                }
                return Action::None;
            }
            _ => return Action::None,
        };
        if decision == Decision::Deny && sandbox.is_required() {
            return Action::Approve(Decision::Deny);
        }
        if grace || !rows.contains(&decision)
            || (editing && matches!(decision, Decision::Always | Decision::UnsandboxedOnce | Decision::UnsandboxedSession))
        {
            return Action::None;
        }
        Action::Approve(decision)
    }

    /// The rows of the pending question in order: the numbered options (each with its
    /// box in multi mode), the custom answers added so far (multi mode) and the
    /// custom-input row last, as label and note.
    fn question_rows(&self) -> Vec<(String, String)> {
        let Some(question) = &self.question else {
            return Vec::new();
        };
        let mut rows: Vec<(String, String)> = question
            .options
            .iter()
            .enumerate()
            .map(|(index, option)| {
                let checked = self.question_checked.get(index).copied().unwrap_or(false);
                (question_option(question.multi, index + 1, option, checked), String::new())
            })
            .collect();
        if question.multi {
            rows.extend(self.question_extras.iter().map(|(text, checked)| (question_box(*checked, text), String::new())));
        }
        rows.push((
            format!("{}. {}", question.options.len() + 1, crate::i18n::text(QUESTION_CUSTOM)),
            crate::i18n::text(QUESTION_CUSTOM_NOTE).to_owned(),
        ));
        rows
    }

    /// Checks or unchecks row `index` of a multi question: an option, or a custom answer.
    fn question_toggle(&mut self, index: usize) {
        let options = self.question.as_ref().map_or(0, |question| question.options.len());
        if index < options {
            if let Some(checked) = self.question_checked.get_mut(index) { *checked = !*checked; }
        } else if let Some((_, checked)) = self.question_extras.get_mut(index - options) {
            *checked = !*checked;
        }
    }

    /// A custom answer of a multi question: the option it names is checked, or the
    /// text becomes a checked row after the options.
    fn question_add(&mut self, text: &str) {
        let Some(question) = &self.question else {
            return;
        };
        if let Some(index) = question.options.iter().position(|option| option == text) {
            if let Some(checked) = self.question_checked.get_mut(index) { *checked = true; }
        } else if let Some((_, checked)) = self.question_extras.iter_mut().find(|(known, _)| known == text) {
            *checked = true;
        } else { self.question_extras.push((text.to_owned(), true)); }
    }

    /// What Enter submits for a multi question: every checked option in order, then
    /// the checked custom answers; `None` while nothing is checked.
    fn question_answer(&self) -> Option<String> {
        let question = self.question.as_ref()?;
        let mut picked: Vec<&str> = question
            .options
            .iter()
            .zip(&self.question_checked)
            .filter(|(_, checked)| **checked)
            .map(|(option, _)| option.as_str())
            .collect();
        picked.extend(self.question_extras.iter().filter(|(_, checked)| *checked).map(|(text, _)| text.as_str()));
        (!picked.is_empty()).then(|| picked.join(", "))
    }

    /// The text of option `index` of the pending question.
    fn question_option(&self, index: usize) -> Option<String> {
        self.question.as_ref()?.options.get(index).cloned()
    }

    /// The keys of a pending question. In the list, ↑/↓ move over the options, the
    /// custom answers and the custom-input row; Enter picks, a digit picks or toggles
    /// its option, Space toggles (or opens the input on the custom row), Esc cancels
    /// and PgUp/PgDn page a long header. With the input open, characters build the
    /// answer, Enter submits it and Esc discards it. The draft is never touched, and
    /// Ctrl+C keeps its meaning of cancelling the job.
    fn answer(&mut self, key: KeyEvent) -> Action {
        if key.kind == KeyEventKind::Release || key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) {
            return Action::None;
        }
        let multi = self.question.as_ref().is_some_and(|question| question.multi);
        if let Some(input) = &mut self.question_input {
            match key.code {
                KeyCode::Char(c)
                    if !c.is_control() && input.chars().count() < QUESTION_INPUT_CHARS =>
                {
                    input.push(c)
                }
                KeyCode::Backspace => pop_grapheme(input),
                KeyCode::Enter if !input.trim().is_empty() => {
                    let typed = input.trim().to_owned();
                    self.question_input = None;
                    if !multi { return Action::Answer(Some(typed)); }
                    self.question_add(&typed);
                }
                KeyCode::Esc => self.question_input = None,
                _ => (),
            }
            return Action::None;
        }
        if key.kind == KeyEventKind::Repeat { return Action::None; }
        let (options, extras) = self.question.as_ref().map_or((0, 0), |question| {
            (question.options.len(), self.question_extras.len())
        });
        let custom = options + extras;
        match key.code {
            KeyCode::PageDown => { self.question_page = self.question_page.saturating_add(1); }
            KeyCode::PageUp => { self.question_page = self.question_page.saturating_sub(1); }
            KeyCode::Up | KeyCode::Down => {
                self.question_selected =
                    (self.question_selected + if key.code == KeyCode::Down { 1 } else { custom }) % (custom + 1);
            }
            KeyCode::Enter => {
                if self.question_selected == custom {
                    self.question_input = Some(String::new());
                } else if multi {
                    return self.question_answer().map_or(Action::None, |text| Action::Answer(Some(text)));
                } else {
                    return self
                        .question_option(self.question_selected)
                        .map_or(Action::None, |text| Action::Answer(Some(text)));
                }
            }
            KeyCode::Char(digit @ '1'..='9') => {
                let index = usize::from(digit as u8 - b'1');
                if index < options {
                    if multi {
                        self.question_toggle(index);
                    } else {
                        return self.question_option(index).map_or(Action::None, |text| Action::Answer(Some(text)));
                    }
                }
            }
            KeyCode::Char(' ') if multi => {
                if self.question_selected == custom {
                    self.question_input = Some(String::new());
                } else { self.question_toggle(self.question_selected); }
            }
            KeyCode::Esc => return Action::Answer(None),
            _ => (),
        }
        Action::None
    }

    fn key(&mut self, key: KeyEvent) -> Action {
        if key.kind == KeyEventKind::Release || (key.kind == KeyEventKind::Repeat && key.code == KeyCode::Enter) {
            return Action::None;
        }
        if self.approval.is_some() {
            return self.approve(key);
        }
        if self.question.is_some() {
            return self.answer(key);
        }
        if self.update.prompting() {
            return self.update.key(key);
        }
        if (self.board.open
            || (!self.has_modal_or_menu() && (self.draft.is_empty() || self.board.active())))
            && self.board.key(key)
        {
            return Action::None;
        }
        if std::mem::take(&mut self.paste_overflow) && key.code == KeyCode::Enter {
            return Action::None;
        }
        if let Some(wizard) = &mut self.connect {
            return match wizard.key(key, &mut self.selected) {
                Outcome::Keep => Action::None,
                Outcome::Cancel => {
                    self.connect = None;
                    self.selected = 0;
                    Action::None
                }
                Outcome::Save => Action::Connect,
            };
        }
        if let Some(panel) = self.mcp.as_mut() {
            return match panel.key(key, &mut self.selected) {
                Outcome::Keep => Action::None,
                Outcome::Cancel => {
                    self.mcp = None;
                    self.selected = 0;
                    Action::None
                }
                Outcome::Save => Action::None,
            };
        }
        if let Some(panel) = self.permissions.as_mut() {
            return match panel.key(key, &mut self.selected) {
                Outcome::Keep => Action::None,
                Outcome::Cancel => {
                    self.permissions = None;
                    self.selected = 0;
                    Action::None
                }
                Outcome::Save => {
                    let panel = self.permissions.take().unwrap();
                    self.selected = 0;
                    if panel.edit.is_none() || panel.choosing_auto {
                        let next = if panel.global_auto { "off" } else { "on" };
                        return Action::Preview(format!("/permissions global {next}"));
                    }
                    panel.saved.map_or(Action::None, |(permissions, notice)| {
                        Action::Permissions(permissions, notice, panel.edit == Some(Scope::Session))
                    })
                }
            };
        }
        if let Some(mut picker) = self.picker.take() {
            let reading = matches!(picker.kind, Pick::View(_) | Pick::Help { .. });
            let count = if reading { picker.entries().len() } else { picker.matches().len() };
            self.selected = self.selected.min(count.saturating_sub(1));
            let mut keep = true;
            match key.code {
                KeyCode::Esc if picker.kind == Pick::Session && !picker.query.is_empty() => {
                    picker.query.clear();
                    self.selected = 0;
                }
                KeyCode::Esc => keep = false,
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => keep = false,
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) && picker.filters_typing() => {
                    picker.query.clear();
                    self.selected = 0;
                }
                KeyCode::Enter if !reading => {
                    if let Some(choice) = picker.chosen(self.selected).cloned() {
                        if picker.kind == Pick::Skill {
                            let index = self.catalog.skills.iter().position(|skill| skill.name == choice.label);
                            let draft = match index {
                                Some(index) => match self.skill_word(index) {
                                    Some(word) => format!("/{word} "),
                                    None => format!("{} ", skill_ref(&self.catalog.skills[index].location)),
                                },
                                None => format!("/{} ", choice.label),
                            };
                            self.fill_draft(draft);
                            return Action::None;
                        }
                        if picker.kind == Pick::Plugins {
                            if let Some(skill) = choice.key.strip_prefix("skill:") {
                                self.fill_draft(format!("/{skill} "));
                                return Action::None;
                            }
                            if let Some(cmd) = choice.key.strip_prefix("cmd:") {
                                self.fill_draft(format!("/{cmd} "));
                                return Action::None;
                            }
                            let text = choice.key.clone();
                            self.remember_command(&text);
                            self.selected = 0;
                            return Action::Preview(text);
                        }
                        if picker.kind == Pick::Profile {
                            self.pick_effort_after_model = true;
                        }
                        let text = picker.command(&choice.key);
                        self.remember_command(&text);
                        self.selected = 0;
                        return Action::Preview(text);
                    }
                }
                KeyCode::Left | KeyCode::Right | KeyCode::Tab if matches!(picker.kind, Pick::Help { .. }) => {
                    let tab = match picker.kind {
                        Pick::Help { tab, .. } => tab,
                        _ => unreachable!("guarded above"),
                    };
                    picker.show_tab(tab.step(key.code != KeyCode::Left));
                    self.selected = 0;
                }
                KeyCode::Left | KeyCode::Right if count != 0 && matches!(picker.kind, Pick::Setting("/effort", _)) => {
                    self.selected = (self.selected + if key.code == KeyCode::Left { count - 1 } else { 1 }) % count;
                }
                KeyCode::Up | KeyCode::Down if count != 0 => {
                    self.selected = (self.selected + if key.code == KeyCode::Up { count - 1 } else { 1 }) % count;
                }
                KeyCode::PageUp | KeyCode::PageDown | KeyCode::Left | KeyCode::Right
                    if count != 0
                        && (matches!(key.code, KeyCode::PageUp | KeyCode::PageDown) || picker.kind == Pick::Session) =>
                {
                    let size = page_size(terminal::size().map_or(24, |(_, rows)| rows));
                    let pages = count.div_ceil(size);
                    let step = if matches!(key.code, KeyCode::PageUp | KeyCode::Left) { pages - 1 } else { 1 };
                    self.selected = ((self.selected / size + step) % pages) * size;
                }
                KeyCode::Backspace if picker.filters_typing() => {
                    pop_grapheme(&mut picker.query);
                    self.selected = 0;
                }
                KeyCode::Char(c)
                    if !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                        && !c.is_control()
                        && picker.filters_typing() =>
                {
                    picker.insert(&c.to_string());
                    self.selected = 0;
                }
                _ => (),
            }
            if keep {
                self.picker = Some(picker);
            } else { self.close_picker(picker); }
            return Action::None;
        }
        if let Some(s) = &mut self.search {
            match key.code {
                KeyCode::Esc => self.search = None,
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    s.query.clear();
                    s.index = 0;
                }
                KeyCode::Enter => {
                    let found = s.matches().nth(s.index).cloned();
                    self.search = None;
                    if let Some(prompt) = found {
                        self.draft = prompt;
                        self.cursor = self.draft.len();
                        self.selected = 0;
                        self.history_at = None;
                    }
                }
                KeyCode::Up => {
                    let n = s.matches().count();
                    s.index = (s.index + 1).min(n.saturating_sub(1));
                }
                KeyCode::Down => s.index = s.index.saturating_sub(1),
                KeyCode::Backspace => {
                    pop_grapheme(&mut s.query);
                    s.index = 0;
                }
                KeyCode::Char(c) if !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) => {
                    self.insert(&c.to_string())
                }
                _ => (),
            }
            return Action::None;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('a') => self.cursor = 0,
                KeyCode::Char('e') => self.cursor = self.draft.len(),
                KeyCode::Char('w') => {
                    let prefix = self.draft[..self.cursor].trim_end();
                    let start = prefix.trim_end_matches(|c: char| !c.is_whitespace()).len();
                    self.draft.drain(start..self.cursor);
                    self.cursor = start;
                    self.history_at = None;
                    self.selected = 0;
                    self.dismissed = false;
                }
                _ => {}
            }
            if key.code == KeyCode::Char('u') {
                self.history_at = None;
                self.draft.drain(..self.cursor);
                self.cursor = 0;
                self.selected = 0;
                self.dismissed = false;
                return Action::None;
            }
            if self.live && key.code == KeyCode::Char('r') { return Action::Run(Command::History); }
            return if key.code == KeyCode::Char('c') { self.handle_ctrl_c_idle() } else { Action::None };
        }
        if key.code != KeyCode::Esc {
            self.last_esc_at = None;
            self.last_ctrl_c_at = None;
            self.ephemeral_hint = None;
        }
        if self.scroll.is_some() && !matches!(key.code, KeyCode::PageUp | KeyCode::PageDown) {
            self.scroll = None;
            if matches!(key.code, KeyCode::End | KeyCode::Esc) { return Action::None; }
        }
        let visible = self.shown();
        if matches!(key.code, KeyCode::Char(_) | KeyCode::Backspace | KeyCode::Delete | KeyCode::Esc | KeyCode::Tab) {
            self.history_at = None;
        }
        let visible_count = self.count(&visible);
        match key.code {
            KeyCode::F(6) if self.live => return Action::Run(Command::Copy),
            KeyCode::BackTab if self.live && visible.is_none() => return Action::CycleMode,
            KeyCode::PageUp | KeyCode::PageDown if visible_count > 0 => {
                let size = page_size(terminal::size().map_or(24, |(_, rows)| rows));
                let pages = visible_count.div_ceil(size);
                let step = if key.code == KeyCode::PageUp { pages - 1 } else { 1 };
                self.selected = ((self.selected / size + step) % pages) * size;
            }
            KeyCode::PageUp | KeyCode::PageDown if self.scrollable => {
                let page = page_rows() as i32;
                return Action::Scroll(if key.code == KeyCode::PageUp { -page } else { page });
            }
            KeyCode::Esc if visible_count > 0 && matches!(visible, Some(Menu::Mention { .. })) => {
                self.dismissed = true;
                self.selected = 0;
                self.last_esc_at = Some(std::time::Instant::now());
            }
            KeyCode::Esc if matches!(visible, Some(Menu::Slash)) => {
                self.dismissed = true;
                self.selected = 0;
                self.last_esc_at = Some(std::time::Instant::now());
            }
            KeyCode::Esc => {
                self.last_ctrl_c_at = None;
                let now = std::time::Instant::now();
                let doubled = self.last_esc_at.is_some_and(|prev| {
                    now.saturating_duration_since(prev) <= std::time::Duration::from_millis(1200)
                });
                if !self.draft.is_empty() {
                    if doubled {
                        self.remember();
                        self.draft.clear();
                        self.cursor = 0;
                        self.selected = 0;
                        self.completed = false;
                        self.dismissed = false;
                        self.last_esc_at = None;
                        self.ephemeral_hint = None;
                    } else {
                        self.dismissed = true;
                        self.last_esc_at = Some(now);
                        self.ephemeral_hint = Some((crate::t!("再按一次 Esc 清空输入（并存入历史）").to_owned(), now));
                    }
                } else if doubled {
                    self.last_esc_at = None;
                    self.ephemeral_hint = None;
                    if self.live { return Action::Run(Command::History); }
                } else {
                    self.last_esc_at = Some(now);
                    self.ephemeral_hint = Some((crate::t!("再按一次 Esc 回溯历史").to_owned(), now));
                }
            }
            KeyCode::Backspace => {
                if let Some((previous, _)) = self.draft[..self.cursor].grapheme_indices(true).next_back() {
                    self.draft.drain(previous..self.cursor);
                    self.cursor = previous;
                }
                self.selected = 0;
                self.completed = false;
                self.menu_navigated = false;
                self.dismissed = false;
            }
            KeyCode::Delete => {
                self.selected = 0;
                self.completed = false;
                self.menu_navigated = false;
                self.dismissed = false;
                if let Some(c) = self.draft[self.cursor..].graphemes(true).next() {
                    self.draft.drain(self.cursor..self.cursor + c.len());
                }
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Home | KeyCode::End => {
                let previous = self.cursor;
                self.cursor = match key.code {
                    KeyCode::Left => self.draft[..self.cursor]
                        .grapheme_indices(true)
                        .next_back()
                        .map_or(0, |(i, _)| i),
                    KeyCode::Right => {
                        self.cursor
                            + self.draft[self.cursor..]
                                .graphemes(true)
                                .next()
                                .map_or(0, str::len)
                    }
                    KeyCode::Home => 0,
                    _ => self.draft.len(),
                };
                self.dismissed = false;
                if previous != self.cursor && matches!(visible, Some(Menu::Mention { .. })) {
                    self.selected = 0;
                }
            }
            KeyCode::Up | KeyCode::Down if visible_count > 0 => {
                self.selected =
                    (self.selected + if key.code == KeyCode::Up { visible_count - 1 } else { 1 }) % visible_count;
                self.menu_navigated = true;
            }
            KeyCode::Tab if visible.is_none() && !self.candidates().is_empty() => {
                self.dismissed = false;
                self.completed = false;
                self.selected = 0;
                self.menu_navigated = false;
            }
            // Shift+Enter edits the draft, even with a highlighted completion.
            KeyCode::Enter if key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.insert("\n");
                self.menu_navigated = false;
                self.dismissed = true;
            }
            KeyCode::Tab | KeyCode::Enter if visible_count > 0 => {
                let draft_has_space = self.draft.contains(char::is_whitespace);
                let selected_entry = self.candidates().get(self.selected).copied();
                let needs_arg = matches!(visible, Some(Menu::Slash))
                    && selected_entry.is_some_and(|entry| match entry {
                        Entry::Builtin(index) => command_requires_arg(self.commands()[index].0),
                        Entry::Subcommand(tbl, sub) => SUBCOMMANDS[tbl].1[sub].0.ends_with(' '),
                        _ => false,
                    });
                // If the user already typed a space (e.g. `/permissions mode` or `/permissions mode auto`)
                // and did NOT explicitly navigate the Level-2 dropdown, Enter submits their typed command
                // directly instead of hijacking it to a suggested subcommand (Tab completes suggestions).
                if matches!(visible, Some(Menu::Slash))
                    && key.code == KeyCode::Enter
                    && draft_has_space
                    && !self.menu_navigated
                    && !selected_entry.is_some_and(|e| self.name(e) == self.draft)
                {
                    self.remember();
                    self.selected = 0;
                    self.completed = false;
                    self.menu_navigated = false;
                    return Action::Preview(std::mem::take(&mut self.draft));
                }
                let confirmed =
                    match &visible {
                        Some(Menu::Slash) if key.code == KeyCode::Enter && !needs_arg => selected_entry
                            .and_then(|entry| {
                                // A skill answers to its directory as well as to its name:
                                // either spelling typed in full is submitted as typed.
                                if let Entry::Skill(index) = entry
                                    && matches!(self.resolve(&self.draft), Resolved::Skill(skill, "")
                                        if std::ptr::eq(skill, &self.catalog.skills[index]))
                                {
                                    return Some(Action::Preview(self.draft.clone()));
                                }
                                let name = self.name(entry);
                                // A unique read-only extension panel may appear twice under its
                                // singular/plural aliases. Never auto-run a fuzzy action or skill.
                                let panel_only = name == "/plugins" && !draft_has_space
                                    && self.candidates().iter().all(|candidate| matches!(candidate,
                                        Entry::Builtin(i) if matches!(self.commands()[*i].0,
                                            Command::Local("/plugins" | "/plugin"))));
                                (name == self.draft || panel_only).then_some(match entry {
                                    Entry::Builtin(_) if name.contains(' ') || name == "/verbose" => Action::Preview(name),
                                    Entry::Builtin(index) => Action::Run(self.commands()[index].0),
                                    Entry::Custom(_) | Entry::Skill(_) | Entry::Subcommand(_, _) => Action::Preview(name),
                                })
                            }),
                        Some(Menu::Mention { query, .. }) if key.code == KeyCode::Enter => {
                            let exact = self.mentions(query).get(self.selected).is_some_and(
                                |(label, _)| label.strip_prefix('@') == Some(query.as_str()),
                            );
                            exact.then(|| Action::Preview(self.draft.clone()))
                        }
                        _ => None,
                    };
                if let Some(action) = confirmed {
                    self.remember();
                    self.draft.clear();
                    self.selected = 0;
                    self.completed = false;
                    self.menu_navigated = false;
                    return action;
                }
                self.menu_navigated = false;
                self.complete_slash(self.selected, key.code == KeyCode::Tab || needs_arg);
            }
            KeyCode::Up | KeyCode::Down if self.draft.contains('\n') && self.history_at.is_none() => {
                let start = self.draft[..self.cursor].rfind('\n').map_or(0, |i| i + 1);
                let col = self.draft[start..self.cursor].width();
                let dest = if key.code == KeyCode::Up {
                    start.checked_sub(1).map(|end| self.draft[..end].rfind('\n').map_or(0, |i| i + 1))
                } else {
                    self.draft[self.cursor..].find('\n').map(|i| self.cursor + i + 1)
                };
                if let Some(line) = dest {
                    let text = self.draft[line..].split('\n').next().unwrap_or_default();
                    self.cursor = line + plain_byte_at_visual_col(text, usize::MAX, 0, col);
                }
            }
            KeyCode::Up | KeyCode::Down if !self.history.is_empty() => {
                if key.code == KeyCode::Up {
                    if self.history_at.is_none() { self.saved_draft = self.draft.clone(); }
                    self.history_at = Some(self.history_at.unwrap_or(self.history.len()).saturating_sub(1));
                } else if let Some(i) = self.history_at {
                    self.history_at = (i + 1 < self.history.len()).then_some(i + 1);
                } else { return Action::None; }
                self.draft = self.history_at.map_or_else(|| self.saved_draft.clone(), |i| self.history[i].clone());
                self.cursor = self.draft.len();
                self.completed = false;
            }
            KeyCode::Enter => {
                let was_completed = self.completed;
                self.selected = 0;
                self.completed = false;
                self.menu_navigated = false;
                if let Some((command, argument)) = self.parse(&self.draft)
                    && argument.is_empty()
                {
                    if command_requires_arg(command) {
                        let (name, _) = split(&self.draft);
                        let draft = format!("{name} ");
                        self.fill_draft(draft);
                        return Action::None;
                    }
                    if was_completed {
                        self.remember();
                        self.draft.clear();
                        return Action::Run(command);
                    }
                }
                self.remember();
                return Action::Preview(std::mem::take(&mut self.draft));
            }
            KeyCode::Char('?')
                if self.live
                    && self.draft.is_empty()
                    && !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                return Action::CheatSheet;
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::ALT) && !c.is_control() => {
                if self.draft.len() + c.len_utf8() <= 65_536 {
                    self.draft.insert(self.cursor, c);
                    self.cursor += c.len_utf8();
                }
                self.selected = 0;
                self.completed = false;
                self.menu_navigated = false;
                self.dismissed = false;
            }
            _ => (),
        }
        Action::None
    }
}

#[derive(Debug, PartialEq)]
enum Job {
    Swarm {
        id: String,
        prompt: String,
    },
    Turn {
        id: String,
        prompt: String,
    },
    Compact {
        id: String,
    },
    SideQuestion {
        prompt: String,
    },
    Plan {
        id: String,
        prompt: String,
    },
    Review {
        id: String,
        root: std::path::PathBuf,
    },
    /// One boosted turn; preserves session effort by default to protect Prompt Cache
    /// unless the model supports cache-safe effort (Responses/GPT-6) or `--effort` was given.
    Boost {
        id: String,
        prompt: String,
        effort: Option<crate::Effort>,
    },
}

impl Job {
    fn label(&self) -> String {
        match self {
            Self::Turn { .. } | Self::Swarm { .. } => crate::t!("思考中").to_owned(),
            Self::Compact { .. } => crate::t!("压缩中").to_owned(),
            Self::SideQuestion { .. } => crate::t!("旁问中").to_owned(),
            Self::Plan { .. } => crate::t!("规划中").to_owned(),
            Self::Review { .. } => crate::t!("审查中").to_owned(),
            Self::Boost { .. } => crate::t!("推进中").to_owned(),
        }
    }

    fn headline(&self) -> String {
        match self {
            Self::Turn { prompt, .. } | Self::Swarm { prompt, .. } => headline(prompt),
            Self::Compact { .. } => crate::t!("压缩会话").to_owned(),
            Self::SideQuestion { prompt } => { crate::t!("旁问：{}", headline(prompt)) }
            Self::Plan { prompt, .. } => crate::t!("规划：{}", headline(prompt)),
            Self::Review { .. } => crate::t!("审查当前改动").to_owned(),
            Self::Boost { prompt, .. } => { crate::t!("推进：{}", headline(prompt)) }
        }
    }
}

pub(crate) fn headline(text: &str) -> String {
    let first = text.lines().next().unwrap_or_default().replace(['\t', '\r'], " ");
    let first = first.trim();
    let mut shown: String = first.chars().filter(|c| !c.is_control()).take(60).collect();
    if first.chars().count() > 60 { shown.push('…'); }
    shown
}

fn session_title(text: &str) -> String {
    let title = headline(text);
    if title.is_empty() { crate::t!("新会话").to_owned() } else { title }
}

fn goal_prompt(task: &str) -> String {
    crate::t!(
        "【目标】{task}\n请把上述内容作为当前目标：先确认理解并拆解步骤，再逐步执行，最后汇报结果与未完成项。",
        task = task
    )
}

#[derive(Debug, PartialEq)]
enum Notice {
    Line(String),
    Status(String),
    Ignore,
}

fn classify(notice: &str) -> Notice {
    if notice.starts_with('✗') { return Notice::Line(safe(notice).trim_end().to_owned()); }
    let notice = safe(notice).replace(['\n', '\t'], " ");
    if notice.starts_with(['☐', '◐', '☑']) {
        Notice::Line(notice.trim_end().to_owned())
    } else if notice.starts_with("Working ·") || notice.starts_with("Finished after") {
        Notice::Ignore
    } else { Notice::Status(notice) }
}

struct Running {
    job: crate::engine::Engine,
    task: tokio::task::JoinHandle<std::result::Result<(), String>>,
    events: tokio::sync::mpsc::Receiver<Update>,
    notices: tokio::sync::mpsc::Receiver<String>,
    approvals: tokio::sync::mpsc::Receiver<crate::engine::Approval>,
    questions: tokio::sync::mpsc::Receiver<crate::engine::Question>,
    started: std::time::Instant,
    status: String,
}

struct BackgroundRun {
    // None holds only unstarted jobs until their session returns to the foreground.
    running: Option<Running>,
    queue: std::collections::VecDeque<Job>,
    pending_approval: Option<crate::engine::Approval>,
    pending_question: Option<crate::engine::Question>,
    notified_wait: bool,
}

impl Running {
    fn status_label(&self, queued: usize) -> String {
        let elapsed = self.started.elapsed();
        crate::t!("{} {}s · {} · 排队 {} · Ctrl+C 取消", spinner(elapsed), elapsed.as_secs(), self.status, queued)
    }
}

fn spinner(elapsed: std::time::Duration) -> char {
    const FRAMES: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
    FRAMES[(elapsed.as_millis() / 100 % 10) as usize]
}

impl Drop for Running {
    fn drop(&mut self) { self.task.abort(); }
}

fn user_line(out: &mut Screen<impl Write>, text: &str) -> io::Result<()> {
    match out.density.effective(out.width) {
        Density::Plain => return transcript(out, &safe(text)),
        Density::Rich => {
            // Emit one logical line per user newline without hard-splitting at
            // `out.width` or forcing a harsh solid background box, so zooming
            // reflows cleanly and matches AGY CLI on both dark and light themes.
            let mut result = String::from("\n");
            let mut label = if crate::i18n::current() == crate::i18n::Lang::En { "You   " } else { "你    " };
            for line in safe(text).lines() {
                result += &crate::render::paint("▎ ", 4, out.color);
                result += &styled(&format!("{label}{line}"), "1", out.color);
                result.push('\n');
                label = "      ";
            }
            return transcript(out, &result);
        }
        _ => (),
    }
    let prompt = styled("› ", "94", out.color);
    let body = styled(&safe(text).replace('\n', "\n  "), "1;97", out.color);
    transcript(out, &format!("\n{prompt}{body}"))
}

#[allow(clippy::too_many_arguments)]
fn cancel_for_session_switch<W: Write>(
    out: &mut Screen<W>,
    chat: &crate::Chat,
    running: &mut Option<Running>,
    queue: &mut std::collections::VecDeque<Job>,
    reply: &mut Reply,
    state: &mut State,
    peer: &mut SessionPeer,
) -> Result<()> {
    queue.clear();
    state.status.clear();
    state.clear_approval();
    state.clear_question();
    if let SessionPeer::Attached { client, remote_busy, remote_status, .. } = peer {
        if *remote_busy {
            client.cancel();
            *remote_busy = false;
        }
        remote_status.clear();
    }
    if let Some(mut active) = running.take() {
        let _ = active.job.try_cancel();
        reply.finish(out)?;
        let _ = chat.runtime.block_on(&mut active.task);
        // Dropping `active` closes and discards its `events`, `notices`, `approvals`,
        // and `questions` channels so stale old-turn events never leak into the new session.
    }
    if let SessionPeer::Host { broker, pending_approval_id, pending_question_id } = peer {
        *pending_approval_id = None;
        *pending_question_id = None;
        broker.publish(crate::broker::WireEvent::TurnDone);
    }
    Ok(())
}

// Check before creating a new session or fork so a blocked switch leaves no empty session.
fn check_queue_switch(chat: &crate::Chat, queue: &std::collections::VecDeque<Job>, peer: &SessionPeer) -> Result<()> {
    if !queue.is_empty() && (peer.remote_busy() || chat.id.is_none()) {
        return Err("仍有排队任务，暂时无法切换会话，请等待队列处理完毕".into());
    }
    Ok(())
}

/// Park local work under its original session; only an active turn continues in the background.
#[allow(clippy::too_many_arguments)]
fn park_for_session_switch<W: Write>(
    out: &mut Screen<W>,
    chat: &crate::Chat,
    running: &mut Option<Running>,
    queue: &mut std::collections::VecDeque<Job>,
    background_runs: &mut std::collections::HashMap<String, BackgroundRun>,
    reply: &mut Reply,
    state: &mut State,
    peer: &mut SessionPeer,
) -> Result<Option<String>> {
    if peer.remote_busy() {
        cancel_for_session_switch(out, chat, running, queue, reply, state, peer)?;
        return Ok(None);
    }
    if let Some(old_id) = chat.id.clone() && (running.is_some() || !queue.is_empty()) {
        reply.finish(out)?;
        state.status.clear();
        let pending_approval = state.clear_approval();
        let pending_question = state.clear_question();
        let old_queue = std::mem::take(queue);
        if let SessionPeer::Host { broker, pending_approval_id, pending_question_id } = peer {
            *pending_approval_id = None;
            *pending_question_id = None;
            broker.publish(crate::broker::WireEvent::TurnDone);
        }
        let short: String = old_id.chars().take(8).collect();
        let notice = if running.is_some() {
            format!("原会话 {short} 已转入后台继续执行（输入 /resume {short} 可随时切回）")
        } else {
            format!("原会话 {short} 保留 {} 项排队任务，输入 /resume {short} 继续", old_queue.len())
        };
        background_runs.insert(
            old_id,
            BackgroundRun { running: running.take(), queue: old_queue, pending_approval, pending_question, notified_wait: false },
        );
        return Ok(Some(notice));
    }
    if running.is_some() || !queue.is_empty() {
        cancel_for_session_switch(out, chat, running, queue, reply, state, peer)?;
    }
    Ok(None)
}

fn poll_background_runs<W: Write>(
    out: &mut Screen<W>,
    chat: &crate::Chat,
    background_runs: &mut std::collections::HashMap<String, BackgroundRun>,
) -> Result<bool> {
    let mut changed = false;
    for (id, bg) in background_runs.iter_mut() {
        let Some(active) = bg.running.as_mut() else { continue; };
        let short: String = id.chars().take(8).collect();
        for _ in 0..256 {
            if active.events.try_recv().is_err() { break; }
        }
        while active.notices.try_recv().is_ok() {}
        if bg.pending_approval.is_none()
            && let Ok(approval) = active.approvals.try_recv()
        {
            bg.pending_approval = Some(approval);
            if !bg.notified_wait {
                bg.notified_wait = true;
                line(out, &format!("后台会话 {short} 等待审批，输入 /resume {short} 切回处理"))?;
                changed = true;
            }
        }
        if bg.pending_question.is_none()
            && let Ok(question) = active.questions.try_recv()
        {
            bg.pending_question = Some(question);
            if !bg.notified_wait {
                bg.notified_wait = true;
                line(out, &format!("后台会话 {short} 等待回答，输入 /resume {short} 切回处理"))?;
                changed = true;
            }
        }
        if active.task.is_finished() && active.events.is_empty() {
            let result = chat.runtime.block_on(&mut active.task);
            bg.running = None;
            bg.pending_approval = None;
            bg.pending_question = None;
            match result {
                Ok(Ok(())) if !bg.queue.is_empty() => (),
                Ok(Ok(())) => { line(out, &format!("后台会话 {short} 已完成（/resume {short} 查看）"))?; }
                Ok(Err(error)) => { failure(out, &format!("后台会话 {short} 失败：{error}"))?; }
                Err(error) => { failure(out, &format!("后台会话 {short} 异常：{error}"))?; }
            }
            if !bg.queue.is_empty() {
                line(out, &format!("后台会话 {short} 仍有 {} 项排队任务，输入 /resume {short} 继续", bg.queue.len()))?;
            }
            changed = true;
        }
    }
    background_runs.retain(|_, bg| bg.running.is_some() || !bg.queue.is_empty());
    Ok(changed)
}

#[allow(clippy::too_many_arguments)]
fn resume_session<W: Write>(
    out: &mut Screen<W>,
    chat: &mut crate::Chat,
    argument: String,
    running: &mut Option<Running>,
    queue: &mut std::collections::VecDeque<Job>,
    background_runs: &mut std::collections::HashMap<String, BackgroundRun>,
    reply: &mut Reply,
    state: &mut State,
    peer: &mut SessionPeer,
) -> Result<()> {
    let sessions = chat.runtime.block_on(chat.store.list())?;
    let id = if argument.is_empty() || argument == "latest" {
        chat.runtime.block_on(chat.store.latest())?.ok_or_else(|| crate::t!("没有可恢复的会话"))?
    } else if sessions.iter().any(|(sid, _)| sid == &argument) {
        argument
    } else {
        let matches: Vec<&str> =
            sessions.iter().filter(|(sid, _)| sid.starts_with(&argument)).map(|(sid, _)| sid.as_str()).collect();
        if matches.len() == 1 { matches[0].to_owned() } else { argument }
    };
    let title = sessions
        .iter()
        .find(|(sid, _)| sid == &id)
        .map(|(_, t)| safe(t).replace(['\n', '\t'], " "))
        .unwrap_or_default();
    if chat.id.as_deref() == Some(id.as_str()) {
        line(out, &format!("当前已在会话：{}", safe(&id)))?;
        return Ok(());
    }
    check_queue_switch(chat, queue, peer)?;
    let messages = chat.runtime.block_on(chat.store.load(&id))?;
    // The load succeeded: from here on the switch happens. A running turn is parked
    // under the session it belongs to, while that is still the current one.
    let parked = if running.is_some() || !queue.is_empty() || peer.remote_busy() {
        park_for_session_switch(out, chat, running, queue, background_runs, reply, state, peer)?
    } else {
        None
    };
    chat.switch_after_park(Some(id.clone()), parked.is_some());
    reset_session_page(out, state, chat)?;
    if messages.is_empty() {
        line(out, crate::t!("该会话暂无历史消息（已切入，下一条消息将在此会话继续）"))?;
    } else {
        show_messages(out, &messages)?;
    }
    state.restore_checklist(chat, &messages);
    if let Some(bg) = background_runs.remove(&id) {
        *running = bg.running;
        *queue = bg.queue;
        if let Some(approval) = bg.pending_approval { state.open_approval(approval); }
        if let Some(question) = bg.pending_question {
            state.question_checked = vec![false; question.options.len()];
            state.question = Some(question);
        }
        if running.is_some() {
            line(out, &format!("已切回运行中会话：{}（后台任务仍在继续 · {} 条消息）", safe(&id), messages.len()))?;
        } else {
            line(out, &format!("已切回会话：{}（继续 {} 项排队任务）", safe(&id), queue.len()))?;
        }
    } else if !title.is_empty() {
        line(out, &format!("{} · {}（{} 条消息）", crate::t!("已恢复：{}", safe(&id)), clip(&title, 40), messages.len()))?;
    } else {
        line(out, &format!("{}（{} 条消息）", crate::t!("已恢复：{}", safe(&id)), messages.len()))?;
    }
    if let Some(notice) = parked { line(out, &notice)?; }
    state.idle = idle_status(crate::idle_label(Some(chat)), &chat.settings.sandbox_status());
    out.flush()?;
    Ok(())
}

/// `/fork`: the committed snapshot of the current session is copied into a new one
/// first, so nothing is parked unless the fork exists; a running turn is then parked
/// under the session it belongs to, while that is still the current one, and the page
/// opens on the fork with its history replayed.
#[allow(clippy::too_many_arguments)]
fn fork_session<W: Write>(
    out: &mut Screen<W>,
    chat: &mut crate::Chat,
    argument: &str,
    running: &mut Option<Running>,
    queue: &mut std::collections::VecDeque<Job>,
    background_runs: &mut std::collections::HashMap<String, BackgroundRun>,
    reply: &mut Reply,
    state: &mut State,
    peer: &mut SessionPeer,
) -> Result<()> {
    let source = chat.id.clone().ok_or_else(|| crate::t!("尚无当前会话"))?;
    check_queue_switch(chat, queue, peer)?;
    let forked = chat
        .runtime
        .block_on(chat.store.fork(&source, if argument.is_empty() { crate::t!("会话分支") } else { argument }))?;
    let replay = chat.runtime.block_on(chat.store.load(&forked))?;
    let parked = if running.is_some() || !queue.is_empty() || peer.remote_busy() {
        park_for_session_switch(out, chat, running, queue, background_runs, reply, state, peer)?
    } else {
        None
    };
    chat.switch_after_park(Some(forked.clone()), parked.is_some());
    reset_session_page(out, state, chat)?;
    show_messages(out, &replay)?;
    state.restore_checklist(chat, &replay);
    line(out, &crate::t!("已分叉会话：{new}", new = safe(&forked)))?;
    if let Some(notice) = parked { line(out, &notice)?; }
    Ok(())
}

/// `/new`: the session exists before anything is parked, so a failed create leaves a
/// running turn exactly where it is; it is then parked under the session it belongs to
/// and the page opens on the new session.
#[allow(clippy::too_many_arguments)]
fn new_session<W: Write>(
    out: &mut Screen<W>,
    chat: &mut crate::Chat,
    argument: &str,
    running: &mut Option<Running>,
    queue: &mut std::collections::VecDeque<Job>,
    background_runs: &mut std::collections::HashMap<String, BackgroundRun>,
    reply: &mut Reply,
    state: &mut State,
    peer: &mut SessionPeer,
) -> Result<()> {
    check_queue_switch(chat, queue, peer)?;
    let id = chat.runtime.block_on(chat.store.create(&session_title(argument)))?;
    let parked = if running.is_some() || !queue.is_empty() || peer.remote_busy() {
        park_for_session_switch(out, chat, running, queue, background_runs, reply, state, peer)?
    } else {
        None
    };
    chat.switch_after_park(Some(id.clone()), parked.is_some());
    reset_session_page(out, state, chat)?;
    line(out, &crate::t!("新会话：{}", safe(&id)))?;
    if let Some(notice) = parked { line(out, &notice)?; }
    Ok(())
}

fn get_or_create_session(chat: &mut crate::Chat, schedule: &mut BoundSchedule, text: &str) -> Result<String> {
    if let Some(id) = &chat.id { return Ok(id.clone()); }
    let id = chat.runtime.block_on(chat.store.create(&session_title(text)))?;
    // Only a first turn materializes an anonymous session; explicit switches never inherit timers.
    schedule.materialize(&ScheduleScope::of(chat), &id);
    chat.id = Some(id.clone());
    Ok(id)
}

pub(crate) fn command_busy(command: Command, local: bool, remote: bool) -> bool {
    local || (remote && command != Command::Local("/diff"))
}

// A parked queue can only be resumed in its owning workspace. Do not
// strand it in the old store or silently kill it when changing projects.
fn workspace_command(
    out: &mut Screen<impl Write>, state: &mut State, chat: &mut crate::Chat,
    name: &str, argument: &str, busy: bool,
    parked: &std::collections::HashMap<String, BackgroundRun>,
) -> Result<()> {
    if !parked.is_empty() {
        return Err("仍有后台会话，请用 /tasks 查看并 /resume 处理后再切换项目".into());
    }
    let notice = crate::commands::execute(chat, name, argument, busy)?;
    reset_session_page(out, state, chat)?;
    line(out, &notice)?;
    Ok(())
}

fn extra(out: &mut Screen<impl Write>, chat: &mut crate::Chat, name: &str, argument: &str, busy: bool) -> Result<()> {
    let text = crate::commands::execute(chat, name, argument, busy)?;
    if !text.is_empty() { line(out, &text)?; }
    Ok(())
}

/// Refreshes the session state that depends on workspace trust: the cached
/// custom-command/skill catalog and the selected agent definition.
fn refresh_trust_dependents(chat: &mut crate::Chat, state: &mut State) -> Result<()> {
    state.catalog = Catalog::load(&chat.settings.root, chat.settings.tools.as_ref());
    crate::commands::refresh_active_agent(chat)
}

/// Runs `/trust` and refreshes the session state that depends on workspace trust:
/// the custom-command/skill catalog and the selected workspace agent. A revoke
/// error still refreshes because the failed policy write may already have
/// tightened the effective permissions or invalidated the trust file.
fn handle_trust_command<W: Write>(
    out: &mut Screen<W>,
    chat: &mut crate::Chat,
    state: &mut State,
    argument: &str,
    busy: bool,
) -> Result<()> {
    let result = extra(out, chat, "/trust", argument, busy);
    let refresh = if matches!(argument.trim(), "allow" | "on" | "revoke" | "off") {
        Some(refresh_trust_dependents(chat, state))
    } else {
        None
    };
    result?;
    if let Some(Err(error)) = refresh {
        failure(out, &error.to_string())?;
    }
    Ok(())
}

fn apply_permissions_action<W: Write>(
    out: &mut Screen<W>,
    chat: &mut crate::Chat,
    state: &mut State,
    permissions: crate::permissions::Permissions,
    notice: &str,
    session: bool,
) -> Result<()> {
    if let Some(id) = &chat.id { chat.engine.clear_grants(id); }
    chat.settings.session_policy = session;
    chat.preset = None;
    chat.settings.set_permissions(permissions);
    chat.engine = chat.engine.clone().options(&chat.settings);
    let refresh = refresh_trust_dependents(chat, state);
    state.status.clear();
    state.idle = crate::idle_label(Some(chat));
    line(out, notice)?;
    if let Err(error) = refresh {
        failure(out, &error.to_string())?;
    }
    Ok(())
}

/// `/editor` and `/terminal`: the terminal is suspended while the user's editor or shell
/// runs in the foreground of it, from `root`. The draft becomes what the editor leaves in
/// its file; the shell changes nothing. Neither sends anything.
fn child(
    terminal: &Terminal,
    out: &mut Screen<impl Write>,
    state: &mut State,
    root: &Path,
    command: Command,
) -> io::Result<()> {
    if command == Command::Editor {
        let mut editor = crate::commands::editor().map_err(io::Error::other)?;
        editor.current_dir(root);
        let file = EditorFile::create(&state.draft)?;
        editor.arg(file.path());
        let result = terminal.suspend(out, state, || foreground(&mut editor));
        return edited(out, state, file, result);
    }
    let mut shell = std::process::Command::new(crate::platform::interactive_shell());
    shell.current_dir(root);
    match terminal.suspend(out, state, || foreground(&mut shell)) {
        Ok(Exited::Code(0)) => line(out, crate::t!("已返回 Lyon。")),
        Ok(Exited::Code(code)) => failure(out, &crate::t!("终端以 {code} 退出。", code = code)),
        #[cfg(unix)]
        Ok(Exited::Stopped) => line(out, crate::t!("终端被挂起，已结束。")),
        Err(error) => failure(out, &crate::t!("无法启动终端：{error}", error = error)),
    }
}

/// The soft reply to a slash name no command answers to: the nearest few of the table's
/// names and of the catalog's custom commands, when some are near enough.
fn unknown(name: &str, table: &[(Command, &str, &str)], catalog: &Catalog) -> String {
    let mut names: Vec<String> = table.iter().map(|(_, name, _)| (*name).to_owned()).collect();
    names.extend(catalog.custom.iter().map(|custom| format!("/{}", custom.name)));
    crate::commands_catalog::unknown(name, &names)
}

/// The prompt `/skills` and `/<skill>` fill the draft with or send: the skill's name and
/// its file, then the arguments.
fn skill_prompt(name: &str, _path: &str, argument: &str) -> String {
    let arg = argument.trim();
    if arg.is_empty() {
        format!("/{name}")
    } else {
        format!("/{name} {arg}")
    }
}

fn load_skill_exact(tools: &crate::tools::Tools, skill: &crate::context::Skill) -> Option<String> {
    if skill.is_builtin() {
        return crate::context::load_skill(tools, &skill.dir).ok();
    }
    let path = Path::new(&skill.location);
    let file = if path.is_absolute() {
        crate::platform::open_absolute(path).ok()?
    } else {
        tools.open(&skill.location).ok()??
    };
    let (bytes, over) = crate::tools::read_up_to(&file, 1024 * 1024).ok()?;
    if over { return None; }
    String::from_utf8(bytes).ok()
}

fn expand_skill_turn(chat: &crate::Chat, skill: &crate::context::Skill, argument: &str) -> String {
    let tools = chat
        .settings
        .tools
        .clone()
        .unwrap_or_else(|| crate::tools::Tools::new(&chat.settings.root, false, false).unwrap());
    let arg = argument.trim();
    let task_line = if arg.is_empty() {
        crate::t!("请直接按此技能规范协助处理当前工作区任务。").to_owned()
    } else {
        arg.to_owned()
    };
    match load_skill_exact(&tools, skill) {
        Some(body) => format!(
            "[Skill: {}]\n{}\n\n{}",
            skill.name,
            body.trim(),
            task_line
        ),
        None => format!("/{} {}", skill.name, task_line),
    }
}

/// What a command says when there is no session yet, in place of the failure each one
/// would otherwise report; `None` for the commands that need no session.
fn empty_session(command: Command, compact_bytes: usize) -> Option<String> {
    Some(match command {
        Command::Local("/usage" | "/stats" | "/cost") => {
            crate::commands::stats_line(0, 0, &crate::model::Usage::default(), 0)
        }
        Command::Local("/context") => crate::commands::context_line(0, 0, compact_bytes),
        Command::Local("/tasks") => crate::t!("当前暂无任务清单").to_owned(),
        Command::Timeline
        | Command::History
        | Command::Copy
        | Command::Compact
        | Command::Local("/undo" | "/redo" | "/export" | "/fork" | "/rename") => {
            crate::t!("当前还没有对话记录，发送一条消息后即可使用").to_owned()
        }
        _ => return None,
    })
}

/// `/reload`: rereads what the session caches, from the configuration directory for the
/// hooks, agents and models and from the project for the commands and skills. Nothing
/// replaces anything until every source was read: the models first, then the hooks and
/// agents, and the catalog last. A failing read is reported with the previous hooks,
/// agents and catalog all in place. The line reports real counts.
fn reload(chat: &mut crate::Chat, catalog: &mut Catalog) -> Result<String> {
    let models = crate::profiles::choices()?.len();
    let agents =
        crate::commands::reload(chat, crate::hooks::path().ok().as_deref(), crate::agents::global_dir().ok().as_deref())?;
    *catalog = Catalog::load(&chat.settings.root, chat.settings.tools.as_ref());
    Ok(reloaded(models, catalog.skills.len(), agents, catalog.custom.len()))
}

/// The `/reload` report: how many of each the session can see after rereading.
fn reloaded(models: usize, skills: usize, agents: usize, custom: usize) -> String {
    crate::t!(
        "已重载配置：{models} 模型 · {skills} 技能 · {agents} Agent · {custom} 自定义命令",
        models = models,
        skills = skills,
        agents = agents,
        custom = custom
    )
}

/// Queues `text` as a user turn; a full queue keeps it in the draft instead.
enum SessionPeer {
    None,
    Host {
        broker: crate::broker::SessionHost,
        pending_approval_id: Option<u64>,
        pending_question_id: Option<u64>,
    },
    Attached {
        client: crate::broker::SessionClient,
        pending_approval_id: Option<u64>,
        pending_question_id: Option<u64>,
        remote_busy: bool,
        remote_status: String,
    },
}

fn cancel_turn(
    out: &mut Screen<impl Write>, chat: &crate::Chat, running: &mut Option<Running>,
    reply: &mut Reply, state: &mut State, peer: &mut SessionPeer, discard_tools: bool,
) -> Result<()> {
    if let SessionPeer::Attached { client, remote_busy: true, .. } = peer {
        client.cancel();
        return Ok(());
    }
    let Some(mut active) = running.take() else { return Ok(()) };
    if active.task.is_finished() || !active.job.try_cancel() {
        *running = Some(active);
        return Ok(());
    }
    to_bottom(out, state)?;
    close_menu(out, state)?;
    out.restore()?;
    if discard_tools { reply.clear_pending_tools(); }
    reply.finish(out)?;
    match chat.runtime.block_on(&mut active.task) {
        Ok(Err(error)) if error != "已取消" => peer.report_error(out, error)?,
        Err(e) if !e.is_cancelled() => peer.report_error(out, e.to_string())?,
        _ => {
            let msg = crate::t!("已取消当前任务。");
            if let SessionPeer::Host { broker, .. } = peer {
                broker.publish(crate::broker::WireEvent::Line { text: msg.to_owned() });
            }
            line(out, msg)?;
        }
    }
    peer.finish_turn(state, Vec::new());
    Ok(())
}

impl SessionPeer {
    fn set_effort(&self, effort: crate::Effort) {
        if let Self::Attached { client, .. } = self {
            client.set_effort(effort);
        }
    }

    fn report_error(&self, out: &mut Screen<impl Write>, text: String) -> io::Result<()> {
        if let Self::Host { broker, .. } = self {
            broker.publish(crate::broker::WireEvent::Error { text: text.clone() });
        }
        failure(out, &text)
    }

    fn finish_turn(&mut self, state: &mut State, mut history: Vec<crate::engine::Snapshot>) {
        if let Self::Host { broker, pending_approval_id, pending_question_id } = self {
            *pending_approval_id = None;
            *pending_question_id = None;
            broker.publish(crate::broker::WireEvent::TurnDone);
        }
        history.retain(|agent| agent.status != "running");
        state.board = board::Board::default();
        state.board.update(history);
        state.status.clear();
        state.turn_active = false;
        state.task_steps.clear();
        state.checklist.clear();
        state.activity.clear_tools();
        state.clear_approval();
        state.clear_question();
    }

    fn session_id(&self) -> Option<&str> {
        match self {
            Self::None => None,
            Self::Host { broker, .. } => Some(broker.session_id()),
            Self::Attached { client, .. } => Some(client.session_id()),
        }
    }

    fn is_attached(&self) -> bool { matches!(self, Self::Attached { .. }) }

    fn remote_busy(&self) -> bool { matches!(self, Self::Attached { remote_busy: true, .. }) }
}

fn sync_session_peer(
    peer: &mut SessionPeer,
    session_id: Option<&str>,
    runtime: &tokio::runtime::Handle,
    out: &mut Screen<impl Write>,
) -> io::Result<()> {
    if peer.session_id() == session_id { return Ok(()); }
    *peer = SessionPeer::None;
    let Some(id) = session_id else {
        return Ok(());
    };
    if let Some(client) = crate::broker::SessionClient::try_attach(id, runtime) {
        let host_ver = client.host_version().map(str::to_owned);
        let host_pid = client.host_pid();
        *peer = SessionPeer::Attached {
            client,
            pending_approval_id: None,
            pending_question_id: None,
            // Wait for the host's initial state snapshot before allowing idle-only edits.
            remote_busy: true,
            remote_status: String::new(),
        };
        line(out, "已连接到活跃会话（多终端实时同步中）")?;
        let cur = env!("CARGO_PKG_VERSION");
        if host_ver.as_deref() != Some(cur) {
            let ver = host_ver.as_deref().unwrap_or("<0.31.2");
            let pid_note = host_pid.map(|p| format!(" · PID {p}")).unwrap_or_default();
            line(
                out,
                &format!(
                    "⚠ 当前会话由不同版本宿主进程托管（宿主 {ver}{pid_note}，当前客户端 {cur}）；若刚升级请退出旧宿主后重连。"
                ),
            )?;
        }
    } else if let Some(broker) = crate::broker::SessionHost::start(id, runtime) {
        *peer = SessionPeer::Host { broker, pending_approval_id: None, pending_question_id: None };
    }
    Ok(())
}

fn enqueue(
    out: &mut Screen<impl Write>,
    state: &mut State,
    chat: &mut crate::Chat,
    schedule: &mut BoundSchedule,
    queue: &mut std::collections::VecDeque<Job>,
    peer: &mut SessionPeer,
    text: String,
) -> Result<()> {
    if let SessionPeer::Attached { client, .. } = peer {
        if !client.submit(text.clone()) {
            state.draft = text;
            state.cursor = state.draft.len();
            failure(out, crate::t!("宿主队列已满或连接已断开；输入已保留，请稍后重试。"))?;
        }
        return Ok(());
    }
    if queue.len() >= 8 {
        state.draft = text;
        state.cursor = state.draft.len();
        failure(out, crate::t!("队列已满（8）；输入已保留，请稍后发送。"))?;
        return Ok(());
    }
    let prompt_copy = text.clone();
    queue_job(out, chat, schedule, queue, text, |id, prompt| Job::Turn { id, prompt })?;
    sync_session_peer(peer, chat.id.as_deref(), &chat.runtime, out)?;
    if let SessionPeer::Host { broker, .. } = peer {
        broker.publish(crate::broker::WireEvent::Prompt { text: prompt_copy });
    }
    Ok(())
}

/// Queues a turn after the room check: the session it belongs to, the line the user
/// sees for it, and the job the queue holds, built from the session and that line.
fn queue_job(
    out: &mut Screen<impl Write>,
    chat: &mut crate::Chat,
    schedule: &mut BoundSchedule,
    queue: &mut std::collections::VecDeque<Job>,
    text: String,
    job: impl FnOnce(String, String) -> Job,
) -> Result<()> {
    let id = get_or_create_session(chat, schedule, &text)?;
    user_line(out, &text)?;
    // The engine already holds the `-f` files for this turn; a later rebuild
    // (`/models`, `/connect`, `/cd`) must not attach them a second time.
    chat.settings.files.clear();
    queue.push_back(job(id, text));
    Ok(())
}

/// `/swarm <任务>`: without a task, the usage line. Otherwise the task is queued as one
/// multi-agent collaboration turn, shown as `协作：任务`; a full queue refuses like the
/// other queued commands, without touching the draft.
fn swarm(
    out: &mut Screen<impl Write>,
    chat: &mut crate::Chat,
    schedule: &mut BoundSchedule,
    queue: &mut std::collections::VecDeque<Job>,
    argument: &str,
) -> Result<()> {
    let trimmed = argument.trim();
    let task: std::borrow::Cow<'_, str> = if trimmed.is_empty() {
        if chat.id.is_none() { return Err(crate::t!("用法：/swarm 任务").into()); }
        std::borrow::Cow::Owned(crate::t!("继续推进当前会话中的任务").to_owned())
    } else {
        std::borrow::Cow::Borrowed(trimmed)
    };
    if queue.len() >= 8 { return Err(crate::t!("队列已满（8）").into()); }
    let id = get_or_create_session(chat, schedule, &task)?;
    user_line(out, &crate::t!("协作：{task}", task = task))?;
    chat.settings.files.clear();
    queue.push_back(Job::Swarm { id, prompt: crate::commands::swarm_prompt(&task) });
    Ok(())
}

fn parse_boost_args(argument: &str) -> Result<(Option<crate::Effort>, &str)> {
    let trimmed = argument.trim();
    if let Some(rest) = trimmed.strip_prefix("--effort")
        && (rest.is_empty() || rest.starts_with(char::is_whitespace) || rest.starts_with('='))
    {
        let rest = rest.trim_start();
        let (val, task) = if let Some(after_eq) = rest.strip_prefix('=') {
            match after_eq.split_once(char::is_whitespace) {
                Some((v, t)) => (v.trim(), t.trim()),
                None => (after_eq.trim(), ""),
            }
        } else {
            match rest.split_once(char::is_whitespace) {
                Some((v, t)) => (v.trim(), t.trim()),
                None => (rest.trim(), ""),
            }
        };
        let Some(effort) = crate::Effort::parse_flexible(val) else {
            return Err(crate::t!("用法：/boost [--effort none|minimal|low|medium|high|xhigh|max] <任务>").into());
        };
        return Ok((Some(effort), task));
    }
    Ok((None, trimmed))
}

/// `/boost [--effort <level>] <任务>`: protects Prompt Cache by preserving the session's
/// current reasoning effort by default on models whose effort switch alters prefix/system
/// prompts (e.g. DeepSeek/Chat), while automatically upgrading to `high` on Responses /
/// GPT-6 Astra routes that send a stable `prompt_cache_key`.
fn boost(
    out: &mut Screen<impl Write>,
    chat: &mut crate::Chat,
    schedule: &mut BoundSchedule,
    queue: &mut std::collections::VecDeque<Job>,
    argument: &str,
) -> Result<()> {
    let (explicit_effort, task) = parse_boost_args(argument)?;
    if task.is_empty() {
        return line(out, crate::t!("用法：/boost [--effort none|minimal|low|medium|high|xhigh|max] <任务>")).map_err(Into::into);
    }
    if queue.len() >= 8 { return Err(crate::t!("队列已满（8）").into()); }
    let cache_safe = chat.engine.model().supports_cache_safe_effort();
    let agent_effort = chat.engine.agent().and_then(|agent| agent.effort);
    let chosen_effort = if agent_effort.is_some() {
        None
    } else if let Some(e) = explicit_effort {
        Some(e)
    } else if cache_safe {
        Some(crate::Effort::High)
    } else {
        None
    };
    let prompt = crate::commands::boost_prompt(task);
    queue_job(out, chat, schedule, queue, crate::t!("推进：{task}", task = task), move |id, _| Job::Boost {
        id,
        prompt,
        effort: chosen_effort,
    })?;
    if let Some(effort) = agent_effort {
        let effort = crate::label(effort);
        line(out, &crate::t!("当前 Agent 固定 effort {effort}，本次推进按 {effort} 运行。", effort = effort))?;
    } else if let Some(e) = explicit_effort {
        if !cache_safe && e != chat.settings.effort {
            let e_lbl = crate::label(e);
            line(
                out,
                &crate::t!(
                    "⚠ 当前模型切换推理强度可能破坏 Prompt Cache 并增加计费，已按显式参数使用 --effort {effort}。",
                    effort = e_lbl
                ),
            )?;
        }
    } else if !cache_safe {
        let cur = crate::label(chat.settings.effort);
        line(
            out,
            &crate::t!(
                "为保护 Prompt Cache，本次 /boost 保留当前推理强度（{effort}）；如需强制提升请用 /boost --effort high <任务>。",
                effort = cur
            ),
        )?;
    }
    Ok(())
}

/// `/copy [N]`: no argument selects the latest reply; `N` counts back from it.
fn copy_index(argument: &str) -> Result<usize> {
    match argument.trim() {
        "" => Ok(1),
        text => text
            .parse::<usize>()
            .ok()
            .filter(|n| *n >= 1 && text.bytes().all(|b| b.is_ascii_digit()))
            .ok_or_else(|| crate::t!("用法：/copy [last|code|thinking|all|N|file [N]]").into()),
    }
}

fn nth_final(messages: &[serde_json::Value], n: usize) -> Option<usize> {
    messages.iter().enumerate().rev()
        .filter(|(_, m)| m["role"] == "assistant" && m.get("lyon_interruption").is_none())
        .filter(|(_, m)| m["tool_calls"].as_array().is_none_or(Vec::is_empty))
        .filter(|(_, m)| m["content"].as_str().is_some_and(|s| !s.trim().is_empty()))
        .nth(n.saturating_sub(1)).map(|(i, _)| i)
}

fn nth_reply(messages: &[serde_json::Value], n: usize) -> Option<&str> {
    messages[nth_final(messages, n)?]["content"].as_str()
}

fn copy_mode(arg: &str) -> &'static str {
    match arg.trim() {
        "" | "on" | "off" | "classic" | "clean" | "status" => crate::t!("完整复制排版：开"),
        _ => crate::t!("用法：/copy-mode [on|off|status]"),
    }
}

fn copy_payload(messages: &[serde_json::Value], arg: &str, visible: bool) -> Result<String> {
    let arg = arg.trim();
    let n = match arg {
        "last" | "thinking" | "code" | "all" => 1,
        _ => copy_index(arg)?,
    };
    let end = nth_final(messages, n).ok_or_else(|| crate::t!("没有可复制的回复"))?;
    let answer = messages[end]["content"].as_str().unwrap();
    let text = match arg {
        "code" => crate::render::last_code(answer).filter(|s| !s.trim().is_empty())
            .ok_or_else(|| crate::t!("没有可复制的完整代码块"))?.to_owned(),
        "thinking" | "all" => {
            let start = messages[..end].iter().rposition(|m| m["role"] == "user").map_or(0, |i| i + 1);
            let mut parts = Vec::new();
            for m in &messages[start..=end] {
                if m["role"] != "assistant" || m.get("lyon_interruption").is_some() { continue; }
                if visible && let Some(t) = m["lyon_thinking"].as_str().filter(|s| !s.trim().is_empty()) {
                    parts.push(t);
                }
                if arg == "all" && let Some(t) = m["content"].as_str().filter(|s| !s.trim().is_empty()) {
                    parts.push(t);
                }
            }
            if arg == "all" { parts.join("\n\n") }
            else { parts.pop().ok_or_else(|| crate::t!("没有可复制的思考过程"))?.to_owned() }
        }
        _ => answer.to_owned(),
    };
    if text.char_indices().any(|(i,c)| c.is_control() && !matches!(c, '\t' | '\n')
        && !(c == '\r' && text[i+1..].starts_with('\n'))) {
        return Err(crate::t!("原文含不安全的控制字符，未复制").into());
    }
    Ok(text)
}

fn copy_to<W: Write>(writer: &mut W, text: &str, mode: &str, local: bool, osc: bool,
    native: impl FnOnce(&str) -> bool) -> Result<&'static str> {
    if matches!(mode, "auto" | "native") && local && native(text) {
        return Ok(crate::t!("已复制到系统剪贴板。"));
    }
    if matches!(mode, "auto" | "osc52") && osc {
        if text.len() > 74_000 { return Err(crate::t!("回复超过终端复制上限，可用 /copy file 保存完整回复。").into()); }
        execute!(writer, crossterm::clipboard::CopyToClipboard::to_clipboard_from(text))
            .map_err(|_| crate::t!("复制失败，可用 /copy file 保存完整回复。"))?;
        return Ok(crate::t!("已向终端发送复制请求。"));
    }
    Err(crate::t!("系统剪贴板不可用，可用 /copy file 保存完整回复。").into())
}

fn clipboard(out: &mut Screen<impl Write>, text: &str) -> Result<&'static str> {
    use std::io::IsTerminal;
    let mode = std::env::var("LYON_CLIPBOARD").unwrap_or_else(|_| "auto".into());
    // SSH is what keeps a local clipboard program out (it would write to the remote
    // display); a multiplexer such as tmux forwards OSC 52 to the outer terminal itself.
    let local = ["SSH_CLIENT", "SSH_CONNECTION", "SSH_TTY"].iter().all(|k| std::env::var_os(k).is_none());
    let osc = io::stdout().is_terminal();
    let desktop = cfg!(any(windows, target_os = "macos"))
        || std::env::var_os("DISPLAY").is_some() || std::env::var_os("WAYLAND_DISPLAY").is_some();
    let native_first = desktop || mode == "native";
    let result = copy_to(&mut out.writer, text, &mode, local && native_first, osc, copy_reply);
    if result.is_err() && mode == "auto" && local && !native_first && copy_reply(text) {
        return Ok(crate::t!("已复制到系统剪贴板。"));
    }
    result
}

/// What a clipboard program did with the text.
#[derive(Debug, PartialEq)]
enum Clip {
    Exited(bool),
    Missing,
    Stuck,
    Serving,
}

/// Copies through the first program that accepts the text: exit status 0, or still
/// running after the wait (wl-copy and xsel stay alive to serve the clipboard).
#[cfg(unix)]
fn local_copy(text: &str, programs: &[&[&str]]) -> bool {
    programs.iter().any(|program| matches!(copy_with(program, text), Clip::Exited(true) | Clip::Serving))
}

fn copy_with(program: &[&str], text: &str) -> Clip {
    enum Phase {
        Spawned(u32),
        Failed(std::io::ErrorKind),
        Written,
        Exited(bool),
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let text = text.to_owned();
    let program: Vec<String> = program.iter().map(|word| word.to_string()).collect();
    std::thread::spawn(move || {
        let mut child = match std::process::Command::new(&program[0])
            .args(&program[1..])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            Ok(child) => child,
            Err(error) => {
                let _ = tx.send(Phase::Failed(error.kind()));
                return;
            }
        };
        let _ = tx.send(Phase::Spawned(child.id()));
        let mut stdin = child.stdin.take().unwrap();
        let written = stdin.write_all(text.as_bytes()).and_then(|()| stdin.flush());
        drop(stdin);
        if written.is_ok() { let _ = tx.send(Phase::Written); }
        let status = child.wait().is_ok_and(|status| status.success());
        let _ = tx.send(Phase::Exited(status));
    });
    let deadline = std::time::Instant::now() + CLIPBOARD_WAIT;
    let left = || deadline.saturating_duration_since(std::time::Instant::now());
    match rx.recv_timeout(CLIPBOARD_WAIT) {
        Ok(Phase::Spawned(pid)) => match rx.recv_timeout(left()) {
            Ok(Phase::Written) => match rx.recv_timeout(left()) {
                Ok(Phase::Exited(status)) => Clip::Exited(status),
                _ => Clip::Serving,
            },
            Ok(Phase::Exited(status)) => Clip::Exited(status),
            // Still writing after the whole window: the program never read its stdin.
            _ => {
                crate::platform::kill(pid);
                Clip::Stuck
            }
        },
        Ok(Phase::Failed(std::io::ErrorKind::NotFound)) => Clip::Missing,
        Ok(_) => Clip::Exited(false),
        Err(_) => Clip::Exited(false),
    }
}

fn help_lines(state: &State, query: &str) -> Vec<String> {
    let query = query.trim();
    let table = state.commands();
    let matches: Vec<&(Command, &str, &str)> = if query.is_empty() {
        if state.snapshot { table.iter().collect() } else { table[..DEFAULT_HELP_COUNT].iter().collect() }
    } else {
        let lower = query.to_lowercase();
        table
            .iter()
            .filter(|(_, name, description)| {
                name.to_lowercase().contains(&lower)
                    || subsequence_score(&lower, name).is_some()
                    || command_description(name, description).to_lowercase().contains(&lower)
            })
            .collect()
    };
    let mut lines: Vec<String> =
        matches.iter().map(|(_, name, description)| format!("{name}  {}", command_description(name, description))).collect();
    if query.is_empty() && !state.snapshot && table.len() > DEFAULT_HELP_COUNT {
        let hidden = table.len() - DEFAULT_HELP_COUNT;
        lines.push(crate::t!("另有 {} 条命令未列出；输入 /help 关键词 筛选，/help / 列出全部。", hidden));
    }
    if lines.is_empty() { lines.push(crate::t!("没有匹配“{query}”的命令。", query = query)); }
    lines
}

/// The `general` tab of the help panel: which Lyon this is, what it talks to
/// and where it runs. Without a live session the rows describe the preview.
fn help_general(chat: Option<&crate::Chat>) -> Vec<String> {
    let version = env!("CARGO_PKG_VERSION");
    let mut lines = vec![crate::t!("Lyon {} · 在终端读写代码、运行命令的编码助手", version)];
    match chat {
        Some(chat) => {
            let agent = chat.settings.agent.as_ref().map_or_else(String::new, |agent| format!(" · Agent {}", agent.name));
            lines.push(crate::t!(
                "模型 {}{} · 推理 {} · 思考 {}",
                chat.engine.model().name,
                agent,
                crate::label(chat.settings.effort),
                if chat.settings.thinking { "on" } else { "off" }
            ));
            lines.push(crate::t!("工作目录 {}", crate::platform::display_path(&crate::directory(Some(chat)))));
            lines.push(crate::t!("会话 {}", chat.id.as_deref().map(safe).unwrap_or_else(|| crate::t!("未创建").into())));
            lines.push(crate::t!("权限 {}", crate::permissions(&chat.settings)));
            lines.push(chat.settings.sandbox_status());
        }
        None => {
            lines.push(crate::t!("模型 未连接 · /connect 选择").into());
            lines.push(crate::t!("工作目录 {}", crate::platform::display_path(&crate::directory(None))));
            lines.push(crate::t!("预览模式：命令只展示，不发送").into());
        }
    }
    lines.push(if chat.is_some() {
        crate::t!("输入 / 浏览命令 · ? 打印快捷键").into()
    } else {
        crate::t!("输入 / 浏览命令").into()
    });
    lines
}

/// The tabbed `/help` panel; the commands tab is the full listing and the
/// shortcuts tab is the `?` cheat sheet.
fn help_picker(state: &State, chat: Option<&crate::Chat>) -> Picker {
    Picker::help(state.help_tab, help_general(chat), help_lines(state, "/"), cheat_sheet())
}

/// Opens `/help` where it was last closed: the remembered tab and row.
fn open_help(state: &mut State, chat: Option<&crate::Chat>) {
    let picker = help_picker(state, chat);
    let row = state.help_row;
    open_picker(state, picker);
    state.selected = row;
}

/// The help footer. The open tab leads so a narrow terminal still names it:
/// with no room for rows the highlighted row's text follows it, a footer too
/// narrow for the tab bar keeps the switch keys, and a wide one shows the bar.
fn help_hint(tab: HelpTab, row: Option<&str>, width: usize) -> String {
    let open = format!("[{}]", tab.name());
    if let Some(row) = row { return crate::t!("{open} · {row} · Esc 返回", open = open, row = row); }
    let full = crate::t!("命令帮助 {} ←/→/Tab 切换 · Esc 返回", tab.strip());
    if full.width() <= width { full } else { crate::t!("{open} ←/→/Tab 切换 · Esc 返回", open = open) }
}

fn open_picker(state: &mut State, picker: Picker) {
    state.selected = picker.items.iter().position(|item| item.note == crate::t!("当前")).unwrap_or(0);
    state.picker = Some(picker);
}

/// `/language [code]`: no code opens the 12-language picker, a code switches at once
/// and persists the choice under `<config_root>/language`.
fn language_command(out: &mut Screen<impl Write>, state: &mut State, argument: &str, color: bool) -> Result<()> {
    language_command_with(out, state, argument, color, |lang| {
        crate::i18n::set(lang);
        crate::i18n::save(lang)
    })
}

fn language_command_with(
    out: &mut Screen<impl Write>,
    state: &mut State,
    argument: &str,
    color: bool,
    commit: impl FnOnce(crate::i18n::Lang) -> Result<()>,
) -> Result<()> {
    let code = argument.trim();
    if code.is_empty() {
        if color {
            state.picker = Some(Picker::languages(crate::i18n::current()));
            state.selected = state
                .picker
                .as_ref()
                .and_then(|picker| {
                    picker
                        .items
                        .iter()
                        .position(|item| item.note == crate::t!("当前"))
                })
                .unwrap_or(0);
            return Ok(());
        }
        return line(out, crate::t!("用法：/language 代码 | /lang")).map_err(Into::into);
    }
    let Some(lang) = crate::i18n::Lang::parse(code) else {
        let code = safe(code);
        return Err(crate::t!("未知语言：{code}", code = code).into());
    };
    let label = lang.label();
    // The confirmation speaks the language the user was reading when they typed
    // the command, not the one just chosen: the rest of the interface follows on
    // the next start, so a notice in the new language could be unreadable here.
    let prev = crate::i18n::current();
    let notice =
        crate::i18n::render_in(prev, "已切换界面语言：{label}。重启 Lyon 后全部界面生效。", &[], &[("label", &label)]);
    let saved = commit(lang);
    line(out, &notice)?;
    if let Err(error) = saved {
        failure(out, &crate::i18n::render_in(prev, "语言保存失败：{error}", &[], &[("error", &error)]))?;
    }
    Ok(())
}

fn brand(out:&mut Screen<impl Write>,state:&State,chat:Option<&crate::Chat>)->io::Result<()>{
 if out.density==Density::Plain{return Ok(())}
 let path=crate::platform::display_path(&crate::directory(chat));
 let model=chat.map_or_else(||crate::t!("未连接模型 · /connect 选择").to_owned(),|c|c.engine.model().name);
 let mode=chat.map_or_else(||"mode: auto · chat only".into(),|c|crate::permissions(&c.settings));
 let sigil=state.theme==Theme::Sigil;
 let compact=out.density==Density::Compact;
 let b=crate::render::banner(out.width,sigil,compact,out.color,&path,&model,&mode);
 // The banner's rows join the transcript whole, from the start of a row, so a repaint
 // at another width can find them and draw the frame again.
 let fresh=out.lines.back().is_none_or(|line|line.ends_with('\n'));
 let lines=b.lines().count();
 transcript(out,&b)?;
 out.banner=(out.color&&fresh&&out.lines.len()>=lines).then(||BannerMark{start:out.base+out.lines.len()-lines,lines,width:out.width,sigil,compact,path,model,mode});
 Ok(())
}
/// The clean page a session switch leaves: no scroll, no checklist, nothing held and no
/// stale status or agent rows. In the alternate screen the transcript starts over on a
/// banner drawn for the page at the current width, so nothing of the previous session
/// stays above it; inline and plain modes keep the scrollback the terminal owns.
fn reset_session_page(
    out: &mut Screen<impl Write>,
    state: &mut State,
    chat: &crate::Chat,
) -> io::Result<()> {
    state.scroll = None;
    state.checklist.clear();
    state.task_steps.clear();
    state.turn_active = false;
    state.status.clear();
    state.running_agent_titles.clear();
    state.board = board::Board::default();
    state.activity.clear_all();
    state.agent_counts = (0, 0);
    out.held = false;
    if out.color {
        out.forget();
        if out.inline && !out.pinned_dock {
            out.inline_row = 0;
            out.inline_drawn = false;
            out.inline_up = 0;
            out.inline_row_widths.clear();
            out.inline_cursor_col = 0;
            out.inline_footer = None;
            out.inline_midline = false;
            execute!(out, Clear(ClearType::All), cursor::MoveTo(0, 0))?;
            brand(out, state, Some(chat))?;
        } else {
            write!(out, "\x1b[r")?;
            execute!(out, Clear(ClearType::All), cursor::MoveTo(0, 0))?;
            set_scroll_bottom(out, out.rows.saturating_sub(FOOTER))?;
            queue!(out, cursor::SavePosition)?;
            brand(out, state, Some(chat))?;
        }
    }
    Ok(())
}
fn idle_status(mut idle: String, sandbox: &str) -> String {
    if sandbox.contains("不可用") || sandbox.to_ascii_lowercase().contains("unavailable") {
        idle.push_str(" · ");
        idle.push_str(sandbox);
    }
    idle
}

fn verbose_command(out: &mut Screen<impl Write>, verbose: bool) -> io::Result<()> {
    let replay = verbose && !out.verbose_tools;
    out.verbose_tools = verbose;
    out.density = Density::Rich;
    transcript(out, if verbose { "工具详情：展开" } else { "工具详情：折叠" })?;
    if replay {
        let history = std::mem::take(&mut out.tool_history);
        let shown = history.iter().try_for_each(|detail| detail.show(out));
        out.tool_history = history;
        shown?;
    }
    Ok(())
}

fn toggle_verbose(out: &mut Screen<impl Write>) -> io::Result<()> {
    verbose_command(out, !out.verbose_tools)
}

fn display_command(out: &mut Screen<impl Write>, state: &mut State, chat: Option<&crate::Chat>,
                   command: Command, arg: &str) -> Result<()> {
    let redraw = match command {
        Command::Local("/verbose") => return Ok(toggle_verbose(out)?),
        Command::Local("/density") => {
            density_command(out, state, arg)?;
            !arg.is_empty() && (chat.is_none() || !matches!(arg, "normal" | "verbose"))
        }
        Command::Themes => {
            theme_command(out, state, arg)?;
            matches!(arg, "edge" | "sigil")
        }
        _ => unreachable!(),
    };
    if redraw { brand(out, state, chat)?; }
    Ok(())
}

fn density_command(out:&mut Screen<impl Write>,state:&mut State,arg:&str)->Result<()>{
 out.density=match arg.trim(){
 "verbose" | "normal" => return Ok(verbose_command(out, arg.trim() == "verbose")?),
 "rich"=>Density::Rich,"compact"=>Density::Compact,"plain"=>Density::Plain,
 "" if out.color=>{let current=match out.density{
     Density::Rich if out.verbose_tools => "verbose",
     Density::Rich if out.collapse_tools => "normal",
     Density::Rich=>"rich",Density::Compact=>"compact",Density::Plain=>"plain"};
 open_picker(state,Picker::setting("/density","输出密度",&["normal","verbose","rich","compact","plain"],current));return Ok(())},
 _=>return Ok(line(out,"/density normal | verbose | rich | compact | plain")?)};
 out.verbose_tools = false;
 transcript(out,&format!("density: {arg}"))?;Ok(())
}
fn theme_command(out: &mut Screen<impl Write>, state: &mut State, argument: &str) -> Result<()> {
    if argument.is_empty() && out.color && !state.snapshot {
        let current = state.theme.name();
        open_picker(
            state,
            Picker::setting("/themes", crate::t!("终端主题"), &["default", "ocean", "mono", "edge", "sigil"], current),
        );
        return Ok(());
    }
    match Theme::parse(argument) {
        Some(theme) => {
            state.theme = theme;
            line(out, &crate::t!("已切换主题 {}，提示符和菜单高亮随之变化。", theme.name()))?;
        }
        None if argument.trim().is_empty() => line(
            out,
            &crate::t!(
                "当前主题 {}。可选：edge · sigil · default（蓝）· ocean（海蓝）· mono（单色）。用法：/themes 名称",
                state.theme.name()
            ),
        )?,
        None => {
            let argument = safe(argument.trim());
            return Err(crate::t!("未知主题 {}；可选 edge · sigil · default · ocean · mono", argument).into());
        }
    }
    Ok(())
}

fn open_effort_picker(state: &mut State, chat: &crate::Chat) -> bool {
    let model = &chat.settings.model;
    let spec = crate::model::detect_effort_spec(model.effective_api(), &model.name, Some(&model.origin()));
    if !spec.is_configurable() {
        return false;
    }
    let current = spec.clamp(chat.settings.effort);
    let current_label = spec.display_label(current);
    let labels: Vec<&'static str> = spec.levels.iter().map(|&e| spec.display_label(e)).collect();
    let mut picker = Picker::setting("/effort", crate::t!("选择思考强度"), &labels, current_label);
    picker.subtitle = model.name.clone();
    let active_idx = spec.levels.iter().position(|&e| e == current).unwrap_or(0);
    for (item, &level) in picker.items.iter_mut().zip(&spec.levels) {
        let desc = spec.level_description(level);
        item.note = if level == current {
            format!("{} · {desc}", crate::t!("[当前]"))
        } else {
            desc
        };
    }
    open_picker(state, picker);
    state.selected = active_idx;
    true
}

fn open_profile_picker(
    out: &mut Screen<impl Write>,
    state: &mut State,
    current_profile: Option<&str>,
    current_model: Option<&str>,
) -> io::Result<()> {
    match crate::profiles::picker_choices() {
        Ok(choices) if !choices.is_empty() => {
            state.picker = Some(profile_picker(choices, current_profile, current_model));
        }
        Ok(_) => line(out, crate::t!("暂无已配置模型，请输入 /connect 接入供应商"))?,
        Err(error) => failure(out, &error.to_string())?,
    }
    Ok(())
}

fn profile_picker(
    choices: Vec<crate::profiles::ModelChoice>,
    current_profile: Option<&str>,
    current_model: Option<&str>,
) -> Picker {
    let hosts: std::collections::BTreeSet<&str> =
        choices.iter().map(|row| row.host.as_str()).filter(|h| !h.is_empty()).collect();
    let subtitle = if hosts.len() == 1 { hosts.into_iter().next().unwrap_or_default().to_owned() } else { String::new() };
    let mut current_found = false;
    let mut items = Vec::with_capacity(choices.len() + 1);
    let mut seen = std::collections::HashSet::new();
    for row in choices {
        if !seen.insert((row.profile.clone(), row.model.clone())) { continue; }
        // Bind a provider explicitly so a later refresh cannot reinterpret the key as an ID.
        let key = if row.key.contains('/') { format!("@{}/{}", row.profile, row.model) } else { row.key };
        let is_current = current_profile == Some(&row.profile) && current_model.is_none_or(|m| m == row.model);
        if is_current { current_found = true; }
        let label = if !row.display.is_empty() {
            row.display
        } else {
            key.split_once('/').map(|(_, model_id)| model_id.to_owned()).unwrap_or_else(|| key.clone())
        };
        let note =
            if is_current { crate::t!("[当前] {detail}", detail = row.detail).trim_end().to_owned() } else { row.detail };
        let search =
            format!("{} {} {} {}", row.profile, row.model, row.host, if row.default { "[默认] default" } else { "" });
        items.push(Choice { key, label, note, search });
    }
    if !current_found && let (Some(profile), Some(model)) = (current_profile, current_model) {
        let key = format!("@{profile}/{model}");
        let note = crate::t!("[当前] {detail}", detail = "").trim_end().to_owned();
        items.push(Choice { key, label: model.to_owned(), note, search: format!("{profile} {model}") });
    }
    Picker { kind: Pick::Profile, query: String::new(), subtitle, items }
}

/// `/title on|off`: OSC 0 titles follow the status bar once switched on.
fn title_command(out: &mut Screen<impl Write>, state: &mut State, argument: &str, color: bool) -> Result<()> {
    match argument {
        "on" if !color => return Err(crate::t!("纯文本模式不支持终端标题。").into()),
        "on" => {
            state.title = true;
            line(out, crate::t!("已开启终端标题。"))?;
        }
        "off" => {
            state.title = false;
            if color && !state.title_text.is_empty() { write!(out, "\x1b]0;\x07")?; }
            state.title_text.clear();
            line(out, crate::t!("已关闭终端标题。"))?;
        }
        "" => line(out, &crate::t!("终端标题：{}。用法：/title on|off", if state.title { "on" } else { "off" }))?,
        _ => return Err(crate::t!("用法：/title on|off").into()),
    }
    Ok(())
}

/// Shift+Tab: auto → accept-edits → plan → auto.
fn next_mode(mode: crate::Execution) -> crate::Execution {
    match mode {
        crate::Execution::Auto => crate::Execution::AcceptEdits,
        crate::Execution::AcceptEdits => crate::Execution::Plan,
        crate::Execution::Plan => crate::Execution::Auto,
    }
}

fn profile_argument(
    out: &mut Screen<impl Write>,
    argument: &str,
    current: Option<&str>,
) -> Result<Option<crate::model::Model>> {
    let mut words = argument.split_whitespace().collect::<Vec<_>>();
    if let Some((prefix, rest)) = argument.trim().split_once(char::is_whitespace) {
        if !matches!(prefix, "default" | "remove") {
            words = vec![argument.trim()];
        } else if prefix == "default" && rest.trim().split_whitespace().next().is_some_and(|s| s.contains('/')) {
            words = vec![prefix, rest.trim()];
        }
    }
    match words.as_slice() {
        ["default", name] => {
            if crate::profiles::set_default(name).is_ok() {
                line(out, &crate::t!("已将 {name} 设为默认配置，下次启动时使用。", name = name))?;
                return Ok(None);
            }
            let model = crate::profiles::resolve_spec(name, current)?;
            if let Some(profile) = model.profile.as_deref() {
                crate::profiles::remember_last(profile, &model.name)?;
            }
            line(out, &crate::t!("已将 {name} 设为默认配置，下次启动时使用。", name = name))?;
            Ok(None)
        }
        ["remove", name] => {
            let was_default = crate::profiles::default_name()?.as_deref() == Some(*name);
            crate::profiles::remove(name)?;
            if was_default {
                line(out, &crate::t!("已移除 {name}，并清除默认配置；密钥文件保留。", name = name))?;
            } else { line(out, &crate::t!("已移除 {name}；密钥文件保留。", name = name))?; }
            Ok(None)
        }
        [name] => crate::profiles::resolve_spec(name, current).map(Some),
        ["default", ..] => Err(crate::t!("用法：/connect default NAME").into()),
        ["remove", ..] => Err(crate::t!("用法：/connect remove NAME").into()),
        _ => Err(crate::t!("用法：/connect NAME | /connect default NAME | /connect remove NAME").into()),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ScheduleScope {
    session_id: Option<String>,
    workspace_root: std::path::PathBuf,
}

impl ScheduleScope {
    fn of(chat: &crate::Chat) -> Self {
        Self { session_id: chat.id.clone(), workspace_root: chat.settings.root.clone() }
    }
}

struct BoundSchedule {
    inner: crate::commands::Schedule,
    scopes: std::collections::HashMap<u64, ScheduleScope>,
    pending: Vec<(u64, String, ScheduleScope)>,
}

impl BoundSchedule {
    fn new() -> Self {
        Self { inner: crate::commands::Schedule::new(), scopes: std::collections::HashMap::new(), pending: Vec::new() }
    }

    fn run(&mut self, runtime: &tokio::runtime::Handle, argument: &str, scope: ScheduleScope) -> String {
        let trimmed = argument.trim();
        let text = crate::commands::schedule(&mut self.inner, runtime, trimmed);
        if let Some(id) = trimmed.strip_prefix("cancel ").and_then(|rest| rest.trim().parse::<u64>().ok()) {
            self.scopes.remove(&id);
            self.pending.retain(|(pending_id, _, _)| *pending_id != id);
        } else if trimmed != "list"
            && let Some(id) = extract_scheduled_id(&text)
        {
            self.scopes.insert(id, scope);
        }
        text
    }

    fn materialize(&mut self, previous: &ScheduleScope, id: &str) {
        for scope in self.scopes.values_mut().chain(self.pending.iter_mut().map(|(_, _, scope)| scope)) {
            if scope == previous { scope.session_id = Some(id.to_owned()); }
        }
    }

    fn harvest_fired(&mut self, current: &ScheduleScope) {
        while let Ok(id) = self.inner.fired.try_recv() {
            let scope = self.scopes.remove(&id);
            if let Some(prompt) = self.inner.take(id)
                && scope.as_ref().is_some_and(|bound| bound == current)
            {
                self.pending.push((id, prompt, scope.unwrap()));
            }
        }
    }

    fn pop_matching(&mut self, current: &ScheduleScope) -> Option<(u64, String)> {
        while !self.pending.is_empty() {
            let (id, prompt, scope) = self.pending.remove(0);
            if &scope == current { return Some((id, prompt)); }
        }
        None
    }

    fn cancel_except(&mut self, keep: Option<&ScheduleScope>) -> usize {
        let stale: Vec<u64> = self.scopes.iter().filter(|(_, scope)| Some(*scope) != keep).map(|(&id, _)| id).collect();
        let mut cancelled = 0;
        for id in stale {
            self.scopes.remove(&id);
            if self.inner.cancel(id).is_some() { cancelled += 1; }
        }
        let before = self.pending.len();
        self.pending.retain(|(_, _, scope)| Some(scope) == keep);
        cancelled += before - self.pending.len();
        cancelled
    }

    fn has_pending(&self) -> bool { !self.pending.is_empty() }

    fn next_deadline(&self) -> Option<std::time::Instant> { self.inner.next_deadline() }
}

fn extract_scheduled_id(text: &str) -> Option<u64> {
    let hash = text.find('#')?;
    let digits: String = text[hash + 1..].chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() { None } else { digits.parse().ok() }
}

const LOADING_REDRAW_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);
const LOADING_POLL_MS: u64 = 80;

#[derive(Default)]
struct LoadingThrottle {
    last: Option<std::time::Instant>,
}

impl LoadingThrottle {
    fn should_redraw(&mut self, loading: bool, now: std::time::Instant) -> bool {
        if !loading {
            self.last = None;
            return false;
        }
        self.last.is_none_or(|prev| now.saturating_duration_since(prev) >= LOADING_REDRAW_INTERVAL)
    }

    fn mark_drawn(&mut self, loading: bool, now: std::time::Instant) {
        if loading {
            self.last = Some(now);
        } else { self.last = None; }
    }
}

fn start_update(out: &mut Screen<impl Write>, state: &mut State, arg: &str, rt: &tokio::runtime::Handle) -> Result<()> {
    if matches!(state.update, StartupUpdate::Installing(_)) {
        line(out, crate::t!("正在下载并校验更新…"))?;
    } else if arg.is_empty() {
        line(out, crate::t!("正在下载并校验更新…"))?;
        state.update = StartupUpdate::Installing(rt.spawn(crate::update::install_latest()));
    } else if arg == "check" {
        line(out, crate::t!("正在检查更新…"))?;
        if !matches!(state.update, StartupUpdate::ManualChecking(_)) {
            state.update = StartupUpdate::ManualChecking(rt.spawn(manual_update_check()));
        }
    } else { return Err(crate::t!("用法：/update 或 /update check").into()); }
    Ok(())
}

async fn manual_update_check() -> Result<String> {
    match crate::update::check().await? {
        crate::update::Status::Latest => Ok(crate::t!("当前已是最新版本 Lyon {}", env!("CARGO_PKG_VERSION"))),
        crate::update::Status::Available(tag) => Ok(crate::i18n::render(
            "发现新版本 Lyon {tag}（当前 {}），使用 /update 更新",
            &[&env!("CARGO_PKG_VERSION")],
            &[("tag", &tag)],
        )),
    }
}

/// Connects `model`, remembers it for its profile and shows the notice. While a turn is
/// running, the notice also says the running turn finishes on the model it started with
/// and the new one applies from the next message: the job holds its own engine, and the
/// replacement is what the next send uses.
fn connect_and_remember(
    out: &mut Screen<impl Write>,
    chat: &mut crate::Chat,
    model: crate::model::Model,
    running: bool,
) -> Result<()> {
    let remembered = model.profile.as_deref().map(|profile| (profile.to_owned(), model.name.clone()));
    let message = crate::connect(chat, model)?;
    if let Some((profile, name)) = remembered
        && let Err(error) = crate::profiles::remember_last(&profile, &name)
    {
        failure(out, &crate::t!("未能保存默认模型记录：{error}", error = error))?;
    }
    let selected = crate::active_model_label(chat);
    if selected == chat.engine.model().name {
        line(out, &message)?;
    } else {
        line(out, &crate::t!("已选择 {}，下次发送时使用。", selected))?;
    }
    if running { line(out, &crate::t!("已切换模型。当前任务将继续安全完成，新模型从下一条消息生效。按 Ctrl+C 可取消当前任务。"))?; }
    Ok(())
}

fn finish_connect(state: &mut State) -> Result<crate::model::Model> {
    state.connect.take().ok_or_else(|| crate::t!("接入已取消"))?.save()
}

fn harvest_connect(out: &mut Screen<impl Write>, state: &mut State) -> io::Result<bool> {
    let Some(polled) = state.connect.as_mut().and_then(Connect::poll) else {
        return Ok(false);
    };
    state.selected = 0;
    if let Polled::Failed(error) = polled {
        close_menu(out, state)?;
        out.restore()?;
        failure(out, &crate::t!("发现模型失败：{error}；可直接输入模型 ID 保存。", error = error))?;
    }
    Ok(true)
}

/// Applies a finished MCP listing; a configuration that cannot be read stays
/// in the panel as its `Failed` view rather than a transcript line.
fn harvest_mcp(state: &mut State) -> bool {
    state.mcp.as_mut().is_some_and(|panel| panel.poll(&mut state.selected))
}

pub fn run_live(mode: Mode, color: bool, mut chat: crate::Chat, pick_effort: bool) -> Result<()> {
    let result = live_loop(mode, color, &mut chat, pick_effort);
    chat.switch_session(None);
    result
}

fn live_loop(mode: Mode, color: bool, chat: &mut crate::Chat, pick_effort: bool) -> Result<()> {
    #[cfg(windows)]
    let mut input = windows_input::Input::default();
    let terminate = chat.runtime.block_on(async { crate::platform::terminate() })?;
    let shutdown = chat.runtime.spawn(terminate);
    #[cfg(unix)]
    let mut job_control = tty::JobControl::new(&chat.runtime)?;
    let guard = Terminal::enter(mode, color, true)?;
    let mut out = Screen::new(io::BufWriter::new(io::stdout()), color);
    out.collapse_tools = true;
    out.expanded = chat.settings.thinking;
    out.set_mode(mode);
    out.pinned_dock = mode == Mode::Inline && color && tty::pinned_dock_enabled();
    let mut state = State {
        live: true,
        update: StartupUpdate::Checking(chat.runtime.spawn(crate::update::startup_check())),
        tools: chat.settings.tools.clone(),
        scrollable: color && mode == Mode::Alternate,
        catalog: Catalog::load(&chat.settings.root, chat.settings.tools.as_ref()),
        ..State::default()
    };
    // The banner opens the page through `brand`, so it is drawn for the width the
    // screen knows and a later repaint at another width can draw it again.
    brand(&mut out, &state, Some(chat))?;
    if pick_effort && color {
        open_effort_picker(&mut state, chat);
    }
    if state.scrollable && alt_mouse_enabled() { enable_mouse_capture(&mut out)?; }
    if let Some(id) = &chat.id {
        let history = chat.runtime.block_on(chat.store.load(id))?;
        show_messages(&mut out, &history)?;
        state.restore_checklist(chat, &history);
    }
    let mut queue = std::collections::VecDeque::new();
    let mut running: Option<Running> = None;
    let mut background_runs: std::collections::HashMap<String, BackgroundRun> = std::collections::HashMap::new();
    let mut peer = SessionPeer::None;
    sync_session_peer(&mut peer, chat.id.as_deref(), &chat.runtime, &mut out)?;
    type ModelRefreshTask = (tokio::task::JoinHandle<Result<(usize, usize)>>, bool);
    let mut discovery: Option<tokio::task::JoinHandle<Result<String>>> = None;
    let mut model_refresh: Option<ModelRefreshTask> = None;
    let mut voice_rec: Option<crate::voice::LiveRecorder> = None;
    let mut voice_stt: Option<tokio::task::JoinHandle<Result<crate::voice::TranscriptionResult>>> = None;
    let mut voice_preview: Option<tokio::task::JoinHandle<Option<String>>> = None;
    let mut voice_partial = String::new();
    let mut voice_last_preview = std::time::Instant::now();
    let mut voice_live = false;
    let mut voice_tick: usize = 0;
    let mut voice_install = VoiceInstall::default();
    let mut reply = Reply::default();
    let mut input_changed = true;
    let mut loading_throttle = LoadingThrottle::default();
    // The `/schedule` timers, bound to the session and workspace that created them,
    // and the prompts that fired while the screen was busy or the queue full.
    let mut schedule = BoundSchedule::new();
    let mut last_scope = ScheduleScope::of(chat);
    // Debounce inline footer redraws during rapid Ctrl+wheel zoom resizes so
    // half-reflowed terminal frames never leave duplicated divider lines behind.
    let mut inline_resize_until: Option<std::time::Instant> = None;
    loop {
        if shutdown.is_finished() { return Err(crate::t!("已终止").into()); }
        #[cfg(unix)]
        job_control.tick(&guard, &mut out, &mut state)?;
        sync_session_peer(&mut peer, chat.id.as_deref(), &chat.runtime, &mut out)?;
        let now = std::time::Instant::now();
        let loading = state.connect.as_ref().is_some_and(Connect::discovering)
            || state.mcp.as_ref().is_some_and(McpPanel::loading);
        let mut redraw = input_changed || loading_throttle.should_redraw(loading, now);
        if running.is_none() && !peer.is_attached() && let Some(id) = chat.id.as_deref() {
            while let Some(notice) = chat.engine.task_notice(id) {
                out.restore()?;
                progress(&mut out, &notice)?;
                redraw = true;
            }
        }
        if let SessionPeer::Host { broker, pending_approval_id, pending_question_id } = &mut peer {
            while let Some(cmd) = broker.try_recv() {
                match cmd {
                    crate::broker::RemoteCommand::Submit { prompt } => {
                        close_menu(&mut out, &mut state)?;
                        out.restore()?;
                        reply.finish(&mut out)?;
                        if queue.len() < 8 {
                            let prompt_copy = prompt.clone();
                            queue_job(&mut out, chat, &mut schedule, &mut queue, prompt, |id, prompt| {
                                Job::Turn { id, prompt }
                            })?;
                            broker.publish(crate::broker::WireEvent::Prompt { text: prompt_copy });
                            redraw = true;
                        }
                    }
                    crate::broker::RemoteCommand::Approve { id, decision } => {
                        if *pending_approval_id == Some(id)
                            && let Some(crate::engine::Approval {
                                name,
                                summary: _,
                                rule: _,
                                sandbox_choice: _, once_only: _,
                                reply: tx,
                            }) = state.clear_approval()
                        {
                            *pending_approval_id = None;
                            let note = decision_note(&name, &decision);
                            let _ = tx.attached(decision);
                            out.restore()?;
                            reply.finish(&mut out)?;
                            line(&mut out, &note)?;
                            broker.publish(crate::broker::WireEvent::ApprovalResolved { id, decision: note });
                            redraw = true;
                        }
                    }
                    crate::broker::RemoteCommand::AnswerQuestion { id, answer } => {
                        if *pending_question_id == Some(id)
                            && let Some(crate::engine::Question { reply: tx, .. }) = state.clear_question()
                        {
                            *pending_question_id = None;
                            let note = answer_note(&answer);
                            let _ = tx.send(answer);
                            out.restore()?;
                            reply.finish(&mut out)?;
                            line(&mut out, &note)?;
                            broker.publish(crate::broker::WireEvent::QuestionResolved { id });
                            redraw = true;
                        }
                    }
                    crate::broker::RemoteCommand::SetEffort { effort } => {
                        let spec = crate::model::detect_effort_spec(
                            chat.settings.model.effective_api(),
                            &chat.settings.model.name,
                            Some(&chat.settings.model.origin()),
                        );
                        if spec.is_configurable() {
                            chat.settings.effort = spec.clamp(effort);
                            chat.settings.model.explicit_off = effort == crate::Effort::None;
                            chat.engine = chat.engine.clone().options(&chat.settings);
                            state.idle = idle_status(crate::idle_label(Some(chat)), &chat.settings.sandbox_status());
                            redraw = true;
                        }
                    }
                    crate::broker::RemoteCommand::Cancel => {
                        if let Some(mut active) = running.take() {
                            if active.task.is_finished() || !active.job.try_cancel() {
                                running = Some(active);
                            } else {
                                to_bottom(&mut out, &mut state)?;
                                close_menu(&mut out, &mut state)?;
                                out.restore()?;
                                reply.finish(&mut out)?;
                                match chat.runtime.block_on(&mut active.task) {
                                    Ok(Err(error)) if error != "已取消" => {
                                        failure(&mut out, &error)?;
                                        broker.publish(crate::broker::WireEvent::Error { text: error });
                                    }
                                    Err(e) if !e.is_cancelled() => {
                                        let msg = e.to_string();
                                        failure(&mut out, &msg)?;
                                        broker.publish(crate::broker::WireEvent::Error { text: msg });
                                    }
                                    _ => {
                                        let msg = crate::t!("已取消当前任务。").to_owned();
                                        line(&mut out, &msg)?;
                                        broker.publish(crate::broker::WireEvent::Line { text: msg });
                                    }
                                }
                                state.status.clear();
                                state.clear_approval();
                                state.clear_question();
                                *pending_approval_id = None;
                                *pending_question_id = None;
                                broker.publish(crate::broker::WireEvent::TurnDone);
                                redraw = true;
                            }
                        }
                    }
                }
            }
        }
        let mut promote_host = false;
        if let SessionPeer::Attached { client, pending_approval_id, pending_question_id, remote_busy, remote_status } =
            &mut peer
        {
            while let Some(ev) = client.try_recv() {
                redraw = true;
                out.restore()?;
                match ev {
                    crate::broker::WireEvent::Prompt { text } => {
                        reply.finish(&mut out)?;
                        user_line(&mut out, &text)?;
                    }
                    crate::broker::WireEvent::Progress(event) => {
                        state.task_progress(&event);
                        state.record_activity(&event);
                        reply.update(&mut out, event, remote_status)?;
                    }
                    crate::broker::WireEvent::Line { text } => {
                        reply.finish(&mut out)?;
                        line(&mut out, &text)?;
                    }
                    crate::broker::WireEvent::Error { text } => {
                        reply.finish(&mut out)?;
                        failure(&mut out, &text)?;
                    }
                    crate::broker::WireEvent::State { status, queued: _, busy } => {
                        attached_remote_state(&mut out, &mut state, remote_busy, remote_status, status, busy);
                    }
                    crate::broker::WireEvent::ApprovalRequested { id, name, summary, rule, once_only, sandbox_choice } => {
                        *pending_approval_id = Some(id);
                        to_bottom(&mut out, &mut state)?;
                        if sandbox_choice.is_required() {
                            state.clear_approval();
                            line(&mut out, &rule_book::local("请在主终端确认无沙箱运行", "Review this unsandboxed command in the host terminal"))?;
                            continue;
                        }
                        let (dummy_tx, _dummy_rx) = tokio::sync::oneshot::channel();
                        state.open_approval(crate::engine::Approval {
                            rule,
                            once_only, sandbox_choice: SandboxChoice::None,
                            name,
                            summary,
                            reply: crate::engine::ApprovalReply::new(dummy_tx),
                        });
                    }
                    crate::broker::WireEvent::ApprovalResolved { id, decision } => {
                        if *pending_approval_id == Some(id) {
                            *pending_approval_id = None;
                            state.clear_approval();
                        }
                        reply.finish(&mut out)?;
                        line(&mut out, &decision)?;
                    }
                    crate::broker::WireEvent::QuestionRequested { id, question, options, multi } => {
                        *pending_question_id = Some(id);
                        to_bottom(&mut out, &mut state)?;
                        state.clear_question();
                        state.question_checked = vec![false; options.len()];
                        let (dummy_tx, _dummy_rx) = tokio::sync::oneshot::channel();
                        state.question = Some(crate::engine::Question { question, options, multi, reply: dummy_tx });
                    }
                    crate::broker::WireEvent::QuestionResolved { id } => {
                        if *pending_question_id == Some(id) {
                            *pending_question_id = None;
                            state.clear_question();
                        }
                        reply.finish(&mut out)?;
                    }
                    crate::broker::WireEvent::TurnDone => {
                        attached_turn_done(&mut out, &mut reply)?;
                        *remote_busy = false;
                        state.board = board::Board::default();
                        state.status.clear();
                        *pending_approval_id = None;
                        *pending_question_id = None;
                        state.clear_approval();
                        state.clear_question();
                    }
                    crate::broker::WireEvent::HostClosing => { promote_host = true; }
                }
            }
            if client.is_closed() { promote_host = true; }
        }
        if promote_host {
            peer = SessionPeer::None;
            reply.finish(&mut out)?;
            state.status.clear();
            state.clear_approval();
            state.clear_question();
            out.restore()?;
            line(&mut out, "原宿主终端已退出，已切换为本地模式")?;
            sync_session_peer(&mut peer, chat.id.as_deref(), &chat.runtime, &mut out)?;
            redraw = true;
        }
        if let Some(result) = state.update.poll(&chat.runtime) {
            close_menu(&mut out, &mut state)?;
            out.restore()?;
            reply.finish(&mut out)?;
            update_result(&mut out, result)?;
            redraw = true;
        }
        if model_refresh.as_ref().is_some_and(|(task, _)| task.is_finished()) {
            let (task, announce) = model_refresh.take().unwrap();
            match chat.runtime.block_on(task)? {
                Ok((refreshed, total)) => {
                    if let Some(picker) = state.picker.as_mut()
                        && picker.kind == Pick::Profile
                        && let Ok(choices) = crate::profiles::picker_choices()
                        && !choices.is_empty()
                    {
                        let active = chat.engine.model();
                        let mut updated = profile_picker(choices, active.profile.as_deref(), Some(active.name.as_str()));
                        let selected_key = picker.matches().get(state.selected).map(|&idx| picker.items[idx].key.clone());
                        let query = picker.query.clone();
                        updated.query = query;
                        let matches = updated.matches();
                        if let Some(key) = selected_key
                            && let Some(pos) = matches.iter().position(|&idx| updated.items[idx].key == key)
                        {
                            state.selected = pos;
                        } else if matches.is_empty() {
                            state.selected = 0;
                        } else if state.selected >= matches.len() {
                            state.selected = matches.len() - 1;
                        }
                        *picker = updated;
                        redraw = true;
                    }
                    if announce {
                        close_menu(&mut out, &mut state)?;
                        out.restore()?;
                        reply.finish(&mut out)?;
                        line(&mut out, &format!("已刷新 {refreshed} 个供应商，共缓存 {total} 个模型"))?;
                        redraw = true;
                    }
                }
                Err(error) if announce => {
                    close_menu(&mut out, &mut state)?;
                    out.restore()?;
                    reply.finish(&mut out)?;
                    failure(&mut out, &error.to_string())?;
                    redraw = true;
                }
                Err(_) => (),
            }
        }
        if discovery.as_ref().is_some_and(|task| task.is_finished()) {
            close_menu(&mut out, &mut state)?;
            out.restore()?;
            reply.finish(&mut out)?;
            match chat.runtime.block_on(discovery.take().unwrap())? {
                Ok(summary) => line(&mut out, &summary)?,
                Err(error) => failure(&mut out, &error.to_string())?,
            }
            redraw = true;
        }
        if running.is_none() && !peer.is_attached()
            && let Some(job) = queue.pop_front()
        {
            reply.clear_pending_tools();
            out.tool_history.clear();
            reply.usage=Default::default();
            let active = start_job(chat, job);
            state.status = active.status_label(queue.len());
            if let SessionPeer::Host { broker, .. } = &peer {
                broker.publish(crate::broker::WireEvent::State {
                    status: state.status.clone(), queued: queue.len(), busy: true,
                });
            }
            running = Some(active);
            redraw = true;
        } else if let Some(active) = running.as_mut() {
            let finished = active.task.is_finished();
            let mut notes = Vec::new();
            while let Ok(notice) = active.notices.try_recv() {
                match classify(&notice) {
                    Notice::Line(text) => {
                        // In interactive color/dock mode, task checklist items live exclusively in
                        // the ephemeral bottom dock (`task_panel_lines`) — never spam static
                        // duplicate `☐/◐/☑` blocks into permanent scrollback on every update.
                        // Preserve `☑ 已保存全局允许规则` / `☑ Global approval saved` notices!
                        let is_approval_saved = text.contains("已保存全局允许规则")
                            || text.contains("Global approval saved");
                        let is_static_task_spam = out.color
                            && (out.pinned_dock || !out.inline)
                            && text.starts_with(['☐', '◐', '☑', '⊘'])
                            && !is_approval_saved;
                        if !is_static_task_spam && notes.last() != Some(&text) {
                            notes.push(text);
                        }
                    }
                    Notice::Status(status) => active.status = status,
                    _ => (),
                }
            }
            if !notes.is_empty() || !active.events.is_empty() || finished {
                redraw = true;
                out.restore()?;
                if !notes.is_empty() { reply.finish(&mut out)?; }
                for item in notes { progress(&mut out, &item)?; }
                for _ in 0..256 {
                    let Ok(event) = active.events.try_recv() else {
                        break;
                    };
                    if let SessionPeer::Host { broker, .. } = &peer {
                        broker.publish(crate::broker::WireEvent::Progress(event.clone()));
                    }
                    redraw |= state.task_progress(&event);
                    redraw |= state.record_activity(&event);
                    reply.update(&mut out, event, &mut active.status)?;
                }
            }
            if !finished
                && state.approval.is_none()
                && state.question.is_none()
                && let Ok(approval) = active.approvals.try_recv()
            {
                to_bottom(&mut out, &mut state)?;
                if let SessionPeer::Host { broker, pending_approval_id, .. } = &mut peer {
                    let id = broker.next_approval_id();
                    *pending_approval_id = Some(id);
                    broker.publish(crate::broker::WireEvent::ApprovalRequested {
                        rule: approval.rule.clone(),
                        once_only: approval.once_only,
                        sandbox_choice: approval.sandbox_choice,
                        id,
                        name: approval.name.clone(),
                        summary: approval.summary.clone(),
                    });
                }
                state.open_approval(approval);
                if !color {
                    out.restore()?;
                    reply.finish(&mut out)?;
                    let approval = state.approval.as_ref().unwrap();
                    let rows = approval_plain(&approval.name, &approval.summary, out.width, approval.rule.as_deref(), approval.once_only, approval.sandbox_choice);
                    for row in &rows { transcript(&mut out, row)?; }
                }
                redraw = true;
            }
            // The model's question waits for the user like an approval does; the tools run
            // one at a time, so never both are pending, and the guards keep it so.
            if !finished
                && state.approval.is_none()
                && state.question.is_none()
                && let Ok(question) = active.questions.try_recv()
            {
                to_bottom(&mut out, &mut state)?;
                if let SessionPeer::Host { broker, pending_question_id, .. } = &mut peer {
                    // Questions share the approval counter: one id space for everything
                    // a remote terminal may be asked to settle.
                    let id = broker.next_approval_id();
                    *pending_question_id = Some(id);
                    broker.publish(crate::broker::WireEvent::QuestionRequested {
                        id,
                        question: question.question.clone(),
                        options: question.options.clone(),
                        multi: question.multi,
                    });
                }
                state.clear_question();
                state.question_checked = vec![false; question.options.len()];
                if !color {
                    out.restore()?;
                    reply.finish(&mut out)?;
                    let rows = question_plain(&question.question, &question.options, question.multi, out.width);
                    for row in &rows { transcript(&mut out, row)?; }
                }
                state.question = Some(question);
                redraw = true;
            }
            let done = finished && active.events.is_empty();
            let status = active.status_label(queue.len());
            if state.status != status {
                redraw = true;
                if !done && let SessionPeer::Host { broker, .. } = &peer {
                    broker.publish(crate::broker::WireEvent::State {
                        status: status.clone(),
                        queued: queue.len(),
                        busy: true,
                    });
                }
            }
            state.status = status;
            if done {
                reply.flush_pending_tools(&mut out)?;
                reply.finish(&mut out)?;
                let mut active = running.take().unwrap();
                let mut history = Vec::new();
                let elapsed_secs = active.started.elapsed().as_secs_f64();
                match chat.runtime.block_on(&mut active.task) {
                    Ok(Ok(())) => {
                        history = active.job.agent_snapshots();
                        let spoken_reply = reply.take_spoken();
                        let vcfg = crate::voice::VoiceConfig::load();
                        if vcfg.speak_replies && !spoken_reply.is_empty() {
                            crate::voice_daemon::speak_async(&spoken_reply);
                        }
                        let used = reply.usage;
                        let d=out.density.effective(out.width);
                        if d!=Density::Plain{
                        let mut footer=format!("{elapsed_secs:.1}s");if used.total()>0{footer+=&format!(" · {} tokens",if d==Density::Compact{crate::format_tokens_short(used.total())}else{used.total().to_string()})}
                        if d==Density::Rich{
                        if used.prompt>0&&used.cached>0{footer+=&format!(" · 缓存 {}%",(used.cached.saturating_mul(100)/used.prompt).min(100))}
                        if !background_runs.is_empty(){footer+=&format!(" · 后台 {}",background_runs.len())}
                        footer=format!("{}\n{footer}","─".repeat(crate::render::cols(out.width).min(72)));
                        }
                        let footer=crate::render::paint(&footer,1,out.color);
                        transcript(&mut out,&footer)?;
                        }
                    }
                    Ok(Err(error)) => peer.report_error(&mut out, error)?,
                    Err(error) => peer.report_error(&mut out, error.to_string())?,
                }
                peer.finish_turn(&mut state, history);
                if !queue.is_empty() {
                    input_changed = true;
                    continue;
                }
            }
        }
        if !background_runs.is_empty() && poll_background_runs(&mut out, chat, &mut background_runs)? {
            redraw = true;
        }
        // A timer that fired leaves the schedule at once; its prompt waits in `pending`
        // while a picker, an approval, a question, the provider list or the MCP panel
        // is open, or the queue is full, so the draft is never touched for it.
        let mut current_scope = ScheduleScope::of(chat);
        schedule.harvest_fired(&current_scope);
        if schedule.has_pending()
            && queue.len() < 8
            && !state.update.prompting()
            && state.picker.is_none()
            && state.approval.is_none()
            && state.question.is_none()
            && state.connect.is_none()
            && state.mcp.is_none()
            && state.permissions.is_none()
        {
            close_menu(&mut out, &mut state)?;
            out.restore()?;
            reply.finish(&mut out)?;
            while queue.len() < 8
                && let Some((id, prompt)) = schedule.pop_matching(&current_scope)
            {
                line(&mut out, &crate::t!("定时任务 #{id} 触发", id = id))?;
                enqueue(&mut out, &mut state, chat, &mut schedule, &mut queue, &mut peer, prompt)?;
                current_scope = ScheduleScope::of(chat);
            }
            // The queued prompt starts on the next pass.
            input_changed = true;
            continue;
        }
        if state.connect.is_some() { redraw |= harvest_connect(&mut out, &mut state)?; }
        if state.mcp.is_some() { redraw |= harvest_mcp(&mut state); }
        redraw |= state.show_update(running.is_some() || !queue.is_empty() || discovery.is_some() || schedule.has_pending());
        if let Some(active) = &running {
            let snaps = active.job.agent_snapshots();
            state.activity.sync_agents(&snaps);
            redraw |= state.board.update(snaps);
        } else {
            state.activity.sync_agents(&[]);
        }
        state.activity.sync_background(
            background_runs.iter().filter_map(|(id, bg)| {
                let active = bg.running.as_ref()?;
                Some((id.as_str(), active.status.as_str(), active.started.elapsed()))
            }),
        );
        redraw |= state.activity.prune();
        if state.activity.has_live() {
            state.activity.advance_tick();
            redraw = true;
        }
        let titles = running.as_ref().map(|active| active.job.running_agent_titles()).unwrap_or_default();
        redraw |= state.set_running_agent_titles(titles);
        let counts = running.as_ref().map(|active| active.job.agent_counts()).unwrap_or_default();
        redraw |= counts != state.agent_counts;
        state.agent_counts = counts;
        // Windows Terminal's font zoom (Ctrl+Scroll, Ctrl+Plus/Minus) changes the grid
        // without a resize event. Poll through the same erase/debounce path.
        if let Ok((cols, rows)) = terminal::size()
            && grid_changed(&out, cols, rows)
        {
            resized(&mut out, &mut state, cols, rows, color)?;
            if out.inline && !out.pinned_dock {
                inline_resize_until = Some(std::time::Instant::now() + INLINE_RESIZE_QUIET);
            } else { redraw = true; }
        }
        let settling_inline_resize = if out.inline && !out.pinned_dock
            && let Some(until) = inline_resize_until
        {
            if std::time::Instant::now() >= until {
                inline_resize_until = None;
                redraw = true;
                false
            } else { true }
        } else {
            false
        };
        if let Some(ref rec) = voice_rec {
            if let Some(err) = rec.failed() {
                if let Some(r) = voice_rec.take() { r.cancel(); }
                if let Some(p) = voice_preview.take() { p.abort(); }
                voice_partial.clear();
                voice_live = false;
                if running.is_none() { state.status.clear(); }
                out.restore()?;
                failure(&mut out, &err)?;
                redraw = true;
            } else if rec.auto_stopped() {
                let r = voice_rec.take().unwrap();
                if let Some(p) = voice_preview.take() { p.abort(); }
                voice_partial.clear();
                let cfg = crate::voice::VoiceConfig::load();
                let model = chat.engine.model();
                let ws = chat.settings.root.clone();
                match r.finish() {
                    Ok(samples) => {
                        state.status = format!("◌ 正在极速识别语音 [{}]… (Esc 取消)", cfg.lang_badge());
                        voice_stt = Some(chat.runtime.spawn(async move {
                            crate::voice::transcribe_pcm(samples, &cfg, Some(&model), Some(&ws)).await
                        }));
                    }
                    Err(e) => {
                        if running.is_none() { state.status.clear(); }
                        out.restore()?;
                        failure(&mut out, &e.to_string())?;
                    }
                }
                redraw = true;
            } else {
                // Harvest completed live partial subtitle preview (~100-350ms warm daemon!)
                if voice_preview.as_ref().is_some_and(tokio::task::JoinHandle::is_finished) {
                    let pt = voice_preview.take().unwrap();
                    if let Ok(Some(partial)) = chat.runtime.block_on(pt) {
                        // Instant barge-in detection on live partial stream!
                        if matches!(crate::desktop::match_reflex(&partial), Some(crate::desktop::ReflexIntent::BargeInStop))
                            && (running.is_some() || peer.remote_busy() || crate::voice_daemon::is_speaking())
                        {
                            crate::voice_daemon::stop_speaking();
                            if running.is_some() || peer.remote_busy() {
                                cancel_turn(&mut out, chat, &mut running, &mut reply, &mut state, &mut peer, true)?;
                            }
                            if let Some(r) = voice_rec.take() { r.cancel(); }
                            voice_partial.clear();
                            out.restore()?;
                            line(&mut out, "⚡ 语音打断：已立即停止当前任务与播报。")?;
                            redraw = true;
                            continue;
                        }
                        voice_partial = partial;
                    }
                }
                // Trigger simulated-streaming live subtitle update every ~450ms when speech is active
                let cfg = crate::voice::VoiceConfig::load();
                if cfg.streaming_subtitles
                    && voice_preview.is_none()
                    && rec.has_speech()
                    && voice_last_preview.elapsed() >= std::time::Duration::from_millis(450)
                {
                    let snap = rec.snapshot_pcm(crate::voice::SAMPLE_RATE as usize * 8);
                    if !snap.is_empty() {
                        voice_last_preview = std::time::Instant::now();
                        let pcfg = cfg.clone();
                        voice_preview = Some(chat.runtime.spawn(async move {
                            crate::voice_daemon::preview_partial_warm(&snap, crate::voice::SAMPLE_RATE, &pcfg).await
                        }));
                    }
                }
                voice_tick = voice_tick.wrapping_add(1);
                let secs = rec.elapsed_ms() as f32 / 1000.0;
                let vu = crate::voice::vu_meter(rec.level(), voice_tick);
                let mode_tag = if voice_live { "LIVE" } else { "录音中" };
                let sub_snip = if voice_partial.is_empty() {
                    String::new()
                } else {
                    let tail: String = voice_partial.chars().rev().take(28).collect::<String>().chars().rev().collect();
                    format!(" · 「{tail}」")
                };
                state.status = format!(
                    "🎙 {mode_tag} [{}] {} {secs:.1}s{sub_snip} · Enter 结束 · Esc 取消",
                    cfg.lang_badge(),
                    vu
                );
                redraw = true;
            }
        }
        if voice_stt.as_ref().is_some_and(tokio::task::JoinHandle::is_finished) {
            let task = voice_stt.take().unwrap();
            if running.is_none() { state.status.clear(); }
            let cfg = crate::voice::VoiceConfig::load();
            match chat.runtime.block_on(task) {
                Ok(Ok(res)) => {
                    let badge = format!(
                        "✓ 语音识别 [{} · {:.1}s · {}ms{}]",
                        res.detected_language,
                        res.audio_ms as f32 / 1000.0,
                        res.stt_ms,
                        if res.polished { " · 精校" } else { "" }
                    );
                    // 1. Check `<10ms` Lyonfall colloquial reflex & barge-in first!
                    let reflex = if cfg.reflex_enabled || voice_live {
                        crate::desktop::match_reflex(&res.text)
                    } else {
                        None
                    };
                    match reflex {
                        Some(crate::desktop::ReflexIntent::BargeInStop) => {
                            crate::voice_daemon::stop_speaking();
                            if running.is_some() || peer.remote_busy() {
                                cancel_turn(&mut out, chat, &mut running, &mut reply, &mut state, &mut peer, true)?;
                            }
                            out.restore()?;
                            line(&mut out, &format!("⚡ 语音打断（{}）：已停止当前任务与播报。", res.text))?;
                        }
                        Some(crate::desktop::ReflexIntent::ExitLiveMode) => {
                            voice_live = false;
                            crate::voice_daemon::stop_speaking();
                            out.restore()?;
                            line(&mut out, "✓ 已退出连续实时语音对话（/voice live）。")?;
                        }
                        Some(intent) => {
                            out.restore()?;
                            match crate::desktop::execute_reflex(&intent) {
                                Ok(outcome) => {
                                    line(&mut out, &format!("⚡ 反射执行 [{}ms]（{}）：{}", outcome.elapsed_ms, res.text, outcome.summary))?;
                                    if cfg.speak_replies {
                                        crate::voice_daemon::speak_async(&outcome.summary);
                                    }
                                }
                                Err(e) => failure(&mut out, &format!("反射执行失败（{}）：{e}", res.text))?,
                            }
                        }
                        None => {
                            if voice_completion_autosends(&cfg, voice_live, running.is_some(), peer.is_attached()) {
                                out.restore()?;
                                line(&mut out, &format!("{badge} · {}", res.text))?;
                                enqueue(&mut out, &mut state, chat, &mut schedule, &mut queue, &mut peer, res.text)?;
                                input_changed = true;
                                continue;
                            } else {
                                apply_live_voice_transcription(&mut state, &res, &badge);
                            }
                        }
                    }
                }
                Ok(Err(e)) => {
                    if !voice_live {
                        out.restore()?;
                        failure(&mut out, &e.to_string())?;
                    }
                }
                Err(e) => {
                    out.restore()?;
                    failure(&mut out, &e.to_string())?;
                }
            }
            // In continuous `/voice live` mode, immediately re-arm mic once idle!
            if voice_live && voice_rec.is_none() && voice_stt.is_none() && running.is_none() && !peer.is_attached() {
                if voice_capture_ready(&cfg, Some(&chat.engine.model()))
                    && let Ok(rec) = crate::voice::LiveRecorder::start(&cfg)
                {
                    voice_tick = 0;
                    voice_partial.clear();
                    voice_rec = Some(rec);
                } else {
                    voice_live = false;
                }
            }
            redraw = true;
        }
        // Auto-rearm mic in `/voice live` mode once an agent turn finishes!
        if voice_live
            && voice_rec.is_none()
            && voice_stt.is_none()
            && running.is_none()
            && queue.is_empty()
            && !peer.is_attached()
            && !state.has_modal_or_menu()
        {
            let cfg = crate::voice::VoiceConfig::load();
            if !voice_capture_ready(&cfg, Some(&chat.engine.model())) {
                voice_live = false;
            } else if let Ok(rec) = crate::voice::LiveRecorder::start(&cfg) {
                voice_tick = 0;
                voice_partial.clear();
                voice_rec = Some(rec);
                redraw = true;
            }
        }
        if poll_voice_install(&mut out, &mut voice_install, &chat.runtime)? {
            redraw = true;
        }
        // Panel keystrokes can persist changes before an Action is returned.
        if peer.remote_busy() {
            state.permissions = None;
            state.mcp = None;
        }
        state.turn_active = running.is_some() || peer.remote_busy();
        if !state.turn_active && (!state.task_steps.is_empty() || !state.checklist.is_empty()) {
            state.task_steps.clear();
            state.checklist.clear();
            redraw = true;
        }
        if redraw && !settling_inline_resize {
            if running.is_none() {
                state.idle = idle_status(crate::idle_label(Some(chat)), &chat.settings.sandbox_status());
            }
            if let Some(top) = state.scroll
                && std::mem::take(&mut out.dirty)
            {
                out.new_output = true;
                let (_, rows) = terminal::size()?;
                let avail = usize::from(rows.saturating_sub(FOOTER));
                let anchored_top = state
                    .scroll_anchor
                    .and_then(|a| anchor_to_row(&out, a))
                    .unwrap_or_else(|| top.saturating_sub(std::mem::take(&mut out.evicted_rows)));
                out.evicted_rows = 0;
                state.scroll = scrolled(transcript_rows(&out), avail, Some(anchored_top), 0);
                if let Some(top) = state.scroll {
                    state.scroll_anchor = viewport_top_anchor(&out, top);
                    draw_scroll_with_selection(&mut out, top, rows, state.selection)?;
                } else {
                    state.scroll_anchor = None;
                    state.selection = None;
                    out.held = false;
                    repaint(&mut out, &mut state)?;
                }
            }
            let streaming_inline = out.inline
                && !out.pinned_dock
                && running.is_some()
                && reply.started
                && state.draft.is_empty()
                && state.approval.is_none()
                && state.question.is_none()
                && state.picker.is_none()
                && state.connect.is_none()
                && state.mcp.is_none()
                && state.permissions.is_none()
                && state.search.is_none()
                && !state.update.prompting();
            if streaming_inline {
                out.flush()?;
            } else { draw_input_row(&mut out, &mut state)?; }
            let loading_now = state.connect.as_ref().is_some_and(Connect::discovering)
                || state.mcp.as_ref().is_some_and(McpPanel::loading);
            loading_throttle.mark_drawn(loading_now, std::time::Instant::now());
        }
        input_changed = false;
        let wait = if running.is_some() {
            8
        } else if voice_rec.is_some() || voice_stt.is_some() || voice_install.pending().is_some() {
            40
        } else if state.activity.has_live() {
            100
        } else if peer.remote_busy() {
            16
        } else if peer.is_attached() {
            50
        } else if state.connect.as_ref().is_some_and(Connect::discovering)
            || state.mcp.as_ref().is_some_and(McpPanel::loading)
        {
            LOADING_POLL_MS
        } else {
            200
        };
        let wait = if let Some(until) = inline_resize_until {
            wait.min(
                u64::try_from(until.saturating_duration_since(std::time::Instant::now()).as_millis()).unwrap_or(wait).max(1),
            )
        } else {
            wait
        };
        // No later than the next timer, so a fired prompt goes out on time.
        let wait = schedule.next_deadline().map_or(wait, |deadline| {
            wait.min(
                u64::try_from(deadline.saturating_duration_since(std::time::Instant::now()).as_millis()).unwrap_or(wait),
            )
            .max(1)
        });
        #[cfg(windows)]
        input.guard(state.approval.is_some() || state.question.is_some() || state.update.prompting());
        #[cfg(windows)]
        let Some(event) = input.next(wait)? else {
            continue;
        };
        #[cfg(not(windows))]
        if !event::poll(std::time::Duration::from_millis(wait))? { continue; }
        #[cfg(not(windows))]
        let event = event::read()?;
        input_changed = !match &event {
            Event::FocusGained | Event::FocusLost => true,
            Event::Key(KeyEvent { kind: KeyEventKind::Release, .. }) => true,
            Event::Mouse(m) => {
                if !out.inline
                    && matches!(m.kind, MouseEventKind::Drag(MouseButton::Left) | MouseEventKind::Up(MouseButton::Left))
                {
                    false
                } else {
                    matches!(m.kind, MouseEventKind::Moved | MouseEventKind::Up(_) | MouseEventKind::Drag(_))
                }
            }
            _ => false,
        };
        if let Event::Resize(cols, rows) = event {
            let (cols, rows) = terminal::size().unwrap_or((cols, rows));
            // The event may carry a grid the poll above already repainted, or one the
            // poll catches on the next pass: only a grid the screen has not drawn for
            // does anything, so neither path repaints twice.
            if grid_changed(&out, cols, rows) {
                resized(&mut out, &mut state, cols, rows, color)?;
                if out.inline && !out.pinned_dock {
                    inline_resize_until = Some(std::time::Instant::now() + INLINE_RESIZE_QUIET);
                }
            }
        } else if input_changed { inline_resize_until = None; }
        let scrolled = state.scroll.is_some();
        let highlighted = state.approval_selected;
        let action = match event {
            // While recording or transcribing, Alt+V / F8 (including OS key-repeat when
            // held or pressed repeatedly) ONLY keeps the active capture and never
            // stops/restarts it or opens another recording.
            Event::Key(key)
                if (voice_rec.is_some() || voice_stt.is_some())
                    && voice_record_shortcut(&key) =>
            {
                Action::None
            }
            // Explicit manual finish is Enter; Esc cancels recording.
            Event::Key(key)
                if voice_rec.is_some()
                    && key.kind == KeyEventKind::Press
                    && matches!(key.code, KeyCode::Esc | KeyCode::Enter) =>
            {
                let rec = voice_rec.take().unwrap();
                if let Some(p) = voice_preview.take() { p.abort(); }
                voice_partial.clear();
                crate::voice_daemon::stop_speaking();
                if key.code == KeyCode::Esc {
                    rec.cancel();
                    voice_live = false;
                    if running.is_none() { state.status.clear(); }
                    out.restore()?;
                    line(&mut out, "已取消语音录音（已退出连续语音模式）。")?;
                } else {
                    let cfg = crate::voice::VoiceConfig::load();
                    let model = chat.engine.model();
                    let ws = chat.settings.root.clone();
                    match rec.finish() {
                        Ok(samples) => {
                            state.status = format!("◌ 正在高精度识别语音 [{}]… (Esc 取消)", cfg.lang_badge());
                            voice_stt = Some(chat.runtime.spawn(async move {
                                crate::voice::transcribe_pcm(samples, &cfg, Some(&model), Some(&ws)).await
                            }));
                        }
                        Err(e) => {
                            if running.is_none() { state.status.clear(); }
                            out.restore()?;
                            failure(&mut out, &e.to_string())?;
                        }
                    }
                }
                input_changed = true;
                Action::None
            }
            Event::Key(key)
                if voice_stt.is_some()
                    && key.kind == KeyEventKind::Press
                    && voice_esc_cancels(&state, true, &key) =>
            {
                if let Some(t) = voice_stt.take() { t.abort(); }
                if running.is_none() { state.status.clear(); }
                out.restore()?;
                line(&mut out, "已取消语音识别。")?;
                input_changed = true;
                Action::None
            }
            Event::Key(key)
                if key.kind == KeyEventKind::Press
                    && !state.has_modal_or_menu()
                    && matches!(key.code, KeyCode::Char('l' | 'L'))
                    && key.modifiers.contains(KeyModifiers::ALT) =>
            {
                Action::Preview("/voice live".into())
            }
            Event::Key(key)
                if key.kind == KeyEventKind::Press
                    && voice_rec.is_none()
                    && voice_stt.is_none()
                    && !state.has_modal_or_menu()
                    && voice_record_shortcut(&key) =>
            {
                Action::Preview("/voice record".into())
            }
            Event::Key(key) if key.code == KeyCode::Char('o')
                && key.modifiers.contains(KeyModifiers::CONTROL)
                && key.kind == KeyEventKind::Press => { Action::Preview("/verbose".into()) }
            Event::Key(key)
                if key.code == KeyCode::Char('c')
                    && key.modifiers.contains(KeyModifiers::CONTROL)
                    && key.kind != KeyEventKind::Release =>
            {
                if state.update.prompting() {
                    state.update = StartupUpdate::Done;
                    continue;
                }
                if state.approval.is_none() && (state.mcp.take().is_some() || state.permissions.take().is_some()) {
                    state.selected = 0;
                    continue;
                }
                if let Some(rec) = voice_rec.take() {
                    rec.cancel();
                    if let Some(p) = voice_preview.take() { p.abort(); }
                    voice_partial.clear();
                    voice_live = false;
                    crate::voice_daemon::stop_speaking();
                    if running.is_none() { state.status.clear(); }
                    out.restore()?;
                    line(&mut out, "已取消语音录音。")?;
                    continue;
                }
                if crate::voice_daemon::is_speaking() {
                    crate::voice_daemon::stop_speaking();
                    continue;
                }
                if let Some(task) = voice_stt.take() {
                    task.abort();
                    if running.is_none() { state.status.clear(); }
                    out.restore()?;
                    line(&mut out, "已取消语音识别。")?;
                    continue;
                }
                if running.is_some() || peer.remote_busy() {
                    cancel_turn(&mut out, chat, &mut running, &mut reply, &mut state, &mut peer, false)?;
                    continue;
                }
                if state.mcp.take().is_some() || state.permissions.take().is_some() {
                    state.selected = 0;
                    continue;
                }
                if let Some(task) = discovery.take() {
                    task.abort();
                    to_bottom(&mut out, &mut state)?;
                    close_menu(&mut out, &mut state)?;
                    out.restore()?;
                    line(&mut out, crate::t!("已取消 MCP 发现。"))?;
                    continue;
                }
                if state.connect.take().is_some() {
                    state.selected = 0;
                    continue;
                }
                if let Some(picker) = state.picker.take() {
                    state.close_picker(picker);
                    continue;
                }
                if state.search.take().is_some() { continue; }
                state.handle_ctrl_c_idle()
            }
            Event::Key(key)
                if key.code == KeyCode::Esc
                    && key.kind != KeyEventKind::Release
                    && !state.has_modal_or_menu()
                    && (running.is_some() || peer.remote_busy()) =>
            {
                cancel_turn(&mut out, chat, &mut running, &mut reply, &mut state, &mut peer, true)?;
                Action::None
            }
            Event::Key(key) => {
                let asked = (!color && state.question.is_some()).then(|| {
                    (
                        state.question_selected,
                        state.question_rows(),
                        state.question_input.clone(),
                    )
                });
                let was_slash = state.draft.starts_with('/');
                let action = state.key(key);
                // The `/` menu opens on a `/` typed, recalled from history, or filled in by
                // a picker: the catalog is reread once for that opening, never per keystroke.
                state.reread_on_slash_open(was_slash, &chat.settings.root, chat.settings.tools.as_ref());
                if let Some(id) = state.board.cancel.take()
                    && let Some(active) = &running
                {
                    active.job.cancel_agent(id);
                }
                if !color && state.approval.is_some() && state.approval_selected != highlighted {
                    // The plain transcript cannot redraw the list, so the row the
                    // highlight moved to is printed instead.
                    transcript(
                        &mut out,
                        &format!(
                            "> {}",
                            { let a = state.approval.as_ref().unwrap(); approval_choices(a.name.starts_with("mcp__"), a.rule.as_deref(), a.once_only, a.sandbox_choice)[state.approval_selected].0 }
                        ),
                    )?;
                }
                if let Some((selected, rows, input)) = asked {
                    question_plain_note(&mut out, &state, selected, &rows, input.as_deref(), key.code)?;
                }
                action
            }
            Event::Mouse(_) if state.approval.is_some() || state.question.is_some() || state.update.prompting() => {
                Action::None
            }
            Event::Paste(text) => {
                if scrolled { state.scroll = None; }
                // A pasted `/` opens the menu the same way.
                let was_slash = state.draft.starts_with('/');
                state.insert(&text);
                state.reread_on_slash_open(was_slash, &chat.settings.root, chat.settings.tools.as_ref());
                Action::None
            }
            Event::Mouse(mouse) if mouse.kind == MouseEventKind::Down(MouseButton::Left) => {
                if state.menu_rows > 0
                    && state.prompt_top.is_some_and(|top| {
                        mouse.row >= top && mouse.row < top + state.menu_rows
                    })
                {
                    click_completion(&mut state, mouse.column, mouse.row)?;
                } else if !out.inline && state.scrollable {
                    let (_, rows) = terminal::size().unwrap_or((out.width as u16, out.rows));
                    begin_mouse_selection(&mut out, &mut state, rows, mouse.column, mouse.row)?;
                } else { click_completion(&mut state, mouse.column, mouse.row)?; }
                Action::None
            }
            Event::Mouse(mouse)
                if !out.inline
                    && state.scrollable
                    && mouse.kind == MouseEventKind::Drag(MouseButton::Left)
                    && state.selection.is_some_and(|s| s.dragging) =>
            {
                let (_, rows) = terminal::size().unwrap_or((out.width as u16, out.rows));
                let avail = usize::from(rows.saturating_sub(FOOTER));
                if avail > 0 {
                    let mut top = state.scroll.unwrap_or_else(|| transcript_rows(&out).saturating_sub(avail));
                    if mouse.row == 0 {
                        if top == 0 {
                            let _ = load_older_history_page(&mut out, chat, &mut state, 20);
                            top = state.scroll.unwrap_or(0);
                        }
                        top = top.saturating_sub(2);
                    } else if usize::from(mouse.row) >= avail.saturating_sub(1) {
                        let max_top = transcript_rows(&out).saturating_sub(avail);
                        top = top.saturating_add(2).min(max_top);
                    }
                    state.scroll = Some(top);
                    state.scroll_anchor = viewport_top_anchor(&out, top);
                    out.held = true;
                    let clamped_row = mouse.row.min(avail.saturating_sub(1) as u16);
                    if let Some(anchor) = screen_pos_to_anchor(&out, top, mouse.column, clamped_row)
                        && let Some(sel) = state.selection.as_mut()
                    {
                        sel.end = anchor;
                    }
                    draw_scroll_with_selection(&mut out, top, rows, state.selection)?;
                }
                Action::None
            }
            Event::Mouse(mouse)
                if !out.inline
                    && state.scrollable
                    && mouse.kind == MouseEventKind::Up(MouseButton::Left)
                    && state.selection.is_some_and(|s| s.dragging) =>
            {
                let (_, rows) = terminal::size().unwrap_or((out.width as u16, out.rows));
                let avail = usize::from(rows.saturating_sub(FOOTER));
                let top = state.scroll.unwrap_or_else(|| transcript_rows(&out).saturating_sub(avail));
                if let Some(mut sel) = state.selection {
                    sel.dragging = false;
                    if sel.start != sel.end {
                        let text = extract_selection_text(&out, sel);
                        if !text.is_empty() {
                            let _ = clipboard(&mut out, &text);
                            let chars = text.chars().count();
                            state.ephemeral_hint = Some((
                                crate::t!("已自动复制选区（{chars} 字符）", chars = chars),
                                std::time::Instant::now(),
                            ));
                        }
                        state.selection = Some(sel);
                    } else { state.selection = None; }
                    draw_scroll_with_selection(&mut out, top, rows, state.selection)?;
                }
                Action::None
            }
            Event::Mouse(mouse)
                if state.scrollable
                    && alt_mouse_enabled()
                    && matches!(mouse.kind, MouseEventKind::ScrollUp | MouseEventKind::ScrollDown) =>
            {
                Action::Scroll(if mouse.kind == MouseEventKind::ScrollUp { -WHEEL_ROWS } else { WHEEL_ROWS })
            }
            _ => Action::None,
        };
        if let Action::Scroll(rows) = action {
            if rows < 0 && state.scroll == Some(0) && !out.inline {
                let _ = load_older_history_page(&mut out, chat, &mut state, 20);
            }
            scroll_by(&mut out, &mut state, rows)?;
            continue;
        }
        if scrolled && state.scroll.is_none() {
            state.scroll_anchor = None;
            state.selection = None;
            out.held = false;
            repaint(&mut out, &mut state)?;
        }
        if matches!(action, Action::None) { continue; }
        close_menu(&mut out, &mut state)?;
        out.restore()?;
        let status = matches!(action, Action::Run(Command::Status))
            || matches!(&action, Action::Preview(text) if matches!(state.parse(text), Some((Command::Status, _))));
        if status && (reply.started || !reply.thought_text.is_empty()) {
            // Status is out-of-band: separate its output without closing an open Markdown fence
            // or flushing a thought that has not received its Thought event yet.
            if reply.started && (!reply.edge.is_empty() || !reply.newline) {
                transcript(&mut out, &reply.edge)?;
                reply.edge.clear();
                reply.newline = true;
            }
        } else {
            reply.finish(&mut out)?;
        }
        let mut exiting = false;
        let busy = running.is_some() || !queue.is_empty();
        // Timer and voice submissions can create a session between key events.
        let action_scope = ScheduleScope::of(chat);
        let mut reset_workspace = false;
        let result: Result<()> = (|| {
            match action {
                Action::InstallUpdate => {
                    line(&mut out, crate::t!("正在下载并校验更新…"))?;
                    state.update = StartupUpdate::Installing(chat.runtime.spawn(crate::update::install_latest()));
                    return Ok(());
                }
                Action::IgnoreUpdate(version) => {
                    return crate::update::save_skipped_version(&version);
                }
                Action::Approve(decision) => {
                    if let SessionPeer::Attached { client, pending_approval_id, .. } = &mut peer {
                        if let Some(id) = pending_approval_id.take() {
                            state.clear_approval();
                            client.approve(id, decision);
                        }
                        return Ok(());
                    }
                    let Some(crate::engine::Approval { name, summary: _, rule: _, sandbox_choice: _, once_only: _, reply }) =
                        state.clear_approval()
                    else {
                        return Ok(());
                    };
                    let note = decision_note(&name, &decision);
                    let _ = reply.send(decision);
                    if let SessionPeer::Host { broker, pending_approval_id, .. } = &mut peer
                        && let Some(id) = pending_approval_id.take()
                    {
                        broker.publish(crate::broker::WireEvent::ApprovalResolved { id, decision: note.clone() });
                    }
                    line(&mut out, &note)?;
                    return Ok(());
                }
                Action::Answer(answer) => {
                    if let SessionPeer::Attached { client, pending_question_id, .. } = &mut peer {
                        if let Some(id) = pending_question_id.take() {
                            state.clear_question();
                            client.answer_question(id, answer);
                        }
                        return Ok(());
                    }
                    let Some(crate::engine::Question { reply, .. }) = state.clear_question() else {
                        return Ok(());
                    };
                    let note = answer_note(&answer);
                    let _ = reply.send(answer);
                    if let SessionPeer::Host { broker, pending_question_id, .. } = &mut peer
                        && let Some(id) = pending_question_id.take()
                    {
                        broker.publish(crate::broker::WireEvent::QuestionResolved { id });
                    }
                    line(&mut out, &note)?;
                    return Ok(());
                }
                Action::CycleMode => {
                    if busy || peer.remote_busy() { return Ok(()); }
                    chat.settings.select_execution(next_mode(chat.settings.execution));
                    chat.engine = chat.engine.clone().options(&chat.settings);
                    state.status.clear();
                    state.idle = crate::idle_label(Some(chat));
                    line(&mut out, &crate::t!("已切换模式：{}", crate::label(chat.settings.execution)))?;
                    return Ok(());
                }
                Action::Permissions(permissions, notice, session) => {
                    if peer.remote_busy() {
                        return Err(crate::t!("请等待队列完成后再切换").into());
                    }
                    apply_permissions_action(&mut out, chat, &mut state, permissions, &notice, session)?;
                    return Ok(());
                }
                Action::CheatSheet => {
                    for text in cheat_sheet() { line(&mut out, &text)?; }
                    return Ok(());
                }
                Action::Scroll(_) => return Ok(()),
                Action::None => return Ok(()),
                _ => (),
            }
            if let Action::Connect = action {
                let model = finish_connect(&mut state)?;
                connect_and_remember(&mut out, chat, model, running.is_some())?;
                if color {
                    open_effort_picker(&mut state, chat);
                }
                return Ok(());
            }
            let (command, argument) = match action {
                Action::Run(command) => (Some(command), String::new()),
                Action::Preview(text) if text.starts_with('/') => {
                    // A skill or command installed while the session runs answers without
                    // `/reload`: a name nothing knows rereads the catalog once, here on submission.
                    state.reread_if_unknown(&text, &chat.settings.root, chat.settings.tools.as_ref());
                    match state.resolve(&text) {
                    Resolved::Builtin(command, argument) => (Some(command), argument.to_owned()),
                    Resolved::Custom(custom, argument) => {
                        // `/name args` sends the expanded body at once; `/name` only fills
                        // the draft, for the arguments to be typed and the prompt edited.
                        let prompt = custom.prompt(argument);
                        if argument.is_empty() {
                            state.fill_draft(prompt);
                        } else { enqueue(&mut out, &mut state, chat, &mut schedule, &mut queue, &mut peer, prompt)?; }
                        return Ok(());
                    }
                    Resolved::Skill(skill, argument) => {
                        // `/name` typed in full only prepares the line for the task, as
                        // `/skills` fills it; the line that kept its space — from Tab, from
                        // `/skills`, or from that preparation once Enter comes again — runs
                        // the skill on the workspace as it stands.
                        if argument.is_empty() && text.trim_end() == text {
                            let (name, _) = split(&text);
                            state.fill_draft(format!("{name} "));
                        } else {
                            let body = expand_skill_turn(chat, &skill, argument);
                            enqueue(&mut out, &mut state, chat, &mut schedule, &mut queue, &mut peer, body)?;
                        }
                        return Ok(());
                    }
                    Resolved::Unknown(name) => {
                        let text = state.unknown(name);
                        line(&mut out, &text)?;
                        return Ok(());
                    }
                    }
                },
                Action::Preview(text) if !text.is_empty() => {
                    return enqueue(&mut out, &mut state, chat, &mut schedule, &mut queue, &mut peer, text);
                }
                _ => return Ok(()),
            };
            let command = command.unwrap();
            // Reject before dispatch (including settings audit and session parking).
            let query = command == Command::Local("/agents")
                && matches!(argument.as_str(), "schedule" | "schedule status" | "model" | "model status");
            let busy = command_busy(command, busy, peer.remote_busy()) && !query;
            if peer.remote_busy() && match command {
                Command::New | Command::Resume | Command::Continue => true,
                Command::Worktrees => !matches!(argument.as_str(), "" | "list"),
                Command::Local("/mcps" | "/mcp" | "/fork" | "/remember" | "/forget" | "/export"
                    | "/workflow" | "/update" | "/plugins" | "/plugin") => true,
                Command::Local("/mode" | "/trust") => !matches!(argument.as_str(), "" | "status"),
                Command::Local("/permissions") => !matches!(argument.split_whitespace().collect::<Vec<_>>().as_slice(),
                    [] | ["check", ..] | ["mode"] | ["global"] | ["global", "status"]),
                Command::Local("/add-dir" | "/rename") => !argument.is_empty(),
                _ => false,
            } {
                return Err(crate::t!("请等待队列完成后再切换").into());
            }
            if matches!(command, Command::Status | Command::Local("/tasks")) {
                let mut text = format!("{} · 后台会话 {}", chat.settings.sandbox_status(), background_runs.len());
                if !background_runs.is_empty() {
                    for (id, title) in chat.runtime.block_on(chat.store.list())? {
                        if let Some(bg) = background_runs.get(&id) {
                            let status = match &bg.running {
                                Some(active) => format!("{}s", active.started.elapsed().as_secs()),
                                None => format!("排队 {}", bg.queue.len()),
                            };
                            text.push_str(&format!("\n/resume {} · {} · {}", safe(&id), status, safe(&session_title(&title))));
                        }
                    }
                }
                if command == Command::Local("/tasks") && color && !background_runs.is_empty() {
                    if chat.id.is_some() {
                        text.push('\n');
                        text.push_str(&crate::commands::execute(chat, "/tasks", "", busy)?);
                    }
                    open_picker(&mut state, Picker::view("Tasks", text));
                    return Ok(());
                }
                line(&mut out, &text)?;
            }
            if chat.id.is_none()
                && let Some(text) = empty_session(command, chat.settings.compact_bytes)
            {
                line(&mut out, &text)?;
                return Ok(());
            }
            match command {
                Command::Exit => exiting = true,
                Command::Status => {
                    let session = chat
                        .id
                        .as_deref()
                        .map(safe)
                        .unwrap_or_else(|| crate::t!("未创建").into());
                    let state_text = if running.is_some() || peer.remote_busy() {
                        crate::t!("运行中")
                    } else {
                        crate::t!("空闲")
                    };
                    line(
                        &mut out,
                        &crate::t!("会话：{} · {} · 排队 {}", session, state_text, queue.len()),
                    )?;
                    let caps = chat.engine.model().capabilities();
                    let flag = |ok| if ok { "✓" } else { "−" };
                    line(&mut out, &format!("{} {} · {} {} · {} {} · {} {} · {} {} · Responses {}",
                        crate::t!("上下文窗口"), caps.context_window, crate::t!("视觉"), flag(caps.supports_vision),
                        crate::t!("并行工具"), flag(caps.supports_parallel_tools), crate::t!("推理"), flag(caps.supports_reasoning),
                        crate::t!("提示缓存"), flag(caps.supports_prompt_cache), flag(caps.prefer_responses)))?;
                    if let Some(gauge) = crate::ctx_gauge(
                        chat.engine.context_tokens(), caps.context_window,
                    ) { line(&mut out, &gauge)?; }
                    extra(&mut out, chat, "/settings", "", busy)?;
                }
                Command::Local("/update") => start_update(&mut out, &mut state, &argument, &chat.runtime)?,
                Command::Local("/language") => {
                    language_command(&mut out, &mut state, &argument, color)?;
                    state.idle = crate::idle_label(Some(chat));
                }
                Command::Local("/mcps" | "/mcp") if argument.is_empty() && color => {
                    let path = crate::mcp::path()?;
                    state.mcp =
                        Some(McpPanel::open(chat.runtime.clone(), path, chat.settings.execution == crate::Execution::Plan));
                    state.selected = 0;
                }
                Command::Local("/mcps" | "/mcp")
                    if matches!(argument.as_str(), "" | "doctor") && chat.settings.execution != crate::Execution::Plan =>
                {
                    let path = crate::mcp::path()?;
                    if let Some(task) = discovery.replace(chat.runtime.spawn(crate::commands::mcp_summary(path))) {
                        task.abort();
                    }
                    line(&mut out, crate::t!("正在发现 MCP 工具…"))?;
                }
                Command::Local("/mcp") => extra(&mut out, chat, "/mcps", &argument, busy)?,
                Command::Local("/permissions") if argument.is_empty() && color && !peer.remote_busy() => {
                    state.permissions = Some(PermissionPanel::open(chat));
                    state.selected = 0;
                }
                #[cfg(windows)]
                Command::Local("/permissions") if argument.starts_with("trial ") || argument.starts_with("export ") || argument.starts_with("apply ") => {
                    use crate::sandbox::trial::Mode;
                    let (mode, command) = if let Some(rest) = argument.strip_prefix("export ") {
                        let (name, cmd) = rest.trim().split_once(' ').unwrap_or(("", ""));
                        (Mode::Export(name), cmd.trim())
                    } else if let Some(cmd) = argument.strip_prefix("apply ") {
                        (Mode::Apply, cmd.trim())
                    } else { (Mode::Trial, argument[6..].trim()) };
                    let result = if busy || peer.is_attached() {
                        Err("Requires an idle local terminal".into())
                    } else {
                        crate::sandbox::trial::run(chat, command, mode, |prompt| PermissionPanel::confirm_local(&mut out, prompt))
                    };
                    line(&mut out, &result.unwrap_or_else(|e| format!("AppContainer: {e}")))?;
                }
                Command::Local("/permissions") if argument.split_whitespace().eq(["mode", "full-access"]) => {
                    let confirmed = !busy && !peer.is_attached() && PermissionPanel::confirm_full_access(&mut out)?;
                    let text = crate::commands::permission_mode(chat, Some("full-access"), busy, confirmed)?;
                    line(&mut out, &text)?;
                }
                Command::Local("/effort" | "/variants") if color && argument.is_empty() => {
                    if !open_effort_picker(&mut state, chat) {
                        extra(&mut out, chat, "/effort", "", busy)?;
                    }
                }
                Command::Local("/thinking") if color && argument.is_empty() => {
                    let next = if chat.settings.thinking { "off" } else { "on" };
                    extra(&mut out, chat, "/thinking", next, busy)?;
                    out.expanded=chat.settings.thinking;
                }
                Command::Local("/agents")
                    if color
                        && argument.is_empty()
                        && (state.board.open || !state.board.rows.is_empty() || busy) =>
                {
                    state.board.open = !state.board.open;
                }
                Command::Local("/agents") if color && argument.is_empty() => {
                    let agents = crate::commands::agent_list(chat, crate::agents::global_dir().ok().as_deref())?;
                    let current = chat.settings.agent.as_ref().map_or("off", |agent| agent.name.as_str());
                    let mut picker = Picker::setting("/agents", crate::t!("选择 Agent"), &["off"], current);
                    picker.items[0].label = "default".into();
                    picker.items.push(Choice { label: "Schedule".into(), key: "schedule".into(), note: chat.engine.schedule_status(), ..Default::default() });
                    picker.items.push(Choice { label: "Models".into(), key: "model".into(), note: crate::agent_routing::summary().unwrap_or_else(|_| "Invalid agent-routing.json".into()), ..Default::default() });
                    for (mode, limit) in [("auto", "4→16"), ("eco", "2"), ("balanced", "4"), ("performance", "8"), ("turbo", "16")] {
                        picker.items.push(Choice { label: format!("Schedule · {mode}"), key: format!("schedule {mode}"), note: limit.into(), ..Default::default() });
                    }
                    picker.items.extend(agents.into_iter().map(|agent| Choice {
                        note: if agent.name == current { crate::t!("当前").to_owned() } else { agent.description },
                        label: agent.name.clone(),
                        key: agent.name,
                        ..Default::default()
                    }));
                    open_picker(&mut state, picker);
                }
                Command::Local("/project" | "/projects") if color && argument.is_empty() => {
                    let mut picker = Picker::setting("/project", crate::t!("近期项目"), &[], "");
                    picker.items = chat
                        .runtime
                        .block_on(chat.store.projects())?
                        .into_iter()
                        .filter(|path| {
                            std::path::Path::new(path).is_dir() && path.trim() == path && !path.chars().any(char::is_control)
                        })
                        .map(|path| Choice {
                            note: if std::path::Path::new(&path) == chat.settings.root {
                                crate::t!("当前").to_owned()
                            } else {
                                String::new()
                            },
                            label: path.clone(),
                            key: path,
                            ..Default::default()
                        })
                        .collect();
                    if picker.items.is_empty() {
                        line(&mut out, crate::t!("尚无可打开的近期项目。用法：/project 目录"))?;
                    } else { open_picker(&mut state, picker); }
                }
                Command::Local(name @ ("/hooks" | "/context" | "/diff" | "/tasks" | "/debug"))
                    if color && argument.is_empty() =>
                {
                    let title = match name {
                        "/hooks" => "Hooks",
                        "/context" => crate::t!("上下文"),
                        "/diff" => crate::t!("工作区变更"),
                        "/debug" => crate::t!("本地诊断"),
                        _ => "Tasks",
                    };
                    let text = crate::commands::execute(chat, name, &argument, busy)?;
                    open_picker(&mut state, Picker::view(title, text));
                }
                Command::Local("/voice") => {
                    let model = chat.engine.model();
                    handle_voice_local(
                        &mut out,
                        &mut state,
                        &chat.settings.root,
                        &chat.runtime,
                        Some(model),
                        &mut voice_rec,
                        &mut voice_stt,
                        &mut voice_live,
                        &mut voice_tick,
                        &mut voice_install,
                        running.is_some(),
                        &argument,
                        color,
                    )?;
                }
                Command::Local("/desktop") => {
                    handle_desktop_local(&mut out, &argument)?;
                }
                Command::Local("/plugins" | "/plugin") if argument.trim().is_empty() && color => {
                    open_plugins_hub(&mut state, &chat.settings.root, chat.settings.tools.as_ref());
                }
                Command::Local("/skills") => {
                    handle_skills_local(
                        &mut out,
                        &mut state,
                        &chat.settings.root,
                        chat.settings.tools.as_ref(),
                        argument,
                        color,
                    )?;
                }
                Command::Local("/reload") => match reload(chat, &mut state.catalog) {
                    Ok(text) => line(&mut out, &text)?,
                    Err(error) => failure(&mut out, &error.to_string())?,
                },
                Command::Worktrees => extra(&mut out, chat, "/worktrees", &argument, busy)?,
                Command::Editor | Command::Terminal => {
                    child(&guard, &mut out, &mut state, &chat.settings.root, command)?
                }
                // A level, typed or picked, also becomes what the profile (or the preference
                // without one) starts with next time; it applies to the next turn, so it
                // is allowed while a queue runs. A failed save keeps the change for the
                // session.
                Command::Local(name @ ("/effort" | "/variants")) if !argument.is_empty() => {
                    extra(&mut out, chat, name, &argument, busy)?;
                    peer.set_effort(chat.settings.effort);
                    if let Err(error) = crate::profiles::set_model_effort(
                        chat.settings.model.profile.as_deref(),
                        Some(chat.settings.model.name.as_str()),
                        chat.settings.effort,
                    ) {
                        failure(&mut out, &error.to_string())?;
                    }
                }
                Command::Local("/fork") => {
                    fork_session(
                        &mut out,
                        chat,
                        &argument,
                        &mut running,
                        &mut queue,
                        &mut background_runs,
                        &mut reply,
                        &mut state,
                        &mut peer,
                    )?;
                }
                cmd @ (Command::Local("/verbose" | "/density") | Command::Themes) =>
                    display_command(&mut out, &mut state, Some(&*chat), cmd, &argument)?,
                Command::Local("/trust") => {
                    handle_trust_command(&mut out, chat, &mut state, &argument, busy)?;
                }
                Command::Local(name @ ("/cd" | "/open" | "/project" | "/projects")) if !argument.trim().is_empty() => {
                    workspace_command(&mut out, &mut state, chat, name, &argument, busy, &background_runs)?;
                    reset_workspace = true;
                }
                Command::Local(name) => {
                    extra(&mut out, chat, name, &argument, busy)?;
                    if name == "/thinking" { out.expanded = chat.settings.thinking; }
                }
                Command::Timeline => {
                    let id = chat.id.as_deref().ok_or_else(|| crate::t!("尚无当前会话"))?;
                    show_messages(&mut out, &chat.runtime.block_on(chat.store.load(id))?)?;
                }
                Command::Models if argument.is_empty() => {
                    let active = chat.engine.model();
                    open_profile_picker(&mut out, &mut state, active.profile.as_deref(), Some(active.name.as_str()))?;
                    if model_refresh.is_none() && crate::profiles::cache_needs_refresh() {
                        model_refresh = Some((chat.runtime.spawn(crate::profiles::refresh_cached_models()), false));
                    }
                }
                Command::Models if argument == "refresh" => {
                    if model_refresh.is_none() {
                        model_refresh = Some((chat.runtime.spawn(crate::profiles::refresh_cached_models()), true));
                    }
                    line(&mut out, "正在刷新供应商模型列表…")?;
                }
                Command::Connect if argument.is_empty() => {
                    state.connect = Some(Connect::start(chat.runtime.clone()));
                }
                Command::Connect | Command::Models => {
                    let pick_effort = std::mem::take(&mut state.pick_effort_after_model);
                    if let Some(model) = profile_argument(&mut out, &argument, chat.engine.model().profile.as_deref())? {
                        connect_and_remember(&mut out, chat, model, running.is_some())?;
                        if pick_effort && color {
                            open_effort_picker(&mut state, chat);
                        }
                    }
                }
                Command::Help if color && argument.is_empty() => { open_help(&mut state, Some(chat)); }
                Command::Help => {
                    for text in help_lines(&state, &argument) { line(&mut out, &text)?; }
                }
                Command::Clear => clear_view(&mut out, &state, Some(chat))?,
                Command::List => {
                    let pinned = chat.store.pinned()?;
                    let sessions = chat.runtime.block_on(chat.store.list())?;
                    if sessions.is_empty() {
                        line(&mut out, crate::t!("当前目录没有会话。"))?;
                    } else {
                        for (id, title) in sessions {
                            let pin = if pinned.contains(&id) { PIN } else { "" };
                            line(&mut out, &format!("{pin}{} · {}", safe(&id), safe(&title)))?;
                        }
                    }
                }
                Command::New => {
                    new_session(
                        &mut out,
                        chat,
                        &argument,
                        &mut running,
                        &mut queue,
                        &mut background_runs,
                        &mut reply,
                        &mut state,
                        &mut peer,
                    )?;
                }
                Command::Resume if argument.is_empty() => {
                    let sessions = chat.runtime.block_on(chat.store.list_with_counts())?;
                    if sessions.is_empty() { return Err(crate::t!("没有可恢复的会话").into()); }
                    let pinned = chat.store.pinned()?;
                    let mut running_ids: std::collections::HashSet<String> = background_runs.iter()
                        .filter(|(_, bg)| bg.running.is_some()).map(|(id, _)| id.clone()).collect();
                    if running.is_some()
                        && let Some(cur) = chat.id.as_ref()
                    {
                        running_ids.insert(cur.clone());
                    }
                    state.picker = Some(Picker::sessions_with_counts(sessions, chat.id.as_deref(), &pinned, &running_ids));
                }
                Command::Resume | Command::Continue => {
                    resume_session(
                        &mut out,
                        chat,
                        argument,
                        &mut running,
                        &mut queue,
                        &mut background_runs,
                        &mut reply,
                        &mut state,
                        &mut peer,
                    )?;
                }
                Command::History => {
                    let id = chat.id.as_deref().ok_or_else(|| crate::t!("尚无当前会话"))?;
                    let messages = chat.runtime.block_on(chat.store.load(id))?;
                    let prompts = messages
                        .iter()
                        .filter(|m| m["role"] == "user")
                        .filter_map(|m| m["content"].as_str())
                        .filter(|s| s.len() <= 65536)
                        .map(safe)
                        .collect();
                    state.search = Some(Search { query: argument, prompts, index: 0 });
                }
                Command::CopyMode => {
                    let status = copy_mode(&argument);
                    line(&mut out, status)?;
                }
                Command::Copy => {
                    let (mode, rest) = split(&argument);
                    let file = mode == "file";

                    let id = chat.id.as_deref().ok_or_else(|| crate::t!("尚无当前会话"))?;
                    let messages = chat.runtime.block_on(chat.store.load(id))?;
                    if file {
                        let index = copy_index(rest)?;
                        let raw = nth_reply(&messages, index).ok_or_else(|| crate::t!("没有可复制的回复"))?;
                        let text = sanitize_paste(raw, true);
                        if text.trim().is_empty() { return Err(crate::t!("没有可复制的回复").into()); }
                        let root = chat.store.directory();
                        let dir = crate::platform::Dir::open_absolute(root)?;
                        let name = format!("reply-{}-{}.md", std::process::id(), crate::log::now_ms());
                        let mut output = dir.create_exclusive(&name)?;
                        if let Err(error) = output.write_all(text.as_bytes()).and_then(|_| output.flush()) {
                            drop(output);
                            let _ = dir.remove(&name);
                            return Err(error.into());
                        }
                        line(&mut out, &format!("已保存回复原文：{}", crate::platform::display_path(&root.join(name))))?;
                    } else {
                        let text = copy_payload(&messages, &argument, out.expanded && out.density == Density::Rich)?;
                        let status = clipboard(&mut out, &text)?;
                        line(&mut out, status)?;
                    }
                }
                Command::Compact | Command::Plan | Command::Goal | Command::Swarm | Command::Review
                | Command::Btw | Command::Init | Command::Handoff | Command::Boost
                    if peer.is_attached() =>
                {
                    return Err(crate::t!("当前为附着终端，请在宿主终端执行该命令或退出附着后重试。").into());
                }
                Command::Compact => {
                    let id = chat.id.clone().ok_or_else(|| crate::t!("尚无当前会话"))?;
                    if queue.len() >= 8 { return Err(crate::t!("队列已满（8）").into()); }
                    queue.push_back(Job::Compact { id });
                    line(&mut out, crate::t!("压缩已排队。"))?;
                }
                Command::Plan => {
                    let task = argument.trim();
                    if task.is_empty() { return Err(crate::t!("用法：/plan 任务").into()); }
                    if queue.len() >= 8 { return Err(crate::t!("队列已满（8）").into()); }
                    let id = get_or_create_session(chat, &mut schedule, task)?;
                    user_line(&mut out, &crate::t!("计划：{task}", task = task))?;
                    chat.settings.files.clear();
                    queue.push_back(Job::Plan { id, prompt: task.to_owned() });
                }
                Command::Goal => {
                    let task = argument.trim();
                    if task.is_empty() { return Err(crate::t!("用法：/goal 目标").into()); }
                    if queue.len() >= 8 { return Err(crate::t!("队列已满（8）").into()); }
                    let id = get_or_create_session(chat, &mut schedule, task)?;
                    user_line(&mut out, &crate::t!("目标：{task}", task = task))?;
                    queue.push_back(Job::Turn { id, prompt: goal_prompt(task) });
                }
                Command::Swarm => swarm(&mut out, chat, &mut schedule, &mut queue, &argument)?,
                Command::Review => {
                    if queue.len() >= 8 { return Err(crate::t!("队列已满（8）").into()); }
                    if chat.settings.tools.is_none() {
                        return Err(crate::t!("请先启用 --allow-read").into());
                    }
                    let id = get_or_create_session(chat, &mut schedule, crate::t!("代码审查"))?;
                    user_line(&mut out, crate::t!("审查当前改动"))?;
                    queue.push_back(Job::Review { id, root: chat.settings.root.clone() });
                }
                Command::Btw => {
                    let prompt = argument.trim();
                    if prompt.is_empty() { return Err(crate::t!("用法：/btw 问题").into()); }
                    if queue.len() >= 8 { return Err(crate::t!("队列已满（8）").into()); }
                    let prompt = safe(prompt);
                    line(&mut out, &crate::t!("旁问（独立回答，不写入会话）：{}", prompt))?;
                    queue.push_back(Job::SideQuestion { prompt: prompt.to_owned() });
                }
                Command::Init => {
                    if queue.len() >= 8 { return Err(crate::t!("队列已满（8）").into()); }
                    queue_job(
                        &mut out,
                        chat,
                        &mut schedule,
                        &mut queue,
                        crate::t!("初始化：分析仓库并生成或更新 LYON.md").to_owned(),
                        |id, _| Job::Turn { id, prompt: crate::commands::init_prompt() },
                    )?;
                }
                Command::Handoff => {
                    // The path is checked before anything is sent.
                    let path = match crate::commands::handoff_path(&chat.settings.root, &argument) {
                        Ok(path) => path,
                        Err(error) => {
                            line(&mut out, &error.to_string())?;
                            return Ok(());
                        }
                    };
                    if queue.len() >= 8 { return Err(crate::t!("队列已满（8）").into()); }
                    let prompt = crate::commands::handoff_prompt(&path);
                    queue_job(
                        &mut out,
                        chat,
                        &mut schedule,
                        &mut queue,
                        crate::t!("交接记录：{path}", path = path),
                        move |id, _| Job::Turn { id, prompt },
                    )?;
                }
                Command::Boost => boost(&mut out, chat, &mut schedule, &mut queue, &argument)?,
                Command::Schedule => {
                    let scope = ScheduleScope::of(chat);
                    let text = schedule.run(&chat.runtime, &argument, scope);
                    for text in text.split('\n') { line(&mut out, text)?; }
                }
                Command::Queue if argument.eq_ignore_ascii_case("clear") => {
                    let count = queue.len();
                    queue.clear();
                    line(&mut out, &crate::t!("已清空排队（{count} 项）。", count = count))?;
                }
                Command::Queue => {
                    if queue.is_empty() {
                        line(&mut out, crate::t!("队列为空。"))?;
                    } else {
                        line(&mut out, &crate::t!("排队 {} 项：", queue.len()))?;
                        for (index, job) in queue.iter().enumerate() {
                            line(&mut out, &format!("{}. {}", index + 1, job.headline()))?;
                        }
                    }
                }
                Command::Title => title_command(&mut out, &mut state, &argument, color)?,
            }
            Ok(())
        })();
        if let Err(error) = result { failure(&mut out, &error.to_string())?; }
        state.tools.clone_from(&chat.settings.tools);
        state.mentions = None;
        // `/cd`, `/project`, `/new`, `/resume`, `/continue`, `/fork` moved the
        // session or workspace: drop scheduled prompts bound to the old context.
        let next_scope = ScheduleScope::of(chat);
        if reset_workspace || next_scope != last_scope || next_scope != action_scope {
            state.checklist.clear();
            state.task_steps.clear();
            if let Some(id) = &chat.id && let Ok(history) = chat.runtime.block_on(chat.store.load(id)) {
                state.restore_checklist(chat, &history);
            }
            let cancelled = schedule.cancel_except((!reset_workspace).then_some(&next_scope));
            if cancelled > 0 {
                line(&mut out, &crate::t!("已取消 {count} 个原会话定时任务。", count = cancelled))?;
            }
            last_scope = next_scope;
        }
        // `/cd` and `/project` moved the session: the project's commands and skills
        // are the new directory's from the next keystroke on.
        if state.catalog.root != chat.settings.root {
            state.catalog = Catalog::load(&chat.settings.root, chat.settings.tools.as_ref());
        }
        if exiting {
            for (_, bg) in background_runs.drain() {
                if let Some(active) = &bg.running { let _ = active.job.try_cancel(); }
                drop(bg);
            }
            drop(running);
            line(&mut out, crate::t!("已退出。"))?;
            out.flush()?;
            return Ok(());
        }
    }
}

const FOOTER: u16 = 3;
const APPROVAL_HINT: &str = "↑↓ 选择 · Enter 确认 · 1/2/3 或 y/a/n 快捷 · Esc 拒绝";
const APPROVAL_PAGES: &str = " · PgUp/PgDn 查看完整";
/// The hint of a multi question; a single question's hint names its shortcuts, so
/// [`question_hint`] builds it.
const QUESTION_HINT_MULTI: &str = "↑↓ 选择 · Space 勾选 · Enter 提交 · Esc 取消";
const QUESTION_HINT_INPUT: &str = "输入答案 · Enter 提交 · Esc 返回";
const QUESTION_CUSTOM: &str = "自定义输入…";
const QUESTION_CUSTOM_NOTE: &str = "输入自己的答案";
/// The most characters a custom answer takes.
const QUESTION_INPUT_CHARS: usize = 1024;
const SCROLL_HINT: &str = "↑ 回看中 · End 跳回底部";
const WHEEL_ROWS: i32 = 3;

fn update_result(out: &mut Screen<impl Write>, result: Result<String>) -> io::Result<()> {
    match result {
        Ok(message) => line(out, &message),
        Err(error) => failure(out, &crate::t!("更新失败：{error}", error = error)),
    }
}

// Inline mode shares the terminal with the user's shell. Clear only the
// viewport on a preview-to-live handoff, never the emulator's saved lines.
fn prepare_live_page(out: &mut Screen<impl Write>) -> io::Result<()> {
    if out.color && out.inline {
        // tmux archives even a 2J erase. Erase the visible preview in place
        // instead, leaving saved lines outside the viewport untouched.
        for row in 0..out.rows {
            queue!(out, cursor::MoveTo(0, row), Clear(ClearType::CurrentLine))?;
        }
        execute!(out, cursor::MoveTo(0, 0))?;
    }
    Ok(())
}

fn clear_view(out: &mut Screen<impl Write>, state: &State, chat: Option<&crate::Chat>) -> io::Result<()> {
    // Inline shares the user's terminal history, even when the prompt is pinned.
    if out.inline || !out.color {
        return line(out, crate::t!("已清理当前输入，滚动历史保留。"));
    }
    out.forget();
    write!(out, "\x1b[r")?;
    execute!(out, Clear(ClearType::All), cursor::MoveTo(0, 0))?;
    reserve_prompt(out)?;
    queue!(out, cursor::SavePosition)?;
    brand(out, state, chat)
}

fn line(out: &mut Screen<impl Write>, text: &str) -> io::Result<()> {
    if let Some(message) = text.strip_prefix('✗') { return failure(out, message.trim_start()); }
    transcript(out, &styled(&format!("· {}", safe(text)), "2", out.color))
}

/// The interface-language wording of a model-layer failure. The model layer reports fixed
/// English reasons that its tests and the retry classification match on, so they are
/// worded here, at the screen; an HTTP status keeps its detail after the category, and
/// anything unrecognized is shown as it came.
fn model_reason(text: &str) -> String {
    const INCOMPLETE: &str = "模型输出不完整：连接在结束前中断";
    const CORRUPT: &str = "模型返回的数据损坏或格式无法识别";
    const BLOCKED: &str = "供应商拒绝了本次请求";
    let category = match text {
        "truncated model stream"
        | "model response incomplete or rejected"
        | "empty model response"
        | "model response interrupted"
        | "model stream ended without a terminal record" => INCOMPLETE,
        "invalid native history" => "原生历史记录与当前供应商不匹配，已忽略",
        "max_tokens must exceed the thinking budget" => "max_tokens 必须大于思考预算",
        "invalid image input" | "invalid image data" | "unsupported user input" => {
            "图片无效或格式不支持"
        }
        _ if text.starts_with("invalid tool ") => "工具定义或调用参数无效",
        _ if text.starts_with("model stream error")
            || text.starts_with("model response blocked (")
            || text.starts_with("model response stopped (") =>
        {
            BLOCKED
        }
        _ if text.starts_with("invalid model stream") || text.starts_with("model stream ") => {
            CORRUPT
        }
        _ if text.starts_with("model HTTP 429") || text.starts_with("model HTTP 5") => {
            "供应商暂时不可用或已限流"
        }
        _ if text.starts_with("model HTTP 4") => BLOCKED,
        _ => return text.to_owned(),
    };
    if text.starts_with("model HTTP ") {
        format!("{} · {text}", crate::i18n::text(category))
    } else { crate::i18n::text(category).to_owned() }
}

fn failure(out: &mut Screen<impl Write>, text: &str) -> io::Result<()> {
    let message = ColorTier::detect(out.color).error(&model_reason(text));
    transcript(out, &message)
}

/// The banner's place in the cached transcript and what it showed: `start` is the
/// absolute index of its first row (see [`Screen::base`]), `lines` how many rows it took
/// at `width`, and the rest what it was drawn from, so a repaint at another width draws
/// it again in place instead of replaying rows framed for the old one.
struct BannerMark {
    start: usize,
    lines: usize,
    width: usize,
    sigil: bool,
    compact: bool,
    path: String,
    model: String,
    mode: String,
}

const TRANSCRIPT_MAX_LINES: usize = 10_000;
const TRANSCRIPT_MAX_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct TextAnchor {
    line_abs: usize,
    byte: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Selection {
    start: TextAnchor,
    end: TextAnchor,
    dragging: bool,
}

#[derive(Clone, PartialEq, Eq)]
struct InlineFooterCache {
    width: usize,
    rows: u16,
    divider: String,
    prompt_lines: Vec<String>,
    hint: String,
    cursor_row: usize,
    cursor_col: usize,
}

struct Screen<W> {
    lines_bytes: usize,
    row_cache: std::collections::VecDeque<std::cell::Cell<(usize, usize)>>,
    evicted_rows: usize,
    history_loaded_from: usize,
    alternate: bool,
    density: Density,
    collapse_tools: bool,
    verbose_tools: bool,
    tool_history: Vec<ToolDetail>,
    new_output: bool,
    expanded: bool,
    writer: W,
    color: bool,
    inline: bool,
    pinned_dock: bool,
    inline_drawn: bool,
    inline_up: u16,
    // In draw order, including the divider, prompt and status. The cursor may
    // be inside the prompt, not on the last physical row of the frame.
    inline_row_widths: Vec<usize>,
    inline_cursor_col: usize,
    inline_footer: Option<InlineFooterCache>,
    // rxvt clips hard-ended lines on the initial page instead of reflowing them.
    clips_initial_page: bool,
    clips_inline_rows: bool,
    inline_midline: bool,
    inline_row: u16,
    lines: std::collections::VecDeque<String>,
    /// The absolute index of `lines.front()`; every row the deque evicts moves it on,
    /// so a banner's `start` keeps pointing at its first row or falls before the deque.
    base: usize,
    /// The newest banner on the page, while the deque still holds all of its rows.
    banner: Option<BannerMark>,
    column: usize,
    width: usize,
    /// The terminal's rows, from the same snapshot as `width` and refreshed with it.
    rows: u16,
    plain_draft: usize,
    held: bool,
    /// Whether the held viewport hides the display gutter of unwrapped prose
    /// (compact history). A selection that begins in the live alternate view
    /// keeps its visible gutter instead.
    hide_gutter: bool,
    dirty: bool,
}

impl<W: Write> Write for Screen<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> { self.writer.write(buf) }
    fn flush(&mut self) -> io::Result<()> { self.writer.flush() }
}

impl<W: Write> Screen<W> {
    fn new(writer: W, color: bool) -> Self {
        let (columns, rows) = terminal::size().unwrap_or((80, 24));
        Self {
            writer,
            density: Density::Rich,
            collapse_tools: false,
            verbose_tools: false,
            tool_history: Vec::new(),
            new_output: false,
            expanded: true,
            color,
            inline: false,
            pinned_dock: false,
            inline_drawn: false,
            inline_up: 0,
            inline_row_widths: Vec::new(),
            inline_cursor_col: 0,
            inline_footer: None,
            clips_initial_page: false,
            clips_inline_rows: false,
            inline_midline: false,
            inline_row: 0,
            lines: Default::default(),
            lines_bytes: 0,
            row_cache: Default::default(),
            evicted_rows: 0,
            history_loaded_from: 0,
            alternate: false,
            base: 0,
            banner: None,
            column: 0,
            width: usize::from(columns.max(1)),
            rows: rows.max(1),
            plain_draft: 0,
            held: false,
            hide_gutter: true,
            dirty: false,
        }
    }

    fn set_mode(&mut self, mode: Mode) {
        self.inline = mode == Mode::Inline;
        self.alternate = !self.inline;
        self.clips_initial_page = self.inline && std::env::var("TERM").is_ok_and(|t| t.starts_with("rxvt"));
        // xterm-256color alone is not an identifier: WT/VTE also advertise it.
        self.clips_inline_rows = self.clips_initial_page || std::env::var_os("TMUX").is_some()
            || std::env::var_os("XTERM_VERSION").is_some()
            || std::env::var("TERM").is_ok_and(|t| t.starts_with("screen") || t.starts_with("tmux"));
    }

    fn enforce_budget(&mut self) {
        while self.lines.len() > TRANSCRIPT_MAX_LINES || self.lines_bytes > TRANSCRIPT_MAX_BYTES {
            let line = self.lines.pop_front().unwrap();
            self.row_cache.pop_front();
            self.lines_bytes -= line.len();
            self.base += 1;
            if self.held {
                self.evicted_rows += line_row_count(&line, self.width);
                self.dirty = true;
            }
        }
    }

    fn row_count(&self, index: usize) -> usize {
        let cache = &self.row_cache[index];
        let (width, count) = cache.get();
        if width == self.width && width != 0 { return count; }
        let count = line_row_count(&self.lines[index], self.width);
        cache.set((self.width, count));
        count
    }

    fn hides_gutter(&self) -> bool { self.held && self.hide_gutter }

    fn append(&mut self, text: &str) -> io::Result<()> {
        if self.held && !text.is_empty() { self.new_output = true; }
        let expanded;
        let text = if text.contains('\t') {
            expanded = text.replace('\t', "    ");
            &expanded
        } else { text };
        let (rows_added, new_col) = measure(text, self.width, self.column, |_| {});
        self.column = new_col;
        if self.inline {
            let max_row = self.rows.saturating_sub(1);
            let added = u16::try_from(rows_added).unwrap_or(max_row);
            self.inline_row = self.inline_row.saturating_add(added).min(max_row);
        }
        if self.color || self.alternate {
            for part in text.split_inclusive('\n') {
                if self.lines.back().is_none_or(|line| line.ends_with('\n')) {
                    self.lines.push_back(String::new());
                    self.row_cache.push_back(Default::default());
                }
                self.lines.back_mut().unwrap().push_str(part);
                self.row_cache.back().unwrap().set((0, 0));
                self.lines_bytes += part.len();
                self.enforce_budget();
            }
            if self.held { return Ok(()); }
        }
        self.write_all(text.replace('\n', "\r\n").as_bytes())
    }

    fn uses_decstbm(&self) -> bool {
        !self.inline || self.pinned_dock
    }

    /// A screen too short for a DECSTBM region lets transcript rows overlap
    /// the pinned dock. At a fresh line, clear the overlapping dock rows before
    /// printing so dock residue never trails the notice: an ambiguously wide
    /// glyph can wrap the last punctuation onto the old prompt row, so the
    /// erase runs to the bottom of the screen rather than one row. It stays
    /// before the write, so it needs no guessed display width, cannot clip an
    /// exact-fit line and never touches earlier text. A held viewport writes
    /// nothing, so it clears nothing either.
    fn clear_overlapping_dock_before_line(&mut self) -> io::Result<()> {
        if self.color
            && self.inline
            && self.pinned_dock
            && !self.held
            && self.rows.saturating_sub(FOOTER) < 2
            && self.column == 0
        {
            queue!(self.writer, Clear(ClearType::FromCursorDown))?;
        }
        Ok(())
    }

    fn save(&mut self) -> io::Result<()> {
        if self.color && self.uses_decstbm() && !self.held {
            tty::note_saved_cursor_midline(self.column != 0);
            queue!(self.writer, cursor::SavePosition)?;
        }
        Ok(())
    }

    fn restore(&mut self) -> io::Result<()> {
        // A redraw can arrive before the resize event.
        let (width, rows) = if self.inline_drawn && !self.pinned_dock {
            terminal::size().map(|(w, h)| (usize::from(w.max(1)), h.max(1))).unwrap_or((self.width, self.rows))
        } else {
            (self.width, self.rows)
        };
        self.restore_at(width, rows)
    }

    fn restore_at(&mut self, width: usize, rows: u16) -> io::Result<()> {
        if self.color && self.inline && !self.pinned_dock {
            if self.inline_drawn {
                let width = width.max(1);
                let rows = rows.max(1);
                let clipped_banner = self.clips_initial_page && width != self.width
                    && self.banner.as_ref().is_some_and(|mark| {
                        mark.start == 0 && self.base == 0 && mark.lines == self.lines.len()
                            && mark.lines == usize::from(self.inline_row)
                            && mark.lines + self.inline_row_widths.len() <= usize::from(rows)
                    });
                let logical_up = self.inline_up;
                self.inline_row = self.inline_row.min(rows.saturating_sub(self.inline_row_widths.len() as u16));
                if width < self.width && !self.clips_inline_rows {
                    // The cursor is on the prompt (the status for a list). Only
                    // preceding rows and the cursor prefix add to MoveUp. ED
                    // clears the suffix and any wrapped status rows below it.
                    let cursor = usize::from(self.inline_up);
                    let wraps = |cells: usize| cells.saturating_sub(1) / width;
                    let mut physical = 0;
                    for (i, &cells) in self.inline_row_widths.iter().enumerate() {
                        if i == cursor {
                            let prefix = (self.inline_cursor_col / width).min(wraps(cells));
                            self.inline_up = (physical + prefix).min(usize::from(rows - 1)) as u16;
                        }
                        physical += 1 + wraps(cells);
                    }
                    let top = usize::from(rows).saturating_sub(physical) as u16;
                    self.inline_row = self.inline_row.min(top);
                }
                // A clipped initial banner is still entirely ours. Replace it
                // together with the prompt, never replay into user scrollback.
                if clipped_banner {
                    self.inline_up = logical_up + self.lines.len() as u16;
                }
                self.inline_up = self.inline_up.min(rows - 1);
                self.width = width;
                queue!(self.writer, cursor::Hide)?;
                if self.inline_up > 0 { queue!(self.writer, cursor::MoveUp(self.inline_up))?; }
                queue!(self.writer, cursor::MoveToColumn(0), Clear(ClearType::FromCursorDown))?;
                if clipped_banner {
                    self.reflow_banner(width);
                    for line in &self.lines {
                        self.writer.write_all(line.replace('\n', "\r\n").as_bytes())?;
                    }
                    self.inline_row = self.lines.len() as u16;
                }
                // Hard breaks survive growth. Keep the actual cursor anchor;
                // jumping to a guessed bottom row can leave holes in the transcript.
                if self.inline_midline && self.inline_up + 1 < rows {
                    queue!(self.writer, cursor::MoveUp(1), cursor::MoveToColumn(self.column.min(self.width) as u16))?;
                }
                self.inline_drawn = false;
                self.inline_up = 0;
                self.inline_row_widths.clear();
                self.inline_cursor_col = 0;
                self.inline_footer = None;
                self.inline_midline = false;
            }
        } else if self.color {
            queue!(self.writer, cursor::RestorePosition)?;
        } else if self.plain_draft != 0 {
            write!(self.writer, "\r{}\r", " ".repeat(self.plain_draft))?;
            self.plain_draft = 0;
        }
        Ok(())
    }

    /// Forgets the cached transcript and the banner's place in it: the next repaint has
    /// nothing of the old page to replay.
    fn forget(&mut self) {
        self.lines.clear();
        self.row_cache.clear();
        self.lines_bytes = 0;
        self.evicted_rows = 0;
        self.base = 0;
        self.banner = None;
        self.column = 0;
        self.dirty = false;
        self.new_output = false;
        self.tool_history.clear();
    }

    /// Draws the cached banner again for `width`, its rows replaced in place by the new
    /// frame's; the rows after it keep their place. A banner the deque has evicted, in
    /// whole or in part, is left as it is: it is off the page anyway.
    fn reflow_banner(&mut self, width: usize) {
        let Some(mut mark) = self.banner.take() else {
            return;
        };
        if mark.width == width {
            self.banner = Some(mark);
            return;
        }
        let Some(offset) = mark.start.checked_sub(self.base) else {
            return;
        };
        let Some(end) = offset.checked_add(mark.lines) else {
            return;
        };
        if end > self.lines.len() { return; }
        let text = crate::render::banner(width, mark.sigil, mark.compact, self.color, &mark.path, &mark.model, &mark.mode);
        let fresh: Vec<String> = text.split_inclusive('\n').map(str::to_owned).collect();
        self.lines_bytes -= self.lines.drain(offset..end).map(|s| s.len()).sum::<usize>();
        self.row_cache.drain(offset..end);
        self.lines_bytes += text.len();
        for (index, line) in fresh.iter().enumerate() {
            self.lines.insert(offset + index, line.clone());
            self.row_cache.insert(offset + index, Default::default());
        }
        self.enforce_budget();
        mark.lines = fresh.len();
        mark.width = width;
        self.banner = Some(mark);
    }
}

fn attached_remote_state(
    out: &mut Screen<impl Write>,
    state: &mut State,
    remote_busy: &mut bool,
    remote_status: &mut String,
    status: String,
    busy: bool,
) {
    if busy && !*remote_busy {
        out.tool_history.clear();
    }
    *remote_busy = busy;
    // The panel can persist edits inside its key handler, before action dispatch.
    if busy && state.permissions.take().is_some() { state.selected = 0; }
    *remote_status = status.clone();
    state.status = if busy { status } else { String::new() };
}

fn attached_turn_done(out: &mut Screen<impl Write>, reply: &mut Reply) -> io::Result<()> {
    reply.finish(out)?;
    reply.clear_pending_tools();
    Ok(())
}

fn transcript(out: &mut Screen<impl Write>, text: &str) -> io::Result<()> {
    out.clear_overlapping_dock_before_line()?;
    out.append(text)?;
    if !text.ends_with('\n') { out.append("\n")?; }
    out.save()
}

static MOUSE_CAPTURE_ACTIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn mouse_enabled() -> bool { std::env::var_os("LYON_RUST_MOUSE").is_some_and(|v| v != "0") }

/// Alternate full-screen mode supports autonomous mouse drag selection, auto-copy,
/// and wheel scroll, so mouse capture stays enabled unless `LYON_RUST_MOUSE=0`.
fn alt_mouse_enabled() -> bool { std::env::var_os("LYON_RUST_MOUSE").is_none_or(|v| v != "0") }

/// On Windows, `crossterm::event::DisableMouseCapture` fails with
/// `"Initial console modes not set"` if `EnableMouseCapture` was never called
/// in this process. Tracking activation keeps startup, `/copy-mode`, suspend,
/// and exit safe across Windows consoles while preserving Unix behavior.
fn enable_mouse_capture(out: &mut impl Write) -> io::Result<()> {
    execute!(out, EnableMouseCapture)?;
    MOUSE_CAPTURE_ACTIVE.store(true, std::sync::atomic::Ordering::Relaxed);
    Ok(())
}

fn disable_mouse_capture(out: &mut impl Write) -> io::Result<()> {
    if MOUSE_CAPTURE_ACTIVE.swap(false, std::sync::atomic::Ordering::Relaxed) {
        let _ = execute!(out, DisableMouseCapture);
    }
    Ok(())
}

fn queue_enable_mouse_capture(out: &mut impl Write) -> io::Result<()> {
    queue!(out, EnableMouseCapture)?;
    MOUSE_CAPTURE_ACTIVE.store(true, std::sync::atomic::Ordering::Relaxed);
    Ok(())
}

fn queue_disable_mouse_capture(out: &mut impl Write) -> io::Result<()> {
    if MOUSE_CAPTURE_ACTIVE.swap(false, std::sync::atomic::Ordering::Relaxed) {
        let _ = queue!(out, DisableMouseCapture);
    }
    Ok(())
}

fn repaint(out: &mut Screen<impl Write>, state: &mut State) -> io::Result<()> {
    let (columns, rows) = terminal::size().unwrap_or((out.width as u16, out.rows));
    repaint_at(out, state, columns.max(1), rows.max(1))
}

// Use one grid for erasure, the scroll region and the replay, even during a drag.
fn repaint_at(out: &mut Screen<impl Write>, state: &mut State, columns: u16, rows: u16) -> io::Result<()> {
    out.rows = rows;
    out.evicted_rows = 0;
    out.dirty = false;
    if state.menu_rows != 0 && mouse_enabled() && !state.scrollable {
        queue_disable_mouse_capture(out)?;
    }
    state.menu_rows = 0;
    state.prompt_top = None;
    if out.inline && !out.pinned_dock {
        let width = usize::from(columns);
        out.restore_at(width, rows)?;
        out.width = width;
        return Ok(());
    }
    set_scroll_bottom(out, rows.saturating_sub(FOOTER))?;
    queue!(out, cursor::MoveTo(0, 0), Clear(ClearType::FromCursorDown))?;
    let width = usize::from(columns.max(1));
    // The banner was framed for the width it was drawn at: draw it again for this one
    // before the rows go out, so the replayed page fits the terminal.
    if width != out.width { out.reflow_banner(width); }
    out.column = 0;
    out.width = width;
    if rows <= FOOTER { return out.save(); }
    let mut remaining = usize::from(rows.saturating_sub(FOOTER + 1));
    let mut first = out.lines.len();
    let mut wraps = std::collections::VecDeque::new();
    for line in out.lines.iter().rev() {
        wraps.clear();
        let (height, col) = measure(line, width, 0, |offset| {
            wraps.push_back(offset);
            if wraps.len() > remaining + 1 { wraps.pop_front(); }
        });
        if first == out.lines.len() { out.column = col; }
        if height > remaining {
            let take = remaining + usize::from(!line.ends_with('\n'));
            if take != 0 {
                let offset = wraps[wraps.len() - take];
                out.writer.write_all(style_at(line, offset).as_bytes())?;
                out.writer.write_all(line[offset..].replace('\n', "\r\n").as_bytes())?;
            }
            break;
        }
        remaining -= height;
        first -= 1;
    }
    for line in out.lines.range(first..) {
        out.writer.write_all(line.replace('\n', "\r\n").as_bytes())?;
    }
    out.save()
}

/// Repaints only the active scroll region `1..(rows - FOOTER - reserved_above)`
/// from `out.lines` without disturbing native scrollback, eliminating blank voids
/// when the bottom dock or completion menu shrinks.
fn repaint_scroll_region(
    out: &mut Screen<impl Write>,
    columns: u16,
    rows: u16,
    reserved_above: u16,
) -> io::Result<()> {
    let scroll_bottom = rows.saturating_sub(FOOTER + reserved_above).max(1);
    set_scroll_bottom(out, scroll_bottom)?;
    for r in 0..scroll_bottom {
        queue!(out, cursor::MoveTo(0, r), Clear(ClearType::CurrentLine))?;
    }
    queue!(out, cursor::MoveTo(0, 0))?;
    if rows <= FOOTER + reserved_above {
        return out.save();
    }
    let mut remaining = usize::from(scroll_bottom.saturating_sub(1));
    let width = usize::from(columns.max(1));
    let mut first = out.lines.len();
    out.column = 0;
    let mut wraps = std::collections::VecDeque::new();
    for line in out.lines.iter().rev() {
        wraps.clear();
        let (height, col) = measure(line, width, 0, |offset| {
            wraps.push_back(offset);
            if wraps.len() > remaining + 1 {
                wraps.pop_front();
            }
        });
        if first == out.lines.len() {
            out.column = col;
        }
        if height > remaining {
            let take = remaining + usize::from(!line.ends_with('\n'));
            if take != 0 {
                let offset = wraps[wraps.len() - take];
                out.writer.write_all(style_at(line, offset).as_bytes())?;
                out.writer
                    .write_all(line[offset..].replace('\n', "\r\n").as_bytes())?;
            }
            break;
        }
        remaining -= height;
        first -= 1;
    }
    for line in out.lines.range(first..) {
        out.writer
            .write_all(line.replace('\n', "\r\n").as_bytes())?;
    }
    out.save()
}

const INLINE_RESIZE_QUIET: std::time::Duration = std::time::Duration::from_millis(320);

/// A changed grid, from a resize event or the size poll that catches a font zoom without
/// one: the alternate screen is repainted from the cached transcript at the new width,
/// the banner drawn again to fit; the inline frame is re-anchored by the same repaint;
/// a plain draft that wrapped is erased so it wraps anew at the new edge.
fn resized(out: &mut Screen<impl Write>, state: &mut State, cols: u16, rows: u16, color: bool) -> io::Result<()> {
    let width = usize::from(cols.max(1));
    out.rows = rows.max(1);
    if color && !out.inline && let Some(top) = state.scroll {
        let mut remaining = top.saturating_sub(out.evicted_rows);
        let mut index = 0;
        while index < out.lines.len() && remaining >= out.row_count(index) {
            remaining -= out.row_count(index);
            index += 1;
        }
        let mut byte = 0;
        if let Some(line) = out.lines.get(index) {
            measure(line, out.width, 0, |offset| {
                if remaining > 0 { byte = offset; remaining -= 1; }
            });
        }
        // A reflowed banner can change length even when no history was evicted.
        let old_len = out.lines.len();
        let old_base = out.base;
        let after_banner = out.banner.as_ref().is_some_and(|m| m.start + m.lines <= old_base + index);
        out.reflow_banner(width);
        index = if after_banner { out.lines.len().saturating_sub(old_len - index) }
            else { index.saturating_sub(out.base - old_base) };
        out.width = width;
        out.evicted_rows = 0;
        out.dirty = false;
        let mut top: usize = (0..index.min(out.lines.len())).map(|i| out.row_count(i)).sum();
        if let Some(line) = out.lines.get(index) {
            measure(line, width, 0, |offset| top += usize::from(offset <= byte));
        }
        let avail = usize::from(rows.saturating_sub(FOOTER));
        if let Some(next) = scrolled(transcript_rows(out), avail, Some(top), 0) {
            state.scroll = Some(next);
            out.held = true;
            set_scroll_bottom(&mut out.writer, rows.saturating_sub(FOOTER))?;
            return draw_scroll(out, next, rows);
        }
    }
    state.scroll = None;
    state.scroll_anchor = None;
    state.selection = None;
    out.hide_gutter = true;
    if color {
        out.held = false;
        if (out.inline && out.inline_drawn) || out.pinned_dock {
            write!(out, "\x1b[?2026h")?;
            repaint_at(out, state, cols.max(1), rows.max(1))?;
            write!(out, "\x1b[?2026l")?;
            return out.flush();
        }
        return repaint_at(out, state, cols.max(1), rows.max(1));
    }
    // plain_draft counts display cells; a full last row is not another wrap.
    let wrapped = out.plain_draft.saturating_sub(1) / width;
    if width < out.width && wrapped > 0 {
        queue!(out, cursor::MoveToColumn(0), Clear(ClearType::CurrentLine))?;
        for _ in 0..wrapped.min(usize::from(rows.saturating_sub(1))) {
            queue!(out, cursor::MoveUp(1), cursor::MoveToColumn(0), Clear(ClearType::CurrentLine))?;
        }
        out.plain_draft = 0;
    } else { out.restore()?; }
    out.width = width;
    Ok(())
}

/// Whether the grid differs from what the screen last drew for: what the per-tick size
/// poll and a resize event both ask before doing anything.
fn grid_changed(out: &Screen<impl Write>, cols: u16, rows: u16) -> bool {
    usize::from(cols.max(1)) != out.width || rows.max(1) != out.rows
}

fn reserve_prompt(out: &mut impl Write) -> io::Result<()> {
    let rows = terminal::size()?.1;
    set_scroll_bottom(out, rows.saturating_sub(FOOTER))
}

fn set_scroll_bottom(out: &mut impl Write, bottom: u16) -> io::Result<()> {
    // DECSTBM ignores equal margins; reset any old region instead.
    if bottom < 2 { out.write_all(b"\x1b[r") } else { write!(out, "\x1b[1;{bottom}r") }
}

fn page_size(rows: u16) -> usize { usize::from(rows.saturating_sub(FOOTER + 2).clamp(1, 6)) }

fn close_menu(out: &mut Screen<impl Write>, state: &mut State) -> io::Result<()> {
    state.last_dock_panel_rows = 0;
    if state.menu_rows != 0 {
        if mouse_enabled() && !state.scrollable { queue_disable_mouse_capture(out)?; }
        if out.inline && !out.pinned_dock {
            out.restore()?;
            state.menu_rows = 0;
            return Ok(());
        }
        let (columns, rows) = terminal::size()?;
        if !out.inline && state.scroll.is_none() {
            repaint_scroll_region(out, columns, rows, 0)?;
            state.menu_rows = 0;
            return Ok(());
        }
        if let Some(top) = state.prompt_top
            && top < rows
        {
            queue!(out, cursor::MoveTo(0, top), Clear(ClearType::FromCursorDown))?;
        }
        reserve_prompt(out)?;
        queue!(out, cursor::RestorePosition)?;
        state.menu_rows = 0;
    }
    Ok(())
}

fn click_completion(state: &mut State, _column: u16, row: u16) -> io::Result<()> {
    if state.menu_rows == 0 || std::env::var_os("LYON_RUST_MOUSE").is_some_and(|v| v == "0") {
        return Ok(());
    }
    let rows = terminal::size()?.1;
    let top = state.prompt_top.unwrap_or_else(|| rows.saturating_sub(FOOTER + state.menu_rows));
    if (top..top + state.menu_rows).contains(&row) {
        let size = page_size(rows);
        let index = state.selected / size * size + usize::from(row - top);
        if state.picker.is_some() || state.connect.is_some() || state.mcp.is_some() || state.permissions.is_some() {
            if index < state.entries().len() { state.selected = index; }
        } else { state.complete(index); }
    }
    Ok(())
}

fn plain_input(out: &mut Screen<impl Write>, state: &mut State) -> io::Result<()> {
    out.restore()?;
    if state.approval.is_some() || out.column != 0 { return out.flush(); }
    if let Some((view, items)) = update_view(state, usize::MAX) {
        writeln!(out, "\r\n{}\r", view.page)?;
        for (index, (name, note)) in items.iter().enumerate() {
            let mark = if index == view.selected { '>' } else { ' ' };
            writeln!(out, "{mark} {name}  {note}\r")?;
        }
        write!(out, "{}\r\n", view.hint)?;
        return out.flush();
    }
    if let Some(text) = &state.question_input {
        // The custom answer being typed, in place of the prompt.
        let text = clip(text, out.width.saturating_sub(2));
        write!(out, "\r> {text}")?;
        out.plain_draft = 2 + text.width();
        return out.flush();
    }
    if state.question.is_some() { return out.flush(); }
    let entries = state.entries();
    if let Some((name, desc)) = entries.get(state.selected) {
        write!(out, "\r\n[{}] {}\r\n", safe(name), safe(desc))?;
    } else if let Some(search) = &state.search { write!(out, "\r\n{}\r\n", safe(&search.hint()))?; }
    if let Some(connect) = &state.connect {
        let at = state.selected + 1;
        write!(out, "\r\n{}\r\n", safe(&connect.hint(&entries, at, at)))?;
    }
    let (text, _) = state.prompt();
    if state.paste_overflow {
        let warning = clip(paste_warning(), out.width.saturating_sub(1));
        write!(out, "\r{warning}")?;
        out.plain_draft = warning.width();
    } else if state.status.is_empty() || !text.is_empty() {
        let draft = text.replace('\n', "↵");
        let draft = clip(&draft, out.width.saturating_sub(3));
        write!(out, "\r› {draft}")?;
        out.plain_draft = 2 + draft.width();
    } else if !state.running_agent_titles.is_empty() {
        let divider = state.input_divider(out.width.saturating_sub(1), false);
        write!(out, "\r{divider}")?;
        out.plain_draft = divider.width();
    } else {
        let status = clip(&state.status, out.width.saturating_sub(1));
        write!(out, "\r{status}")?;
        out.plain_draft = status.width();
    }
    out.flush()
}

/// Emits an OSC 0 title when `/title` is on and the status bar text has changed.
/// The sequence bypasses `Screen::append` so it moves no cursor and wraps no row.
fn draw_title(out: &mut impl Write, state: &mut State) -> io::Result<()> {
    if !state.title { return Ok(()); }
    let status = if state.status.is_empty() { &state.idle } else { &state.status };
    let full = title_text(status);
    let text = clip(&full, 200);
    if text != state.title_text {
        write!(out, "\x1b]0;{text}\x07")?;
        state.title_text = text.to_owned();
    }
    Ok(())
}

fn title_text(status: &str) -> String {
    let status = safe(status).replace(['\n', '\t'], " ").replace(['\x07', '\x1b'], "");
    format!("Lyon · {status}")
}

impl State {
    fn set_running_agent_titles(&mut self, titles: Vec<String>) -> bool {
        if self.running_agent_titles == titles { return false; }
        self.running_agent_titles = titles;
        true
    }

    fn record_activity(&mut self, event: &crate::progress::Event) -> bool {
        match event {
            crate::progress::Event::ToolStart { call_id, name, title } => {
                self.activity.on_tool_start(call_id.as_deref(), name, title);
                true
            }
            crate::progress::Event::ToolEnd { call_id, status, elapsed, summary, .. } => {
                self.activity.on_tool_done(call_id.as_deref(), Some(summary.as_str()), *status, *elapsed);
                true
            }
            _ => false,
        }
    }

    fn restore_checklist(&mut self, _chat: &crate::Chat, _history: &[serde_json::Value]) {
        // AGY-style ephemeral checklist: never re-pin historical checklists onto an idle dock
        // after /resume or /fork. Full task history remains accessible anytime via `/tasks`.
        self.task_steps.clear();
        self.checklist.clear();
        self.turn_active = false;
    }

    fn task_progress(&mut self, event: &crate::progress::Event) -> bool {
        let crate::progress::Event::TasksUpdated { tasks, done } = event else { return false };
        let total = tasks.len();
        self.task_steps = tasks
            .iter()
            .filter_map(|t| {
                let text = safe(t["text"].as_str().unwrap_or_default())
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                let status = t["status"].as_str().unwrap_or("pending").to_owned();
                if text.is_empty() && status.is_empty() {
                    None
                } else {
                    Some(TaskStep { text, status })
                }
            })
            .collect();
        self.turn_active = !self.task_steps.is_empty();
        self.checklist = if total == 0 {
            String::new()
        } else if *done == total {
            format!("[{done}/{total}] ✓")
        } else {
            let text = tasks.iter().find(|t| t["status"] == "in_progress")
                .or_else(|| tasks.iter().find(|t| t["status"] == "pending"))
                .and_then(|t| t["text"].as_str()).unwrap_or_default();
            if text.is_empty() {
                format!("[{done}/{total}] ⊘")
            } else {
                format!("[{done}/{total}] ▸ {}", safe(text).split_whitespace().collect::<Vec<_>>().join(" "))
            }
        };
        true
    }

    pub(super) fn task_panel_lines(&self, width: usize, max_rows: usize, color: bool) -> Vec<String> {
        if self.task_steps.is_empty() || width < 12 || max_rows < 2 {
            return Vec::new();
        }
        let total = self.task_steps.len();
        let done = self.task_steps.iter().filter(|s| s.status == "completed").count();
        let mut out = Vec::new();
        let header_plain = if done == total {
            format!("  ✓ 任务清单 · {done}/{total}")
        } else {
            format!("  ▸ 任务清单 · {done}/{total}")
        };
        let header = styled(inline_clip(&header_plain, width), if done == total { "1;32" } else { "1;36" }, color);
        out.push(header);

        // Center sliding window on the active `in_progress` (or next `pending`) step so
        // short terminals NEVER truncate off the currently running task row.
        let avail = max_rows.saturating_sub(1);
        let max_visible = avail.min(5);
        let (start, end) = if total <= max_visible {
            (0, total)
        } else {
            let step_slots = if max_visible >= 2 { max_visible - 1 } else { max_visible };
            let focus = self
                .task_steps
                .iter()
                .position(|s| s.status == "in_progress")
                .or_else(|| self.task_steps.iter().position(|s| s.status == "pending"))
                .unwrap_or(total.saturating_sub(1));
            let s = if step_slots <= 1 {
                focus
            } else {
                focus.saturating_sub(1).min(total - step_slots)
            };
            (s, (s + step_slots).min(total))
        };
        for step in &self.task_steps[start..end] {
            let (glyph, g_style, t_style) = match step.status.as_str() {
                "completed" => ("✓", "32", "2"),
                "in_progress" => ("▸", "1;36", "1"),
                "failed" => ("✗", "1;31", "31"),
                "skipped" => ("–", "2", "2"),
                _ => ("○", "2", ""),
            };
            let title = inline_clip(&step.text, width.saturating_sub(6));
            let line = if color {
                let g = styled(glyph, g_style, true);
                let t = if t_style.is_empty() { title.to_owned() } else { styled(title, t_style, true) };
                format!("    {g} {t}")
            } else {
                format!("    {glyph} {title}")
            };
            out.push(line);
        }
        if end < total && out.len() < max_rows {
            let more = format!("    … +{} 项", total - end);
            out.push(styled(inline_clip(&more, width), "2", color));
        }
        out
    }

    fn input_divider(&self, width: usize, color: bool) -> String {
        const DOT: &str = " · ";
        const SEP: &str = "  /  ";
        let total = self.running_agent_titles.len();
        // Always prioritize live running subagents in the divider even when a task checklist is active.
        if total == 0 {
            if !self.checklist.is_empty() {
                return styled(clip(&self.checklist, width).trim_end(), "1", color);
            }
            return styled(&"─".repeat(width), "2", color);
        }
        let count = total.to_string();
        let mut header = "Agents ·  running".width() + count.len();
        if width < header {
            let mut line = styled(clip(&count, width), "1", color);
            if width >= count.len() + " running".len() { line.push_str(" running"); }
            return line;
        }
        let dot = styled(DOT, "2", color);
        let sep = styled(SEP, "2", color);
        let mut line = format!("Agents{dot}{} running", styled(&count, "1", color));
        let (queued, completed) = self.agent_counts;
        if queued + completed > 0 && width >= header + 48 {
            let extra = format!("{DOT}{queued} queued{DOT}{completed} done");
            header += extra.width();
            line.push_str(&extra);
        }
        let titles: Vec<_> = self
            .running_agent_titles
            .iter()
            .map(|s| safe(s).replace(['\n', '\t', '\u{2028}', '\u{2029}'], " "))
            .filter(|s| !s.trim().is_empty())
            .take(3)
            .collect();
        // Reserve the hidden count and separators before sharing cells among titles.
        for shown in (1..=titles.len()).rev() {
            let more = if shown < total { format!("+{}", total - shown) } else { String::new() };
            let fixed = header + DOT.width() + more.len() + SEP.width() * (shown - 1 + usize::from(!more.is_empty()));
            let mut left = width.saturating_sub(fixed);
            // Fit short titles first, leaving the rest for longer ones in queue order.
            let mut sizes = [0; 3];
            for (i, title) in titles[..shown].iter().enumerate() { sizes[i] = title.trim().width(); }
            let mut order = [0, 1, 2];
            order[..shown].sort_unstable_by_key(|&i| sizes[i]);
            let mut budgets = [0; 3];
            for (n, &i) in order[..shown].iter().enumerate() {
                budgets[i] = sizes[i].min(left / (shown - n));
                left -= budgets[i];
            }
            if (0..shown).any(|i| budgets[i] < sizes[i].min(3)) { continue; }
            line.push_str(&dot);
            for (i, title) in titles[..shown].iter().enumerate() {
                if i > 0 { line.push_str(&sep); }
                let title = title.trim();
                if sizes[i] > budgets[i] {
                    line.push_str(clip(title, budgets[i] - 1));
                    line.push('…');
                } else { line.push_str(title); }
            }
            if !more.is_empty() {
                line.push_str(&sep);
                line.push_str(&styled(&more, "1", color));
            }
            break;
        }
        line
    }
}

fn draw_input_row(out: &mut Screen<impl Write>, state: &mut State) -> io::Result<()> {
    if !out.color { return plain_input(out, state); }
    draw_title(out, state)?;
    let (columns, rows) = terminal::size().unwrap_or((out.width as u16, out.rows));
    draw_input_at(out, state, columns.max(1), rows.max(1))
}

fn footer_hint(state: &State, entries: &[(String, String)], start: usize, end: usize,
               height: u16, width: usize, menu: Option<Menu>) -> (String, &'static str) {
    if let Some(search) = &state.search {
        (search.hint(), "")
    } else if let Some(connect) = &state.connect {
        (connect.hint(entries, start + 1, end), "")
    } else if let Some(picker) = &state.picker {
        (picker.hint(entries, start + 1, end, height, state.selected), "")
    } else if let Some(panel) = &state.mcp {
        (panel.hint(entries, start + 1, end, height, state.selected), "")
    } else if let Some(panel) = &state.permissions {
        (panel.hint(entries, height, state.selected, width), "")
    } else if height > 0 && !entries.is_empty() {
        let hint = match menu {
            Some(Menu::Mention { .. }) => crate::t!(
                "[@ {}-{}/{}] ↑↓ 选择  PgUp/PgDn 翻页  Tab 补全  Enter 确认  Esc 关闭", start + 1, end, entries.len()),
            _ => crate::t!("[{}-{}/{}] ↑↓ 选择  PgUp/PgDn 翻页  Tab 补全  Enter 确认", start + 1, end, entries.len()),
        };
        (hint, "")
    } else if state.paste_overflow {
        (paste_warning().to_owned(), "")
    } else if let Some(msg) = state.active_ephemeral_hint() {
        (msg.to_owned(), "")
    } else if entries.is_empty() && state.status.is_empty() && state.draft.contains('\n') {
        let row = 1 + state.draft.bytes().take(state.cursor).filter(|&b| b == b'\n').count();
        let total = 1 + state.draft.matches('\n').count();
        (format!("row {row}/{total}  {}", state.idle), crate::i18n::text("就绪"))
    } else if entries.is_empty() && state.status.is_empty() {
        (state.idle.clone(), crate::i18n::text("就绪"))
    } else if let Some((name, _)) = entries.get(state.selected) {
        (format!("[{name}]"), "")
    } else { (state.status.clone(), "") }
}

fn status_line(label: &str, right: &str, width: usize) -> String {
    let right = clip(right, width);
    if right.is_empty() { return clip(label, width).trim_end().to_owned(); }
    let space = width.saturating_sub(right.width());
    let left = clip(label, space.saturating_sub(1));
    format!("{left}{}{right}", " ".repeat(space.saturating_sub(left.width())))
}

fn approval_head(tool: &str, summary: &str) -> String {
    let one_line = |text: &str| safe(text).split_whitespace().collect::<Vec<_>>().join(" ");
    let tool = one_line(tool);
    let summary = safe(summary).replace(['\n', '\t'], " ");
    crate::t!("需要授权：{} ({})", tool, summary)
}

fn approval_decisions(once_only: bool, rule: Option<&str>, sandbox_choice: SandboxChoice) -> Vec<crate::engine::Decision> {
    use crate::engine::Decision::*;
    if let SandboxChoice::Required { allow_session } = sandbox_choice {
        let mut rows = vec![UnsandboxedOnce];
        if allow_session { rows.push(UnsandboxedSession); }
        rows.push(Deny);
        return rows;
    }
    let mut rows = vec![Once, Session, Deny];
    if once_only {
        rows.remove(1);
    } else if rule.is_some() { rows.push(Always); }
    if sandbox_choice == SandboxChoice::Optional { rows.push(UnsandboxedOnce); }
    rows
}

type ChoiceView = (ListView, Vec<(String, String)>);

fn choice_view(state: &mut State, width: usize) -> Option<ChoiceView> {
    question_view(state, width).map(|view| (view, state.question_rows())).or_else(|| update_view(state, width))
}

fn update_view(state: &mut State, width: usize) -> Option<ChoiceView> {
    let StartupUpdate::Prompt { notice, selected, page } = &mut state.update else {
        return None;
    };
    let mut header = crate::t!("发现新版本 Lyon v{}（当前 v{}）", notice.latest_version, env!("CARGO_PKG_VERSION"));
    if notice.recommended {
        header.push_str(" · ");
        header.push_str(crate::t!("包含重要修复"));
    }
    if !notice.notes.is_empty() {
        header.push_str(" · ");
        header.push_str(&safe(&notice.notes.replace(['\r', '\n', '\t'], " ")));
    }
    let items = vec![
        (format!("1. {}", crate::t!("立即更新")), crate::t!("下载并校验 SHA-256，原子替换当前程序").to_owned()),
        (format!("2. {}", crate::t!("本次跳过")), crate::t!("下次启动再提醒").to_owned()),
        (format!("3. {}", crate::t!("忽略此版本")), crate::t!("直到有更新版本发布").to_owned()),
    ];
    let hint = question_hint(false, items.len(), false);
    Some((list_view(&header, page, *selected, &hint, String::new(), width, true), items))
}

/// A list prompt laid out for one width: the highlighted row, the header page on
/// screen, the hint (with its paging suffix once the header has more than one page)
/// and the status row. The page only picks the visible part of a long header; the
/// keys answer at once whatever page is shown.
struct ListView {
    actions: Vec<(String, String)>,
    selected: usize,
    page: String,
    hint: String,
    status: String,
    pinned_status: bool,
}

/// Lays out a list prompt: `page` is clamped to the header's last page. With
/// `paging` off (the question's input mode) the status row keeps the text being
/// typed and the hint carries no paging suffix.
fn list_view(
    header: &str,
    page: &mut usize,
    selected: usize,
    hint: &str,
    status: String,
    width: usize,
    paging: bool,
) -> ListView {
    let pages = cells(header, width);
    *page = (*page).min(pages.len().saturating_sub(1));
    let paged = paging && pages.len() > 1;
    ListView {
        actions: vec![],
        selected,
        page: pages.get(*page).cloned().unwrap_or_default(),
        hint: if paged { format!("{hint}{}", crate::i18n::text(APPROVAL_PAGES)) } else { hint.to_owned() },
        status: if paged { format!("PgUp/PgDn {}/{}", *page + 1, pages.len()) } else { status },
        pinned_status: !paging,
    }
}

/// The view of the pending approval, with `approval_page` clamped to its last page.
fn approval_view(state: &mut State, width: usize) -> Option<ListView> {
    let approval = state.approval.as_ref()?;
    let mut view = list_view(
        &approval_head(&approval.name, &approval.summary),
        &mut state.approval_page,
        state.approval_selected,
        &approval_hint(approval.rule.as_deref(), approval.once_only, approval.sandbox_choice),
        safe(&state.status),
        width,
        true,
    );
    view.actions = approval_choices(approval.name.starts_with("mcp__"), approval.rule.as_deref(), approval.once_only, approval.sandbox_choice)
        .into_iter().map(|(label, note)| (label.into(),note.into())).collect();
    Some(view)
}

/// The header of the question: one line, whatever the model wrote.
fn question_head(question: &str) -> String {
    format!("? {}", safe(question).replace(['\n', '\t'], " "))
}

/// The hint under the question: the keys of the list for its mode, or of the input.
fn question_hint(multi: bool, options: usize, input: bool) -> String {
    if input {
        crate::i18n::text(QUESTION_HINT_INPUT).to_owned()
    } else if multi {
        crate::i18n::text(QUESTION_HINT_MULTI).to_owned()
    } else { crate::t!("↑↓ 选择 · Enter 确认 · 1-{options} 快捷 · Esc 取消", options = options) }
}

/// The box of a multi question in front of `text`: `[x] ` when checked.
fn question_box(checked: bool, text: &str) -> String {
    format!("{}{text}", if checked { "[x] " } else { "[ ] " })
}

/// One option of the question as a row label: its number, which is also its
/// shortcut, with its box in multi mode.
fn question_option(multi: bool, number: usize, option: &str, checked: bool) -> String {
    if multi { question_box(checked, &format!("{number}. {option}")) } else { format!("{number}. {option}") }
}

/// The view of the pending question, with `question_page` clamped to its last
/// page; the status row shows the text being typed once the input is open.
fn question_view(state: &mut State, width: usize) -> Option<ListView> {
    let question = state.question.as_ref()?;
    let input = state.question_input.is_some();
    let hint = question_hint(question.multi, question.options.len(), input);
    let status = match &state.question_input {
        Some(text) => format!("> {text}"),
        None => safe(&state.status),
    };
    Some(list_view(
        &question_head(&question.question),
        &mut state.question_page,
        state.question_selected,
        &hint,
        status,
        width,
        !input,
    ))
}

/// The question for the plain transcript: the header, the options (boxed in multi
/// mode), the custom row and the hint, each wrapped to `width`. The whole header
/// is printed, so the hint carries no paging suffix.
fn question_plain(question: &str, options: &[String], multi: bool, width: usize) -> Vec<String> {
    let mut rows = wrap(&question_head(question), width);
    for (index, option) in options.iter().enumerate() {
        rows.extend(wrap(&question_option(multi, index + 1, option, false), width));
    }
    rows.extend(wrap(
        &row_text(
            &format!("{}. {}", options.len() + 1, crate::i18n::text(QUESTION_CUSTOM)),
            crate::i18n::text(QUESTION_CUSTOM_NOTE),
        ),
        width,
    ));
    rows.extend(wrap(&question_hint(multi, options.len(), false), width));
    rows
}

/// The plain transcript cannot redraw the question, so the row the highlight moved
/// to or a toggle changed is printed instead, like a custom answer submitted to a
/// multi question, and the hint of the mode entered: the input, or the list again
/// once the input is left. `key` is the key that was pressed: only Enter submits the
/// text, Esc discards it.
fn question_plain_note(
    out: &mut Screen<impl Write>,
    state: &State,
    selected_before: usize,
    rows_before: &[(String, String)],
    input_before: Option<&str>,
    key: KeyCode,
) -> io::Result<()> {
    out.restore()?;
    let Some(question) = &state.question else {
        return Ok(());
    };
    let list_hint = question_hint(question.multi, question.options.len(), false);
    match (state.question_input.as_deref(), input_before) {
        (Some(_), None) => transcript(out, crate::i18n::text(QUESTION_HINT_INPUT)),
        // Typing: `plain_input` echoes the text in place of the prompt.
        (Some(_), Some(_)) => Ok(()),
        (None, None) => {
            let rows = state.question_rows();
            let moved = state.question_selected != selected_before || rows != rows_before;
            if !moved { return Ok(()); }
            let row = &rows[state.question_selected.min(rows.len() - 1)].0;
            transcript(out, &format!("> {row}"))
        }
        // A single question's custom answer is the answer, noted with the transcript line.
        (None, Some(_)) if !question.multi => Ok(()),
        // Submitted to a multi question: the answer, then the hint of the list.
        (None, Some(text)) if key == KeyCode::Enter && !text.trim().is_empty() => {
            transcript(out, &format!("> {}", text.trim()))?;
            transcript(out, &list_hint)
        }
        (None, Some(_)) => transcript(out, &list_hint),
    }
}

/// The approval prompt for the plain transcript: the header, the three choices
/// and the hint, each wrapped to `width`. The whole header is printed, so the
/// hint carries no paging suffix.
fn approval_plain(tool: &str, summary: &str, width: usize, rule: Option<&str>, once_only: bool, sandbox_choice: SandboxChoice) -> Vec<String> {
    let mut rows = wrap(&approval_head(tool, summary), width);
    for (label, note) in approval_choices(tool.starts_with("mcp__"), rule, once_only, sandbox_choice) {
        rows.extend(wrap(&format!("{label}  {note}"), width));
    }
    rows.extend(wrap(&approval_hint(rule, once_only, sandbox_choice), width));
    rows
}

fn approval_cells(hint: &str, width: usize, max: usize) -> Vec<String> {
    let wrapped = wrap(hint, width);
    if wrapped.len() <= max { return wrapped; }
    cells(hint, width).into_iter().take(max).collect()
}

fn decision_note(name: &str, decision: &crate::engine::Decision) -> String {
    let name = safe(name);
    match decision {
        crate::engine::Decision::Once => { crate::t!("已允许一次：{name}", name = name) }
        crate::engine::Decision::Session if name.starts_with("mcp__") => format!("✓ {name} · {}", crate::t!("仅本次会话，不写入文件")),
        crate::engine::Decision::Session => { crate::t!("本会话允许同类：{name}", name = name) }
        crate::engine::Decision::UnsandboxedOnce => rule_book::local("已允许单次无沙箱运行", "Allowed once without sandbox").to_owned(),
        crate::engine::Decision::UnsandboxedSession => rule_book::local("已允许本会话无沙箱运行", "Allowed unsandboxed for this session").to_owned(),
        crate::engine::Decision::Always => format!("{} · {name}", rule_book::local("请求保存全局规则", "Requested global rule")),
        crate::engine::Decision::Deny => crate::t!("已拒绝：{name}", name = name),
    }
}

/// The line shown once a question is answered, wherever the answer came from.
fn answer_note(answer: &Option<String>) -> String {
    match answer {
        Some(text) => crate::t!("已回答：{text}", text = text),
        None => crate::t!("已取消提问").to_owned(),
    }
}

fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut lines = Vec::new();
    let mut line = String::new();
    for word in text.split(' ') {
        if !line.is_empty() && line.width() + 1 + word.width() > width {
            lines.push(line.trim_end().to_owned());
            line.clear();
        }
        if !line.is_empty() { line.push(' '); }
        let mut rest = word;
        while !rest.is_empty() {
            let head = clip(rest, width);
            if head.len() == rest.len() { break; }
            if head.is_empty() {
                let cluster = rest.graphemes(true).next().unwrap_or(rest);
                rest = &rest[cluster.len()..];
                lines.push("?".into());
                continue;
            }
            rest = &rest[head.len()..];
            lines.push(head.to_owned());
        }
        line.push_str(rest);
    }
    if !line.is_empty() { lines.push(line.trim_end().to_owned()); }
    lines
}

fn cells(text: &str, width: usize) -> Vec<String> {
    if width == 0 { return Vec::new(); }
    let mut rows = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let head = clip(rest, width);
        if head.is_empty() {
            let cluster = rest.graphemes(true).next().unwrap_or(rest);
            rows.push("?".into());
            rest = &rest[cluster.len()..];
            continue;
        }
        rows.push(head.to_owned());
        rest = &rest[head.len()..];
    }
    rows
}

fn page_rows() -> usize {
    usize::from(terminal::size().map_or(24, |(_, rows)| rows).saturating_sub(FOOTER + 1).max(1))
}

fn transcript_rows(out: &Screen<impl Write>) -> usize {
    let total: usize = (0..out.lines.len()).map(|i| out.row_count(i)).sum();
    total + usize::from(out.lines.back().is_none_or(|line| line.ends_with('\n')))
}

fn scrolled(total: usize, avail: usize, current: Option<usize>, rows: i32) -> Option<usize> {
    let max_top = total.saturating_sub(avail.max(1));
    let top = current.unwrap_or(max_top).min(max_top);
    let next = if rows < 0 {
        top.saturating_sub(rows.unsigned_abs() as usize)
    } else {
        top.saturating_add(rows as usize).min(max_top)
    };
    (next < max_top).then_some(next)
}

/// A transcript line as the review viewport paints it: the unwrapped prose
/// gutter is hidden in compact history, so selection anchors stay in raw
/// `plain_line` bytes and subtract `gutter` to reach the displayed text.
struct ScrollLine<'a> {
    plain: Cow<'a, str>,
    gutter: usize,
}

impl ScrollLine<'_> {
    fn display(&self) -> &str { &self.plain[self.gutter..] }
}

fn scroll_line<'a>(line: &'a str, count: usize, hide_gutter: bool) -> ScrollLine<'a> {
    let plain = plain_line(line);
    let gutter = if hide_gutter && count == 1 && line.starts_with(crate::render::PROSE_GUTTER) {
        plain_line(crate::render::PROSE_GUTTER).len().min(plain.len())
    } else {
        0
    };
    ScrollLine { plain, gutter }
}

/// Largest grapheme boundary at or before `byte`, never splitting a cluster.
fn floor_grapheme_boundary(text: &str, byte: usize) -> usize {
    let byte = byte.min(text.len());
    if byte == text.len() { return text.len(); }
    let mut boundary = 0;
    for (index, _) in text.grapheme_indices(true) {
        if index > byte { break; }
        boundary = index;
    }
    boundary
}

fn plain_byte_at_visual_col(plain: &str, width: usize, target_subrow: usize, target_col: usize) -> usize {
    let w = width.max(1);
    let mut subrow = 0usize;
    let mut col = 0usize;
    for (idx, cluster) in plain.grapheme_indices(true) {
        let cw = cluster.width();
        if col > 0 && col + cw > w {
            subrow += 1;
            col = 0;
        }
        if subrow == target_subrow && col >= target_col { return idx; }
        if subrow > target_subrow { return idx; }
        col += cw;
    }
    plain.len()
}

fn screen_pos_to_anchor<W: Write>(out: &Screen<W>, top: usize, col: u16, row: u16) -> Option<TextAnchor> {
    let target = top.saturating_add(usize::from(row));
    let mut cur = 0usize;
    for (i, line) in out.lines.iter().enumerate() {
        let count = out.row_count(i);
        let rows = count.max(1);
        if target < cur + rows {
            let view = scroll_line(line, count, out.hides_gutter());
            let subrow = target - cur;
            let byte = plain_byte_at_visual_col(view.display(), out.width, subrow, usize::from(col)) + view.gutter;
            return Some(TextAnchor { line_abs: out.base + i, byte });
        }
        cur += rows;
    }
    out.lines
        .back()
        .map(|last| TextAnchor { line_abs: out.base + out.lines.len().saturating_sub(1), byte: plain_line(last).len() })
}

fn viewport_top_anchor<W: Write>(out: &Screen<W>, top: usize) -> Option<TextAnchor> {
    screen_pos_to_anchor(out, top, 0, 0)
}

fn anchor_to_row<W: Write>(out: &Screen<W>, anchor: TextAnchor) -> Option<usize> {
    if anchor.line_abs < out.base { return Some(0); }
    let idx = anchor.line_abs - out.base;
    if idx >= out.lines.len() { return None; }
    let mut row = 0usize;
    for i in 0..idx { row += out.row_count(i); }
    let view = scroll_line(&out.lines[idx], out.row_count(idx), out.hides_gutter());
    let plain = view.display();
    let target = floor_grapheme_boundary(plain, anchor.byte.saturating_sub(view.gutter));
    let w = out.width.max(1);
    let mut subrow = 0usize;
    let mut col = 0usize;
    for (b, cluster) in plain.grapheme_indices(true) {
        let cw = cluster.width();
        if col > 0 && col + cw > w {
            subrow += 1;
            col = 0;
        }
        if b >= target { break; }
        col += cw;
    }
    Some(row + subrow)
}

/// Extracts selected plain text across logical lines, automatically restoring
/// soft-wrapped lines (joining only actual logical newlines).
fn extract_selection_text<W: Write>(out: &Screen<W>, sel: Selection) -> String {
    let (start, end) = if sel.start <= sel.end { (sel.start, sel.end) } else { (sel.end, sel.start) };
    if start == end || out.lines.is_empty() { return String::new(); }
    let first_abs = start.line_abs.max(out.base);
    let last_abs = end.line_abs.min(out.base + out.lines.len().saturating_sub(1));
    if first_abs > last_abs { return String::new(); }
    let mut parts = Vec::with_capacity(last_abs - first_abs + 1);
    for abs in first_abs..=last_abs {
        let idx = abs - out.base;
        let view = scroll_line(&out.lines[idx], out.row_count(idx), out.hides_gutter());
        let plain = view.display();
        let lo = if abs == start.line_abs {
            floor_grapheme_boundary(plain, start.byte.saturating_sub(view.gutter))
        } else {
            0
        };
        let hi = if abs == end.line_abs {
            floor_grapheme_boundary(plain, end.byte.saturating_sub(view.gutter))
        } else {
            plain.len()
        };
        if lo <= hi { parts.push(plain[lo..hi].to_owned()); }
    }
    parts.join("\n")
}

/// Loads an older page of messages from SQLite session history and prepends them
/// into the alternate-screen buffer while locking the reader's content anchor.
fn load_older_history_page(
    out: &mut Screen<impl Write>,
    chat: &crate::Chat,
    state: &mut State,
    page_messages: usize,
) -> io::Result<bool> {
    if out.history_loaded_from == 0 { return Ok(false); }
    let Some(id) = chat.id.as_deref() else {
        return Ok(false);
    };
    let Ok(messages) = chat.runtime.block_on(chat.store.load(id)) else {
        return Ok(false);
    };
    let end = out.history_loaded_from.min(messages.len());
    if end == 0 {
        out.history_loaded_from = 0;
        return Ok(false);
    }
    let start = end.saturating_sub(page_messages.max(1));
    let mut older_lines: Vec<String> = Vec::new();
    for msg in &messages[start..end] {
        let role = msg["role"].as_str().unwrap_or("");
        let content = msg["content"].as_str().unwrap_or("");
        if content.trim().is_empty() { continue; }
        let prefix = if role == "user" {
            if crate::i18n::current() == crate::i18n::Lang::En { "▎ You   " } else { "▎ 你    " }
        } else {
            ""
        };
        for (i, l) in content.lines().enumerate() {
            let p = if i == 0 { prefix } else if !prefix.is_empty() { "        " } else { "" };
            older_lines.push(format!("{p}{l}\n"));
        }
    }
    out.history_loaded_from = start;
    if older_lines.is_empty() { return Ok(false); }
    let added = older_lines.len();
    let mut added_rows = 0usize;
    for line in older_lines.into_iter().rev() {
        added_rows += line_row_count(&line, out.width);
        out.lines_bytes += line.len();
        out.lines.push_front(line);
        out.row_cache.push_front(std::cell::Cell::new((0, 0)));
    }
    if let Some(mark) = out.banner.as_mut() { mark.start += added; }
    if let Some(top) = state.scroll.as_mut() { *top = top.saturating_add(added_rows); }
    if let Some(a) = state.scroll_anchor.as_mut() { a.line_abs += added; }
    if let Some(s) = state.selection.as_mut() {
        s.start.line_abs += added;
        s.end.line_abs += added;
    }
    Ok(true)
}

fn draw_scroll(out: &mut Screen<impl Write>, top: usize, rows: u16) -> io::Result<()> {
    draw_scroll_with_selection(out, top, rows, None)
}

fn highlight_plain_span(plain: &str, lo: usize, hi: usize) -> String {
    let lo = floor_grapheme_boundary(plain, lo);
    let hi = floor_grapheme_boundary(plain, hi);
    if lo >= hi { return plain.to_owned(); }
    format!("{}\x1b[7m{}\x1b[27m{}", &plain[..lo], &plain[lo..hi], &plain[hi..])
}

fn draw_scroll_with_selection(
    out: &mut Screen<impl Write>,
    top: usize,
    rows: u16,
    selection: Option<Selection>,
) -> io::Result<()> {
    let avail = usize::from(rows.saturating_sub(FOOTER));
    if avail == 0 { return Ok(()); }
    let norm_sel = selection.and_then(|s| {
        if s.start == s.end {
            None
        } else if s.start <= s.end {
            Some((s.start, s.end))
        } else { Some((s.end, s.start)) }
    });
    let hide_gutter = out.hides_gutter();
    queue!(out.writer, cursor::Hide)?;
    for y in 0..avail {
        queue!(out.writer, cursor::MoveTo(0, y as u16), Clear(ClearType::CurrentLine))?;
    }
    let mut row = 0;
    let bottom = top.saturating_add(avail);
    for (i, line) in out.lines.iter().enumerate() {
        if row >= bottom { break; }
        let count = out.row_count(i);
        if row + count > top && count != 0 {
            let skip = top.saturating_sub(row);
            let stop = bottom - row;
            let abs = out.base + i;
            let line_selected = norm_sel.and_then(|(s, e)| {
                if abs < s.line_abs || abs > e.line_abs {
                    None
                } else {
                    Some((if abs == s.line_abs { s.byte } else { 0 }, if abs == e.line_abs { e.byte } else { usize::MAX }))
                }
            });
            queue!(out.writer, cursor::MoveTo(0, row.saturating_sub(top) as u16))?;
            if let Some((sel_lo, sel_hi)) = line_selected {
                let view = scroll_line(line, count, hide_gutter);
                let plain = view.display();
                let mut start = 0;
                let mut end = plain.len();
                if skip != 0 || stop < count {
                    let mut index = 0;
                    measure(plain, out.width, 0, |offset| {
                        index += 1;
                        if index == skip { start = offset; }
                        if index == stop { end = offset; }
                    });
                }
                let slice = &plain[start..end];
                let lo = sel_lo.saturating_sub(view.gutter).saturating_sub(start).min(slice.len());
                let hi = sel_hi.saturating_sub(view.gutter).saturating_sub(start).min(slice.len());
                write!(out.writer, "{}\x1b[0m", highlight_plain_span(slice, lo, hi))?;
            } else {
                let mut start = 0;
                let mut end = line.len() - usize::from(line.ends_with('\n'));
                if skip != 0 || stop < count {
                    let mut index = 0;
                    measure(line, out.width, 0, |offset| {
                        index += 1;
                        if index == skip { start = offset; }
                        if index == stop { end = offset; }
                    });
                }
                // Position once per logical line: cursor motion between its rows breaks selection.
                let text = &line[start..end];
                // In compact history, omit only the display gutter of unwrapped prose,
                // whether or not a selection is active, so dragging never shifts text.
                let text = if hide_gutter && count == 1 {
                    text.strip_prefix(crate::render::PROSE_GUTTER)
                        .unwrap_or(text)
                } else {
                    text
                };
                write!(out.writer, "{}{}\x1b[0m", style_at(line, start), text)?;
                if line.contains("\x1b]8;") { write!(out.writer, "\x1b]8;;\x1b\\")?; }
            }
        }
        row += count;
    }
    Ok(())
}

fn begin_mouse_selection(
    out: &mut Screen<impl Write>,
    state: &mut State,
    rows: u16,
    column: u16,
    row: u16,
) -> io::Result<bool> {
    let avail = usize::from(rows.saturating_sub(FOOTER));
    if usize::from(row) >= avail { return Ok(false); }
    let top = state.scroll.unwrap_or_else(|| transcript_rows(out).saturating_sub(avail));
    let hide_gutter = out.hides_gutter();
    let Some(anchor) = screen_pos_to_anchor(out, top, column, row) else { return Ok(false); };
    state.selection = Some(Selection { start: anchor, end: anchor, dragging: true });
    state.scroll = Some(top);
    state.scroll_anchor = viewport_top_anchor(out, top);
    out.hide_gutter = hide_gutter;
    out.held = true;
    draw_scroll_with_selection(out, top, rows, state.selection)?;
    Ok(true)
}

fn to_bottom(out: &mut Screen<impl Write>, state: &mut State) -> io::Result<()> {
    if state.scroll.take().is_some() {
        state.scroll_anchor = None;
        state.selection = None;
        out.held = false;
        repaint(out, state)?;
    }
    Ok(())
}

fn scroll_by(out: &mut Screen<impl Write>, state: &mut State, rows: i32) -> io::Result<()> {
    let (cols, height) = terminal::size()?;
    if grid_changed(out, cols, height) {
        resized(out, state, cols, height, out.color)?;
    }
    scroll_by_at(out, state, height.max(1), rows)
}

fn scroll_by_at(out: &mut Screen<impl Write>, state: &mut State, height: u16, rows: i32) -> io::Result<()> {
    let avail = usize::from(height.saturating_sub(FOOTER));
    let current = state
        .scroll_anchor
        .and_then(|a| anchor_to_row(out, a))
        .or_else(|| state.scroll.map(|top| top.saturating_sub(std::mem::take(&mut out.evicted_rows))));
    out.evicted_rows = 0;
    let next = scrolled(transcript_rows(out), avail, current, rows);
    if state.scroll.is_none() || next.is_none() { out.new_output = false; }
    if next == state.scroll && !out.dirty { return Ok(()); }
    state.scroll = next;
    if let Some(top) = next {
        if state.selection.is_none() { out.hide_gutter = true; }
        out.held = true;
        state.scroll_anchor = viewport_top_anchor(out, top);
        out.dirty = false;
        draw_scroll_with_selection(out, top, height, state.selection)?;
        // The footer must use the same grid as the review rows. A second size
        // query during a resize could otherwise silently exit review.
        if !out.color { return plain_input(out, state); }
        draw_title(out, state)?;
        draw_input_at(out, state, out.width as u16, height)
    } else {
        state.scroll_anchor = None;
        state.selection = None;
        out.held = false;
        repaint_at(out, state, out.width as u16, height)
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_skills_local<W: Write>(
    out: &mut Screen<W>,
    state: &mut State,
    root: &Path,
    existing_tools: Option<&crate::tools::Tools>,
    argument: String,
    color: bool,
) -> Result<()> {
    let trimmed = argument.trim();
    if let Some(rest) = trimmed.strip_prefix("external") {
        let sub = rest.trim().to_ascii_lowercase();
        match sub.as_str() {
            "" | "status" => {
                let on = crate::context::external_skills_enabled();
                line(out, &format!("外部第三方工具技能（.codex/.claude/.cursor/.gemini）：{}（用法：/skills external on|off）", if on { "已开启" } else { "已关闭（仅显示 Lyon 自有技能）" }))?;
            }
            "on" | "1" | "true" => {
                crate::context::set_external_skills(true)?;
                state.catalog = Catalog::load(root, existing_tools);
                line(out, "已开启外部第三方工具技能发现（将在 Lyon 自有技能之后显示并标注来源）。")?;
            }
            "off" | "0" | "false" => {
                crate::context::set_external_skills(false)?;
                state.catalog = Catalog::load(root, existing_tools);
                line(out, "已关闭外部第三方工具技能发现（/skills 仅显示 Lyon 自有与内置技能）。")?;
            }
            _ => line(out, "用法：/skills external [on|off|status]")?,
        }
        return Ok(());
    }
    let tools = existing_tools.cloned().map_or_else(
        || crate::tools::Tools::new(root, false, false),
        Ok,
    )?;
    // One reread serves the picker and the catalog alike: a skill installed since the
    // session opened is listed here and answers in the `/` menu and by `/<name>` too.
    let list = if state.snapshot {
        crate::context::skill_list(&tools)
    } else {
        state.catalog = Catalog::load(root, Some(&tools));
        state.catalog.skills.clone()
    };
    if list.is_empty() {
        line(out, crate::t!("未找到 SKILL.md"))?;
    } else if color {
        state.picker = Some(Picker::skills(list, argument));
        state.selected = 0;
    } else {
        for s in list {
            let desc = if s.description.is_empty() { String::new() } else { format!(" — {}", s.description) };
            line(out, &format!("/{} [{}]{desc}", s.name, s.source_badge()))?;
        }
    }
    Ok(())
}

fn open_plugins_hub(state: &mut State, root: &Path, tools: Option<&crate::tools::Tools>) {
    let catalog = Catalog::load(root, tools);
    let lock = crate::plugins::discover(crate::plugins::load_lockfile);
    let mut items: Vec<Choice> = Vec::new();
    for (name, e) in &lock.plugins {
        let label = format!("[Plugin] {name}");
        let note = format!(
            "v{} · {} · skills:{} mcp:{} hooks:{} agents:{}",
            e.version,
            if e.enabled { "已启用" } else { "已停用" },
            e.skills,
            if e.mcp { "yes" } else { "no" },
            if e.hooks { "yes" } else { "no" },
            e.agents
        );
        items.push(Choice {
            key: format!("/plugins info {name}"),
            search: format!("plugin 插件 {name} {} {}", e.version, e.source),
            label,
            note,
        });
    }
    for skill in &catalog.skills {
        let desc = if skill.description.is_empty() {
            "Lyon 技能".to_owned()
        } else {
            skill.description.clone()
        };
        items.push(Choice {
            key: format!("skill:{}", skill.name),
            search: format!("skill 技能 {} {} {}", skill.name, skill.dir, desc),
            label: format!("[Skill] {}", skill.name),
            note: desc,
        });
    }
    for custom in &catalog.custom {
        items.push(Choice {
            key: format!("cmd:{}", custom.name),
            search: format!("command 命令 {} {}", custom.name, custom.description),
            label: format!("[Cmd] /{}", custom.name),
            note: custom.description.clone(),
        });
    }
    items.push(Choice {
        key: "/mcps".into(),
        search: "mcp 服务器 扩展 管理".into(),
        label: "[MCP] 管理 MCP 服务".into(),
        note: "查看、添加、启用或诊断 MCP 服务".into(),
    });
    items.push(Choice {
        key: "/agents".into(),
        search: "agent 代理 角色 切换".into(),
        label: "[Agent] 切换/查看代理角色".into(),
        note: "管理自定义子代理角色".into(),
    });
    items.push(Choice {
        key: "/hooks".into(),
        search: "hooks 钩子 工具拦截".into(),
        label: "[Hooks] 查看工具钩子".into(),
        note: "查看 pre_tool / post_tool 钩子配置".into(),
    });
    items.push(Choice {
        key: "/plugins reload".into(),
        search: "reload 重载 刷新 插件 扩展".into(),
        label: "[Action] 重载全部插件与扩展".into(),
        note: "重新加载本地 Hooks、Agents 与自定义命令".into(),
    });
    state.picker = Some(Picker::plugins_hub(items));
    state.selected = 0;
}

fn handle_desktop_local<W: Write>(out: &mut Screen<W>, argument: &str) -> Result<()> {
    let arg = argument.trim();
    let (sub, rest) = split(arg);
    match sub.to_ascii_lowercase().as_str() {
        "" | "status" | "observe" => {
            let obs = crate::desktop::observe_screen(rest.eq_ignore_ascii_case("--image") || rest.eq_ignore_ascii_case("image"));
            line(out, &format!(
                "Lyonfall 原生桌面感知 [{} · frame #{} · {} · {}ms]",
                obs.platform,
                obs.frame_seq,
                if obs.frame_changed { "画面已更新" } else { "画面无变化" },
                obs.elapsed_ms
            ))?;
            for l in obs.ui_summary.lines() {
                line(out, l)?;
            }
            if let Some(ref p) = obs.screenshot_path {
                line(out, &format!("截图已保存：{p}"))?;
            }
            line(out, "子命令：/desktop windows · /desktop observe [image] · /desktop reflex <口语指令> · /desktop note <内容>")?;
        }
        "windows" | "list" => {
            let wins = crate::desktop::list_windows();
            if wins.is_empty() {
                line(out, "未检测到可见桌面窗口（无头 SSH 环境正常）。")?;
            } else {
                line(out, &format!("可见桌面窗口（共 {} 个）：", wins.len()))?;
                for w in wins.iter().take(20) {
                    line(out, &format!("  {}. [{}] {}", w.index, w.process, w.title))?;
                }
            }
        }
        "note" => {
            if rest.trim().is_empty() {
                line(out, &format!("本地笔记路径：{}（用法：/desktop note <内容>）", crate::desktop::notes_file_path().display()))?;
            } else {
                let path = crate::desktop::save_local_note(rest.trim())?;
                line(out, &format!("✓ 已保存笔记到 {}：{}", path.display(), rest.trim()))?;
            }
        }
        "reflex" => {
            if rest.trim().is_empty() {
                line(out, "用法：/desktop reflex <自然语言指令>（如：往下翻一页 / 列出窗口 / 看看屏幕 / 记一下 明天开会）")?;
            } else if let Some(intent) = crate::desktop::match_reflex(rest.trim()) {
                match crate::desktop::execute_reflex(&intent) {
                    Ok(outcome) => line(out, &format!("⚡ 反射执行 [{}ms]：{}", outcome.elapsed_ms, outcome.summary))?,
                    Err(e) => failure(out, &e.to_string())?,
                }
            } else {
                line(out, &format!("「{}」不属于本地毫秒反射规则，将交由 Lyon 智能体规划执行。", rest.trim()))?;
            }
        }
        _ => {
            if let Some(intent) = crate::desktop::match_reflex(arg) {
                match crate::desktop::execute_reflex(&intent) {
                    Ok(outcome) => line(out, &format!("⚡ 反射执行 [{}ms]：{}", outcome.elapsed_ms, outcome.summary))?,
                    Err(e) => failure(out, &e.to_string())?,
                }
            } else {
                line(out, "用法：/desktop [windows | observe [image] | reflex <口语指令> | note <内容>]")?;
            }
        }
    }
    Ok(())
}

type VoiceInstallResult = Result<(std::path::PathBuf, std::path::PathBuf, std::path::PathBuf)>;

/// A background native-model install. A newer selection or cancellation bumps the
/// generation and aborts the old task, so an old completion can never save its model.
#[derive(Default)]
struct VoiceInstall {
    generation: u64,
    target: Option<String>,
    task: Option<tokio::task::JoinHandle<(u64, String, VoiceInstallResult)>>,
}

impl VoiceInstall {
    fn cancel(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        if let Some(task) = self.task.take() {
            task.abort();
        }
        self.target = None;
    }

    fn start(&mut self, runtime: &tokio::runtime::Handle, model_id: &str) {
        self.cancel();
        let generation = self.generation;
        let model = model_id.to_owned();
        self.target = Some(model_id.to_owned());
        self.task = Some(runtime.spawn(async move {
            let result = crate::voice::ensure_native_model_installed(&model).await;
            (generation, model, result)
        }));
    }

    #[cfg(test)]
    fn start_test(&mut self, runtime: &tokio::runtime::Handle, model_id: &str, result: VoiceInstallResult) {
        self.cancel();
        let generation = self.generation;
        let model = model_id.to_owned();
        self.target = Some(model_id.to_owned());
        self.task = Some(runtime.spawn(async move { (generation, model, result) }));
    }

    #[cfg(test)]
    fn start_test_gated(
        &mut self,
        runtime: &tokio::runtime::Handle,
        model_id: &str,
        gate: std::sync::Arc<tokio::sync::Notify>,
        result: VoiceInstallResult,
    ) {
        self.cancel();
        let generation = self.generation;
        let model = model_id.to_owned();
        self.target = Some(model_id.to_owned());
        self.task = Some(runtime.spawn(async move {
            gate.notified().await;
            (generation, model, result)
        }));
    }

    fn pending(&self) -> Option<&str> { self.target.as_deref() }
}

fn local_voice_selection(previous: &crate::voice::VoiceConfig, id: &str) -> crate::voice::VoiceConfig {
    crate::voice::VoiceConfig {
        source: "local".into(), native_model: id.into(), backend: "auto".into(),
        local_engine: "auto".into(), external_profile: String::new(),
        base_url: String::new(), api_key: String::new(), ..previous.clone()
    }
}

fn retained_voice_config(cfg: &crate::voice::VoiceConfig) -> String {
    if cfg.needs_initial_setup() { "尚未配置语音模型".to_owned() }
    else { format!("已保留原有语音配置：{}", voice_config_summary(cfg)) }
}

/// Writes a finished background install, or reports its failure. Failure leaves the
/// previously saved config untouched, so a failed selection never becomes the old choice.
fn poll_voice_install<W: Write>(
    out: &mut Screen<W>,
    install: &mut VoiceInstall,
    runtime: &tokio::runtime::Handle,
) -> Result<bool> {
    let Some(task) = install.task.as_ref() else {
        return Ok(false);
    };
    if !task.is_finished() {
        return Ok(false);
    }
    let task = install.task.take().unwrap();
    let finished = runtime.block_on(task);
    let (generation, model, result) = match finished {
        Ok(value) => value,
        Err(error) => {
            install.target = None;
            failure(out, &format!("后台下载本地语音模型失败：{error}（{}；输入 /voice 可重新选择）", retained_voice_config(&crate::voice::VoiceConfig::load())))?;
            return Ok(true);
        }
    };
    if generation != install.generation {
        // A newer selection already owns the configuration; drop this stale completion.
        return Ok(false);
    }
    install.target = None;
    match result {
        Ok((_, _, dir)) => {
            let previous = crate::voice::VoiceConfig::load();
            let mut cfg = local_voice_selection(&previous, &model);
            let effective = crate::voice::preferred_native_model_id(&cfg).to_owned();
            if effective != model && !voice_native_ready(&effective) {
                let kept = retained_voice_config(&previous);
                failure(
                    out,
                    &format!(
                        "本地原生语音小模型 [{}] 下载完成，但当前语言实际使用 [{}]（尚未就绪；{kept}；输入 /voice 重新选择）",
                        model, effective
                    ),
                )?;
                return Ok(true);
            }
            cfg.native_model = effective.clone();
            let dir = if effective == model {
                dir
            } else {
                crate::voice::native_model_dir(&effective).unwrap_or(dir)
            };
            match cfg.save() {
                Ok(()) => line(
                    out,
                    &format!(
                        "✓ 本地原生语音小模型 [{}] 已就绪：{}。按 Alt+V / F8 录音，或输入 /voice 更换配置。",
                        effective,
                        dir.display()
                    ),
                )?,
                Err(error) => failure(
                    out,
                    &format!("本地原生语音小模型 [{}] 下载完成但保存配置失败：{error}（{}）", effective, retained_voice_config(&previous)),
                )?,
            }
        }
        Err(error) => {
            let cfg = crate::voice::VoiceConfig::load();
            let kept = retained_voice_config(&cfg);
            failure(
                out,
                &format!(
                    "本地原生语音小模型 [{}] 下载失败：{error}（{kept}；输入 /voice 可重新选择）",
                    model
                ),
            )?;
        }
    }
    Ok(true)
}

fn voice_native_ready(id: &str) -> bool {
    crate::voice::sherpa_bin_path().is_some() && crate::voice::native_model_dir(id).is_some()
}

#[cfg(test)]
fn voice_config_ready_with(
    cfg: &crate::voice::VoiceConfig,
    native_ready: impl Fn(&str) -> bool,
) -> bool {
    voice_config_ready_resolving(cfg, native_ready, crate::voice::voice_external_route_ready)
}

#[cfg(test)]
fn voice_config_ready_resolving(
    cfg: &crate::voice::VoiceConfig,
    native_ready: impl Fn(&str) -> bool,
    external_ready: impl Fn(&crate::voice::VoiceConfig) -> bool,
) -> bool {
    if cfg.needs_initial_setup() {
        return false;
    }
    if cfg.source.eq_ignore_ascii_case("external") || !cfg.base_url.trim().is_empty() {
        return external_ready(cfg);
    }
    if cfg.source.eq_ignore_ascii_case("local") {
        return native_ready(crate::voice::preferred_native_model_id(cfg));
    }
    false
}

#[cfg(test)]
fn voice_config_ready(cfg: &crate::voice::VoiceConfig) -> bool {
    voice_config_ready_with(cfg, voice_native_ready)
}

fn voice_capture_ready_with(
    cfg: &crate::voice::VoiceConfig,
    local_ready: impl Fn(&crate::voice::VoiceConfig) -> bool,
    external_available: impl Fn(&crate::voice::VoiceConfig) -> bool,
    multimodal_ready: bool,
) -> bool {
    let backend = if cfg.source.eq_ignore_ascii_case("local") && cfg.backend == "auto" {
        "local"
    } else {
        cfg.backend.trim()
    };
    match backend.to_ascii_lowercase().as_str() {
        "local" | "native" => local_ready(cfg),
        "external" | "openai" | "custom" => external_available(cfg),
        "multimodal" => multimodal_ready,
        "auto" => {
            if cfg.needs_initial_setup() {
                return false;
            }
            if cfg.source.eq_ignore_ascii_case("external") || !cfg.base_url.trim().is_empty() {
                external_available(cfg)
            } else {
                local_ready(cfg)
            }
        }
        _ => false,
    }
}

fn voice_capture_ready(
    cfg: &crate::voice::VoiceConfig,
    active_model: Option<&crate::model::Model>,
) -> bool {
    voice_capture_ready_with(
        cfg,
        crate::voice::voice_local_capture_ready,
        crate::voice::voice_external_route_available,
        active_model.is_some(),
    )
}

fn voice_config_summary(cfg: &crate::voice::VoiceConfig) -> String {
    if cfg.needs_initial_setup() {
        return "尚未配置".to_owned();
    }
    if cfg.source.eq_ignore_ascii_case("external") && cfg.external_configured() {
        let profile = if cfg.external_profile.trim().is_empty() {
            "自定义地址"
        } else {
            cfg.external_profile.as_str()
        };
        let model = if cfg.model.trim().is_empty() {
            String::new()
        } else {
            format!(" · {}", cfg.model)
        };
        return format!("外部({profile}{model})");
    }
    if cfg.source.eq_ignore_ascii_case("local") {
        let id = crate::voice::preferred_native_model_id(cfg);
        return format!("本地({id}{})", if voice_native_ready(id) { "" } else { " · 未就绪" });
    }
    if !cfg.base_url.trim().is_empty() {
        return "外部(自定义地址)".to_owned();
    }
    cfg.source.clone()
}

fn voice_record_shortcut(key: &KeyEvent) -> bool {
    key.code == KeyCode::F(8)
        || (matches!(key.code, KeyCode::Char('v' | 'V'))
            && key.modifiers.contains(KeyModifiers::ALT))
}

fn voice_usage() -> &'static str {
    "用法：/voice 打开配置（内置本地模型或 /connect 已接入模型；选中后后台下载，就绪后自动启用）· Alt+V / F8 按已就绪配置录音（Enter 结束 · Esc 取消）· Alt+L 或 /voice live（免提连续对话）· /voice model | lang | speak | reflex | subtitles | daemon | autosend | polish | vad | glossary | config | help · /voice <音频路径>"
}

fn voice_config_picker(cfg: &crate::voice::VoiceConfig, pending: Option<&str>) -> Picker {
    let active_native = crate::voice::preferred_native_model_id(cfg);
    let mut items = Vec::new();
    for spec in crate::voice::NATIVE_MODELS {
        let ready = voice_native_ready(spec.id);
        let current = cfg.source.eq_ignore_ascii_case("local") && active_native == spec.id;
        let downloading = pending == Some(spec.id);
        let status = if downloading {
            "后台下载中"
        } else if ready {
            "已安装"
        } else {
            "未安装 · 选中后后台下载"
        };
        items.push(Choice {
            key: format!("use-local {}", spec.id),
            label: spec.id.into(),
            note: format!(
                "{}{} · ~{} MiB · {}",
                if current { "[当前] " } else { "" },
                status,
                spec.size_mb,
                spec.label
            ),
            search: format!("local 本地 {} {}", spec.id, spec.label),
            ..Default::default()
        });
    }
    for c in crate::profiles::picker_choices().unwrap_or_default() {
        let current = cfg.source.eq_ignore_ascii_case("external") && cfg.external_profile == c.key;
        items.push(Choice {
            key: format!("use-external {}", c.key),
            label: if c.model.trim().is_empty() { c.key.clone() } else { c.model.clone() },
            note: format!("{}{} · {} · {}", if current { "[当前] " } else { "" }, c.key, c.profile, c.host),
            search: format!("external 外部 {} {} {} {}", c.key, c.profile, c.model, c.host),
        });
    }
    items.push(Choice {
        key: "use-external __connect__".into(),
        label: "+ 前往 /connect 接入外部模型".into(),
        note: "接入后回到 /voice 即可选择".into(),
        search: "connect 外部 接入".into(),
    });
    Picker {
        kind: Pick::Setting("/voice", "语音模型配置"),
        query: String::new(),
        subtitle: "选择内置本地模型或 /connect 已接入模型；选中后后台下载，就绪后自动启用".into(),
        items,
    }
}

fn insert_voice_completion_text(state: &mut State, text: &str) {
    if !state.draft.is_empty() && !state.draft.ends_with([' ', '\n']) {
        state.insert_voice_completion(" ");
    }
    state.insert_voice_completion(text);
}

fn voice_completion_autosends(
    cfg: &crate::voice::VoiceConfig,
    voice_live: bool,
    busy: bool,
    attached: bool,
) -> bool {
    (cfg.autosend || voice_live) && !busy && !attached
}

fn apply_live_voice_transcription(
    state: &mut State,
    res: &crate::voice::TranscriptionResult,
    badge: &str,
) {
    insert_voice_completion_text(state, &res.text);
    state.ephemeral_hint = Some((
        format!("{badge} · 按 Enter 发送（/voice autosend on 或 /voice live 可免提直发）"),
        std::time::Instant::now(),
    ));
}

fn apply_preview_voice_transcription(
    state: &mut State,
    res: &crate::voice::TranscriptionResult,
) {
    let badge = format!(
        "✓ 语音识别 [{} · {:.1}s · {}ms{}]",
        res.detected_language,
        res.audio_ms as f32 / 1000.0,
        res.stt_ms,
        if res.polished { " · 精校" } else { "" }
    );
    insert_voice_completion_text(state, &res.text);
    state.ephemeral_hint = Some((
        format!("{badge} · 已填入输入框（连接模型后按 Enter 发送）"),
        std::time::Instant::now(),
    ));
}

fn voice_esc_cancels(state: &State, pending_voice: bool, key: &KeyEvent) -> bool {
    pending_voice && state.picker.is_none() && key.code == KeyCode::Esc
}

fn show_voice_config<W: Write>(
    out: &mut Screen<W>,
    state: &mut State,
    cfg: &crate::voice::VoiceConfig,
    pending: Option<&str>,
    color: bool,
) -> Result<()> {
    if color {
        state.picker = Some(voice_config_picker(cfg, pending));
        state.selected = 0;
        return Ok(());
    }
    if cfg.needs_initial_setup() {
        line(out, "尚未配置语音模型。请选择内置本地模型或 /connect 已接入模型（按 Alt+V / F8 使用已就绪配置录音）：")?;
    } else {
        line(
            out,
            &format!(
                "语音配置：当前 {}（按 Alt+V / F8 使用已就绪配置录音；输入 /voice 打开此配置）：",
                voice_config_summary(cfg)
            ),
        )?;
    }
    if let Some(id) = pending {
        line(out, &format!("后台正在下载本地原生语音小模型 [{id}]，下载完成后自动启用。"))?;
    }
    line(out, "本地原生小模型（内置，离线免费）：")?;
    let active_native = crate::voice::preferred_native_model_id(cfg);
    for spec in crate::voice::NATIVE_MODELS {
        let ready = voice_native_ready(spec.id);
        let mark = if cfg.source.eq_ignore_ascii_case("local") && active_native == spec.id {
            "▸"
        } else {
            " "
        };
        line(
            out,
            &format!(
                "  {mark} /voice use-local {}  [{} · ~{} MiB] {}",
                spec.id,
                if ready { "已安装" } else { "未安装" },
                spec.size_mb,
                spec.label
            ),
        )?;
    }
    line(out, "外部语音模型（来自 /connect）：")?;
    let ext = crate::profiles::picker_choices().unwrap_or_default();
    if ext.is_empty() {
        line(out, "  暂无已接入模型，请运行 /connect 接入（或 /voice use-external __connect__）。")?;
    } else {
        for c in ext.iter().take(20) {
            let mark = if cfg.source.eq_ignore_ascii_case("external") && cfg.external_profile == c.key {
                "▸"
            } else {
                " "
            };
            line(out, &format!("  {mark} /voice use-external {}  ({} · {})", c.key, c.profile, c.host))?;
        }
    }
    Ok(())
}

fn select_voice_local<W: Write>(
    out: &mut Screen<W>,
    runtime: &tokio::runtime::Handle,
    install: &mut VoiceInstall,
    spec: &'static crate::voice::NativeModelSpec,
) -> Result<()> {
    let previous = crate::voice::VoiceConfig::load();
    let selected = local_voice_selection(&previous, spec.id);
    let effective = crate::voice::preferred_native_model_id(&selected);
    let spec = crate::voice::find_native_spec(effective).unwrap_or(spec);
    if voice_native_ready(spec.id) {
        let cfg = local_voice_selection(&previous, spec.id);
        match cfg.save() {
            Ok(()) => {
                install.cancel();
                line(
                out,
                &format!(
                    "✓ 已切换本地原生语音小模型 [{}]（已就绪，离线可用）。按 Alt+V / F8 录音；输入 /voice 更换配置。",
                    spec.id
                ),
                )?;
            }
            Err(error) => failure(out, &format!("无法保存语音配置：{error}（{}）", retained_voice_config(&previous)))?,
        }
    } else {
        install.start(runtime, spec.id);
        line(
            out,
            &format!(
                "正在后台下载本地原生语音小模型 [{}]（约 {} MiB，按地区自动选择 Gitee / GitHub 源；下载时终端仍可操作，就绪后自动启用）。",
                spec.id, spec.size_mb
            ),
        )?;
    }
    Ok(())
}

fn select_voice_external_model<W: Write>(
    out: &mut Screen<W>,
    install: &mut VoiceInstall,
    choice: &str,
    model: &crate::model::Model,
) -> Result<()> {
    let previous = crate::voice::VoiceConfig::load();
    let mut cfg = previous.clone();
    cfg.source = "external".into();
    cfg.external_profile = choice.to_owned();
    cfg.model = model.name.clone();
    cfg.base_url.clear();
    cfg.api_key.clear();
    cfg.backend = "auto".into();
    match cfg.save() {
        Ok(()) => {
            install.cancel();
            line(out, &format!(
                "✓ 已选用 /connect 外部语音模型：{}（{} · 外部不可用时自动回落本地小模型）。按 Alt+V / F8 录音；输入 /voice 更换配置。",
                choice, model.name
            ))?;
        }
        Err(error) => failure(out, &format!("无法保存语音配置：{error}（{}）", retained_voice_config(&previous)))?,
    }
    Ok(())
}

fn select_voice_external<W: Write>(
    out: &mut Screen<W>,
    state: &mut State,
    runtime: &tokio::runtime::Handle,
    install: &mut VoiceInstall,
    choice: &str,
) -> Result<()> {
    let choice = choice.trim();
    if choice.is_empty() || choice == "__connect__" {
        line(out, "正在打开 `/connect` 接入外部模型（接入完成后输入 /voice 选择模型）…")?;
        state.connect = Some(Connect::start(runtime.clone()));
        return Ok(());
    }
    match crate::voice::voice_resolve_external_route(choice) {
        Ok(m) => select_voice_external_model(out, install, choice, &m)?,
        Err(e) => failure(
            out,
            &format!("无法从 /connect 解析外部语音模型 {choice}：{e}（请先通过 /connect 接入并检查凭据；已保留原有配置与任务）"),
        )?,
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn handle_voice_local<W: Write>(
    out: &mut Screen<W>,
    state: &mut State,
    root: &Path,
    runtime: &tokio::runtime::Handle,
    active_model: Option<crate::model::Model>,
    voice_rec: &mut Option<crate::voice::LiveRecorder>,
    voice_stt: &mut Option<tokio::task::JoinHandle<Result<crate::voice::TranscriptionResult>>>,
    voice_live: &mut bool,
    voice_tick: &mut usize,
    voice_install: &mut VoiceInstall,
    running: bool,
    argument: &str,
    color: bool,
) -> Result<()> {
    if state.snapshot {
        line(out, "快照视图为只读，语音配置与录音不可用。")?;
        return Ok(());
    }
    let arg = argument.trim();
    let (sub, rest) = split(arg);
    let sub_low = sub.to_ascii_lowercase();
    let mut cfg = crate::voice::VoiceConfig::load();
    match sub_low.as_str() {
        "" => {
            if voice_rec.is_some() {
                // Already recording: maintain the active recording (Enter finishes, Esc cancels).
            } else {
                // Pending transcription does not block choosing a different voice config;
                // opening the picker leaves the active transcription running.
                show_voice_config(out, state, &cfg, voice_install.pending(), color)?;
            }
        }
        "record" => {
            if voice_rec.is_some() {
                // Shortcut repeats while recording only maintain the active recording.
            } else if voice_stt.is_some() {
                line(out, "语音正在识别中，请稍候或按 Esc 取消。")?;
            } else if !voice_capture_ready(&cfg, active_model.as_ref()) {
                show_voice_config(out, state, &cfg, voice_install.pending(), color)?;
            } else {
                crate::voice_daemon::prewarm_in_background(runtime, cfg.clone());
                match crate::voice::LiveRecorder::start(&cfg) {
                    Ok(rec) => {
                        *voice_tick = 0;
                        line(out, &format!("🎙 开始语音录音（采集：{} · 语音源：{} · 语言：{} · 实时字幕：{} · 模式：{}）——{}按 Enter 结束（Esc 取消）。",
                            rec.backend(),
                            if cfg.source.eq_ignore_ascii_case("external") { format!("外部({})", cfg.external_profile) } else { format!("本地({})", crate::voice::preferred_native_model_id(&cfg)) },
                            cfg.lang_badge(),
                            if cfg.streaming_subtitles { "开" } else { "关" },
                            if cfg.autosend && active_model.is_some() { "自动发送" } else { "填入输入框" },
                            if cfg.vad_auto_stop { "说完停顿自动结束，或" } else { "" }
                        ))?;
                        *voice_rec = Some(rec);
                    }
                    Err(e) => failure(out, &e.to_string())?,
                }
            }
        }
        "live" => {
            let r = rest.trim().to_ascii_lowercase();
            let enable = match r.as_str() {
                "off" | "0" | "false" | "stop" => false,
                "on" | "1" | "true" | "start" => true,
                "" => !*voice_live,
                _ => {
                    line(out, "用法：/voice live [on|off]（或按 Alt+L 切换免提连续实时对话）")?;
                    return Ok(());
                }
            };
            if !enable {
                *voice_live = false;
                if let Some(rec) = voice_rec.take() {
                    rec.cancel();
                }
                crate::voice_daemon::stop_speaking();
                if !running { state.status.clear(); }
                line(out, "✓ 已关闭免提连续实时语音对话（/voice live off）。")?;
            } else {
                if !voice_capture_ready(&cfg, active_model.as_ref()) {
                    show_voice_config(out, state, &cfg, voice_install.pending(), color)?;
                    return Ok(());
                }
                crate::voice_daemon::prewarm_in_background(runtime, cfg.clone());
                match crate::voice::LiveRecorder::start(&cfg) {
                    Ok(rec) => {
                        *voice_live = true;
                        *voice_tick = 0;
                        line(out, &format!(
                            "🎙 已开启免提连续实时语音（LIVE · 采集：{} · 语言：{} · 本地反射：{} · 播报：{}）——直接说话即可，喊「停一下」随时打断，喊「关闭麦克风」或按 Esc 退出。",
                            rec.backend(),
                            cfg.lang_badge(),
                            if cfg.reflex_enabled { "开" } else { "关" },
                            if cfg.speak_replies { "开" } else { "关" }
                        ))?;
                        *voice_rec = Some(rec);
                    }
                    Err(e) => failure(out, &e.to_string())?,
                }
            }
        }
        "speak" | "tts" => {
            match rest.trim().to_ascii_lowercase().as_str() {
                "" | "status" => line(out, &format!("语音结果播报（TTS）：{}（用法：/voice speak on|off|stop）",
                    if cfg.speak_replies { "开启（精简 1-2 句播报）" } else { "关闭" }
                ))?,
                "on" | "1" | "true" => {
                    cfg.speak_replies = true;
                    cfg.save()?;
                    line(out, "已开启低延迟原生语音播报（回复完成时仅播报 1-2 句核心结论，按键或语音打断毫秒静音）。")?;
                }
                "off" | "0" | "false" => {
                    cfg.speak_replies = false;
                    cfg.save()?;
                    crate::voice_daemon::stop_speaking();
                    line(out, "已关闭语音播报。")?;
                }
                "stop" | "mute" => {
                    crate::voice_daemon::stop_speaking();
                    line(out, "已静音当前语音播报。")?;
                }
                _ => line(out, "用法：/voice speak on|off|stop")?,
            }
        }
        "reflex" => {
            match rest.trim().to_ascii_lowercase().as_str() {
                "" | "status" => line(out, &format!("Lyonfall 本地毫秒反射（翻页/窗口/笔记/打断）：{}（用法：/voice reflex on|off）",
                    if cfg.reflex_enabled { "开启" } else { "关闭" }
                ))?,
                "on" | "1" | "true" => {
                    cfg.reflex_enabled = true;
                    cfg.save()?;
                    line(out, "已开启本地毫秒反射：口语控制指令（翻页/缩放/笔记/看屏/停一下）不走大模型 <10ms 直达。")?;
                }
                "off" | "0" | "false" => {
                    cfg.reflex_enabled = false;
                    cfg.save()?;
                    line(out, "已关闭本地反射：所有语音文字均按普通消息处理。")?;
                }
                _ => line(out, "用法：/voice reflex on|off")?,
            }
        }
        "subtitles" | "stream" => {
            match rest.trim().to_ascii_lowercase().as_str() {
                "" | "status" => line(out, &format!("边说边出实时字幕：{}（用法：/voice subtitles on|off）",
                    if cfg.streaming_subtitles { "开启" } else { "关闭" }
                ))?,
                "on" | "1" | "true" => {
                    cfg.streaming_subtitles = true;
                    cfg.save()?;
                    line(out, "已开启边说边出实时字幕。")?;
                }
                "off" | "0" | "false" => {
                    cfg.streaming_subtitles = false;
                    cfg.save()?;
                    line(out, "已关闭实时字幕预览。")?;
                }
                _ => line(out, "用法：/voice subtitles on|off")?,
            }
        }
        "daemon" => {
            match rest.trim().to_ascii_lowercase().as_str() {
                "" | "status" => line(out, &format!("常驻热语音引擎：{}", crate::voice_daemon::daemon_status()))?,
                "start" | "warm" => {
                    line(out, "正在预热启动常驻本地语音引擎…")?;
                    out.flush()?;
                    match runtime.block_on(crate::voice_daemon::ensure_daemon_running(&cfg)) {
                        Ok((port, model_id)) => line(out, &format!("✓ 常驻语音引擎已热启动：{} @ 127.0.0.1:{}（后续识别 0ms 重载）。", model_id, port))?,
                        Err(e) => failure(out, &e.to_string())?,
                    }
                }
                "stop" => {
                    crate::voice_daemon::stop_daemon();
                    line(out, "✓ 已停止常驻本地语音引擎并释放内存。")?;
                }
                "restart" => {
                    crate::voice_daemon::stop_daemon();
                    match runtime.block_on(crate::voice_daemon::ensure_daemon_running(&cfg)) {
                        Ok((port, model_id)) => line(out, &format!("✓ 常驻语音引擎已重启：{} @ 127.0.0.1:{}。", model_id, port))?,
                        Err(e) => failure(out, &e.to_string())?,
                    }
                }
                _ => line(out, "用法：/voice daemon [status | start | stop | restart]")?,
            }
        }
        "choose" => {
            match rest.trim().to_ascii_lowercase().as_str() {
                "local" => {
                    if color {
                        state.picker = Some(Picker::voice_local_models(&cfg.native_model));
                        state.selected = 0;
                    } else {
                        for spec in crate::voice::NATIVE_MODELS {
                            line(out, &format!("  /voice use-local {}  (~{} MiB · {})", spec.id, spec.size_mb, spec.label))?;
                        }
                    }
                }
                "external" => {
                    if color {
                        state.picker = Some(Picker::voice_external_models(&cfg.external_profile));
                        state.selected = 0;
                    } else {
                        let list = crate::profiles::picker_choices().unwrap_or_default();
                        if list.is_empty() {
                            line(out, "尚未在 /connect 接入任何外部模型，请先运行 `/connect` 接入后再回到 `/voice model` 选用。")?;
                        } else {
                            for c in list.iter().take(20) {
                                line(out, &format!("  /voice use-external {}  ({} · {})", c.key, c.profile, c.host))?;
                            }
                        }
                    }
                }
                _ => {
                    if color {
                        state.picker = Some(Picker::voice_source(&cfg.source));
                        state.selected = 0;
                    } else {
                        line(out, "用法：/voice choose local | external")?;
                    }
                }
            }
        }
        "use-local" | "setup" | "install" => {
            let target_id = if rest.trim().is_empty() {
                crate::voice::preferred_native_model_id(&cfg).to_owned()
            } else {
                rest.trim().to_ascii_lowercase()
            };
            if let Some(spec) = crate::voice::find_native_spec(&target_id) {
                select_voice_local(out, runtime, voice_install, spec)?;
            } else {
                failure(out, &format!("未知本地原生模型：{target_id}（可选：sensevoice-small | whisper-base | whisper-turbo）"))?;
            }
        }
        "use-external" => {
            select_voice_external(out, state, runtime, voice_install, rest)?;
        }
        "lang" | "language" => {
            if rest.trim().is_empty() {
                if color {
                    state.picker = Some(Picker::voice_languages(&cfg.language));
                    state.selected = 0;
                } else {
                    line(out, &format!("当前语音语言：{}（用法：/voice lang auto|zh|en|ja|ko|fr|de|es|...）", cfg.lang_badge()))?;
                }
            } else {
                let norm = crate::voice::normalize_language(rest);
                if !crate::voice::is_valid_language_code(&norm) {
                    failure(out, &format!("无效的语言代码：{rest}（示例：auto / zh / en / ja / ko / fr / de / es / ru）"))?;
                } else {
                    cfg.language = norm;
                    cfg.save()?;
                    line(out, &format!("已设置语音识别语言：{}", cfg.lang_badge()))?;
                }
            }
        }
        "translate" => {
            let target = rest.trim();
            if target.is_empty() {
                line(out, &format!("语音翻译目标：{}（用法：/voice translate off|zh|en|<lang>）",
                    if cfg.translate_to.is_empty() { "关闭（保留原语种）" } else { &cfg.translate_to }
                ))?;
            } else if matches!(target.to_ascii_lowercase().as_str(), "off" | "none" | "0" | "false") {
                cfg.translate_to.clear();
                cfg.save()?;
                line(out, "已关闭语音翻译（保持说话原语种输出）。")?;
            } else {
                let norm = crate::voice::normalize_language(target);
                if !crate::voice::is_valid_language_code(&norm) || norm == "auto" {
                    failure(out, &format!("无效的目标语言：{target}"))?;
                } else {
                    cfg.translate_to = norm;
                    cfg.save()?;
                    line(out, &format!("已开启语音翻译目标：{}", cfg.lang_badge()))?;
                }
            }
        }
        "autosend" => {
            match rest.trim().to_ascii_lowercase().as_str() {
                "" | "status" => line(out, &format!("语音自动发送：{}（用法：/voice autosend on|off）",
                    if cfg.autosend { "开启（识别后直接发送）" } else { "关闭（填入输入框待确认）" }
                ))?,
                "on" | "1" | "true" => {
                    cfg.autosend = true;
                    cfg.save()?;
                    line(out, "已开启语音自动发送：识别完成后直接发送消息。")?;
                }
                "off" | "0" | "false" => {
                    cfg.autosend = false;
                    cfg.save()?;
                    line(out, "已关闭语音自动发送：识别完成后填入输入框，按 Enter 发送。")?;
                }
                _ => line(out, "用法：/voice autosend on|off")?,
            }
        }
        "polish" => {
            match rest.trim().to_ascii_lowercase().as_str() {
                "" | "status" => line(out, &format!("语音二阶段代码术语精校：{}（用法：/voice polish on|off）",
                    if cfg.polish { "开启" } else { "关闭" }
                ))?,
                "on" | "1" | "true" => {
                    cfg.polish = true;
                    cfg.save()?;
                    line(out, "已开启语音二阶段代码术语精校（注意：开启后识别文字将发送至当前聊天模型精校，严格保留原语种与原意）。")?;
                }
                "off" | "0" | "false" => {
                    cfg.polish = false;
                    cfg.save()?;
                    line(out, "已关闭语音二阶段精校（直出 STT 原始转写）。")?;
                }
                _ => line(out, "用法：/voice polish on|off")?,
            }
        }
        "vad" => {
            let r = rest.trim().to_ascii_lowercase();
            if r == "on" || r == "true" {
                cfg.vad_auto_stop = true;
                cfg.save()?;
                line(out, &format!("已开启语音停顿自动结束（静音 {}ms）。", cfg.vad_silence_ms))?;
            } else if r == "off" || r == "false" {
                cfg.vad_auto_stop = false;
                cfg.save()?;
                line(out, "已关闭语音停顿自动结束（需手动按 Enter 结束，Esc 取消）。")?;
            } else if let Ok(ms) = r.parse::<u32>() {
                cfg.vad_auto_stop = true;
                cfg.vad_silence_ms = crate::voice::clamp_vad_ms(ms);
                cfg.save()?;
                line(out, &format!("已设置停顿自动结束时长：{}ms。", cfg.vad_silence_ms))?;
            } else {
                line(out, &format!("VAD 自动结束：{}（{}ms，用法：/voice vad on|off|<ms>）",
                    if cfg.vad_auto_stop { "开" } else { "关" }, cfg.vad_silence_ms
                ))?;
            }
        }
        "backend" => {
            let b = rest.trim().to_ascii_lowercase();
            if matches!(b.as_str(), "auto" | "local" | "native" | "external" | "multimodal") {
                cfg.backend = b;
                cfg.save()?;
                line(out, &format!("已设置语音识别策略：{}", cfg.backend))?;
            } else {
                line(out, &format!("当前策略：{}（可选：auto | local | external | multimodal）", cfg.backend))?;
            }
        }
        "model" | "models" => {
            let target = rest.trim();
            if target.is_empty() {
                if color {
                    state.picker = Some(Picker::voice_source(&cfg.source));
                    state.selected = 0;
                } else {
                    let active_native = crate::voice::preferred_native_model_id(&cfg);
                    line(out, "【本地原生小模型】（离线免费 · 零 API Key）：")?;
                    for spec in crate::voice::NATIVE_MODELS {
                        let ready = crate::voice::native_model_dir(spec.id).is_some()
                            && crate::voice::sherpa_bin_path().is_some();
                        let mark = if cfg.source == "local" && spec.id == active_native { "▸" } else { " " };
                        line(out, &format!("  {mark} {:<17} [{}] ~{} MiB · {}", spec.id, if ready { "已安装" } else { "未安装" }, spec.size_mb, spec.label))?;
                    }
                    line(out, "【外部云端模型】（统一由 /connect 接入）：")?;
                    let ext = crate::profiles::picker_choices().unwrap_or_default();
                    if ext.is_empty() {
                        line(out, "  暂无已接入模型，请运行 /connect 接入后即可在此查看选用。")?;
                    } else {
                        for c in ext.iter().take(12) {
                            let mark = if cfg.source == "external" && cfg.external_profile == c.key { "▸" } else { " " };
                            line(out, &format!("  {mark} {} ({} · {})", c.key, c.profile, c.host))?;
                        }
                    }
                    line(out, "切换用法：/voice use-local <模型名>  或  /voice use-external <profile/model>")?;
                }
            } else if let Some(spec) = crate::voice::find_native_spec(target) {
                select_voice_local(out, runtime, voice_install, spec)?;
            } else {
                match crate::voice::voice_resolve_external_route(target) {
                    Ok(model) => select_voice_external_model(out, voice_install, target, &model)?,
                    Err(_) => failure(
                        out,
                        &format!("未找到本地或 /connect 语音模型：{target}（运行 /voice 打开配置，或 /connect 接入新模型）"),
                    )?,
                }
            }
        }
        "glossary" => {
            let (gcmd, gval) = split(rest);
            match gcmd.to_ascii_lowercase().as_str() {
                "" | "list" => {
                    let list = crate::voice::load_glossary();
                    if list.is_empty() {
                        line(out, "自定义语音热词表为空（用法：/voice glossary add 词1,词2）")?;
                    } else {
                        line(out, &format!("自定义语音热词（{} 项）：{}", list.len(), list.join(" · ")))?;
                    }
                }
                "add" if !gval.trim().is_empty() => {
                    let n = crate::voice::add_glossary_terms(gval)?;
                    line(out, &format!("已新增 {n} 条语音热词（将自动注入 STT 上下文提升识别精度）。"))?;
                }
                "clear" => {
                    crate::voice::clear_glossary()?;
                    line(out, "已清空自定义语音热词表。")?;
                }
                _ => line(out, "用法：/voice glossary [list | add 词1,词2 | clear]")?,
            }
        }
        "config" | "status" | "doctor" => {
            line(out, &format!("语音配置：当前 {}", voice_config_summary(&cfg)))?;
            if let Some(id) = voice_install.pending() {
                line(out, &format!("后台正在下载本地原生语音小模型 [{id}]，完成后自动启用。"))?;
            }
            line(out, &format!("Lyon Voice 2.0 诊断：{}", crate::voice::diagnose()))?;
            line(out, voice_usage())?;
        }
        "help" | "?" => {
            line(out, &voice_usage())?;
        }
        _ => {
            let p = Path::new(arg);
            let full = if p.is_absolute() { p.to_path_buf() } else { root.join(p) };
            if !full.is_file() {
                failure(out, &format!("未找到音频文件或未知子命令：{arg}（输入 /voice help 查看用法）"))?;
            } else {
                match crate::voice::load_audio_file(&full) {
                    Ok((bytes, fname, mime, audio_ms)) => {
                        let ws = root.to_path_buf();
                        state.status = format!("◌ 正在高精度识别音频 [{}]… (Esc 取消)", cfg.lang_badge());
                        *voice_stt = Some(runtime.spawn(async move {
                            crate::voice::transcribe_audio_bytes(&bytes, fname, mime, audio_ms, &cfg, active_model.as_ref(), Some(&ws)).await
                        }));
                    }
                    Err(e) => failure(out, &e.to_string())?,
                }
            }
        }
    }
    Ok(())
}

pub fn preview(mode: Mode, db: Option<&Path>, color: bool) -> Result<Option<crate::model::Model>> {
    #[cfg(windows)]
    let mut input = windows_input::Input::default();
    // Register synchronously, before raw mode; poll the notification on the UI tick.
    #[cfg(unix)]
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
    #[cfg(unix)]
    let shutdown = runtime.spawn(runtime.block_on(async { crate::platform::terminate() })?);
    #[cfg(unix)]
    let mut job_control = tty::JobControl::new(runtime.handle())?;
    #[cfg(unix)]
    let mut discovery_runtime = Some(runtime);
    #[cfg(windows)]
    let mut discovery_runtime: Option<tokio::runtime::Runtime> = None;
    let mut refresh: Option<tokio::task::JoinHandle<Result<(usize, usize)>>> = None;
    let guard = Terminal::enter(mode, color, false)?;
    let mut out = Screen::new(io::BufWriter::new(io::stdout()), color);
    out.expanded=false;
    out.set_mode(mode);
    out.pinned_dock = mode == Mode::Inline && color && tty::pinned_dock_enabled();
    let mut state = State {
        snapshot: db.is_some(),
        idle: crate::idle_label(None),
        // A snapshot is a read-only viewer with its five commands; a plain preview
        // resolves custom commands and skills of the current directory like a session.
        catalog: if db.is_some() { Catalog::default() } else { Catalog::load(&std::env::current_dir()?, None) },
        ..State::default()
    };
    // Like the live loop, the page opens on a banner the screen can draw again at
    // another width.
    brand(&mut out, &state, None)?;
    let mut voice_rec: Option<crate::voice::LiveRecorder> = None;
    let mut voice_stt: Option<tokio::task::JoinHandle<Result<crate::voice::TranscriptionResult>>> = None;
    let mut voice_live = false;
    let mut manual_finish = false;
    let mut voice_tick: usize = 0;
    let mut voice_install = VoiceInstall::default();
    loop {
        #[cfg(unix)]
        if shutdown.is_finished() { return Err(crate::t!("已终止").into()); }
        #[cfg(unix)]
        job_control.tick(&guard, &mut out, &mut state)?;
        if let Some(rt) = &discovery_runtime
            && refresh.as_ref().is_some_and(|task| task.is_finished())
        {
            out.restore()?;
            match rt.block_on(refresh.take().unwrap())? {
                Ok((refreshed, total)) => line(&mut out, &format!("已刷新 {refreshed} 个供应商，共缓存 {total} 个模型"))?,
                Err(error) => failure(&mut out, &error.to_string())?,
            }
        }
        if let Some(rt) = &discovery_runtime
            && let Some(result) = state.update.poll(rt.handle())
        {
            out.restore()?;
            update_result(&mut out, result)?;
        }
        if let Some(ref rec) = voice_rec {
            if let Some(err) = rec.failed() {
                if let Some(r) = voice_rec.take() { r.cancel(); }
                state.status.clear();
                out.restore()?;
                failure(&mut out, &err)?;
            } else if manual_finish || rec.auto_stopped() {
                let r = voice_rec.take().unwrap();
                let cfg = crate::voice::VoiceConfig::load();
                let ws = std::env::current_dir()?;
                if discovery_runtime.is_none() {
                    discovery_runtime = Some(tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?);
                }
                match r.finish() {
                    Ok(samples) => {
                        state.status = format!("◌ 正在高精度识别语音 [{}]… (Esc 取消)", cfg.lang_badge());
                        voice_stt = Some(discovery_runtime.as_ref().unwrap().spawn(async move {
                            crate::voice::transcribe_pcm(samples, &cfg, None, Some(&ws)).await
                        }));
                    }
                    Err(e) => {
                        state.status.clear();
                        out.restore()?;
                        failure(&mut out, &e.to_string())?;
                    }
                }
            } else {
                voice_tick = voice_tick.wrapping_add(1);
                let cfg = crate::voice::VoiceConfig::load();
                let secs = rec.elapsed_ms() as f32 / 1000.0;
                let vu = crate::voice::vu_meter(rec.level(), voice_tick);
                state.status = format!("🎙 录音中 [{}] {}  {secs:.1}s · Enter 结束 · Esc 取消", cfg.lang_badge(), vu);
            }
        }
        manual_finish = false;
        if voice_stt.as_ref().is_some_and(tokio::task::JoinHandle::is_finished)
            && let Some(rt) = &discovery_runtime
        {
            let task = voice_stt.take().unwrap();
            state.status.clear();
            match rt.block_on(task) {
                Ok(Ok(res)) => apply_preview_voice_transcription(&mut state, &res),
                Ok(Err(e)) => {
                    out.restore()?;
                    failure(&mut out, &e.to_string())?;
                }
                Err(e) => {
                    out.restore()?;
                    failure(&mut out, &e.to_string())?;
                }
            }
        }
        if let Some(rt) = &discovery_runtime {
            poll_voice_install(&mut out, &mut voice_install, rt.handle())?;
        }
        // The grid is asked every tick: a font zoom changes it without a resize event.
        if let Ok((cols, rows)) = terminal::size()
            && grid_changed(&out, cols, rows)
        {
            resized(&mut out, &mut state, cols, rows, color)?;
        }
        draw_input_row(&mut out, &mut state)?;
        if harvest_connect(&mut out, &mut state)? { continue; }
        let wait = if state.connect.as_ref().is_some_and(Connect::discovering) {
            8
        } else if voice_rec.is_some() || voice_stt.is_some() || voice_install.pending().is_some() {
            40
        } else {
            200
        };
        #[cfg(windows)]
        input.guard(state.approval.is_some() || state.question.is_some() || state.update.prompting());
        #[cfg(windows)]
        let Some(event) = input.next(wait)? else {
            continue;
        };
        #[cfg(not(windows))]
        if !event::poll(std::time::Duration::from_millis(wait))? { continue; }
        #[cfg(not(windows))]
        let event = event::read()?;
        if let Event::Resize(cols, rows) = event {
            let (cols, rows) = terminal::size().unwrap_or((cols, rows));
            if grid_changed(&out, cols, rows) { resized(&mut out, &mut state, cols, rows, color)?; }
        }
        let action = match event {
            // Reuse the automatic finish path before accepting another event.
            // Never let an Enter intended for the recorder submit the draft.
            Event::Key(key) if voice_rec.is_some() && key.code == KeyCode::Enter => {
                manual_finish = key.kind == KeyEventKind::Press;
                continue;
            }
            Event::Key(key) if (voice_rec.is_some() || voice_stt.is_some())
                && voice_record_shortcut(&key) => continue,
            Event::Key(key) if (voice_rec.is_some() || voice_stt.is_some())
                && key.kind == KeyEventKind::Press
                && (voice_esc_cancels(&state, true, &key)
                    || (key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL))) => {
                if let Some(rec) = voice_rec.take() { rec.cancel(); }
                if let Some(task) = voice_stt.take() { task.abort(); }
                state.status.clear();
                out.restore()?;
                line(&mut out, "已取消语音录音/识别。")?;
                continue;
            }
            Event::Key(key) if !state.snapshot && !state.has_modal_or_menu()
                && key.kind == KeyEventKind::Press
                && matches!(key.code, KeyCode::Char('l' | 'L'))
                && key.modifiers.contains(KeyModifiers::ALT) => Action::Preview("/voice live".into()),
            Event::Key(key)
                if voice_record_shortcut(&key)
                    && key.kind == KeyEventKind::Press
                    && voice_rec.is_none()
                    && voice_stt.is_none()
                    && !state.snapshot =>
            {
                Action::Preview("/voice record".into())
            }
            Event::Key(key) => state.key(key),
            Event::Paste(text) => {
                state.insert(&text);
                Action::None
            }
            Event::Mouse(mouse) if mouse.kind == MouseEventKind::Down(MouseButton::Left) => {
                click_completion(&mut state, mouse.column, mouse.row)?;
                Action::None
            }
            _ => Action::None,
        };
        if matches!(action, Action::None) { continue; }
        close_menu(&mut out, &mut state)?;
        out.restore()?;
        if let Action::Connect = action {
            match finish_connect(&mut state) {
                Ok(model) => {
                    if let Some(profile) = model.profile.as_deref() {
                        let _ = crate::profiles::remember_last(profile, &model.name);
                    }
                    prepare_live_page(&mut out)?;
                    line(
                        &mut out,
                        &crate::t!("已选择 {}，下次发送时使用。", model.profile.as_deref().unwrap_or(&model.name)),
                    )?;
                    out.flush()?;
                    return Ok(Some(model));
                }
                Err(error) => failure(&mut out, &error.to_string())?,
            }
            continue;
        }
        let (command, argument) = match action {
            Action::Run(command) => (command, String::new()),
            Action::Preview(text) if text.starts_with('/') => match state.resolve(&text) {
                Resolved::Builtin(command, argument) => (command, argument.to_owned()),
                Resolved::Custom(custom, argument) => {
                    let prompt = custom.prompt(argument);
                    if argument.is_empty() {
                        state.fill_draft(prompt);
                    } else { line(&mut out, &crate::t!("仅预览，未发送：{prompt}", prompt = prompt))?; }
                    continue;
                }
                Resolved::Skill(skill, argument) => {
                    let prompt = skill_prompt(&skill.name, &skill.location, argument);
                    if argument.is_empty() {
                        state.fill_draft(prompt);
                    } else { line(&mut out, &crate::t!("仅预览，未发送：{prompt}", prompt = prompt))?; }
                    continue;
                }
                Resolved::Unknown(name) => {
                    let text = state.unknown(name);
                    line(&mut out, &text)?;
                    continue;
                }
            },
            Action::Preview(text) if !text.is_empty() => {
                line(&mut out, &crate::t!("仅预览，未发送：{text}", text = text))?;
                continue;
            }
            _ => continue,
        };
        match command {
            Command::Exit => {
                line(&mut out, crate::t!("已退出。"))?;
                out.flush()?;
                return Ok(None);
            }
            Command::Clear => clear_view(&mut out, &state, None)?,
            Command::Help if argument.is_empty() && out.color && !state.snapshot => {
                open_help(&mut state, None);
            }
            Command::Help => {
                line(&mut out, crate::t!("可用命令："))?;
                for text in help_lines(&state, &argument) { line(&mut out, &text)?; }
            }
            Command::Local("/update") if db.is_none() => {
                if discovery_runtime.is_none() { discovery_runtime = Some(crate::runtime()?); }
                if let Err(e) = start_update(&mut out, &mut state, &argument, discovery_runtime.as_ref().unwrap().handle()) {
                    failure(&mut out, &e.to_string())?;
                }
            }
            Command::Connect | Command::Models if db.is_some() => {
                line(
                    &mut out,
                    crate::t!(
                        "预览模式不连接模型。请配置 lyon-rust/profiles.json 或 LYON_RUST_BASE_URL 与 LYON_RUST_MODEL 后启动实时会话。"
                    ),
                )?;
            }
            Command::Models if argument == "refresh" => {
                if discovery_runtime.is_none() { discovery_runtime = Some(crate::runtime()?); }
                if refresh.is_none() {
                    let rt = discovery_runtime.as_ref().unwrap();
                    refresh = Some(rt.spawn(crate::profiles::refresh_cached_models()));
                }
                line(&mut out, "正在刷新供应商模型列表…")?;
            }
            Command::Models if argument.is_empty() => {
                open_profile_picker(&mut out, &mut state, None, None)?;
            }
            Command::Connect if argument.is_empty() => {
                let handle = match &discovery_runtime {
                    Some(discovery_runtime) => discovery_runtime.handle().clone(),
                    None => {
                        let built = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
                        let handle = built.handle().clone();
                        discovery_runtime = Some(built);
                        handle
                    }
                };
                if !color { guard.enable_paste()?; }
                state.connect = Some(Connect::start(handle));
            }
            Command::Connect | Command::Models => match profile_argument(&mut out, &argument, None) {
                Ok(Some(model)) => {
                    if let Some(profile) = model.profile.as_deref() {
                        let _ = crate::profiles::remember_last(profile, &model.name);
                    }
                    prepare_live_page(&mut out)?;
                    out.flush()?;
                    return Ok(Some(model));
                }
                Ok(None) => (),
                Err(error) => failure(&mut out, &error.to_string())?,
            },
            Command::Local("/language") => {
                let color = out.color;
                language_command(&mut out, &mut state, &argument, color)?;
                state.idle = crate::idle_label(None);
            }
            Command::CopyMode => {
                let status = copy_mode(&argument);
                line(&mut out, status)?;
            }
            cmd @ (Command::Local("/verbose" | "/density") | Command::Themes) =>
                    display_command(&mut out, &mut state, None, cmd, &argument)?,
            Command::List => {
                let mut listing = Vec::new();
                let result = match db {
                    Some(path) => history::show(path, true, None, None, false, &mut listing),
                    None => Err(crate::t!("请用 --db 或 LYON_RUST_DB 指定数据库副本").into()),
                };
                match result {
                    Ok(()) if listing.is_empty() => { line(&mut out, crate::t!("当前目录没有会话。"))? }
                    Ok(()) => line(&mut out, &String::from_utf8_lossy(&listing))?,
                    Err(error) => failure(&mut out, &error.to_string())?,
                }
            }
            Command::Status => line(&mut out, crate::t!("预览模式 · 未连接模型"))?,
            // A plain preview has no store to add worktrees to; the listing is read-only.
            Command::Worktrees if argument.trim().is_empty() || argument.trim() == "list" => {
                let current = std::env::current_dir()?;
                match crate::commands::worktrees(&current, None, &argument) {
                    Ok(text) => line(&mut out, &text)?,
                    Err(error) => failure(&mut out, &error.to_string())?,
                }
            }
            Command::Local("/skills") if db.is_none() => {
                let root = std::env::current_dir()?;
                handle_skills_local(&mut out, &mut state, &root, None, argument, color)?;
            }
            Command::Local("/voice") if db.is_none() => {
                // Continuous conversation requires the connected turn loop. Never
                // start a one-shot microphone while advertising hands-free mode.
                if split(argument.trim()).0.eq_ignore_ascii_case("live") {
                    line(&mut out, "连续语音对话需要先连接模型。预览中可按 Alt+V / F8 单次录音。")?;
                    continue;
                }
                let root = std::env::current_dir()?;
                let handle = match &discovery_runtime {
                    Some(rt) => rt.handle().clone(),
                    None => {
                        let built = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
                        let handle = built.handle().clone();
                        discovery_runtime = Some(built);
                        handle
                    }
                };
                handle_voice_local(
                    &mut out,
                    &mut state,
                    &root,
                    &handle,
                    None,
                    &mut voice_rec,
                    &mut voice_stt,
                    &mut voice_live,
                    &mut voice_tick,
                    &mut voice_install,
                    false,
                    &argument,
                    color,
                )?;
            }
            Command::Local("/desktop") if db.is_none() => {
                handle_desktop_local(&mut out, &argument)?;
            }
            Command::Local("/plugins" | "/plugin") if db.is_none() => {
                let root = std::env::current_dir()?;
                let trimmed = argument.trim();
                if trimmed.is_empty() && color {
                    open_plugins_hub(&mut state, &root, None);
                } else {
                    let catalog = Catalog::load(&root, None);
                    let lock = crate::plugins::discover(crate::plugins::load_lockfile);
                    let project_agents = crate::tools::Tools::new(&root, false, false)
                        .ok()
                        .and_then(|t| t.open_dir(".lyon/agents").ok());
                    let preview_agents = crate::agents::load(crate::agents::global_dir().ok().as_deref(), project_agents.as_ref()).unwrap_or_default();
                    let rows = crate::mcp::configured_rows().unwrap_or_default();
                    let hooks = crate::hooks::path().and_then(|p| crate::hooks::Hooks::load_with_plugins(&p)).unwrap_or_default();
                    let mut parts = trimmed.splitn(2, char::is_whitespace);
                    let sub = parts.next().unwrap_or("").to_ascii_lowercase();
                    let rest = parts.next().unwrap_or("").trim();
                    match sub.as_str() {
                        "install" | "update" | "remove" | "uninstall" | "verify" => {
                            let result = crate::permissions::load(&root, &crate::permissions::Change::default())
                                .and_then(|policy| crate::commands::plugin_operation(&sub, rest, policy))
                                .unwrap_or_else(|err| format!("/plugins {sub}: {err}"));
                            state.catalog = Catalog::load(&root, None);
                            line(&mut out, &result)?;
                        }
                        "reload" => {
                            // Preview has no running agent. The catalog and agents above
                            // were loaded for this command, never from the old picker.
                            if rest.is_empty() {
                                line(&mut out, &format!("Lyon 扩展（已重载） Skills:{} Agents:{} Plugins:{}",
                                    catalog.skills.len(), preview_agents.len(), lock.plugins.len()))?;
                            } else { line(&mut out, "用法：/plugins reload")?; }
                        }
                        "" | "list" => {
                            line(&mut out, "Lyon 扩展")?;
                            line(&mut out, &format!("  - Skills：{} 项 · 用 /skills 选择或 /plugins search <词> 查询", catalog.skills.len()))?;
                            line(&mut out, &format!("  - Agents：{} 个 · 用 /agents 切换", preview_agents.len()))?;
                            line(&mut out, &format!("  - Commands：{} 个自定义命令", catalog.custom.len()))?;
                            line(&mut out, &format!("  - MCP：{} 个 · Hooks：{} 个", rows.len(), hooks.labels().count()))?;
                            line(&mut out, &format!("  - Plugins：{} 个已安装 · /plugins search <词> · /plugins info <名称>", lock.plugins.len()))?;
                        }
                        _ => {
                            let (action, query) = match sub.as_str() {
                                "info" | "show" => ("info", rest),
                                "search" | "find" | "query" | "s" | "q" => ("search", rest),
                                _ => ("search", trimmed),
                            };
                            let text = crate::commands::extension_query(action, query, &catalog,
                                &preview_agents, &lock, &rows, &hooks).unwrap_or_else(|e| e.to_string());
                            line(&mut out, &text)?;
                        }
                    }
                }
            }
            Command::Editor | Command::Terminal => child(&guard, &mut out, &mut state, &std::env::current_dir()?, command)?,
            _ => line(&mut out, crate::t!("此命令需要实时会话。请先用 /connect NAME 选择模型。"))?,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attached_turn_done_after_canceled_thought_restores_next_header() {
        let mut out = Screen::new(Vec::new(), true);
        out.expanded = false;
        out.width = 100;
        let mut status = String::new();
        let mut reply = Reply::default();
        reply
            .update(&mut out, Update::Thinking("canceled thought".into()), &mut status)
            .unwrap();
        attached_turn_done(&mut out, &mut reply).unwrap();
        reply
            .update(&mut out, Update::Thinking("next thought".into()), &mut status)
            .unwrap();
        reply
            .update(
                &mut out,
                Update::Thought(crate::progress::ThoughtEvent::new(
                    std::time::Duration::from_millis(420),
                    3,
                )),
                &mut status,
            )
            .unwrap();
        reply.finish(&mut out).unwrap();
        let text = strip_ansi_line(&out.lines.iter().cloned().collect::<String>());
        assert_eq!(text.matches("tokens").count(), 2, "{text:?}");
        assert!(text.contains("0.4s"), "{text:?}");
    }
    fn key(state: &mut State, code: KeyCode) -> Action {
        state.key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    #[test]
    fn r48_model_reasons_are_worded_in_the_interface_language() {
        let _guard = crate::i18n::scoped(crate::i18n::Lang::En);
        assert_eq!(
            model_reason("truncated model stream"),
            "model output incomplete: the connection ended before the finish"
        );
        assert_eq!(
            model_reason("invalid model stream JSON"),
            "the model returned corrupt or unrecognized data"
        );
        assert_eq!(
            model_reason("model stream error (overloaded_error): Overloaded"),
            "the provider refused this request"
        );
        assert_eq!(
            model_reason("model response blocked (SAFETY)"),
            "the provider refused this request"
        );
        assert_eq!(
            model_reason("invalid tool call arguments"),
            "invalid tool definition or call arguments"
        );
        assert_eq!(
            model_reason("unsupported user input"),
            "invalid or unsupported image"
        );
        assert_eq!(
            model_reason("invalid native history"),
            "native history from another provider was ignored"
        );
        assert_eq!(
            model_reason("max_tokens must exceed the thinking budget"),
            "max_tokens must exceed the thinking budget"
        );
        assert_eq!(
            model_reason("model HTTP 503: overloaded"),
            "the provider is temporarily unavailable or rate limiting · model HTTP 503: overloaded"
        );
        assert_eq!(
            model_reason("model HTTP 401: bad key"),
            "the provider refused this request · model HTTP 401: bad key"
        );
        assert_eq!(
            model_reason("model request failed: connection timed out"),
            "model request failed: connection timed out",
            "an unrecognized reason is shown as it came"
        );
    }

    #[test]
    fn r48_model_reasons_default_to_simplified_chinese() {
        assert_eq!(
            model_reason("truncated model stream"),
            "模型输出不完整：连接在结束前中断"
        );
        assert_eq!(
            model_reason("model HTTP 429: Rate limit exceeded"),
            "供应商暂时不可用或已限流 · model HTTP 429: Rate limit exceeded"
        );
    }

    #[test]
    fn r43_task_divider_respects_cells_and_completion() {
        use crate::progress::Event::TasksUpdated;
        let mut state = State::default();
        let tasks = vec![serde_json::json!({"status":"in_progress","text":"中文 review"})];
        state.task_progress(&TasksUpdated { tasks, done: 0 });
        assert_eq!(state.input_divider(12, false), "[0/1] ▸ 中文");
        state.task_progress(&TasksUpdated { tasks: vec![serde_json::json!({"status":"completed"})], done: 1 });
        assert_eq!(state.input_divider(30, false), "[1/1] ✓");
    }

    #[test]
    fn agent_divider_tracks_nine_running_and_clears_with_foreground_job() {
        let mut state = State::default();
        let mut titles = vec![
            "整理真实 NPC 与场景素材".to_owned(),
            "右手移动左手视角".to_owned(),
            "准备手机实机联动验证".to_owned(),
        ];
        titles.resize(9, "未展示".to_owned());
        assert!(state.set_running_agent_titles(titles.clone()));
        assert!(!state.set_running_agent_titles(titles.clone()));
        assert_eq!(
            state.input_divider(120, false),
            "Agents · 9 running · 整理真实 NPC 与场景素材  /  右手移动左手视角  /  准备手机实机联动验证  /  +6"
        );
        titles[0] = "检查地图".to_owned();
        assert!(state.set_running_agent_titles(titles));
        assert!(state.input_divider(120, false).contains("检查地图"));
        assert!(state.set_running_agent_titles(Vec::new()));
        assert_eq!(state.input_divider(12, false), "─".repeat(12));
        assert!(!state.set_running_agent_titles(Vec::new()));
    }

    #[test]
    fn agent_divider_preserves_counts_on_narrow_cjk_rows() {
        let mut state = State::default();
        state.set_running_agent_titles(vec!["准备手机实机联动验证".to_owned(); 9]);
        assert_eq!(state.input_divider(1, false), "9");
        assert_eq!(state.input_divider(9, false), "9 running");
        assert_eq!(state.input_divider(31, false), "Agents · 9 running · 准…  /  +8");
        assert_eq!(
            state.input_divider(47, false),
            "Agents · 9 running · 准…  /  准…  /  准…  /  +6"
        );
        for width in 0..=100 {
            let row = state.input_divider(width, false);
            assert!(row.width() <= width, "{width}: {row}");
            assert!(!row.chars().any(char::is_control));
        }
    }

    #[test]
    fn agent_divider_keeps_titles_on_one_line_without_terminal_controls() {
        let mut state = State::default();
        state.set_running_agent_titles(vec!["整\x1b理\n场景\t素材\r\x07\u{009b}".to_owned()]);
        assert_eq!(state.input_divider(80, false), "Agents · 1 running · 整理 场景 素材");
    }

    fn pending_update(recommended: bool) -> State {
        State {
            update: StartupUpdate::Pending(crate::update::UpdateNotice {
                latest_version: "1.2.3".into(),
                recommended, notes: String::new() }),
            ..State::default()
        }
    }

    #[test]
    fn audit_ui_multiline_update_pages_preserve_text_and_option_rows() {
        let mut state = pending_update(true);
        if let StartupUpdate::Pending(notice) = &mut state.update {
            notice.notes = "alpha\rbravo\n\ncharlie\tdelta\x07".into();
        }
        assert!(state.show_update(false));
        let mut pages = String::new();
        for index in 0..100 {
            let StartupUpdate::Prompt { page, .. } = &mut state.update else { unreachable!() };
            *page = index;
            let (view, items) = update_view(&mut state, 14).unwrap();
            if !matches!(state.update, StartupUpdate::Prompt { page, .. } if page == index) { break; }
            assert!(!view.page.chars().any(char::is_control), "{:?}", view.page);
            assert!(view.page.width() <= 14);
            assert_eq!(items.len(), 3);
            pages.push_str(&view.page);
        }
        assert!(pages.split_whitespace().collect::<Vec<_>>().join(" ").contains("alpha bravo charlie delta"));
    }

    #[test]
    fn audit_ui_short_resize_settles_and_recovers() {
        let mut out = Screen::new(Vec::new(), true);
        let mut state = State::default();
        out.append("history\n").unwrap();
        state.insert("draft");
        for rows in 1..=4 {
            let cols = 60 + rows;
            out.writer.clear();
            draw_input_at(&mut out, &mut state, cols, rows).unwrap();
            assert!(!grid_changed(&out, cols, rows), "height {rows}");
            let frame = std::str::from_utf8(&out.writer).unwrap();
            assert!(frame.contains("\x1b[r") && !frame.contains("\x1b[1;1r"));
            out.writer.clear();
            draw_input_at(&mut out, &mut state, cols, rows).unwrap();
            assert!(!out.writer.windows(3).any(|w| w == b"\x1b[r"));
        }
        out.writer.clear();
        draw_input_at(&mut out, &mut state, 64, 24).unwrap();
        let frame = std::str::from_utf8(&out.writer).unwrap();
        assert!(frame.contains("\x1b[1;21r") && frame.contains("history") && frame.contains("draft"));
    }

    #[test]
    fn startup_update_waits_for_idle_without_changing_the_draft() {
        let mut state = pending_update(false);
        assert!(!state.show_update(true));
        state.insert("/up");
        assert!(!state.show_update(false));
        assert_eq!(state.draft, "/up");
        state.fill_draft(String::new());
        state.search = Some(Search::default());
        assert!(!state.show_update(false));
        state.search = None;
        state.scroll = Some(0);
        assert!(!state.show_update(false));
        state.scroll = None;
        state.picker = Some(Picker::view("test", String::new()));
        assert!(!state.show_update(false));
        state.picker = None;
        assert!(state.show_update(false));
        state.insert("1");
        assert!(state.draft.is_empty());
        assert!(
            !choice_view(&mut state, 100)
                .unwrap()
                .0
                .page
                .contains(crate::t!("包含重要修复"))
        );
    }

    #[test]
    fn startup_update_shortcuts_and_wrapping_confirm_once() {
        use KeyCode::*;
        for (keys, choice) in [
            (vec![Char('1')], 1),
            (vec![Char('2')], 2),
            (vec![Char('3')], 3),
            (vec![Esc], 2),
            (vec![Up, Enter], 3),
            (vec![Down, Enter], 2),
            (vec![Up, Down, Enter], 1),
        ] {
            let mut state = pending_update(true);
            assert!(state.show_update(false));
            let (last, arrows) = keys.split_last().unwrap();
            for &code in arrows {
                assert!(matches!(key(&mut state, code), Action::None));
            }
            match key(&mut state, *last) {
                Action::InstallUpdate => assert_eq!(choice, 1),
                Action::None => assert_eq!(choice, 2),
                Action::IgnoreUpdate(version) => {
                    assert_eq!(choice, 3);
                    assert_eq!(version, "1.2.3");
                }
                _ => panic!("unexpected update action"),
            }
            assert!(choice_view(&mut state, 100).is_none());
            assert!(!state.show_update(false));
        }
    }

    #[test]
    fn startup_update_renders_in_both_layouts_and_plain_output() {
        let mut state = pending_update(true);
        assert!(state.show_update(false));
        key(&mut state, KeyCode::Up);
        let (view, items) = choice_view(&mut state, 100).unwrap();
        for mode in 0..3 {
            let mut out = Screen::new(Vec::new(), mode != 2);
            match mode {
                0 => list_rows(&mut out, &view, &items, true, Theme::default(), 24, 100),
                1 => list_inline(&mut out, &view, &items, true, Theme::default(), 24, 100),
                _ => plain_input(&mut out, &mut state),
            }
            .unwrap();
            let text = String::from_utf8(out.writer).unwrap();
            for part in [
                "v1.2.3",
                env!("CARGO_PKG_VERSION"),
                crate::t!("包含重要修复"),
                "SHA-256",
                "1. ",
                "2. ",
                "3. ",
                "Esc",
            ] {
                assert!(text.contains(part), "{text:?}");
            }
            assert!(text.contains(if mode == 2 { "> 3." } else { "[3." }));
        }
    }

    #[test]
    fn startup_update_background_tasks_only_report_once() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let mut state = State::default();
        for available in [false, true] {
            state.update = StartupUpdate::Checking(rt.spawn(async move {
                available.then(|| crate::update::UpdateNotice {
                    latest_version: "1.2.3".into(),
                    recommended: true, notes: String::new() })
            }));
            assert!(state.update.poll(rt.handle()).is_none());
            assert!(!state.show_update(false));
            rt.block_on(tokio::task::yield_now());
            assert!(state.update.poll(rt.handle()).is_none());
            assert_eq!(state.show_update(false), available);
        }
        assert!(matches!(
            key(&mut state, KeyCode::Enter),
            Action::InstallUpdate
        ));
        state.update = StartupUpdate::Installing(rt.spawn(async { Ok("installed".into()) }));
        assert!(state.update.poll(rt.handle()).is_none());
        assert!(!state.show_update(false));
        assert!(!matches!(
            key(&mut state, KeyCode::Char('1')),
            Action::InstallUpdate
        ));
        rt.block_on(tokio::task::yield_now());
        assert_eq!(
            state.update.poll(rt.handle()).unwrap().unwrap(),
            "installed"
        );
        assert!(state.update.poll(rt.handle()).is_none());
    }

    #[test]
    fn startup_update_displays_install_success_and_failure() {
        let mut out = Screen::new(Vec::new(), false);
        update_result(&mut out, Ok("installed".into())).unwrap();
        update_result(&mut out, Err("checksum mismatch".into())).unwrap();
        let text = String::from_utf8(out.writer).unwrap();
        assert!(text.contains("· installed"));
        assert!(text.contains('✗') && text.contains("checksum mismatch"));
    }

    #[test]
    fn untrusted_output_and_bounded_drafts() {
        assert_eq!(safe("a\x1b[2J\r\x07\u{009b}\nb\t"), "a[2J\nb\t");
        let mut state = State::default();
        state.insert(&"中".repeat(30_000));
        assert!(state.draft.is_empty() && state.paste_overflow);
        assert!(matches!(key(&mut state, KeyCode::Enter), Action::None));
        let mut output = Screen::new(Vec::new(), true);
        output.width = 120;
        output.density = Density::Compact;
        user_line(&mut output, "test\x1b[2J").unwrap();
        assert!(output.writer.starts_with(b"\r\n\x1b[94m"));
        assert!(!output.writer.windows(4).any(|bytes| bytes == b"\x1b[2J"));

        let mut rich = Screen::new(Vec::new(), true);
        rich.width = 120;
        rich.density = Density::Rich;
        user_line(&mut rich, "test\x1b[2J").unwrap();
        let text = String::from_utf8(rich.writer).unwrap();
        assert!(text.contains("test[2J"));
        assert!(!text.contains("\x1b[2J"));
    }

    #[test]
    fn plain_status_repaints_between_lines_without_overwriting_fragments() {
        let mut out = Screen::new(Vec::new(), false);
        out.width = 25;
        let mut state = State {
            status: "思考中".into(),
            ..State::default()
        };
        let mut reply = Reply::default();
        plain_input(&mut out, &mut state).unwrap();
        out.restore().unwrap();
        reply
            .update(&mut out, Update::Thinking("先看".into()), &mut state.status)
            .unwrap();
        state.insert("草稿");
        plain_input(&mut out, &mut state).unwrap();
        out.restore().unwrap();
        reply
            .update(&mut out, Update::Thinking("文件".into()), &mut state.status)
            .unwrap();
        reply
            .update(
                &mut out,
                Update::Thought(std::time::Duration::from_millis(350).into()),
                &mut state.status,
            )
            .unwrap();
        let text = String::from_utf8(out.writer).unwrap();
        assert!(text.starts_with("\r思考中\r      \r"));
        assert!(text.contains("先看文件\r\n") && (text.contains("▾ 思考 · ") || text.contains("▾ 思考过程 · ")));
        assert!(!text.contains('\x1b'));
    }

    #[test]
    fn plain_input_erases_agent_divider_and_restores_status() {
        let mut out = Screen::new(Vec::new(), false);
        out.width = 25;
        let mut state = State {
            status: "思考中".into(),
            ..State::default()
        };
        state.set_running_agent_titles(vec!["检查地图".into()]);
        plain_input(&mut out, &mut state).unwrap();
        let divider = "Agents · 1 running · 检…";
        assert_eq!(out.plain_draft, divider.width());

        state.set_running_agent_titles(Vec::new());
        plain_input(&mut out, &mut state).unwrap();
        assert_eq!(
            String::from_utf8(out.writer).unwrap(),
            format!("\r{divider}\r{}\r\r思考中", " ".repeat(divider.width()))
        );
    }

    #[test]
    fn plain_running_draft_erases_old_cells() {
        let mut out = Screen::new(Vec::new(), false);
        out.width = 25;
        let mut state = State {
            status: "思考中".into(),
            ..State::default()
        };
        state.insert("中文");
        plain_input(&mut out, &mut state).unwrap();
        key(&mut state, KeyCode::Backspace);
        plain_input(&mut out, &mut state).unwrap();
        assert_eq!(
            String::from_utf8(out.writer).unwrap(),
            "\r› 中文\r      \r\r› 中"
        );
    }

    #[test]
    fn live_completion_keeps_resume_arguments() {
        let mut state = State {
            live: true,
            ..State::default()
        };
        state.insert("/resume saved-id");
        assert!(
            matches!(key(&mut state, KeyCode::Enter), Action::Preview(text) if text == "/resume saved-id")
        );
        state.insert("/com");
        assert!(matches!(key(&mut state, KeyCode::Enter), Action::None));
        assert_eq!(state.draft, "/compact");
        assert!(matches!(
            key(&mut state, KeyCode::Enter),
            Action::Run(Command::Compact)
        ));
    }

    #[test]
    fn completion_never_executes_until_exact_enter() {
        let mut s = State::default();
        s.insert("/");
        key(&mut s, KeyCode::Down);
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::None));
        assert_eq!(s.draft, "/exit");
        assert!(matches!(
            s.key(KeyEvent::new_with_kind(
                KeyCode::Enter,
                KeyModifiers::NONE,
                KeyEventKind::Repeat
            )),
            Action::None
        ));
        assert!(matches!(key(&mut s, KeyCode::Tab), Action::None));
        assert!(matches!(
            key(&mut s, KeyCode::Enter),
            Action::Run(Command::Exit)
        ));
        s.insert("/he");
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::None));
        assert_eq!(s.draft, "/help");
        assert!(matches!(
            key(&mut s, KeyCode::Enter),
            Action::Run(Command::Help)
        ));
    }

    #[test]
    fn exact_slash_name_outranks_longer_prefix_for_tab_and_enter() {
        let mut s = State::default();
        s.insert("/MODE");
        assert_eq!(s.entries()[s.selected].0, "/mode");
        key(&mut s, KeyCode::Tab);
        assert_eq!(s.draft, "/mode ");
        assert!(matches!(
            key(&mut s, KeyCode::Enter),
            Action::Run(Command::Local("/mode"))
        ));

        s.insert("/q");
        assert_eq!(s.entries()[s.selected].0, "/q");
        key(&mut s, KeyCode::Down);
        key(&mut s, KeyCode::Down);
        assert_eq!(s.entries()[s.selected].0, "/queue");
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::None));
        assert_eq!(s.draft, "/queue");
        assert!(matches!(
            key(&mut s, KeyCode::Enter),
            Action::Run(Command::Queue)
        ));
    }

    #[test]
    fn slash_picker_esc_hides_and_tab_or_typing_reopens_like_agy() {
        let mut s = State::default();
        s.insert("/co");
        assert_eq!(s.shown(), Some(Menu::Slash));
        assert_eq!(s.entries()[0].0, "/connect");

        // The first Esc hides the picker and keeps the draft; Tab brings it back untouched.
        key(&mut s, KeyCode::Down);
        key(&mut s, KeyCode::Esc);
        assert_eq!(s.draft, "/co");
        assert_eq!(s.shown(), None, "Esc hides the picker");
        assert!(
            s.entries().is_empty(),
            "nothing is drawn while it is hidden"
        );
        assert!(matches!(key(&mut s, KeyCode::Tab), Action::None));
        assert_eq!(
            s.shown(),
            Some(Menu::Slash),
            "Tab reopens the hidden picker"
        );
        assert_eq!(s.draft, "/co", "without completing");
        assert_eq!(s.selected, 0, "the reopened picker starts at the top");

        // Typing and editing reopen it as well.
        key(&mut s, KeyCode::Esc);
        assert_eq!(s.shown(), None);
        key(&mut s, KeyCode::Backspace);
        assert_eq!(s.draft, "/c");
        assert_eq!(
            s.shown(),
            Some(Menu::Slash),
            "editing brings the picker back"
        );
        key(&mut s, KeyCode::Esc);
        assert_eq!(s.shown(), None);
        key(&mut s, KeyCode::Char('o'));
        assert_eq!(s.draft, "/co");
        assert_eq!(
            s.shown(),
            Some(Menu::Slash),
            "typing brings the picker back"
        );

        // A hidden picker never completes: Enter sends the draft as typed, and the
        // second Esc clears it like before.
        key(&mut s, KeyCode::Esc);
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::Preview(t) if t == "/co"));
        s.insert("/co");
        key(&mut s, KeyCode::Esc);
        assert_eq!(s.draft, "/co");
        key(&mut s, KeyCode::Esc);
        assert!(s.draft.is_empty(), "the second Esc clears the draft");

        // Enter completes the highlighted entry first and runs only an exact name; the
        // completion hides the picker and Tab reopens it without touching the draft.
        s.insert("/co");
        key(&mut s, KeyCode::Down);
        let highlighted = s.entries()[s.selected].0.clone();
        assert_eq!(highlighted, "/copy");
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::None));
        assert_eq!(s.draft, highlighted);
        assert_eq!(s.shown(), None, "the completion hides the picker");
        assert!(matches!(key(&mut s, KeyCode::Tab), Action::None));
        assert_eq!(
            s.shown(),
            Some(Menu::Slash),
            "Tab reopens it after a completion too"
        );
        assert_eq!(s.draft, highlighted);
        assert!(matches!(
            key(&mut s, KeyCode::Enter),
            Action::Run(Command::Copy)
        ));
        assert!(s.draft.is_empty());
        assert_eq!(s.history.last(), Some(&highlighted));
    }

    #[test]
    fn history_browses_past_slash_commands_and_restores_the_draft() {
        let mut s = State::default();
        for command in ["/pwd", "/status"] {
            s.insert(command);
            key(&mut s, KeyCode::Enter);
        }
        s.insert("草稿");
        for (code, expected) in [
            (KeyCode::Up, "/status"),
            (KeyCode::Left, "/status"),
            (KeyCode::Up, "/pwd"),
            (KeyCode::Down, "/status"),
            (KeyCode::Down, "草稿"),
        ] {
            key(&mut s, code);
            assert_eq!(s.draft, expected);
        }
        key(&mut s, KeyCode::Up);
        key(&mut s, KeyCode::Esc);
        key(&mut s, KeyCode::Esc);
        key(&mut s, KeyCode::Down);
        assert!(s.draft.is_empty());
    }

    #[test]
    fn unicode_editing_paste_and_cancel() {
        let mut s = State::default();
        s.insert("中文\x1b\n\r\t\x03");
        assert_eq!(s.draft, "中文\n\n\t");
        key(&mut s, KeyCode::Backspace);
        key(&mut s, KeyCode::Backspace);
        key(&mut s, KeyCode::Backspace);
        assert_eq!(s.draft, "中文");
        key(&mut s, KeyCode::Backspace);
        assert_eq!(s.draft, "中");
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::Preview(t) if t == "中"));
        s.insert("/help");
        key(&mut s, KeyCode::Esc);
        assert_eq!(s.draft, "/help", "the first Esc only hides the picker");
        key(&mut s, KeyCode::Esc);
        assert!(s.draft.is_empty());
        assert!(matches!(
            s.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Action::None
        ));
        assert!(matches!(
            s.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Action::Run(Command::Exit)
        ));
    }

    #[test]
    fn cursor_editing_and_history_restore_unsent_draft() {
        let mut s = State::default();
        s.insert("中🙂文");
        key(&mut s, KeyCode::Left);
        key(&mut s, KeyCode::Backspace);
        s.insert("好\n");
        assert_eq!(s.draft, "中好\n文");
        key(&mut s, KeyCode::Home);
        key(&mut s, KeyCode::Delete);
        key(&mut s, KeyCode::End);
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::Preview(t) if t == "好\n文"));
        s.insert("未发送🙂");
        key(&mut s, KeyCode::Up);
        assert_eq!(s.draft, "好\n文");
        key(&mut s, KeyCode::Down);
        assert_eq!(s.draft, "未发送🙂");
        assert_eq!(s.cursor, s.draft.len());
    }

    #[test]
    fn connect_completion_does_not_execute_and_arguments_survive() {
        let mut s = State::default();
        s.insert("/conn");
        s.complete(0);
        assert_eq!(s.draft, "/connect ");
        assert_eq!(s.cursor, s.draft.len());
        s.insert("local");
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::Preview(t) if t == "/connect local"));
    }

    #[test]
    fn effort_and_thinking_complete_with_argument_space_and_keep_typed_levels() {
        let mut s = State::default();
        s.insert("/effo");
        s.complete(0);
        assert_eq!(s.draft, "/effort ");
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::Run(Command::Local("/effort"))));
        s.insert("/effort high");
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::Preview(t) if t == "/effort high"));
        s.insert("/thin");
        s.complete(0);
        assert_eq!(s.draft, "/thinking ");
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::Run(Command::Local("/thinking"))));
        s.insert("/thinking off");
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::Preview(t) if t == "/thinking off"));
        assert_eq!(s.parse("/effort high"), Some((Command::Local("/effort"), "high")));
        assert_eq!(s.parse("/variants low"), Some((Command::Local("/variants"), "low")));
        assert_eq!(s.parse("/thinking off"), Some((Command::Local("/thinking"), "off")));
        assert_eq!(s.parse("/effort"), Some((Command::Local("/effort"), "")));
        assert_eq!(s.parse("/thinking"), Some((Command::Local("/thinking"), "")));
    }

    #[test]
    fn required_argument_commands_complete_on_enter_instead_of_running_empty() {
        for (typed, full) in [
            ("/ren", "/rename"),
            ("/rename", "/rename"),
            ("/plan", "/plan"),
            ("/goal", "/goal"),
            ("/btw", "/btw"),
            ("/boost", "/boost"),
            ("/read", "/read"),
            ("/remember", "/remember"),
            ("/forget", "/forget"),
        ] {
            let mut s = State::default();
            s.insert(typed);
            assert!(s.shown().is_some(), "{typed}: menu must be open");
            assert!(matches!(key(&mut s, KeyCode::Enter), Action::None), "{typed}");
            assert_eq!(s.draft, format!("{full} "), "{typed}");
            assert_eq!(s.cursor, s.draft.len());
            assert_eq!(s.shown(), None, "{typed}: menu must close");
            assert!(s.history.is_empty(), "{typed}: nothing was submitted");
            s.insert("我的标题");
            let action = key(&mut s, KeyCode::Enter);
            let Action::Preview(text) = &action else {
                panic!("{typed} + argument: unexpected action")
            };
            assert_eq!(text.as_str(), format!("{full} 我的标题").as_str(), "{typed}");
            assert_eq!(
                s.parse(text),
                Some((s.parse(&format!("{full} x")).unwrap().0, "我的标题")),
                "{typed}"
            );
        }
        assert_eq!(
            State::default().parse("/rename\u{3000}我的标题"),
            Some((Command::Local("/rename"), "我的标题"))
        );
        for typed in ["/rename", "/rename "] {
            let mut s = State::default();
            s.insert(typed);
            assert!(matches!(key(&mut s, KeyCode::Enter), Action::None), "{typed:?}");
            assert_eq!(s.draft, "/rename ", "{typed:?}");
            assert_eq!(s.cursor, s.draft.len());
            s.insert("我的标题");
            assert!(matches!(key(&mut s, KeyCode::Enter), Action::Preview(t) if t == "/rename 我的标题"));
        }
    }

    #[test]
    fn optional_argument_commands_keep_enter_behavior() {
        assert!(!command_requires_arg(Command::Models));
        assert!(!command_requires_arg(Command::Resume));
        assert!(!command_requires_arg(Command::Local("/mode")));
        assert!(!command_requires_arg(Command::Help));
        assert!(!command_requires_arg(Command::Exit));
        let mut s = State::default();
        s.insert("/mode");
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::Run(Command::Local("/mode"))));
        assert_eq!(s.draft, "");
        s.insert("/help");
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::Run(Command::Help)));
        s.insert("/exit");
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::Run(Command::Exit)));
        s.insert("/models");
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::Run(Command::Models)));
        s.insert("/resume");
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::Run(Command::Resume)));
    }

    #[test]
    fn menu_keeps_core_order_and_registers_every_extra_after_quit() {
        let names: Vec<&str> = COMMANDS.iter().map(|(_, name, _)| *name).collect();
        assert_eq!(
            names[..DEFAULT_HELP_COUNT],
            [
                "/help",
                "/exit",
                "/clear",
                "/connect",
                "/list",
                "/new",
                "/resume",
                "/history",
                "/copy",
                "/copy-mode",
                "/compact",
                "/sessions",
                "/models",
                "/status",
                "/agents",
                "/timeline",
                "/continue",
                "/quit",
            ]
        );
        // The canonical extras in order; an alias row points at one of them and is
        // covered by the registered check below.
        let extras: Vec<&str> = COMMANDS[DEFAULT_HELP_COUNT..]
            .iter()
            .filter_map(|(command, name, _)| match command {
                Command::Local(extra) if *extra == *name => Some(*name),
                _ => None,
            })
            .collect();
        assert_eq!(
            extras,
            [
                "/rename",
                "/fork",
                "/undo",
                "/redo",
                "/export",
                "/effort",
                "/thinking",
                "/mode",
                "/tasks",
                "/cd",
                "/diff",
                "/context",
                "/read",
                "/memory",
                "/remember",
                "/forget",
                "/skills",
                "/voice",
                "/desktop",
                "/mcps",
                "/mcp",
                "/verbose",
                "/stats",
                "/usage",
                "/cost",
                "/settings",
                "/permissions",
                "/update",
                "/trust",
                "/doctor",
                "/pwd",
                "/pin",
                "/unpin",
                "/density",
                "/add-dir",
                "/hooks",
                "/open",
                "/project",
                "/projects",
                "/debug",
                "/variants",
                "/plugins",
                "/plugin",
                "/workflow",
                "/reload",
                "/language",
            ]
        );
        for (command, name, description) in COMMANDS {
            let registered = match command {
                // An alias carries the command it stands for, which the table registers.
                Command::Local(extra) => *extra == *name || names.contains(extra),
                _ => true,
            };
            assert!(registered, "{name} must carry its own slash name");
            assert!(
                name.starts_with('/') && !description.is_empty()
                    && (!name.contains(' ') || matches!(*name, "/mcp doctor" | "/permissions mode autosafe")
                        && State::default().parse(name).is_some_and(|(cmd, arg)| cmd == *command && !arg.is_empty())),
                "{name}"
            );
        }
        let mut unique = names.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), names.len(), "slash names must be unique");
        assert_eq!(
            State {
                snapshot: true,
                ..State::default()
            }
            .commands()
            .iter()
            .map(|(_, name, _)| *name)
            .collect::<Vec<_>>(),
            ["/help", "/exit", "/clear", "/connect", "/list"]
        );
        assert_eq!(parse("/q", COMMANDS), Some((Command::Exit, "")));
        assert_eq!(
            parse("/quit now", COMMANDS),
            Some((Command::Exit, "now")),
            "arguments are passed through; Exit ignores them"
        );
        assert_eq!(parse("/models", COMMANDS), Some((Command::Models, "")));
        assert_eq!(parse("/continue", COMMANDS), Some((Command::Continue, "")));
        assert_eq!(
            names[COMMANDS.len() - 26..],
            [
                "/density",
                "/themes",
                "/add-dir",
                "/hooks",
                "/hook",
                "/open",
                "/project",
                "/projects",
                "/debug",
                "/variants",
                "/plugins",
                "/plugin",
                "/workflow",
                "/worktrees",
                "/reload",
                "/init",
                "/handoff",
                "/boost",
                "/schedule",
                "/title",
                "/language",
                "/lang",
                "/model",
                "/theme",
                "/agent",
                "/q"
            ],
            "the engine lane's commands sit before the /q alias"
        );
        assert_eq!(parse("/title on", COMMANDS), Some((Command::Title, "on")));
        assert_eq!(
            parse("/hooks", COMMANDS),
            Some((Command::Local("/hooks"), ""))
        );
    }

    #[test]
    fn parse_splits_registered_names_from_arguments() {
        let state = State::default();
        assert_eq!(
            state.parse("  /help   关键词  "),
            Some((Command::Help, "关键词"))
        );
        assert_eq!(
            state.parse("/connect local"),
            Some((Command::Connect, "local"))
        );
        assert_eq!(
            state.parse("/connect default local"),
            Some((Command::Connect, "default local"))
        );
        assert_eq!(
            state.parse("/connect remove local"),
            Some((Command::Connect, "remove local"))
        );
        assert_eq!(state.parse("/models beta"), Some((Command::Models, "beta")));
        assert_eq!(
            state.parse("/models default beta"),
            Some((Command::Models, "default beta"))
        );
        assert_eq!(
            state.parse("/rename 我的标题"),
            Some((Command::Local("/rename"), "我的标题"))
        );
        assert_eq!(state.parse("/btw"), Some((Command::Btw, "")));
        assert_eq!(
            state.parse("/settings"),
            Some((Command::Local("/settings"), ""))
        );
        assert_eq!(state.parse("普通输入"), None);
        assert_eq!(state.parse("/unknown"), None);
        let snapshot = State {
            snapshot: true,
            ..State::default()
        };
        assert_eq!(snapshot.parse("/list x"), Some((Command::List, "x")));
        assert_eq!(
            snapshot.parse("/quit"),
            None,
            "snapshot offers five commands only"
        );
    }

    fn custom(name: &str, body: &str) -> CustomCommand {
        CustomCommand {
            name: name.to_owned(),
            description: body.to_owned(),
            path: format!(".lyon/commands/{name}.md"),
            body: body.to_owned(),
        }
    }

    fn skill(dir: &str, name: &str, global: bool) -> crate::context::Skill {
        crate::context::Skill {
            name: name.to_owned(),
            description: String::new(),
            location: if global {
                format!("/home/u/.config/lyon-rust/skills/{dir}/SKILL.md")
            } else {
                format!(".lyon/skills/{dir}/SKILL.md")
            },
            global,
            dir: dir.to_owned(),
        }
    }

    #[test]
    fn aliases_resolve_to_the_command_they_stand_for() {
        assert_eq!(
            parse("/skill", COMMANDS),
            Some((Command::Local("/skills"), ""))
        );
        assert_eq!(
            parse("/skill demo", COMMANDS),
            Some((Command::Local("/skills"), "demo"))
        );
        assert_eq!(
            parse("/agent off", COMMANDS),
            Some((Command::Local("/agents"), "off"))
        );
        assert_eq!(
            parse("/hook", COMMANDS),
            Some((Command::Local("/hooks"), ""))
        );
        assert_eq!(
            parse("/worktrees", COMMANDS),
            Some((Command::Worktrees, ""))
        );
        assert_eq!(
            parse("/reload", COMMANDS),
            Some((Command::Local("/reload"), ""))
        );
        let mut s = State::default();
        s.insert("/hook");
        assert!(s.entries()[0].1.starts_with("[需连接]"));
        s.live = true;
        assert_eq!(
            s.entries(),
            [
                ("/hook".to_owned(), "查看工具钩子（/hooks 别名）".to_owned()),
                (
                    "/hooks".to_owned(),
                    "查看工具钩子（pre_tool / post_tool）".to_owned()
                )
            ],
            "the exact alias ranks first, right beside what it stands for"
        );
        assert!(
            matches!(
                key(&mut s, KeyCode::Enter),
                Action::Run(Command::Local("/hooks"))
            ),
            "Enter on the alias runs the command it stands for"
        );
        let state = State::default();
        for query in ["/reload", "worktree"] {
            assert_eq!(
                help_lines(&state, query).len(),
                1,
                "/help lists the new commands: {query}"
            );
        }
        assert_eq!(help_lines(&state, "reload").len(), 2, "also finds /plugins reload");
        assert_eq!(
            help_lines(&state, "别名").len(),
            7,
            "every alias is listed: mcp, plugin, skill, hook, agent, lang, q"
        );
    }

    #[test]
    fn resolve_answers_builtins_first_then_custom_commands_then_skills() {
        let state = State {
            catalog: Catalog {
                custom: vec![
                    custom("notes", "请记录：$ARGUMENTS"),
                    custom("help", "not the builtin"),
                ],
                skills: vec![
                    skill("demo", "Demo Skill", false),
                    skill("demo", "Global demo", true),
                    skill("notes", "Shadowed by the command", false),
                ],
                ..Catalog::default()
            },
            ..State::default()
        };
        assert!(
            matches!(state.resolve("/help"), Resolved::Builtin(Command::Help, "")),
            "a builtin shadows a custom command of the same name"
        );
        assert!(matches!(state.resolve("/notes"), Resolved::Custom(c, "") if c.name == "notes"));
        assert!(
            matches!(state.resolve("/notes 今天"), Resolved::Custom(c, "今天") if c.path == ".lyon/commands/notes.md")
        );
        assert!(
            matches!(state.resolve("/demo"), Resolved::Skill(s, "") if s.dir == "demo" && !s.global),
            "the project skill shadows the global one of the same directory"
        );
        assert!(matches!(
            state.resolve("  /demo   请这样做  "),
            Resolved::Skill(s, "请这样做") if s.location == ".lyon/skills/demo/SKILL.md"
        ));
        assert!(matches!(
            state.resolve("/nosuch"),
            Resolved::Unknown("/nosuch")
        ));
        assert_eq!(
            state.parse("/notes"),
            None,
            "parse still answers built-ins only"
        );
        let snapshot = State {
            snapshot: true,
            catalog: state.catalog.clone(),
            ..State::default()
        };
        assert!(
            matches!(snapshot.resolve("/notes"), Resolved::Unknown("/notes")),
            "a snapshot offers five commands only"
        );
        assert_eq!(
            skill_prompt("Demo Skill", ".lyon/skills/demo/SKILL.md", ""),
            "/Demo Skill"
        );
        assert_eq!(
            skill_prompt("Demo Skill", ".lyon/skills/demo/SKILL.md", "请这样做"),
            "/Demo Skill 请这样做"
        );
    }

    #[test]
    fn unknown_names_get_the_nearest_few_instead_of_a_failure() {
        let state = State {
            catalog: Catalog {
                custom: vec![custom("notes", "x")],
                ..Catalog::default()
            },
            ..State::default()
        };
        assert_eq!(
            state.unknown("/hlep"),
            "未找到命令 /hlep，你是不是想输入：/help（输入 /help 查看全部）"
        );
        assert_eq!(
            state.unknown("/note"),
            "未找到命令 /note，你是不是想输入：/notes、/mode（输入 /help 查看全部）",
            "custom commands are suggested too, nearest first"
        );
        assert_eq!(
            state.unknown("/zzzzzzzzzz"),
            "未找到命令 /zzzzzzzzzz（输入 /help 查看全部）"
        );
        let snapshot = State {
            snapshot: true,
            catalog: Catalog {
                custom: vec![custom("notes", "x")],
                ..Catalog::default()
            },
            ..State::default()
        };
        assert_eq!(
            snapshot.unknown("/lis"),
            "未找到命令 /lis，你是不是想输入：/list（输入 /help 查看全部）"
        );
    }

    /// A project with a `.lyon/skills` directory, removed when the test ends.
    struct SkillProject(std::path::PathBuf);

    impl SkillProject {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "lyon-terminal-skill-slash-{tag}-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(path.join(".lyon/skills")).unwrap();
            Self(path)
        }

        /// Writes `.lyon/skills/<dir>/SKILL.md` whose `name` is `name`; the folder.
        fn install(&self, dir: &str, name: &str, description: &str, body: &str) -> std::path::PathBuf {
            let folder = self.0.join(".lyon/skills").join(dir);
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(
                folder.join("SKILL.md"),
                format!("---\nname: {name}\ndescription: {description}\n---\n{body}\n"),
            )
            .unwrap();
            folder
        }

        /// Writes `.lyon/commands/<name>.md`, a custom command taking `$ARGUMENTS`.
        fn command(&self, name: &str, description: &str, body: &str) {
            let folder = self.0.join(".lyon/commands");
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(
                folder.join(format!("{name}.md")),
                format!("---\ndescription: {description}\n---\n{body}\n"),
            )
            .unwrap();
        }
    }

    impl Drop for SkillProject {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A live state over `project` with the catalog read now, through `project`'s tools.
    fn skill_state(project: &SkillProject) -> Result<State> {
        let tools = crate::tools::Tools::new(&project.0, false, false)?;
        Ok(State {
            live: true,
            tools: Some(tools.clone()),
            catalog: Catalog::load(&project.0, Some(&tools)),
            ..State::default()
        })
    }

    fn skill_index(state: &State, dir: &str) -> usize {
        state.catalog.skills.iter().position(|skill| skill.dir == dir).unwrap_or_else(|| panic!("{dir} is in the catalog"))
    }

    #[test]
    fn skill_slash_25_skill_installed_mid_session_answers_by_name_without_reload() -> Result<()> {
        let project = SkillProject::new("live");
        let tools = crate::tools::Tools::new(&project.0, false, false)?;
        let mut state = State {
            live: true,
            tools: Some(tools.clone()),
            catalog: Catalog::load(&project.0, Some(&tools)),
            ..State::default()
        };
        // The session opened before the skill existed: neither spelling is known.
        for text in ["/ss25-office-assistant", "/办公小助理 整理周报"] {
            assert!(matches!(state.resolve(text), Resolved::Unknown(_)), "{text}");
        }
        // Installed while the session runs: an English directory, a Chinese name. What
        // the loader refuses stays out: a linked folder, a linked SKILL.md, a hidden one.
        project.install(
            "ss25-office-assistant",
            "办公小助理",
            "整理周报",
            "1. 收集本周完成事项\n2. 输出周报",
        );
        #[cfg(unix)]
        {
            let real = project.0.join("elsewhere");
            std::fs::create_dir_all(&real).unwrap();
            std::fs::write(real.join("SKILL.md"), "---\nname: ss25-link-dir\n---\nlinked\n").unwrap();
            std::os::unix::fs::symlink(&real, project.0.join(".lyon/skills/ss25-link-dir")).unwrap();
            std::fs::write(project.0.join("target.md"), "---\nname: ss25-link-file\n---\nlinked\n").unwrap();
            let linked = project.install("ss25-link-file", "ss25-link-file", "d", "linked");
            std::fs::remove_file(linked.join("SKILL.md")).unwrap();
            std::os::unix::fs::symlink(project.0.join("target.md"), linked.join("SKILL.md")).unwrap();
        }
        project.install(".ss25-hidden", "ss25-hidden", "d", "hidden");

        // Keystrokes never reread the disk: typing the line and submitting it from the
        // draft leave the catalog as it was.
        let before = state.catalog.clone();
        state.insert("/办公小助理 整理周报");
        assert!(matches!(
            key(&mut state, KeyCode::Enter),
            Action::Preview(text) if text == "/办公小助理 整理周报"
        ));
        assert_eq!(state.catalog, before, "typing does not reread the project");

        // The submitted line rereads once, through the loader: both spellings reach the
        // skill and the task text after the name is kept.
        state.reread_if_unknown("/办公小助理 整理周报", &project.0, Some(&tools));
        for (text, argument) in [
            ("/办公小助理 整理周报", "整理周报"),
            ("/ss25-office-assistant 整理周报", "整理周报"),
            ("  /办公小助理   整理 周报  ", "整理 周报"),
            ("/办公小助理 ", ""),
        ] {
            assert!(
                matches!(state.resolve(text), Resolved::Skill(skill, found) if skill.dir == "ss25-office-assistant"
                    && skill.name == "办公小助理"
                    && !skill.global
                    && found == argument),
                "{text}"
            );
        }
        let dirs: Vec<&str> = state.catalog.skills.iter().map(|skill| skill.dir.as_str()).collect();
        for refused in ["ss25-link-dir", "ss25-link-file", ".ss25-hidden"] {
            assert!(!dirs.contains(&refused), "the reread keeps the loader's rules: {dirs:?}");
        }

        // A line something already answers does not reread: the skill is gone from disk
        // yet still known; one nothing answers does.
        std::fs::remove_dir_all(project.0.join(".lyon/skills/ss25-office-assistant")).unwrap();
        for text in ["/help", "/办公小助理 整理周报"] {
            state.reread_if_unknown(text, &project.0, Some(&tools));
        }
        assert!(matches!(state.resolve("/办公小助理"), Resolved::Skill(..)));
        state.reread_if_unknown("/ss25-nothing", &project.0, Some(&tools));
        assert!(matches!(state.resolve("/办公小助理"), Resolved::Unknown("/办公小助理")));
        Ok(())
    }

    #[test]
    fn skill_slash_25_skill_name_is_an_alias_below_commands_and_the_directory() {
        let state = State {
            catalog: Catalog {
                custom: vec![custom("notes", "x")],
                skills: vec![
                    skill("ss25-office-assistant", "办公小助理", false),
                    skill("weekly-report", "周报助手", true),
                    skill("help", "help-alias", false),
                    skill("skill", "alias-killer", false),
                    skill("anything", "notes", false),
                    skill("report", "日报", false),
                    skill("daily", "report", true),
                ],
                ..Catalog::default()
            },
            ..State::default()
        };
        // The built-in table with its aliases, then the custom commands, keep precedence.
        assert!(matches!(state.resolve("/help"), Resolved::Builtin(Command::Help, "")));
        assert!(matches!(state.resolve("/skill"), Resolved::Builtin(Command::Local("/skills"), "")));
        assert!(matches!(state.resolve("/notes"), Resolved::Custom(c, "") if c.name == "notes"));
        // The frontmatter name addresses the skill like its directory does.
        for name in ["/办公小助理", "/ss25-office-assistant"] {
            assert!(
                matches!(state.resolve(name), Resolved::Skill(s, "") if s.dir == "ss25-office-assistant" && s.name == "办公小助理"),
                "{name}"
            );
        }
        assert!(
            matches!(state.resolve("/周报助手"), Resolved::Skill(s, "") if s.dir == "weekly-report" && s.global),
            "a global skill by name"
        );
        // A directory outranks another skill's name, so `/report` keeps its meaning.
        assert!(matches!(state.resolve("/report"), Resolved::Skill(s, "") if s.dir == "report"));
        assert!(matches!(state.resolve("/日报"), Resolved::Skill(s, "") if s.dir == "report"));
        assert!(matches!(state.resolve("/daily"), Resolved::Skill(s, "") if s.dir == "daily" && s.name == "report"));
        // The match is exact, as `load_skill` is.
        assert!(matches!(state.resolve("/办公小助理x"), Resolved::Unknown("/办公小助理x")));
        assert_eq!(
            state.unknown("/办公小助理x"),
            "未找到命令 /办公小助理x（输入 /help 查看全部）"
        );
        // A snapshot offers its five commands only, by either spelling, and never rereads.
        let project = SkillProject::new("snapshot");
        project.install("ss25-office-assistant", "办公小助理", "d", "body");
        let mut snapshot = State {
            snapshot: true,
            catalog: state.catalog.clone(),
            ..State::default()
        };
        for text in ["/办公小助理", "/ss25-office-assistant", "/notes"] {
            assert!(
                matches!(snapshot.resolve(text), Resolved::Unknown(name) if name == text),
                "{text}"
            );
        }
        snapshot.reread_if_unknown("/办公小助理", &project.0, None);
        assert_eq!(snapshot.catalog, state.catalog, "a snapshot stays read-only");
    }

    #[test]
    fn skill_slash_25_picker_fill_and_typed_name_reach_the_same_turn() -> Result<()> {
        let project = SkillProject::new("picker");
        project.install(
            "ss25-office-assistant",
            "办公小助理",
            "整理周报",
            "1. 收集本周完成事项\n2. 输出周报",
        );
        let tools = crate::tools::Tools::new(&project.0, false, false)?;
        let skills = crate::context::skill_list(&tools);
        let office = skills
            .iter()
            .find(|skill| skill.dir == "ss25-office-assistant")
            .cloned()
            .expect("the project skill is listed");
        let fresh = || State {
            live: true,
            tools: Some(tools.clone()),
            catalog: Catalog::load(&project.0, Some(&tools)),
            ..State::default()
        };
        // `/skills` lists the name; Enter fills the draft with it.
        let mut picked = fresh();
        picked.picker = Some(Picker::skills(skills, String::new()));
        picked.selected = picked
            .picker
            .as_ref()
            .unwrap()
            .entries()
            .iter()
            .position(|(label, _)| label == "办公小助理")
            .unwrap();
        assert!(matches!(key(&mut picked, KeyCode::Enter), Action::None));
        assert!(picked.picker.is_none());
        assert_eq!(picked.draft, "/办公小助理 ");
        picked.insert("整理周报");
        assert_eq!(picked.draft, "/办公小助理 整理周报");
        // The same line typed from scratch, submitted from the draft.
        let mut typed = fresh();
        typed.insert("/办公小助理 整理周报");
        let Action::Preview(text) = key(&mut typed, KeyCode::Enter) else {
            panic!("Enter submits the draft as typed")
        };
        // What the preview fills for the directory spelling: the name, then the task text.
        let prompt = skill_prompt(&office.name, &office.location, "整理周报");

        let (_rt, chat) =
            crate::commands::fixture_chat(&project.0, &project.0.join("sessions.db"), "http://127.0.0.1:1")?;
        let turn = |state: &State, text: &str| match state.resolve(text) {
            Resolved::Skill(skill, argument) => expand_skill_turn(&chat, skill, argument),
            _ => panic!("{text:?} did not reach the skill"),
        };
        let from_picker = turn(&picked, &picked.draft);
        assert_eq!(
            from_picker,
            "[Skill: 办公小助理]\n---\nname: 办公小助理\ndescription: 整理周报\n---\n\
             1. 收集本周完成事项\n2. 输出周报\n\n整理周报",
            "the skill's file, then the task text as typed"
        );
        assert_eq!(turn(&typed, &text), from_picker, "typed directly");
        assert_eq!(prompt, "/办公小助理 整理周报");
        assert_eq!(turn(&typed, &prompt), from_picker, "through the preview's fill");
        assert_eq!(turn(&typed, "/ss25-office-assistant 整理周报"), from_picker, "by directory");
        Ok(())
    }

    #[test]
    fn skill_slash_25_skills_picker_avoids_custom_and_crossed_name_conflicts() -> Result<()> {
        let project = SkillProject::new("slash-conflicts");
        project.command("notes", "自定义笔记", "CUSTOM-BODY $ARGUMENTS");
        project.command("blocked", "重名命令", "BLOCKED-CUSTOM $ARGUMENTS");
        project.install("ss25-memo", "notes", "备忘录", "SKILL-MEMO-BODY");
        project.install("report", "日报", "日报技能", "SKILL-DAILY-BODY");
        project.install("daily", "report", "日报别名", "SKILL-DAILY-ALIAS-BODY");
        project.install("notes", "办公小助理", "目录冲突", "SKILL-NOTES-DIR-BODY");
        project.install("blocked", "blocked", "完全重名", "SKILL-BLOCKED-BODY");
        let tools = crate::tools::Tools::new(&project.0, false, false)?;
        let mut state = State {
            live: true,
            tools: Some(tools.clone()),
            catalog: Catalog::load(&project.0, Some(&tools)),
            ..State::default()
        };
        let (_rt, chat) =
            crate::commands::fixture_chat(&project.0, &project.0.join("sessions.db"), "http://127.0.0.1:1")?;
        let pick = |state: &mut State, label: &str, extra: &str| -> Result<String> {
            state.picker = Some(Picker::skills(state.catalog.skills.clone(), String::new()));
            state.selected = state
                .picker
                .as_ref()
                .unwrap()
                .entries()
                .iter()
                .position(|(entry, _)| entry == label)
                .unwrap_or_else(|| panic!("{label} is listed in /skills"));
            assert!(matches!(key(state, KeyCode::Enter), Action::None));
            assert!(state.picker.is_none());
            assert!(state.draft.starts_with('/') && state.draft.ends_with(' '), "picked draft: {:?}", state.draft);
            state.insert(extra);
            let draft = state.draft.clone();
            let Action::Preview(text) = key(state, KeyCode::Enter) else {
                panic!("{draft:?} submits on Enter")
            };
            assert_eq!(text, draft, "the selected line is submitted as edited");
            let Resolved::Skill(skill, argument) = state.resolve(&text) else {
                panic!("{text:?} reaches a skill instead of a custom command")
            };
            assert_eq!(argument, extra.trim(), "{text:?} keeps the task arguments");
            Ok(expand_skill_turn(&chat, skill, argument))
        };

        // A skill named like a custom command is selected through its directory alias.
        let body = pick(&mut state, "notes", "整理 周报")?;
        assert!(body.contains("SKILL-MEMO-BODY") && body.ends_with("整理 周报"), "{body}");
        assert!(!body.contains("CUSTOM-BODY"), "{body}");

        // Crossed directory/display names must resolve to the selected skill's own file.
        let body = pick(&mut state, "report", "别名任务")?;
        assert!(body.contains("SKILL-DAILY-ALIAS-BODY") && body.ends_with("别名任务"), "{body}");
        assert!(!body.contains("SKILL-DAILY-BODY"), "{body}");
        let body = pick(&mut state, "日报", "日报任务")?;
        assert!(body.contains("SKILL-DAILY-BODY") && body.ends_with("日报任务"), "{body}");
        assert!(!body.contains("SKILL-DAILY-ALIAS-BODY"), "{body}");
        let body = pick(&mut state, "办公小助理", "目录任务")?;
        assert!(body.contains("SKILL-NOTES-DIR-BODY") && body.ends_with("目录任务"), "{body}");

        // A skill whose name and directory both collide with a custom command still runs
        // its own content through the exact reference fallback.
        let body = pick(&mut state, "blocked", "精确任务")?;
        assert!(body.contains("SKILL-BLOCKED-BODY") && body.ends_with("精确任务"), "{body}");
        assert!(!body.contains("BLOCKED-CUSTOM"), "{body}");

        // Direct typing keeps the documented precedence: built-ins, then custom commands.
        assert!(matches!(state.resolve("/notes"), Resolved::Custom(c, "") if c.name == "notes"));
        assert!(matches!(state.resolve("/blocked x"), Resolved::Custom(c, "x") if c.name == "blocked"));
        assert!(matches!(state.resolve("/report"), Resolved::Skill(s, "") if s.dir == "report"));
        assert!(matches!(state.resolve("/daily"), Resolved::Skill(s, "") if s.dir == "daily"));
        Ok(())
    }

    #[test]
    fn skill44_slash_menu_lists_a_skill_installed_mid_session_and_never_takes_over_a_command() -> Result<()> {
        let project = SkillProject::new("slash-menu");
        project.command("notes", "笔记", "记录：$ARGUMENTS");
        let mut state = skill_state(&project)?;
        let tools = state.tools.clone();
        // Installed after the session read its catalog: a Chinese name in an English
        // directory, one without a name, and three whose names would take over a command
        // or another skill's directory.
        project.install("ss25-office-assistant", "办公小助理", "整理周报", "1. 收集\n2. 输出");
        project.install("ss25-plain", "", "没有名字的技能", "plain");
        project.install("ss25-rescue", "help", "d", "body");
        project.install("ss25-memo", "notes", "d", "body");
        project.install("report", "日报", "d", "body");
        project.install("daily", "report", "d", "body");

        // The menu does not know them yet.
        state.fill_draft("/".to_owned());
        let names: Vec<String> = state.entries().into_iter().map(|(name, _)| name).collect();
        assert!(names.iter().any(|name| name == "/notes"), "the custom command read at start-up");
        for missing in ["/办公小助理", "/日报", "/ss25-plain"] {
            assert!(!names.iter().any(|name| name == missing), "{missing} is not known before the menu opens");
        }

        // Typing `/` is what opens the menu: the loop rereads the catalog once for that,
        // and the menu lists built-ins, then the custom command, then the skills.
        state.fill_draft(String::new());
        assert!(matches!(key(&mut state, KeyCode::Char('/')), Action::None));
        state.reread_on_slash_open(false, &project.0, tools.as_ref());
        let rows = state.entries();
        let at = |label: &str| {
            rows.iter().position(|(name, _)| name == label).unwrap_or_else(|| panic!("{label} is listed: {rows:?}"))
        };
        let notes = at("/notes");
        let last_builtin =
            rows.iter().rposition(|(name, _)| state.commands().iter().any(|(_, builtin, _)| builtin == name)).unwrap();
        assert!(last_builtin < notes, "the built-ins come first");
        for (label, description) in [
            ("/办公小助理", "整理周报"),
            ("/ss25-plain", "没有名字的技能"),
            ("/ss25-rescue", "d"),
            ("/ss25-memo", "d"),
            ("/日报", "d"),
            ("/daily", "d"),
        ] {
            assert!(notes < at(label), "{label} comes after the custom command");
            assert_eq!(rows[at(label)].1, description);
        }
        assert_eq!(rows.iter().filter(|(name, _)| name == "/help").count(), 1, "`/help` stays the built-in's");
        assert_eq!(rows.iter().filter(|(name, _)| name == "/notes").count(), 1, "`/notes` stays the custom command's");

        // The search finds a skill by its name and by its directory alike.
        for (query, dir, label) in [
            ("/办公", "ss25-office-assistant", "/办公小助理"),
            ("/ss25-of", "ss25-office-assistant", "/办公小助理"),
            ("/日报", "report", "/日报"),
            ("/report", "report", "/日报"),
            ("/daily", "daily", "/daily"),
            ("/ss25-plain", "ss25-plain", "/ss25-plain"),
        ] {
            state.fill_draft(query.to_owned());
            assert_eq!(state.candidates().first(), Some(&Entry::Skill(skill_index(&state, dir))), "{query}");
            assert_eq!(state.entries()[0].0, label, "{query}");
        }
        // A skill named like a command, or like another skill's directory, is not listed
        // under that word: the query is answered by what owns the word and the skill
        // stays reachable only through its directory.
        for (query, hidden, shown) in [
            ("/help", "ss25-rescue", "/help"),
            ("/notes", "ss25-memo", "/notes"),
            ("/report", "daily", "/日报"),
        ] {
            state.fill_draft(query.to_owned());
            let found = state.candidates();
            assert!(!found.contains(&Entry::Skill(skill_index(&state, hidden))), "{query}: {found:?}");
            assert_eq!(state.entries()[0].0, shown, "{query}");
        }
        state.fill_draft("/report".to_owned());
        assert_eq!(state.candidates().first(), Some(&Entry::Skill(skill_index(&state, "report"))));

        // A keystroke after the opening does not reread: the skill is gone from disk and
        // the menu keeps it; opening the menu again is what drops it.
        std::fs::remove_dir_all(project.0.join(".lyon/skills/ss25-office-assistant")).unwrap();
        let before = state.catalog.clone();
        let was_slash = state.draft.starts_with('/');
        assert!(matches!(key(&mut state, KeyCode::Char('x')), Action::None));
        state.reread_on_slash_open(was_slash, &project.0, tools.as_ref());
        assert_eq!(state.catalog, before, "a keystroke after the opening reads nothing");
        state.fill_draft("/办公".to_owned());
        assert_eq!(state.entries()[0].0, "/办公小助理");
        state.fill_draft(String::new());
        key(&mut state, KeyCode::Char('/'));
        state.reread_on_slash_open(false, &project.0, tools.as_ref());
        assert_ne!(state.catalog, before, "opening the menu rereads once");
        state.fill_draft("/办公".to_owned());
        assert!(!state.candidates().iter().any(|entry| matches!(entry, Entry::Skill(_))));

        // A snapshot offers its five built-ins only and rereads nothing.
        let mut snapshot = State { snapshot: true, catalog: before.clone(), ..State::default() };
        snapshot.fill_draft("/".to_owned());
        let names: Vec<String> = snapshot.entries().into_iter().map(|(name, _)| name).collect();
        assert!(
            names.iter().all(|name| snapshot.commands().iter().any(|(_, builtin, _)| builtin == name)),
            "a snapshot lists built-ins only: {names:?}"
        );
        snapshot.fill_draft("/办公".to_owned());
        assert!(!snapshot.candidates().iter().any(|entry| matches!(entry, Entry::Skill(_))));
        let read_only = snapshot.catalog.clone();
        snapshot.reread_on_slash_open(false, &project.0, None);
        assert_eq!(snapshot.catalog, read_only, "a snapshot stays read-only");
        Ok(())
    }

    #[test]
    fn skill44_chinese_directory_named_like_its_display_name_works_on_all_paths() -> Result<()> {
        let project = SkillProject::new("slash-chinese-dir");
        let mut state = skill_state(&project)?;
        let tools = state.tools.clone();
        project.install("周报小助理", "周报小助理", "整理周报", "1. 收集\n2. 输出");
        // Bare `/` rereads when it opens the menu and lists the skill once.
        state.fill_draft(String::new());
        key(&mut state, KeyCode::Char('/'));
        state.reread_on_slash_open(false, &project.0, tools.as_ref());
        assert_eq!(
            state.entries().iter().filter(|(name, _)| name == "/周报小助理").count(),
            1,
            "a Chinese directory equal to the display name is listed once"
        );
        // `/办公` style prefix + Tab completes to the display name with a space for a task.
        state.fill_draft("/周报".to_owned());
        assert_eq!(state.entries()[0].0, "/周报小助理");
        assert!(matches!(key(&mut state, KeyCode::Tab), Action::None));
        assert_eq!(state.draft, "/周报小助理 ");
        // Direct input and directory spelling reach the same skill and keep the task text.
        let Resolved::Skill(by_name, argument) = state.resolve("/周报小助理 整理周报") else {
            panic!("the Chinese name reaches the skill")
        };
        assert_eq!((by_name.dir.as_str(), argument), ("周报小助理", "整理周报"));
        assert!(matches!(state.resolve("/周报小助理"), Resolved::Skill(skill, "") if skill.dir == "周报小助理"));
        // `/skills` lists the same skill; its fill is the same line direct input uses.
        let list = crate::context::skill_list(tools.as_ref().unwrap());
        let picker = Picker::skills(list, String::new());
        assert!(picker.items.iter().any(|choice| choice.label == "周报小助理"));
        // A snapshot still offers only built-ins for the Chinese directory.
        let mut snapshot = State { snapshot: true, catalog: state.catalog.clone(), ..State::default() };
        snapshot.fill_draft("/".to_owned());
        assert!(snapshot.entries().iter().all(|(name, _)| snapshot.commands().iter().any(|(_, b, _)| b == name)));
        assert!(matches!(snapshot.resolve("/周报小助理"), Resolved::Unknown("/周报小助理")));
        Ok(())
    }

    #[test]
    fn skill44_tab_completes_the_chinese_name_and_enter_dispatches_the_skill() -> Result<()> {
        let project = SkillProject::new("slash-tab");
        project.install("ss25-office-assistant", "办公小助理", "整理周报", "1. 收集\n2. 输出");
        project.install("ss25-plain", "", "d", "plain");
        let mut state = skill_state(&project)?;
        // Tab on the Chinese prefix completes the name, with room for the task.
        state.fill_draft("/办公".to_owned());
        assert_eq!(state.candidates().first(), Some(&Entry::Skill(skill_index(&state, "ss25-office-assistant"))));
        assert!(matches!(key(&mut state, KeyCode::Tab), Action::None));
        assert_eq!(state.draft, "/办公小助理 ");
        assert_eq!(state.cursor, state.draft.len());
        // Tab on the directory spelling completes the row's word, the name the picker
        // shows; a skill without a name of its own completes to its directory.
        for (typed, completed) in [("/ss25-of", "/办公小助理 "), ("/ss25-pl", "/ss25-plain ")] {
            state.fill_draft(String::new());
            state.insert(typed);
            assert!(matches!(key(&mut state, KeyCode::Tab), Action::None), "{typed}");
            assert_eq!(state.draft, completed);
        }
        // Enter on the name typed in full dispatches the line as typed, in either spelling,
        // with a task or without: nothing of the menu is substituted for it.
        for text in ["/办公小助理", "/ss25-office-assistant", "/办公小助理 整理周报"] {
            state.fill_draft(text.to_owned());
            let Action::Preview(submitted) = key(&mut state, KeyCode::Enter) else {
                panic!("{text}: Enter dispatches the line")
            };
            assert_eq!(submitted, text);
            assert!(state.draft.is_empty(), "{text}");
        }
        // Enter on the menu's row while the name is still partial completes it, the way a
        // custom command's row does.
        state.fill_draft(String::new());
        state.insert("/办公");
        assert!(matches!(key(&mut state, KeyCode::Enter), Action::None));
        assert_eq!(state.draft, "/办公小助理 ");
        // No-argument Enter: the first Enter prepares the line, the second sends the skill
        // with an empty task instead of leaving an unknown or bare command.
        state.fill_draft("/办公小助理".to_owned());
        let Action::Preview(first) = key(&mut state, KeyCode::Enter) else {
            panic!("first Enter prepares the no-argument line")
        };
        assert_eq!(first, "/办公小助理");
        let Resolved::Skill(_, "") = state.resolve(&first) else {
            panic!("{first:?} reaches the skill without an argument")
        };
        let (name, _) = split(&first);
        state.fill_draft(format!("{name} "));
        let Action::Preview(second) = key(&mut state, KeyCode::Enter) else {
            panic!("second Enter sends the prepared no-argument line")
        };
        assert_eq!(second, "/办公小助理 ");
        let Resolved::Skill(skill, argument) = state.resolve(&second) else {
            panic!("{second:?} reaches the skill on the second Enter")
        };
        assert_eq!((skill.dir.as_str(), argument), ("ss25-office-assistant", ""));
        let (_rt, chat) =
            crate::commands::fixture_chat(&project.0, &project.0.join("sessions.db"), "http://127.0.0.1:1")?;
        let body = expand_skill_turn(&chat, skill, argument);
        assert!(
            body.starts_with("[Skill: 办公小助理]\n") && body.ends_with("请直接按此技能规范协助处理当前工作区任务。"),
            "no-argument Enter sends the skill file: {body}"
        );
        Ok(())
    }

    #[test]
    fn skill44_pasted_slash_line_opens_the_menu_on_a_skill_installed_mid_session() -> Result<()> {
        let project = SkillProject::new("slash-paste");
        let mut partial = skill_state(&project)?;
        let mut whole = skill_state(&project)?;
        let tools = partial.tools.clone();
        project.install("ss25-office-assistant", "办公小助理", "整理周报", "1. 收集\n2. 输出");
        // `Event::Paste` inserts the text; the loop rereads when that turns the draft into
        // a `/` line, so a pasted prefix offers the skill and Tab completes it.
        let was_slash = partial.draft.starts_with('/');
        partial.insert("/办公");
        partial.reread_on_slash_open(was_slash, &project.0, tools.as_ref());
        assert_eq!(partial.entries()[0].0, "/办公小助理");
        assert!(matches!(key(&mut partial, KeyCode::Tab), Action::None));
        assert_eq!(partial.draft, "/办公小助理 ");
        // A whole line pasted is known before it is submitted: submitting it rereads
        // nothing, even once the file is gone from disk.
        let was_slash = whole.draft.starts_with('/');
        whole.insert("/办公小助理 整理周报");
        whole.reread_on_slash_open(was_slash, &project.0, tools.as_ref());
        std::fs::remove_dir_all(project.0.join(".lyon/skills/ss25-office-assistant")).unwrap();
        let before = whole.catalog.clone();
        whole.reread_if_unknown("/办公小助理 整理周报", &project.0, tools.as_ref());
        assert_eq!(whole.catalog, before, "a known line is not reread on submission");
        assert!(matches!(whole.resolve("/办公小助理 整理周报"), Resolved::Skill(skill, "整理周报")
            if skill.dir == "ss25-office-assistant"));
        // A paste that does not make the draft a `/` line rereads nothing.
        whole.fill_draft("见 /办公".to_owned());
        whole.reread_on_slash_open(false, &project.0, tools.as_ref());
        assert_eq!(whole.catalog, before);
        Ok(())
    }

    #[test]
    fn skill44_skills_picker_lists_a_skill_installed_mid_session_and_its_fill_answers() -> Result<()> {
        let project = SkillProject::new("skills-picker");
        let mut state = skill_state(&project)?;
        let tools = state.tools.clone();
        project.install(
            "ss25-office-assistant",
            "办公小助理",
            "整理周报",
            "1. 收集本周完成事项\n2. 输出周报",
        );
        // `/skills` is a built-in; it rereads the catalog its picker lists from.
        state.fill_draft("/skills".to_owned());
        assert!(matches!(key(&mut state, KeyCode::Enter), Action::Run(Command::Local("/skills"))));
        let mut out = Screen::new(Vec::new(), true);
        handle_skills_local(&mut out, &mut state, &project.0, tools.as_ref(), String::new(), true)?;
        assert!(
            state.catalog.skills.iter().any(|skill| skill.dir == "ss25-office-assistant"),
            "/skills rereads the catalog"
        );
        let row = state
            .picker
            .as_ref()
            .unwrap()
            .entries()
            .iter()
            .position(|(label, _)| label == "办公小助理")
            .expect("listed by name");
        state.selected = row;
        assert!(matches!(key(&mut state, KeyCode::Enter), Action::None));
        assert!(state.picker.is_none());
        assert_eq!(state.draft, "/办公小助理 ");
        // The loop rereads for the fill too; Enter submits it without a direct line ever
        // naming the skill, and the turn is the skill's file with no task.
        state.reread_on_slash_open(false, &project.0, tools.as_ref());
        let Action::Preview(text) = key(&mut state, KeyCode::Enter) else {
            panic!("Enter submits the filled line")
        };
        state.reread_if_unknown(&text, &project.0, tools.as_ref());
        let Resolved::Skill(skill, argument) = state.resolve(&text) else {
            panic!("{text:?} reaches the skill")
        };
        assert_eq!((skill.dir.as_str(), argument), ("ss25-office-assistant", ""));
        let (_rt, chat) =
            crate::commands::fixture_chat(&project.0, &project.0.join("sessions.db"), "http://127.0.0.1:1")?;
        let body = expand_skill_turn(&chat, skill, argument);
        assert!(
            body.starts_with("[Skill: 办公小助理]\n") && body.ends_with("请直接按此技能规范协助处理当前工作区任务。"),
            "{body}"
        );
        // A snapshot's `/skills` lists without touching its catalog.
        let mut snapshot = State { snapshot: true, catalog: state.catalog.clone(), ..State::default() };
        let read_only = snapshot.catalog.clone();
        let mut out = Screen::new(Vec::new(), false);
        handle_skills_local(&mut out, &mut snapshot, &project.0, None, String::new(), false)?;
        assert_eq!(snapshot.catalog, read_only, "a snapshot stays read-only");
        Ok(())
    }

    #[test]
    fn menu_lists_custom_commands_after_the_builtins_and_completes_them() {
        let mut s = State {
            catalog: Catalog {
                custom: vec![
                    custom("notes", "请记录：$ARGUMENTS"),
                    custom("deploy", "发布"),
                    custom("exit", "shadowed"),
                ],
                ..Catalog::default()
            },
            ..State::default()
        };
        s.insert("/");
        let rows = s.entries();
        let count = COMMANDS.iter().filter(|(_, name, _)| primary(name)).count();
        assert_eq!(count, 73);
        assert_eq!(rows.len(), count + 2);
        assert!(rows[1].1.contains("/quit, /q"));
        assert_eq!(
            rows[..count]
                .iter()
                .map(|row| row.0.clone())
                .collect::<Vec<_>>(),
            COMMANDS
                .iter()
                .filter(|(_, name, _)| primary(name))
                .map(|(_, name, _)| name.to_string())
                .collect::<Vec<_>>(),
            "the table keeps its order; the catalog follows"
        );
        assert_eq!(
            &rows[count..],
            [
                ("/notes".to_owned(), "请记录：$ARGUMENTS".to_owned()),
                ("/deploy".to_owned(), "发布".to_owned())
            ]
        );
        s.key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
        s.insert("/depl");
        assert_eq!(s.entries(), [("/deploy".to_owned(), "发布".to_owned())]);
        key(&mut s, KeyCode::Tab);
        assert_eq!(s.draft, "/deploy", "Tab completes a custom command");
        assert!(
            matches!(
                key(&mut s, KeyCode::Enter),
                Action::Preview(text) if text == "/deploy"
            ),
            "Enter on the exact name previews it, which fills the draft with its body"
        );
        s.key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
        s.insert("/deploy x");
        assert!(s.entries().is_empty(), "an argument closes the menu");
    }

    #[test]
    fn empty_session_answers_softly_for_the_commands_that_need_one() {
        let stats = "0 轮 · 0 字符 · 未返回 usage，估算约 0 tokens · 已记录耗时 0 ms · 无计费单价";
        assert_eq!(
            empty_session(Command::Local("/usage"), 196_608).as_deref(),
            Some(stats)
        );
        assert_eq!(
            empty_session(Command::Local("/stats"), 0),
            empty_session(Command::Local("/cost"), 0)
        );
        assert_eq!(
            empty_session(Command::Local("/context"), 196_608).as_deref(),
            Some("消息 0 · 上下文 0 字节 · 阈值 196608 · 0.0%")
        );
        assert_eq!(
            empty_session(Command::Local("/tasks"), 0).as_deref(),
            Some("当前暂无任务清单")
        );
        let hint = "当前还没有对话记录，发送一条消息后即可使用";
        for command in [
            Command::Timeline,
            Command::History,
            Command::Copy,
            Command::Compact,
            Command::Local("/undo"),
            Command::Local("/redo"),
            Command::Local("/export"),
            Command::Local("/fork"),
            Command::Local("/rename"),
        ] {
            assert_eq!(
                empty_session(command, 0).as_deref(),
                Some(hint),
                "{command:?}"
            );
        }
        for command in [
            Command::Help,
            Command::Exit,
            Command::List,
            Command::New,
            Command::Status,
            Command::Worktrees,
            Command::Editor,
            Command::Terminal,
            Command::Init,
            Command::Handoff,
            Command::Boost,
            Command::Schedule,
            Command::Local("/reload"),
            Command::Local("/open"),
            Command::Local("/skills"),
            Command::Local("/pin"),
            Command::Local("/unpin"),
        ] {
            assert_eq!(
                empty_session(command, 0),
                None,
                "{command:?} needs no session"
            );
        }
        for (command, _, _) in COMMANDS {
            assert!(
                !empty_session(*command, 0).unwrap_or_default().contains('✗'),
                "{command:?} never fails for lack of a session"
            );
        }
    }

    #[test]
    fn session_picker_marks_pinned_sessions_and_still_finds_them_by_title() {
        let pinned = std::collections::BTreeSet::from(["a1".to_owned(), "b2".to_owned()]);
        let mut s = State {
            live: true,
            picker: Some(Picker::sessions(
                vec![
                    ("a1".to_owned(), "修复登录问题".to_owned()),
                    ("b2".to_owned(), "写文档".to_owned()),
                    ("c3".to_owned(), "另一会话".to_owned()),
                ],
                Some("b2"),
                &pinned,
            )),
            ..State::default()
        };
        let entries = s.entries();
        assert_eq!(entries.len(), 3);
        assert_eq!(
            entries
                .iter()
                .map(|(label, _)| label.as_str())
                .collect::<Vec<_>>(),
            ["📌 修复登录问题", "📌 写文档 · 当前", "另一会话"],
            "the pin goes before the title, the current marker after it"
        );
        s.insert("title:写文档");
        assert_eq!(
            s.entries()
                .iter()
                .map(|(_, id)| id.as_str())
                .collect::<Vec<_>>(),
            ["b2"],
            "a title search looks past the pin and the current marker"
        );
        key(&mut s, KeyCode::Esc);
        assert_eq!(s.entries().len(), 3, "the first Esc clears the search");
        s.insert("title:修复");
        assert_eq!(
            s.entries()
                .iter()
                .map(|(_, id)| id.as_str())
                .collect::<Vec<_>>(),
            ["a1"],
            "a pinned title without the current marker is searched without the pin"
        );
        key(&mut s, KeyCode::Esc);
        s.insert("title:另一");
        assert_eq!(s.entries().len(), 1, "an unpinned title still matches");
        assert_eq!(s.entries()[0].1, "c3");
        key(&mut s, KeyCode::Esc);
        key(&mut s, KeyCode::Esc);
        assert!(s.picker.is_none());
    }

    #[test]
    fn editor_file_is_private_prefilled_and_read_again_by_name() -> io::Result<()> {
        use std::io::{Read, Seek, SeekFrom, Write};
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt;
        let file = EditorFile::create("草稿\r\n")?;
        let path = file.path();
        // The editor runs from the project: the path must not depend on where that is,
        // even under a relative TMPDIR.
        assert!(path.is_absolute(), "{}", path.display());
        assert_eq!(
            path.parent(),
            Some(std::path::absolute(std::env::temp_dir())?.as_path()),
            "{path:?}"
        );
        let name = path.file_name().unwrap().to_str().unwrap();
        assert!(
            name.starts_with(&format!("lyon-editor-{}-", std::process::id()))
                && name.ends_with(".md"),
            "{name}"
        );
        // Only Unix has mode bits; Windows keeps the file private by its directory.
        #[cfg(unix)]
        {
            let mode = std::fs::metadata(&path)?.permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        assert_eq!(std::fs::read_to_string(&path)?, "草稿\r\n");

        // An editor that appends: one trailing newline is dropped.
        let mut open = std::fs::OpenOptions::new().append(true).open(&path)?;
        open.write_all("补充\n".as_bytes())?;
        drop(open);
        assert_eq!(file.read()?, Left::Text("草稿\n补充".to_owned(), false));

        // An editor that replaces the file: the new file is read, not the old one.
        let replaced = path.with_extension("md.new");
        std::fs::write(&replaced, "替换后的内容\n\n")?;
        std::fs::rename(&replaced, &path)?;
        assert_eq!(file.read()?, Left::Text("替换后的内容\n".to_owned(), false));

        // An editor that empties the file left a file, an empty one.
        std::fs::write(&path, "")?;
        assert_eq!(file.read()?, Left::Text(String::new(), false));

        // More than 64 KiB is cut at a character boundary and said so.
        let mut open = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)?;
        open.write_all("中".repeat(30_000).as_bytes())?;
        open.seek(SeekFrom::Start(0))?;
        let mut written = String::new();
        open.read_to_string(&mut written)?;
        drop(open);
        assert_eq!(written.len(), 90_000);
        let Left::Text(text, truncated) = file.read()? else {
            panic!("90 KiB is a file");
        };
        assert!(truncated, "90 KiB does not fit the draft");
        assert_eq!(
            text.len(),
            65_535,
            "cut at a boundary: 65536 falls inside a character"
        );
        assert_eq!(text, "中".repeat(21_845));

        // Nothing under the name is nothing left; so is a link planted there, where a
        // test may plant one.
        std::fs::remove_file(&path)?;
        assert_eq!(file.read()?, Left::Nothing);
        #[cfg(unix)]
        {
            let elsewhere = path.with_extension("elsewhere");
            std::fs::write(&elsewhere, "别处")?;
            std::os::unix::fs::symlink(&elsewhere, &path)?;
            assert_eq!(file.read()?, Left::Nothing, "a link is not followed");
            drop(file);
            assert!(!path.exists(), "the name is removed, the link included");
            assert_eq!(std::fs::read_to_string(&elsewhere)?, "别处");
            std::fs::remove_file(&elsewhere)?;
        }
        Ok(())
    }

    /// Runs `sh -c` in the foreground of this process, without a terminal: the path a
    /// test takes. The child still gets a group of its own, and one that stops is ended.
    #[cfg(unix)]
    #[test]
    fn foreground_child_runs_in_its_own_group_and_a_stopped_one_is_reaped() -> io::Result<()> {
        fn sh(script: &str) -> std::process::Command {
            let mut command = std::process::Command::new("/bin/sh");
            command.args(["-c", script]);
            command
        }
        // The dispositions before, probed by setting them and putting them back.
        fn probe() -> (libc::sighandler_t, libc::sighandler_t) {
            let found = unsafe {
                (
                    libc::signal(libc::SIGTTOU, libc::SIG_IGN),
                    libc::signal(libc::SIGTTIN, libc::SIG_IGN),
                )
            };
            unsafe {
                libc::signal(libc::SIGTTOU, found.0);
                libc::signal(libc::SIGTTIN, found.1);
            }
            found
        }
        let before = probe();
        assert_eq!(foreground(&mut sh("exit 3"))?, Exited::Code(3));
        assert_eq!(foreground(&mut sh("exit 0"))?, Exited::Code(0));
        assert_eq!(
            foreground(&mut sh("kill -TERM $$"))?,
            Exited::Code(128 + libc::SIGTERM),
            "a signalled death is reported the way a shell reports it"
        );
        assert_eq!(
            foreground(&mut sh("kill -STOP $$"))?,
            Exited::Stopped,
            "a child that stops itself is killed and reaped, not left behind"
        );
        assert!(
            foreground(&mut std::process::Command::new("/nonexistent/lyon-editor")).is_err(),
            "a child that cannot start fails"
        );
        assert_eq!(probe(), before, "the dispositions are back on every path");
        // The child is the leader of its own process group.
        let report =
            std::env::temp_dir().join(format!("lyon-foreground-{}.txt", std::process::id()));
        let script = format!(
            "pgid=$(ps -o pgid= -p $$ | tr -d ' '); echo \"$$ $pgid\" > '{}'",
            report.display()
        );
        assert_eq!(foreground(&mut sh(&script))?, Exited::Code(0));
        let ids: Vec<i32> = std::fs::read_to_string(&report)?
            .split_whitespace()
            .map(|id| id.parse().unwrap())
            .collect();
        std::fs::remove_file(&report)?;
        assert_eq!(ids.len(), 2, "{ids:?}");
        assert_eq!(ids[0], ids[1], "the child's group is led by the child");
        assert_ne!(
            ids[1],
            rustix::process::getpgrp().as_raw_pid(),
            "and is not this process's group"
        );
        Ok(())
    }

    #[test]
    fn edited_draft_follows_the_editor_exit_and_the_file_is_gone() -> io::Result<()> {
        let mut state = State::default();
        state.insert("旧草稿");
        let mut out = Screen::new(Vec::new(), false);
        // Exit 0: the file becomes the draft, minus one trailing newline; nothing is sent.
        let file = EditorFile::create("旧草稿\n")?;
        let path = file.path();
        std::fs::write(&path, "第一行\n第二行\n")?;
        edited(&mut out, &mut state, file, Ok(Exited::Code(0)))?;
        assert_eq!(state.draft, "第一行\n第二行");
        assert_eq!(state.cursor, state.draft.len());
        assert!(!path.exists(), "the temp file is removed on success");
        assert_eq!(
            String::from_utf8(out.writer.clone()).unwrap(),
            "· 已载入编辑内容，按 Enter 发送。\r\n"
        );

        // Exit 1: the draft is untouched and the failure is red.
        let file = EditorFile::create(&state.draft)?;
        let path = file.path();
        edited(&mut out, &mut state, file, Ok(Exited::Code(1)))?;
        assert_eq!(state.draft, "第一行\n第二行");
        assert!(!path.exists(), "and on failure");
        assert!(
            String::from_utf8(out.writer.clone())
                .unwrap()
                .ends_with("✗ 编辑器以 1 退出；草稿未改动。\r\n")
        );

        // A stopped editor and one that could not start say so.
        #[cfg(unix)]
        {
            let file = EditorFile::create("x")?;
            edited(&mut out, &mut state, file, Ok(Exited::Stopped))?;
        }
        let file = EditorFile::create("x")?;
        edited(
            &mut out,
            &mut state,
            file,
            Err(io::Error::other("No such file")),
        )?;
        assert_eq!(state.draft, "第一行\n第二行");
        let text = String::from_utf8(out.writer).unwrap();
        #[cfg(unix)]
        assert!(
            text.contains("· 编辑器被挂起，已结束；草稿保持不变。\r\n"),
            "{text}"
        );
        assert!(
            text.contains("✗ 无法启动编辑器：No such file\r\n"),
            "{text}"
        );

        // Exit 0 without a file: an editor that deleted it edited nothing, so the draft
        // stays as it was and the line says so, dim.
        let mut out = Screen::new(Vec::new(), false);
        let file = EditorFile::create("x")?;
        let path = file.path();
        std::fs::remove_file(&path)?;
        edited(&mut out, &mut state, file, Ok(Exited::Code(0)))?;
        assert_eq!(state.draft, "第一行\n第二行", "the draft is not cleared");
        assert_eq!(state.cursor, state.draft.len());
        assert_eq!(
            String::from_utf8(out.writer).unwrap(),
            "· 编辑器没有留下文件；草稿未改动。\r\n"
        );

        // Exit 0 with an emptied file: the user emptied it on purpose, and so is the
        // draft, with the usual line.
        let mut out = Screen::new(Vec::new(), false);
        let file = EditorFile::create("x")?;
        std::fs::write(file.path(), "")?;
        edited(&mut out, &mut state, file, Ok(Exited::Code(0)))?;
        assert_eq!(state.draft, "", "an emptied file empties the draft");
        assert_eq!(state.cursor, 0);
        assert_eq!(
            String::from_utf8(out.writer).unwrap(),
            "· 已载入编辑内容，按 Enter 发送。\r\n"
        );

        // More than 64 KiB: the clip is announced before the load.
        let mut state = State::default();
        let mut out = Screen::new(Vec::new(), false);
        let file = EditorFile::create("x")?;
        std::fs::write(file.path(), "a".repeat(65_537))?;
        edited(&mut out, &mut state, file, Ok(Exited::Code(0)))?;
        assert_eq!(state.draft.len(), 65_536);
        assert_eq!(
            String::from_utf8(out.writer).unwrap(),
            "· 编辑内容超过 64 KiB，已截断。\r\n· 已载入编辑内容，按 Enter 发送。\r\n"
        );
        Ok(())
    }

    #[test]
    fn reload_reports_what_it_reread() {
        assert_eq!(
            reloaded(1, 2, 3, 4),
            "已重载配置：1 模型 · 2 技能 · 3 Agent · 4 自定义命令"
        );
    }

    #[test]
    fn help_keeps_quit_visible_and_filters_on_query() {
        let state = State::default();
        let plain = help_lines(&state, "");
        assert_eq!(
            plain.len(),
            DEFAULT_HELP_COUNT + 1,
            "core list plus one footer line"
        );
        assert!(
            plain[..DEFAULT_HELP_COUNT]
                .iter()
                .all(|line| line.starts_with('/'))
        );
        assert!(plain[DEFAULT_HELP_COUNT - 1].contains("/quit  退出 Lyon"));
        assert!(
            plain[DEFAULT_HELP_COUNT].starts_with("另有")
                && plain[DEFAULT_HELP_COUNT].contains("/help /")
        );
        assert_eq!(
            help_lines(&state, "   "),
            plain,
            "blank query is the core list"
        );
        assert_eq!(
            help_lines(&state, "/").len(),
            COMMANDS.len(),
            "slash query lists everything"
        );
        assert_eq!(
            help_lines(&state, "主题"),
            [
                format!("/themes  {}", description("/themes")),
                format!("/theme  {}", description("/theme"))
            ]
        );
        let connect = help_lines(&state, "CONNECT");
        assert_eq!(
            connect.len(),
            2,
            "name and description both match: {connect:?}"
        );
        assert!(connect[0].starts_with("/connect  ") && connect[1].starts_with("/models  "));
        assert_eq!(help_lines(&state, "zzz"), ["没有匹配“zzz”的命令。"]);
        let snapshot = State {
            snapshot: true,
            ..State::default()
        };
        let lines = help_lines(&snapshot, "");
        assert_eq!(lines.len(), 5);
        assert!(!lines.iter().any(|line| line.contains("另有")));
    }

    fn description(name: &str) -> &'static str {
        COMMANDS
            .iter()
            .find(|(_, candidate, _)| *candidate == name)
            .map(|(_, _, description)| *description)
            .unwrap()
    }

    #[test]
    fn session_picker_filters_confirms_and_cancels() {
        let sessions = vec![
            ("a1".to_owned(), "修复登录问题".to_owned()),
            ("b2".to_owned(), "写文档".to_owned()),
            ("c3".to_owned(), "修复崩溃\x1b[2J\n第二行".to_owned()),
        ];
        let mut s = State {
            live: true,
            picker: Some(Picker::sessions(sessions, Some("b2"), &Default::default())),
            ..State::default()
        };
        let entries = s.entries();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[1].0, "写文档 · 当前");
        assert_eq!(entries[0].1, "a1");
        assert_eq!(
            entries[2].0, "修复崩溃[2J 第二行",
            "control codes are stripped"
        );
        assert!(s.candidates().is_empty(), "picker replaces the slash menu");
        s.insert("修复");
        assert_eq!(s.entries().len(), 2);
        let entries = s.entries();
        assert!(
            s.picker
                .as_ref()
                .unwrap()
                .hint(&entries, 1, 2, 2, 0)
                .contains("恢复会话 [修复] [1-2/2]")
        );
        key(&mut s, KeyCode::Down);
        assert_eq!(s.entries()[s.selected].1, "c3");
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::Preview(t) if t == "/resume c3"));
        assert!(s.picker.is_none() && s.draft.is_empty() && s.selected == 0);
        assert_eq!(
            s.history,
            ["/resume c3"],
            "confirmed commands are remembered"
        );

        s.picker = Some(Picker::sessions(
            vec![("a1".to_owned(), "one".to_owned())],
            None,
            &Default::default(),
        ));
        s.insert("zzz");
        assert!(s.entries().is_empty());
        let hint = s.picker.as_ref().unwrap().hint(&[], 1, 0, 0, 0);
        assert!(
            hint.contains("无匹配") && hint.contains("Esc 清搜索"),
            "{hint}"
        );
        assert!(
            matches!(key(&mut s, KeyCode::Enter), Action::None),
            "nothing to confirm"
        );
        key(&mut s, KeyCode::Backspace);
        key(&mut s, KeyCode::Backspace);
        assert!(s.entries().is_empty(), "zz still matches nothing");
        key(&mut s, KeyCode::Backspace);
        assert_eq!(s.entries().len(), 1, "empty query lists everything again");
        s.insert("title:a1");
        assert!(s.entries().is_empty(), "title search does not match IDs");
        key(&mut s, KeyCode::Esc);
        assert_eq!(s.entries().len(), 1, "first Esc clears the search");
        s.insert("title:ONE");
        assert_eq!(s.entries().len(), 1, "title search ignores case");
        key(&mut s, KeyCode::Esc);
        key(&mut s, KeyCode::Esc);
        assert!(s.picker.is_none());

        s.picker = Some(Picker::sessions(
            vec![("a1".to_owned(), "one".to_owned())],
            None,
            &Default::default(),
        ));
        s.insert("one");
        assert!(matches!(
            s.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Action::None
        ));
        assert!(
            s.picker.is_none(),
            "Ctrl+C closes the picker instead of exiting"
        );

        s.picker = Some(Picker::sessions(
            vec![("a1".to_owned(), "one".to_owned())],
            None,
            &Default::default(),
        ));
        s.insert("o");
        s.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(s.picker.as_ref().unwrap().query, "");
        assert_eq!(s.entries().len(), 1);
    }

    #[test]
    fn model_picker_marks_manual_id_and_prefers_exact_case() {
        let mut picker = profile_picker(vec![crate::profiles::ModelChoice {
            key: "local".into(), profile: "local".into(), model: "base".into(), ..Default::default()
        }], Some("local"), Some("custom ID"));
        assert!(!picker.items[0].note.contains("[当前]"));
        assert!(picker.items[1].note.contains("[当前]"));
        assert_eq!(picker.command(&picker.items[1].key), "/models @local/custom ID");
        picker = Picker::models(&["Model".into(), "model".into()]);
        picker.insert("model");
        assert_eq!(picker.chosen(0).unwrap().key, "model");
    }

    #[test]
    fn codex_profile_picker_keeps_hidden_host_searchable_and_renders_aligned_rows() {
        let picker = profile_picker(
            vec![
                crate::profiles::ModelChoice {
                    key: "business-gpt-6-astra".into(),
                    profile: "business-gpt-6-astra".into(),
                    model: "business-gpt-6-astra".into(),
                    display: "business-gpt-6-astra".into(),
                    detail: String::new(),
                    host: "tsen.ai-union.club".into(),
                    ready: true,
                    ..Default::default()
                },
                crate::profiles::ModelChoice {
                    key: "custom".into(),
                    profile: "custom".into(),
                    model: "staff-gpt-6.3-astra".into(),
                    display: "custom".into(),
                    detail: "→ staff-gpt-6.3-astra".into(),
                    host: "tsen.ai-union.club".into(),
                    ready: true,
                    ..Default::default()
                },
                crate::profiles::ModelChoice {
                    key: "legacy".into(),
                    profile: "legacy".into(),
                    model: "legacy".into(),
                    display: "legacy".into(),
                    detail: "✗ 不可用".into(),
                    host: "tsen.ai-union.club".into(),
                    ready: false,
                    ..Default::default()
                },
            ],
            Some("business-gpt-6-astra"),
            Some("business-gpt-6-astra"),
        );
        // Single-host subtitle appears in the header hint, not repeated per row.
        let entries = picker.entries();
        assert_eq!(entries[0], ("business-gpt-6-astra".into(), "[当前]".into()));
        assert_eq!(entries[1], ("custom".into(), "→ staff-gpt-6.3-astra".into()));
        assert_eq!(entries[2], ("legacy".into(), "✗ 不可用".into()));
        assert!(
            picker
                .hint(&entries, 1, 3, 3, 0)
                .contains("选择模型 · tsen.ai-union.club"),
            "{}",
            picker.hint(&entries, 1, 3, 3, 0)
        );
        // Hidden host and model remain searchable.
        let mut s = State {
            picker: Some(picker),
            ..State::default()
        };
        s.insert("tsen.ai-union.club");
        assert_eq!(s.entries().len(), 3);
        s.picker.as_mut().unwrap().query.clear();
        s.insert("staff-gpt-6.3");
        assert_eq!(s.entries().len(), 1);
        assert_eq!(s.entries()[0].0, "custom");

        // Codex-style fixed `› ` cursor, aligned columns, dim/red styling, no `[name]` wrapper.
        let col = profile_label_col(s.picker.as_ref().unwrap(), 80);
        let (row_sel, _) = format_profile_row(
            "business-gpt-6-astra",
            "[当前]",
            true,
            col,
            true,
            Theme::Default,
            80,
        );
        let (row_err, _) = format_profile_row(
            "legacy",
            "✗ 不可用",
            false,
            col,
            true,
            Theme::Default,
            80,
        );
        assert!(row_sel.contains("› business-gpt-6-astra"), "{row_sel:?}");
        assert!(!row_sel.contains("[business-gpt-6-astra]"), "{row_sel:?}");
        assert!(row_sel.contains("\x1b[2m[当前]\x1b[0m"), "{row_sel:?}");
        assert!(row_err.contains("  legacy"), "{row_err:?}");
        assert!(row_err.contains("\x1b[31m✗ 不可用\x1b[0m"), "{row_err:?}");
        // Plain-text column alignment check: note starts at the exact same display column.
        let (plain_a, _) = format_profile_row("business-gpt-6-astra", "[当前]", true, col, false, Theme::Default, 80);
        let (plain_b, _) = format_profile_row("custom", "→ staff-gpt-6.3-astra", false, col, false, Theme::Default, 80);
        let col_a = plain_a[..plain_a.find("[当前]").unwrap()].width();
        let col_b = plain_b[..plain_b.find("→").unwrap()].width();
        assert_eq!(
            col_a, col_b,
            "columns must align:\n{plain_a}\n{plain_b}"
        );
    }

    #[test]
    fn tool_headers_and_user_lines_emit_full_reflowable_lines_without_width_clipping() {
        let mut out = Screen::new(Vec::<u8>::new(), false);
        out.width = 48;
        out.expanded = true;
        let mut reply = Reply::default();
        let mut status = String::new();
        let long_cmd = format!("Shell set -eo pipefail; {}", "echo arg_segment; ".repeat(20));
        reply.update(
            &mut out,
            Update::Thinking("**Planning Go MCP**".into()),
            &mut status,
        ).unwrap();
        reply.update(
            &mut out,
            Update::Thinking("**Designing client**".into()),
            &mut status,
        ).unwrap();
        reply.update(
            &mut out,
            Update::Thought(std::time::Duration::from_secs(1).into()),
            &mut status,
        ).unwrap();
        reply.update(
            &mut out,
            Update::ToolStart {
                call_id: Some("c1".into()),
                name: "shell".into(),
                title: long_cmd.clone(),
            },
            &mut status,
        ).unwrap();
        reply.update(
            &mut out,
            Update::ToolEnd {
                call_id: Some("c1".into()),
                name: "shell".into(),
                summary: "exit 1 · very long summary detail that must stay complete across resizes".into(),
                status: crate::progress::ToolStatus::Failed,
                ok: false,
                elapsed: std::time::Duration::from_millis(25),
                preview: vec!["error preview line exceeding narrow 48-column terminal width completely".into()],
            },
            &mut status,
        ).unwrap();
        user_line(&mut out, "这是一条很长的用户输入消息，用来验证不会被旧终端宽度硬拆行导致缩放错乱。").unwrap();
        let rendered = String::from_utf8(out.writer).unwrap();
        // AGY style clips the ● Shell header cleanly to a single row while keeping
        // summary, error preview, thinking headings and user input complete & reflowable.
        assert!(rendered.contains("● Shell set -eo pipefail;"), "tool header missing:\n{rendered}");
        assert!(rendered.contains("must stay complete across resizes"), "summary was clipped:\n{rendered}");
        assert!(rendered.contains("exceeding narrow 48-column terminal width completely"), "preview was clipped:\n{rendered}");
        assert!(rendered.contains("Planning Go MCP\r\nDesigning client") || rendered.contains("Planning Go MCP\nDesigning client"), "headings not cleanly separated:\n{rendered}");
        assert!(!rendered.contains("**Planning Go MCP**"), "raw ** markers leaked in thinking:\n{rendered}");
        assert!(rendered.contains("这是一条很长的用户输入消息，用来验证不会被旧终端宽度硬拆行导致缩放错乱。"), "user_line was hard-split:\n{rendered}");
    }

    #[test]
    fn profile_picker_previews_availability_and_confirms_connect() {
        let picker = Picker::profiles(
            vec![
                ("local".into(), "m1 · 127.0.0.1:11434 · ✓ 可连接".into()),
                (
                    "remote".into(),
                    "z-model · api.example.org · [默认] · ✓ 可连接".into(),
                ),
                ("broken".into(), "m3 · down.example.org · ✗ 不可用".into()),
            ],
            Some("broken"),
        );
        assert_eq!(picker.kind, Pick::Profile);
        let entries: Vec<(String, String)> = picker
            .matches()
            .into_iter()
            .map(|index| {
                let choice = &picker.items[index];
                (choice.label.clone(), choice.note.clone())
            })
            .collect();
        assert_eq!(entries[0].1, "m1 · 127.0.0.1:11434 · ✓ 可连接");
        assert_eq!(entries[2].1, "[当前] m3 · down.example.org · ✗ 不可用");
        assert!(
            entries[1].1.contains("[默认]"),
            "the default marker comes from profiles::choices"
        );
        assert!(
            picker
                .hint(&entries, 1, 3, 3, 0)
                .contains("选择模型 [1-3/3] ↑↓ 选择 · Enter 切换 · Esc 取消")
        );
        let mut s = State {
            picker: Some(picker),
            ..State::default()
        };
        s.insert("REM");
        assert_eq!(s.entries().len(), 1);
        s.insert("zz");
        assert!(s.entries().is_empty());
        for query in ["Z-MODEL", "api.example", "[默认]"] {
            s.picker.as_mut().unwrap().query.clear();
            s.insert(query);
            assert_eq!(
                s.entries().len(),
                1,
                "{query} matches by model or host: {:?}",
                s.entries()
            );
            assert_eq!(s.entries()[0].0, "remote");
        }
        s.picker.as_mut().unwrap().query.clear();
        s.insert("remote");
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::Preview(t) if t == "/models remote"));
        assert!(s.picker.is_none());
    }

    #[test]
    fn skill_picker_ranks_the_exact_name_before_longer_prefixes() {
        let skills = ["aaa-plugin", "aaa"]
            .into_iter()
            .map(|name| crate::context::Skill {
                name: name.to_owned(),
                description: String::new(),
                location: format!("{name}/SKILL.md"),
                global: false,
                dir: name.to_owned(),
            })
            .collect();
        let mut s = State {
            picker: Some(Picker::skills(skills, String::new())),
            ..State::default()
        };
        s.insert("AAA");
        assert_eq!(s.entries()[s.selected].0, "aaa");
        key(&mut s, KeyCode::Enter);
        assert_eq!(s.draft, "/aaa ");
    }

    fn mcp_row(
        name: &str,
        status: &str,
        tools: &[&str],
        enabled: Option<bool>,
    ) -> crate::mcp::McpRow {
        crate::mcp::McpRow {
            name: name.to_owned(),
            status: status.to_owned(),
            tools: tools.iter().map(|tool| tool.to_string()).collect(),
            enabled,
        }
    }

    /// A runtime that keeps running spawned listings in the background.
    fn mcp_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap()
    }

    /// A panel whose listing already arrived.
    fn mcp_panel(
        runtime: &tokio::runtime::Runtime,
        path: std::path::PathBuf,
        rows: Vec<crate::mcp::McpRow>,
        plan: bool,
    ) -> State {
        State {
            mcp: Some(McpPanel {
                runtime: runtime.handle().clone(),
                path,
                plan,
                rows,
                task: None,
                started: std::time::Instant::now(),
                view: McpView::List,
                query: String::new(),
                focus: None,
                notice: None,
            }),
            ..State::default()
        }
    }

    #[test]
    fn mcp_alias_sits_beside_mcps_without_moving_other_commands() {
        let names: Vec<&str> = COMMANDS.iter().map(|(_, name, _)| *name).collect();
        let at = names.iter().position(|name| *name == "/mcps").unwrap();
        assert_eq!(names[at + 1], "/mcp");
        assert_eq!(names[COMMANDS.len() - 1], "/q", "the /q alias stays last");
        assert_eq!(parse("/mcp", COMMANDS), Some((Command::Local("/mcp"), "")));
        assert_eq!(
            parse("/mcp add docs /bin/true", COMMANDS),
            Some((Command::Local("/mcp"), "add docs /bin/true")),
            "add/remove arguments pass through the alias"
        );
        let mut s = State::default();
        s.insert("/mcp");
        assert_eq!(
            s.entries()[s.selected].0,
            "/mcp",
            "the exact name ranks first"
        );
        s.insert("s");
        assert_eq!(s.draft, "/mcps");
        assert!(matches!(
            key(&mut s, KeyCode::Enter),
            Action::Run(Command::Local("/mcps"))
        ));
    }

    #[test]
    fn mcp_panel_lists_short_status_and_shows_tools_in_actions() {
        let runtime = mcp_runtime();
        let mut s = mcp_panel(
            &runtime,
            std::path::PathBuf::new(),
            vec![
                mcp_row(
                    "docs",
                    "stdio · 2 工具：search, read",
                    &["search", "read"],
                    Some(true),
                ),
                mcp_row("remote", "HTTP · 仅展示", &[], None),
                mcp_row("off", "stdio · 已禁用", &[], Some(false)),
            ],
            false,
        );
        assert!(
            s.candidates().is_empty() && s.menu().is_none(),
            "the panel replaces the slash menu"
        );
        let entries = s.entries();
        assert_eq!(
            entries,
            [
                ("docs".to_owned(), "2 工具".to_owned()),
                ("remote".to_owned(), "HTTP · 仅展示".to_owned()),
                ("off".to_owned(), "stdio · 已禁用".to_owned()),
            ],
            "tool names stay in the actions view; rows without tools keep their status"
        );
        let panel = s.mcp.as_ref().unwrap();
        let hint = panel.hint(&entries, 1, 3, 3, 0);
        assert_eq!(
            hint,
            "MCP Servers [1-3/3] · ↑/↓ Navigate  enter Actions  esc Exit"
        );
        assert_eq!(s.prompt().0, "", "the prompt row shows the filter query");

        key(&mut s, KeyCode::Down);
        assert_eq!(s.entries()[s.selected].0, "remote");
        s.insert("READ");
        assert_eq!(
            s.entries().len(),
            1,
            "the filter matches server and tool names"
        );
        assert_eq!(s.entries()[0].0, "docs");
        assert_eq!(s.prompt().0, "READ");
        s.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(s.prompt().0, "");
        s.insert("zzz");
        assert!(s.entries().is_empty());
        let entries = s.entries();
        assert_eq!(
            s.mcp.as_ref().unwrap().hint(&entries, 1, 0, 0, 0),
            "MCP Servers [zzz] · 无匹配 · esc Exit"
        );
        assert!(
            matches!(key(&mut s, KeyCode::Enter), Action::None),
            "nothing to open"
        );
        key(&mut s, KeyCode::Backspace);
        key(&mut s, KeyCode::Backspace);
        key(&mut s, KeyCode::Backspace);
        assert_eq!(s.entries().len(), 3);

        key(&mut s, KeyCode::Enter);
        assert_eq!(s.selected, 0);
        let entries = s.entries();
        assert_eq!(
            entries,
            [
                ("search".to_owned(), String::new()),
                ("read".to_owned(), String::new()),
                ("禁用服务".to_owned(), "后续轮次生效".to_owned()),
                ("返回".to_owned(), "返回列表".to_owned()),
            ]
        );
        let hint = s.mcp.as_ref().unwrap().hint(&entries, 1, 4, 4, 0);
        assert_eq!(
            hint,
            "docs · 2 工具  ↑/↓ Navigate  enter Select  esc Go Back"
        );
        assert_eq!(
            s.mcp.as_ref().unwrap().hint(&entries, 1, 0, 0, 2),
            "[禁用服务] · esc Go Back"
        );
        assert!(
            s.prompt().0.is_empty(),
            "typing in the actions view does not filter"
        );
        s.insert("x");
        assert_eq!(s.entries().len(), 4);
        key(&mut s, KeyCode::Esc);
        assert_eq!(
            s.entries()[s.selected].0,
            "docs",
            "Esc returns to the list on the same server"
        );

        key(&mut s, KeyCode::Enter);
        for _ in 0..3 {
            key(&mut s, KeyCode::Down);
        }
        assert_eq!(s.entries()[s.selected].0, "返回");
        key(&mut s, KeyCode::Enter);
        assert_eq!(s.mcp.as_ref().unwrap().view, McpView::List);

        key(&mut s, KeyCode::Esc);
        assert!(
            s.mcp.is_none() && s.selected == 0 && s.draft.is_empty(),
            "Esc exits the panel without touching the draft"
        );
    }

    #[test]
    fn mcp_panel_switches_servers_and_plan_mode_only_lists() {
        let root = std::env::temp_dir().join(format!("lyon-terminal-mcp-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("mcp.json");
        std::fs::write(
            &path,
            br#"{"mcpServers":{"docs":{"command":"/bin/false"}}}"#,
        )
        .unwrap();

        let runtime = mcp_runtime();
        let mut s = mcp_panel(
            &runtime,
            path.clone(),
            vec![mcp_row("docs", "stdio · 启动失败：exited", &[], Some(true))],
            false,
        );
        key(&mut s, KeyCode::Enter);
        assert_eq!(s.entries()[0].0, "禁用服务");
        key(&mut s, KeyCode::Enter);
        let panel = s.mcp.as_ref().unwrap();
        assert_eq!(panel.view, McpView::Loading, "a switch reloads the rows");
        assert!(panel.loading());
        assert!(s.entries().is_empty());
        let entries = Vec::new();
        let hint = s.mcp.as_ref().unwrap().hint(&entries, 1, 0, 0, 0);
        assert!(
            hint.starts_with("已禁用 docs · MCP Servers · 正在发现 MCP 工具"),
            "{hint}"
        );
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"enabled\": false"), "{text}");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !s
            .mcp
            .as_ref()
            .unwrap()
            .task
            .as_ref()
            .is_some_and(|task| task.is_finished())
        {
            assert!(
                std::time::Instant::now() < deadline,
                "discovery did not finish"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(harvest_mcp(&mut s));
        let panel = s.mcp.as_ref().unwrap();
        assert_eq!(panel.view, McpView::List);
        assert_eq!(panel.rows[0].name, "docs");
        assert_eq!(
            panel.rows[0].enabled,
            Some(false),
            "the reloaded row reflects the write"
        );
        assert_eq!(s.selected, 0, "the switched server stays under the cursor");
        assert_eq!(s.entries()[0].0, "docs");
        assert!(
            s.entries()[0].1.contains("禁用"),
            "status text comes from the listing: {}",
            s.entries()[0].1
        );
        key(&mut s, KeyCode::Enter);
        assert_eq!(
            s.entries()[0].0,
            "启用服务",
            "the action flips with the state"
        );
        key(&mut s, KeyCode::Esc);
        assert!(
            matches!(
                s.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
                Action::None
            ) && s.mcp.is_none(),
            "Ctrl+C closes the panel instead of exiting"
        );

        let mut plan = mcp_panel(
            &runtime,
            path.clone(),
            vec![mcp_row("docs", "stdio · 已禁用", &[], Some(false))],
            true,
        );
        key(&mut plan, KeyCode::Enter);
        assert_eq!(
            plan.entries(),
            [("返回".to_owned(), "返回列表".to_owned())],
            "plan mode lists tools and the way back but offers no switch"
        );
        let before = std::fs::read_to_string(&path).unwrap();
        assert!(matches!(key(&mut plan, KeyCode::Enter), Action::None));
        assert_eq!(plan.mcp.as_ref().unwrap().view, McpView::List);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            before,
            "plan mode writes nothing"
        );
        key(&mut plan, KeyCode::Esc);
        assert!(plan.mcp.is_none());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn mcp_panel_reports_empty_loading_and_failed_states_in_place() {
        let runtime = mcp_runtime();
        let mut empty = mcp_panel(&runtime, std::path::PathBuf::new(), Vec::new(), false);
        assert_eq!(empty.entries(), [(MCP_EMPTY.to_owned(), String::new())]);
        let entries = empty.entries();
        assert_eq!(
            empty.mcp.as_ref().unwrap().hint(&entries, 1, 1, 1, 0),
            "MCP Servers · ↑/↓ Navigate  enter Actions  esc Exit"
        );
        assert_eq!(
            empty.mcp.as_ref().unwrap().hint(&entries, 1, 0, 0, 0),
            "No MCP servers configured. · esc Exit"
        );
        assert!(
            matches!(key(&mut empty, KeyCode::Enter), Action::None),
            "nothing to act on"
        );
        assert!(empty.mcp.is_some());

        let mut loading = State {
            mcp: Some(McpPanel::open(
                runtime.handle().clone(),
                std::path::PathBuf::new(),
                true,
            )),
            ..State::default()
        };
        assert!(loading.mcp.as_ref().unwrap().loading());
        assert!(
            loading.entries().is_empty(),
            "the loading view draws no rows"
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !loading
            .mcp
            .as_ref()
            .unwrap()
            .task
            .as_ref()
            .is_some_and(|task| task.is_finished())
        {
            assert!(
                std::time::Instant::now() < deadline,
                "listing did not finish"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(harvest_mcp(&mut loading));
        let view = loading.mcp.as_ref().unwrap().view.clone();
        assert!(matches!(view, McpView::Failed(_)), "empty path: {view:?}");
        assert!(!loading.mcp.as_ref().unwrap().loading());
        drop(loading);

        let mut failed = mcp_panel(&runtime, std::path::PathBuf::new(), Vec::new(), false);
        failed.mcp.as_mut().unwrap().view = McpView::Failed("MCP 配置格式错误".to_owned());
        assert!(
            failed.entries().is_empty(),
            "a broken file is not an empty list"
        );
        let entries = failed.entries();
        assert_eq!(
            failed.mcp.as_ref().unwrap().hint(&entries, 1, 0, 0, 0),
            "MCP Servers · 读取 MCP 配置失败：MCP 配置格式错误 · esc Exit"
        );
        for code in [KeyCode::Enter, KeyCode::Up, KeyCode::Backspace] {
            assert!(matches!(key(&mut failed, code), Action::None) && failed.mcp.is_some());
        }
        assert_eq!(
            failed.mcp.as_ref().unwrap().view,
            McpView::Failed("MCP 配置格式错误".to_owned())
        );
        key(&mut failed, KeyCode::Esc);
        assert!(failed.mcp.is_none());
    }

    #[test]
    fn mcp_panel_rows_use_the_shared_menu_renderer() {
        let runtime = mcp_runtime();
        let mut s = mcp_panel(
            &runtime,
            std::path::PathBuf::new(),
            vec![mcp_row("docs", "stdio · 1 工具", &["search"], Some(true))],
            false,
        );
        let entries = s.entries();
        let mut output = Vec::new();
        draw_rows(&mut output, &entries, 20, 0, true, Theme::Default, 64).unwrap();
        let text = String::from_utf8(output).unwrap();
        assert!(
            text.contains("[docs]") && text.contains("1 工具") && !text.contains("search"),
            "{text:?}"
        );
    }

    /// A scratch workspace below the temp dir, resolved: the configuration reader
    /// refuses a path that passes through a link.
    pub(super) fn permissions_root(tag: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!(
            "lyon-terminal-permissions-{tag}-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).unwrap();
        root.canonicalize().unwrap()
    }

    fn permissions_state(
        root: &Path,
        cli: crate::permissions::Change,
        values: crate::permissions::Permissions,
    ) -> State {
        State {
            permissions: Some(PermissionPanel {
                book: None,
                global_auto: false,
                choosing_auto: false,
                workspace: root.to_path_buf(),
                cli,
                opened: values,
                values,
                global_edits: [false; 7],
                edit: None,
                notice: None,
                saved: None,
            }),
            ..State::default()
        }
    }

    #[test]
    fn permissions_panel_lists_scopes_then_edits_the_seven_fields() -> Result<()> {
        use crate::permissions::{Level, Mode, Permissions};
        let root = permissions_root("scopes");
        let (_rt, mut chat) =
            crate::commands::fixture_chat(&root, &root.join("sessions.db"), "http://127.0.0.1:1")?;
        chat.settings.permissions = Permissions {
            mode: Mode::Plan,
            shell: Level::Deny,
            ..Permissions::default()
        };
        let mut s = State {
            permissions: Some(PermissionPanel::open(&chat)),
            ..State::default()
        };
        assert!(
            s.candidates().is_empty() && s.menu().is_none(),
            "the panel replaces the slash menu"
        );
        let project = crate::permissions::rules::path(Some(&root))?;
        let entries = s.entries();
        assert_eq!(entries[0].0, "Project");
        assert_eq!(
            entries[0].1,
            format!(
                "项目规则 · {} · 未创建",
                crate::platform::display_path(&project)
            )
        );
        assert_eq!(entries[1].0, "Global");
        assert!(
            entries[1].1.ends_with("已存在")
                || entries[1].1.ends_with("未创建")
                || entries[1].1 == "配置目录不可用",
            "{}",
            entries[1].1
        );
        assert_eq!(
            (entries[2].0.as_str(), entries[2].1.as_str()),
            ("Session", "/permissions mode [plan|read-only|auto|autosafe|full-access|reset] · 仅本次会话，不写入文件")
        );
        let panel = s.permissions.as_ref().unwrap();
        assert_eq!(
            panel.hint(&entries, 3, 0, 80),
            "Permission Config Editor · 选择配置作用域 · ↑/↓ 选择 · Enter 编辑 · Esc 关闭"
        );
        assert_eq!(
            panel.hint(&entries, 3, 2, 64),
            "Permission Config Editor · ↑/↓ 选择 · Enter 编辑 · Esc 关闭"
        );
        assert_eq!(panel.hint(&entries, 0, 2, 64), "[Session] · Esc 关闭");
        s.insert("/permissions");
        assert_eq!(s.entries(), entries, "typing does not reach the draft");

        assert!(matches!(key(&mut s, KeyCode::Enter), Action::None));
        assert!(s.entries()[1].0.contains("allowlist"));
        key(&mut s, KeyCode::Up);
        key(&mut s, KeyCode::Up);
        key(&mut s, KeyCode::Enter);
        s.permissions.as_mut().unwrap().notice = None;
        let entries = s.entries();
        assert_eq!(
            entries[1..],
            [
                ("mode".to_owned(), "[plan]".to_owned()),
                ("read".to_owned(), "[allow]".to_owned()),
                ("write".to_owned(), "[ask]".to_owned()),
                ("shell".to_owned(), "[deny]".to_owned()),
                ("web".to_owned(), "[ask]".to_owned()),
                ("mcp".to_owned(), "[ask]".to_owned()),
                ("sandbox".to_owned(), "[workspace-write]".to_owned()),
            ],
            "the rows start from what is in force"
        );
        let panel = s.permissions.as_ref().unwrap();
        assert_eq!(panel.edit, Some(Scope::Project));
        assert_eq!(
            panel.hint(&entries, 6, 1, 100),
            "Permission Config Editor · Project · ↑/↓ 选择 · Space/←/→ 切换 · Enter 保存并应用 · Esc 返回"
        );
        assert_eq!(
            panel.hint(&entries, 6, 1, 64),
            "Project · ↑/↓ 选择 · Space/←/→ 切换 · Enter 保存 · Esc 返回"
        );
        assert_eq!(panel.hint(&entries, 0, 4, 64), "[shell] · Esc 返回");
        assert!(!project.exists(), "nothing is written before Enter");

        key(&mut s, KeyCode::Down);
        key(&mut s, KeyCode::Char(' '));
        assert_eq!(s.entries()[2].1, "[ask]", "Space cycles forward");
        key(&mut s, KeyCode::Right);
        assert_eq!(s.entries()[2].1, "[deny]", "→ cycles forward");
        key(&mut s, KeyCode::Left);
        assert_eq!(s.entries()[2].1, "[ask]", "← cycles backward");
        key(&mut s, KeyCode::Up);
        key(&mut s, KeyCode::Left);
        assert_eq!(s.entries()[1].1, "[auto]", "the mode toggles either way");
        key(&mut s, KeyCode::Right);
        assert_eq!(s.entries()[1].1, "[plan]");
        for _ in 0..5 {
            key(&mut s, KeyCode::Down);
        }
        assert_eq!(s.selected, 6);
        key(&mut s, KeyCode::Right);
        assert_eq!(s.entries()[6].1, "[deny]");
        key(&mut s, KeyCode::Down);
        key(&mut s, KeyCode::Right);
        assert_eq!(s.entries()[7].1, "[read-only]");
        key(&mut s, KeyCode::Char(' '));
        assert_eq!(s.entries()[7].1, "[off]");
        key(&mut s, KeyCode::Left);
        assert_eq!(s.entries()[7].1, "[read-only]");

        key(&mut s, KeyCode::Esc);
        key(&mut s, KeyCode::Esc);
        assert_eq!(s.entries().len(), 4, "Esc goes back to the scopes and global switch");
        assert_eq!(
            s.selected, 0,
            "the scope that was open stays under the cursor"
        );
        key(&mut s, KeyCode::Down);
        key(&mut s, KeyCode::Enter);
        assert_eq!(s.permissions.as_ref().unwrap().edit, Some(Scope::Global));
        key(&mut s, KeyCode::Down);
        key(&mut s, KeyCode::Esc);
        assert_eq!(s.selected, 1, "the step-1 selection is kept");
        assert_eq!(s.entries()[1].0, "Global");
        key(&mut s, KeyCode::Enter);
        key(&mut s, KeyCode::Up);
        key(&mut s, KeyCode::Up);
        key(&mut s, KeyCode::Enter);
        assert_eq!(
            s.entries()[2].1,
            "[ask]",
            "the working values survive the round trip"
        );

        assert!(matches!(key(&mut s, KeyCode::Esc), Action::None));
        key(&mut s, KeyCode::Esc);
        assert_eq!(s.permissions.as_ref().unwrap().edit, None);
        assert!(matches!(key(&mut s, KeyCode::Esc), Action::None));
        assert!(s.permissions.is_none());
        assert_eq!(s.selected, 0);

        let mut s = State {
            permissions: Some(PermissionPanel::open(&chat)),
            ..State::default()
        };
        key(&mut s, KeyCode::Enter);
        assert!(
            matches!(
                s.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
                Action::None
            ) && s.permissions.is_none(),
            "Ctrl+C closes the panel instead of exiting"
        );
        drop(chat);
        drop(_rt);
        std::fs::remove_dir_all(&root)?;
        Ok(())
    }

    // FS207: drive the real permissions panel through its keys in a fresh temporary
    // configuration root. Each test runs in its own child process so XDG_CONFIG_HOME
    // cannot affect any other test, and all navigation uses the same key path a user does.
    fn fs207_child(test_name: &str, marker: &str) -> Result<Option<std::path::PathBuf>> {
        if let Some(root) = std::env::var_os(marker) {
            return Ok(Some(std::path::PathBuf::from(root)));
        }
        let root = std::env::temp_dir().join(format!("lyon-{test_name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("config"))?;
        std::fs::create_dir_all(root.join("workspace"))?;
        let root = root.canonicalize()?;
        let status = std::process::Command::new(std::env::current_exe()?)
            .arg(test_name)
            .env(marker, &root)
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("APPDATA", root.join("config"))
            .status()?;
        let _ = std::fs::remove_dir_all(&root);
        assert!(status.success(), "{test_name} child exited with {status}");
        Ok(None)
    }

    fn fs207_prepare(root: &Path) -> Result<(std::path::PathBuf, std::path::PathBuf)> {
        use crate::permissions::{self, Change, Level};
        let config = root.join("config");
        let workspace = root.join("workspace");
        let global = config.join("lyon-rust").join(permissions::FILE);
        let project = permissions::project_path(&workspace);
        assert_eq!(permissions::global_path()?, global);
        std::fs::create_dir_all(global.parent().unwrap())?;
        std::fs::create_dir_all(project.parent().unwrap())?;
        std::fs::write(&global, b"{\"shell\":\"deny\"}\n")?;
        std::fs::write(&project, b"{\"shell\":\"allow\"}\n")?;
        permissions::set_trust(&workspace, true, &Change::default())?;
        assert!(permissions::trusted(&workspace)?);
        assert_eq!(permissions::load(&workspace, &Change::default())?.shell, Level::Deny);
        Ok((global, project))
    }

    fn fs207_open(root: &Path) -> Result<(tokio::runtime::Runtime, crate::Chat, State)> {
        use crate::permissions::{self, Change, Level};
        let workspace = root.join("workspace");
        let cli = Change::default();
        let loaded = permissions::load(&workspace, &cli)?;
        assert_eq!(loaded.shell, Level::Deny);
        let (rt, mut chat) = crate::commands::fixture_chat(
            &workspace,
            &workspace.join("sessions.db"),
            "http://127.0.0.1:1",
        )?;
        chat.settings.permissions = loaded;
        chat.settings.permission_cli = cli;
        let state = State {
            permissions: Some(PermissionPanel::open(&chat)),
            ..State::default()
        };
        assert_eq!(state.permissions.as_ref().unwrap().opened.shell, Level::Deny);
        Ok((rt, chat, state))
    }

    fn fs207_to_shell(state: &mut State) {
        for _ in 0..3 {
            assert!(matches!(key(state, KeyCode::Down), Action::None));
        }
        assert_eq!(state.selected, 4);
        assert_eq!(state.entries()[4].0, "shell");
    }

    #[test]
    fn fs207_project_draft_does_not_lift_global_deny_on_global_save() -> Result<()> {
        use crate::permissions::{self, Level, Permissions};
        let Some(root) = fs207_child(
            "fs207_project_draft_does_not_lift_global_deny_on_global_save",
            "LYON_TEST_FS207_PROJECT",
        )? else {
            return Ok(());
        };
        let (global, project) = fs207_prepare(&root)?;
        let (_rt, _chat, mut s) = fs207_open(&root)?;

        // Project Advanced: shell deny -> allow, then back without saving.
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::None));
        assert!(matches!(key(&mut s, KeyCode::Up), Action::None));
        assert!(matches!(key(&mut s, KeyCode::Up), Action::None));
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::None));
        assert_eq!(s.permissions.as_ref().unwrap().edit, Some(Scope::Project));
        assert_eq!(s.selected, 1);
        fs207_to_shell(&mut s);
        assert_eq!(s.entries()[4].1, "[deny]");
        assert!(matches!(key(&mut s, KeyCode::Char(' ')), Action::None));
        assert_eq!(s.entries()[4].1, "[allow]", "Project shell cycles deny -> allow");
        assert!(matches!(key(&mut s, KeyCode::Esc), Action::None));
        assert!(matches!(key(&mut s, KeyCode::Esc), Action::None));
        assert!(s.permissions.as_ref().unwrap().edit.is_none());
        assert!(s.permissions.as_ref().unwrap().book.is_none());
        assert_eq!(s.selected, 0, "back at the scopes with Project selected");
        assert_eq!(permissions::read(&project)?.shell, Some(Level::Allow), "Project was left unsaved");
        assert_eq!(permissions::read(&global)?.shell, Some(Level::Deny));

        // Switch to Global Advanced and save while its editor shows the Project draft.
        assert!(matches!(key(&mut s, KeyCode::Down), Action::None));
        assert_eq!(s.selected, 1);
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::None));
        assert!(matches!(key(&mut s, KeyCode::Up), Action::None));
        assert!(matches!(key(&mut s, KeyCode::Up), Action::None));
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::None));
        assert_eq!(s.permissions.as_ref().unwrap().edit, Some(Scope::Global));
        assert_eq!(s.selected, 1);
        fs207_to_shell(&mut s);
        assert_eq!(s.entries()[4].1, "[allow]", "Global shows the Project draft");
        let Action::Permissions(permissions, _notice, session) = key(&mut s, KeyCode::Enter) else {
            panic!("Global save through the panel must return Action::Permissions");
        };
        assert!(!session);
        assert_eq!(permissions.shell, Level::Deny, "Global save must not lift the global deny");
        let expected = Permissions {
            shell: Level::Deny,
            ..Permissions::default()
        };
        assert_eq!(
            Permissions::default().apply(&permissions::read(&global)?),
            expected,
            "the global file must keep its own shell deny"
        );
        assert_eq!(permissions::read(&project)?.shell, Some(Level::Allow), "Global save must not rewrite Project");
        Ok(())
    }

    #[test]
    fn fs207_deliberate_global_change_control_saves_global_file() -> Result<()> {
        use crate::permissions::{self, Level, Permissions};
        let Some(root) = fs207_child(
            "fs207_deliberate_global_change_control_saves_global_file",
            "LYON_TEST_FS207_GLOBAL_CONTROL",
        )? else {
            return Ok(());
        };
        let (global, project) = fs207_prepare(&root)?;
        let (_rt, _chat, mut s) = fs207_open(&root)?;

        assert!(matches!(key(&mut s, KeyCode::Down), Action::None));
        assert_eq!(s.selected, 1);
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::None));
        assert!(matches!(key(&mut s, KeyCode::Up), Action::None));
        assert!(matches!(key(&mut s, KeyCode::Up), Action::None));
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::None));
        assert_eq!(s.permissions.as_ref().unwrap().edit, Some(Scope::Global));
        assert_eq!(s.selected, 1);
        fs207_to_shell(&mut s);
        assert_eq!(s.entries()[4].1, "[deny]");
        assert!(matches!(key(&mut s, KeyCode::Char(' ')), Action::None));
        assert_eq!(s.entries()[4].1, "[allow]", "deliberate Global edit deny -> allow");
        let Action::Permissions(permissions, _notice, session) = key(&mut s, KeyCode::Enter) else {
            panic!("Global save through the panel must return Action::Permissions");
        };
        assert!(!session);
        assert_eq!(permissions.shell, Level::Allow, "a deliberate Global edit applies");
        let expected = Permissions {
            shell: Level::Allow,
            ..Permissions::default()
        };
        assert_eq!(
            Permissions::default().apply(&permissions::read(&global)?),
            expected,
            "a deliberate Global edit is written to the global file"
        );
        assert_eq!(permissions::read(&project)?.shell, Some(Level::Allow));
        Ok(())
    }

    #[test]
    fn fs207_session_draft_does_not_leak_into_global_save() -> Result<()> {
        use crate::permissions::{self, Level, Permissions};
        let Some(root) = fs207_child(
            "fs207_session_draft_does_not_leak_into_global_save",
            "LYON_TEST_FS207_SESSION_DRAFT",
        )? else {
            return Ok(());
        };
        let (global, project) = fs207_prepare(&root)?;
        let (_rt, _chat, mut s) = fs207_open(&root)?;

        assert!(matches!(key(&mut s, KeyCode::Down), Action::None));
        assert!(matches!(key(&mut s, KeyCode::Down), Action::None));
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::None));
        assert_eq!(s.permissions.as_ref().unwrap().edit, Some(Scope::Session));
        assert!(s.permissions.as_ref().unwrap().book.is_none());
        assert_eq!(s.selected, 1);
        fs207_to_shell(&mut s);
        assert_eq!(s.entries()[4].1, "[deny]");
        assert!(matches!(key(&mut s, KeyCode::Char(' ')), Action::None));
        assert_eq!(s.entries()[4].1, "[allow]", "Session draft shell deny -> allow");
        assert_eq!(s.permissions.as_ref().unwrap().values.shell, Level::Allow);
        assert!(matches!(key(&mut s, KeyCode::Esc), Action::None));
        assert!(s.permissions.as_ref().unwrap().edit.is_none());
        assert!(s.permissions.as_ref().unwrap().book.is_none());
        assert_eq!(s.selected, 2, "back at the scopes with Session selected");
        assert_eq!(permissions::read(&project)?.shell, Some(Level::Allow));
        assert_eq!(permissions::read(&global)?.shell, Some(Level::Deny));

        assert!(matches!(key(&mut s, KeyCode::Up), Action::None));
        assert_eq!(s.selected, 1);
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::None));
        assert!(matches!(key(&mut s, KeyCode::Up), Action::None));
        assert!(matches!(key(&mut s, KeyCode::Up), Action::None));
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::None));
        assert_eq!(s.permissions.as_ref().unwrap().edit, Some(Scope::Global));
        assert_eq!(s.selected, 1);
        fs207_to_shell(&mut s);
        assert_eq!(s.entries()[4].1, "[allow]", "Global shows the Session draft");
        let Action::Permissions(permissions, _notice, session) = key(&mut s, KeyCode::Enter) else {
            panic!("Global save through the panel must return Action::Permissions");
        };
        assert!(!session);
        assert_eq!(permissions.shell, Level::Deny, "Session draft must not lift the global deny");
        let expected = Permissions {
            shell: Level::Deny,
            ..Permissions::default()
        };
        assert_eq!(
            Permissions::default().apply(&permissions::read(&global)?),
            expected,
            "the global file must keep its own shell deny after a Session draft"
        );
        assert_eq!(permissions::read(&project)?.shell, Some(Level::Allow));
        Ok(())
    }

    #[test]
    fn fs207_session_save_writes_no_files_and_respects_global_deny() -> Result<()> {
        use crate::permissions::{Level, Permissions};
        let Some(root) = fs207_child(
            "fs207_session_save_writes_no_files_and_respects_global_deny",
            "LYON_TEST_FS207_SESSION_SAVE",
        )? else {
            return Ok(());
        };
        let (global, project) = fs207_prepare(&root)?;
        let global_before = std::fs::read(&global)?;
        let project_before = std::fs::read(&project)?;
        let (_rt, _chat, mut s) = fs207_open(&root)?;

        assert!(matches!(key(&mut s, KeyCode::Down), Action::None));
        assert!(matches!(key(&mut s, KeyCode::Down), Action::None));
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::None));
        assert_eq!(s.permissions.as_ref().unwrap().edit, Some(Scope::Session));
        fs207_to_shell(&mut s);
        assert!(matches!(key(&mut s, KeyCode::Char(' ')), Action::None));
        assert_eq!(s.entries()[4].1, "[allow]");
        let Action::Permissions(applied, _notice, session) = key(&mut s, KeyCode::Enter) else {
            panic!("Session save through the panel must return Action::Permissions");
        };
        assert!(session, "Session save is session-only");
        let expected = Permissions {
            shell: Level::Deny,
            ..Permissions::default()
        };
        assert_eq!(applied, expected, "global deny still floors the in-memory Session edit");
        assert_eq!(std::fs::read(&global)?, global_before, "Session save must not touch the global file");
        assert_eq!(std::fs::read(&project)?, project_before, "Session save must not touch the project file");
        Ok(())
    }

    #[test]
    fn permissions_rules_offer_global_choice_without_saving_rules() {
        for scope in 0..SCOPES.len() {
            let mut state =
                permissions_state(Path::new("."), Default::default(), Default::default());
            state.selected = scope;
            key(&mut state, KeyCode::Enter);
            assert!(state.entries()[0].1.contains("ON/OFF"));
            key(&mut state, KeyCode::Up);
            key(&mut state, KeyCode::Enter);
            let enabled = state.permissions.as_ref().unwrap().global_auto;
            assert_eq!(state.selected, usize::from(enabled));
            assert_eq!(
                state.entries()[state.selected].0,
                if enabled { "ON" } else { "OFF" }
            );
            key(&mut state, KeyCode::Down);
            assert!(matches!(key(&mut state, KeyCode::Esc), Action::None));
            assert_eq!(state.selected, 0);
            key(&mut state, KeyCode::Enter);
            key(&mut state, KeyCode::Down);
            let next = if enabled { "off" } else { "on" };
            assert!(
                matches!(key(&mut state, KeyCode::Enter), Action::Preview(command)
                if command == format!("/permissions global {next}"))
            );
        }
    }

    #[test]
    fn permissions_global_toggle_uses_explicit_state() {
        for (enabled, next) in [(false, "on"), (true, "off")] {
            let mut state = permissions_state(Path::new("."), Default::default(), Default::default());
            state.permissions.as_mut().unwrap().global_auto = enabled;
            key(&mut state, KeyCode::Up);
            assert_eq!(state.selected, SCOPES.len());
            assert!(matches!(key(&mut state, KeyCode::Enter), Action::Preview(command)
                if command == format!("/permissions global {next}")));
        }
    }

    #[test]
    fn permissions_panel_respects_global_deny_in_project_and_session() -> Result<()> {
        use crate::permissions::{Change, Level, Permissions};
        // Give just this test a private configuration root, not the other test threads.
        if std::env::var_os("LYON_TEST_PANEL_DENY").is_none() {
            let root = permissions_root("deny");
            let status = std::process::Command::new(std::env::current_exe()?)
                .arg("permissions_panel_respects_global_deny_in_project_and_session")
                .env("LYON_TEST_PANEL_DENY", &root)
                .env("XDG_CONFIG_HOME", &root)
                .env("APPDATA", &root)
                .status()?;
            std::fs::remove_dir_all(root)?;
            assert!(status.success());
            return Ok(());
        }
        let config = std::path::PathBuf::from(std::env::var_os("LYON_TEST_PANEL_DENY").unwrap());
        let global = config.join("lyon-rust/permissions.json");
        assert_eq!(crate::permissions::global_path()?, global);
        std::fs::create_dir(config.join("lyon-rust"))?;
        let root = permissions_root("deny-project");
        let values = Permissions {
            sandbox: crate::sandbox::SandboxPolicy::Off,
            shell: Level::Allow,
            ..Permissions::default()
        };
        crate::permissions::write(
            &global,
            &Permissions {
                sandbox: crate::sandbox::SandboxPolicy::ReadOnly,
                shell: Level::Deny,
                ..values
            },
        )?;
        for scope in [Scope::Session, Scope::Project] {
            let mut state = permissions_state(&root, Change::default(), values);
            let panel = state.permissions.as_mut().unwrap();
            panel.save(scope);
            let saved = panel.saved.take().unwrap().0;
            assert_eq!(saved.shell, Level::Deny);
            assert_eq!(saved.sandbox, crate::sandbox::SandboxPolicy::ReadOnly);
            panel.cli.shell = Some(Level::Allow);
            panel.save(scope);
            assert_eq!(panel.saved.take().unwrap().0.shell, Level::Allow);
        }
        assert_eq!(
            crate::permissions::read(&crate::permissions::project_path(&root))?.shell,
            Some(Level::Deny)
        );
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn permissions_panel_applies_the_session_and_writes_the_project_file() -> Result<()> {
        use crate::permissions::{Change, Level, Mode, Permissions};
        if std::env::var_os("LYON_TEST_PANEL_APPLY").is_none() {
            let config = permissions_root("apply-config");
            let status = std::process::Command::new(std::env::current_exe()?)
                .arg("permissions_panel_applies_the_session_and_writes_the_project_file")
                .env("LYON_TEST_PANEL_APPLY", "1")
                .env("XDG_CONFIG_HOME", &config)
                .env("APPDATA", &config)
                .status()?;
            std::fs::remove_dir_all(config)?;
            assert!(status.success());
            return Ok(());
        }
        let root = permissions_root("apply");
        let cli = Change {
            shell: Some(Level::Deny),
            ..Change::default()
        };
        let values = Permissions {
            mode: Mode::Plan,
            write: Level::Allow,
            shell: Level::Allow,
            ..Permissions::default()
        };
        let project = crate::permissions::project_path(&root);

        let mut s = permissions_state(&root, Change::default(), values);
        key(&mut s, KeyCode::Down);
        key(&mut s, KeyCode::Down);
        key(&mut s, KeyCode::Enter);
        assert_eq!(s.selected, 1);
        key(&mut s, KeyCode::Char(' '));
        let Action::Permissions(applied, notice, true) = key(&mut s, KeyCode::Enter) else {
            panic!("Session applies the edited values")
        };
        assert_eq!(
            applied,
            Permissions {
                mode: Mode::Auto,
                ..values
            }
        );
        assert_eq!(notice, "已应用会话权限（不写入文件）");
        assert!(
            s.permissions.is_none() && !project.exists(),
            "Session writes nothing"
        );

        let mut s = permissions_state(&root, cli, values);
        key(&mut s, KeyCode::Enter);
        key(&mut s, KeyCode::Up);
        key(&mut s, KeyCode::Up);
        key(&mut s, KeyCode::Enter);
        let Action::Permissions(loaded, notice, false) = key(&mut s, KeyCode::Enter) else {
            panic!("Project saves")
        };
        assert!(crate::permissions::trusted(&root)?);
        assert_eq!(loaded.write, Level::Allow);
        assert_eq!(
            notice,
            "已保存权限配置（Project）并应用 · read=allow write=deny shell=deny web=deny mcp=deny sandbox=read-only；命令行 --allow-* 参数优先于文件"
        );
        assert_eq!(
            Permissions::default().apply(&crate::permissions::read(&project)?),
            values,
            "all permission fields are written"
        );
        assert_eq!(
            loaded,
            crate::permissions::load(&root, &cli)?,
            "the files and the command line are folded again"
        );
        assert_eq!(
            loaded.shell,
            Level::Deny,
            "the command line wins over the file"
        );

        // The Global scope stores the same way wherever its file lives; the real
        // configuration directory is not touched here. These values are the user's
        // choices, made from the defaults this workspace opened on, so every field
        // moved from them is stored.
        let panel = PermissionPanel {
            book: None,
            global_auto: false,
            choosing_auto: false,
            workspace: root.clone(),
            cli,
            opened: crate::permissions::Permissions::default(),
            values,
            // mode, write and shell moved from the defaults: the Global scope's moves.
            global_edits: [true, false, true, true, false, false, false],
            edit: Some(Scope::Global),
            notice: None,
            saved: None,
        };
        let aside = root.join("aside").join(crate::permissions::FILE);
        let (loaded, notice) = panel.store(Scope::Global, &aside)?;
        assert_eq!(
            notice,
            "已保存权限配置（Global）并应用 · read=allow write=deny shell=deny web=deny mcp=deny sandbox=read-only；命令行 --allow-* 参数优先于文件"
        );
        assert_eq!(
            Permissions::default().apply(&crate::permissions::read(&aside)?),
            values
        );
        assert_eq!(loaded, crate::permissions::load(&root, &cli)?);
        std::fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn permissions_panel_applies_session_sandbox_off_on_enter() -> Result<()> {
        use crate::permissions::{Change, Permissions};
        use crate::sandbox::SandboxPolicy;
        if std::env::var_os("LYON_TEST_PANEL_SANDBOX_OFF").is_none() {
            let config = permissions_root("sandbox-off-config");
            let status = std::process::Command::new(std::env::current_exe()?)
                .arg("permissions_panel_applies_session_sandbox_off_on_enter")
                .env("LYON_TEST_PANEL_SANDBOX_OFF", "1")
                .env("XDG_CONFIG_HOME", &config)
                .env("APPDATA", &config)
                .status()?;
            std::fs::remove_dir_all(config)?;
            assert!(status.success());
            return Ok(());
        }
        let root = permissions_root("sandbox-off");
        let mut s = permissions_state(&root, Change::default(), Permissions::default());
        assert_eq!(
            s.permissions.as_ref().unwrap().values.sandbox,
            SandboxPolicy::WorkspaceWrite
        );
        key(&mut s, KeyCode::Down);
        key(&mut s, KeyCode::Down);
        key(&mut s, KeyCode::Enter);
        assert_eq!(s.permissions.as_ref().unwrap().edit, Some(Scope::Session));
        assert_eq!(s.selected, 1, "the mode field is highlighted first");
        let fields = s.permissions.as_ref().unwrap().fields();
        assert_eq!(fields.len(), 8, "{fields:?}");
        assert_eq!(fields[7].0, "sandbox");
        for _ in 0..6 {
            key(&mut s, KeyCode::Down);
        }
        assert_eq!(s.selected, 7, "the sandbox field");
        key(&mut s, KeyCode::Char(' '));
        assert_eq!(
            s.permissions.as_ref().unwrap().values.sandbox,
            SandboxPolicy::ReadOnly
        );
        key(&mut s, KeyCode::Char(' '));
        assert_eq!(
            s.permissions.as_ref().unwrap().values.sandbox,
            SandboxPolicy::Off
        );
        let Action::Permissions(applied, notice, true) = key(&mut s, KeyCode::Enter) else {
            panic!("Enter applies the session scope: {:?}", s.permissions.as_ref().unwrap().notice);
        };
        assert_eq!(applied.sandbox, SandboxPolicy::Off, "{applied:?}");
        assert_eq!(
            applied,
            Permissions {
                sandbox: SandboxPolicy::Off,
                ..Permissions::default()
            }
        );
        assert_eq!(notice, "已应用会话权限（不写入文件）");
        assert!(s.permissions.is_none() && s.selected == 0);
        assert!(
            !crate::permissions::project_path(&root).exists(),
            "Session writes nothing"
        );
        std::fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn permissions_panel_keeps_the_fields_open_when_the_file_cannot_be_written() -> Result<()> {
        use crate::permissions::{Change, Permissions};
        let root = permissions_root("refused");
        std::fs::write(root.join(".lyon"), "")?;
        let mut s = permissions_state(&root, Change::default(), Permissions::default());
        key(&mut s, KeyCode::Enter);
        key(&mut s, KeyCode::Up);
        key(&mut s, KeyCode::Up);
        key(&mut s, KeyCode::Enter);
        assert!(
            matches!(key(&mut s, KeyCode::Enter), Action::None),
            "a failed save keeps the panel"
        );
        let entries = s.entries();
        let panel = s.permissions.as_ref().unwrap();
        assert_eq!(panel.edit, Some(Scope::Project));
        let notice = panel.notice.as_deref().unwrap();
        assert!(notice.starts_with("保存失败："), "{notice}");
        let hint = panel.hint(&entries, 6, 0, 200);
        assert!(
            hint.starts_with(notice) && hint.ends_with("Esc 返回"),
            "{hint}"
        );
        assert!(matches!(key(&mut s, KeyCode::Up), Action::None));
        assert!(
            s.permissions.as_ref().unwrap().notice.is_none(),
            "the next key clears the notice"
        );
        assert!(matches!(key(&mut s, KeyCode::Esc), Action::None));
        key(&mut s, KeyCode::Esc);
        assert_eq!(s.permissions.as_ref().unwrap().edit, None);
        std::fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn update_sits_after_permissions_and_takes_check_as_its_only_argument() {
        let names: Vec<&str> = COMMANDS.iter().map(|(_, name, _)| *name).collect();
        let at = names
            .iter()
            .position(|name| *name == "/permissions")
            .unwrap();
        assert_eq!(names[at + 1], "/update");
        assert_eq!(COMMANDS[at + 1].2, "检查并更新 Lyon；/update check 只检查");
        assert_eq!(
            parse("/update", COMMANDS),
            Some((Command::Local("/update"), ""))
        );
        assert_eq!(
            parse("/update check", COMMANDS),
            Some((Command::Local("/update"), "check"))
        );
        let mut s = State::default();
        s.insert("/update");
        assert_eq!(
            s.entries()[s.selected].0,
            "/update",
            "the exact name ranks first"
        );
        assert!(matches!(
            key(&mut s, KeyCode::Enter),
            Action::Run(Command::Local("/update"))
        ));
    }

    #[test]
    fn profile_argument_rejects_incomplete_forms_before_touching_config() {
        let mut out = Screen::new(Vec::new(), false);
        let mut error = |argument: &str| {
            profile_argument(&mut out, argument, None)
                .err()
                .unwrap()
                .to_string()
        };
        let usage = "用法：/connect NAME | /connect default NAME | /connect remove NAME";
        assert_eq!(error(""), usage);
        assert_eq!(error("default two names"), "用法：/connect default NAME");
        assert_eq!(error("remove a b"), "用法：/connect remove NAME");
        assert!(
            String::from_utf8(out.writer.clone()).unwrap().is_empty(),
            "usage errors print nothing"
        );
    }

    #[test]
    fn themes_change_prompt_and_highlight_colors() {
        assert_eq!(Theme::parse(" Ocean "), Some(Theme::Ocean));
        assert_eq!(Theme::parse("MONO"), Some(Theme::Mono));
        assert_eq!(Theme::parse("default"), Some(Theme::Default));
        assert_eq!(Theme::parse("solarized"), None);
        assert_eq!(Theme::default(), Theme::Default);
        assert_eq!(Theme::Default.prompt(true), Some("\x1b[94m"));
        assert_eq!(Theme::Default.highlight(true), Some("\x1b[1;36m"));
        assert!(
            Theme::Ocean
                .prompt(true)
                .is_some_and(|code| code != "\x1b[94m")
        );
        assert!(Theme::Ocean.highlight(true).is_some());
        assert_eq!(Theme::Mono.prompt(true), None);
        assert_eq!(Theme::Mono.highlight(true), None);
        for theme in [Theme::Default, Theme::Ocean, Theme::Mono] {
            assert_eq!(theme.prompt(false), None);
            assert_eq!(theme.highlight(false), None);
        }
        let mut s = State::default();
        let mut output = Screen::new(Vec::new(), false);
        theme_command(&mut output, &mut s, "").unwrap();
        assert!(
            String::from_utf8(output.writer.clone())
                .unwrap()
                .contains("当前主题 default")
        );
        theme_command(&mut output, &mut s, "ocean").unwrap();
        assert_eq!(s.theme, Theme::Ocean);
        assert!(
            String::from_utf8(output.writer.clone())
                .unwrap()
                .contains("已切换主题 ocean")
        );
        assert_eq!(
            theme_command(&mut output, &mut s, "nope")
                .unwrap_err()
                .to_string(),
            "未知主题 nope；可选 edge · sigil · default · ocean · mono"
        );
        theme_command(&mut output, &mut s, "mono").unwrap();
        assert_eq!(s.theme, Theme::Mono);
        assert_eq!(s.theme.name(), "mono");
    }

    #[test]
    fn theme_picker_previews_candidate_and_only_enter_commits() {
        let mut out = Screen::new(Vec::new(), true);
        let mut s = State::default();
        // Bare `/theme` in a colorful session opens the picker at the committed theme.
        theme_command(&mut out, &mut s, "").unwrap();
        assert!(matches!(
            s.picker.as_ref().unwrap().kind,
            Pick::Setting("/themes", _)
        ));
        assert_eq!(s.selected, 0, "opens on the current theme");
        assert_eq!(s.display_theme(), Theme::Default);

        // Moving the cursor previews the candidate in both paint sites while the
        // committed theme, and the `当前` mark, stay where they were.
        key(&mut s, KeyCode::Down);
        assert_eq!(s.display_theme(), Theme::Ocean);
        assert_eq!(s.display_theme().prompt(true), Some("\x1b[38;5;39m"));
        let entries = s.entries();
        let mut rows = Vec::new();
        draw_rows(
            &mut rows,
            &entries,
            20,
            s.selected,
            true,
            s.display_theme(),
            64,
        )
        .unwrap();
        let text = String::from_utf8(rows).unwrap();
        assert!(text.contains("\x1b[1;38;5;51m[ocean]"), "{text:?}");
        assert!(text.contains(" default      当前"), "{text:?}");
        assert!(
            !text.contains("\x1b[1;36m"),
            "default's highlight is gone: {text:?}"
        );
        assert_eq!(s.theme, Theme::Default, "previewing never commits");

        // Esc closes and rolls the preview back to the committed theme.
        key(&mut s, KeyCode::Esc);
        assert!(s.picker.is_none());
        assert_eq!(s.theme, Theme::Default);
        assert_eq!(s.display_theme(), Theme::Default);
        assert_eq!(s.display_theme().prompt(true), Some("\x1b[94m"));

        // Ctrl+C leaves the committed theme alone too.
        theme_command(&mut out, &mut s, "").unwrap();
        key(&mut s, KeyCode::Down);
        assert_eq!(s.display_theme(), Theme::Ocean);
        s.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(s.picker.is_none() && s.theme == Theme::Default);

        // Enter runs the existing command, which is the only thing that commits.
        theme_command(&mut out, &mut s, "").unwrap();
        key(&mut s, KeyCode::Down);
        assert_eq!(s.theme, Theme::Default, "still only a preview");
        assert!(matches!(
            key(&mut s, KeyCode::Enter),
            Action::Preview(text) if text == "/themes ocean"
        ));
        assert_eq!(
            s.display_theme(),
            Theme::Default,
            "closed picker paints the commit"
        );
        theme_command(&mut out, &mut s, "ocean").unwrap();
        assert_eq!(s.theme, Theme::Ocean);
        assert_eq!(s.display_theme(), Theme::Ocean);

        // Reopening lands on the committed theme; mono previews without color.
        theme_command(&mut out, &mut s, "").unwrap();
        assert_eq!(s.selected, 1, "opens on ocean");
        key(&mut s, KeyCode::Down);
        assert_eq!(s.display_theme(), Theme::Mono);
        assert_eq!(s.display_theme().prompt(true), None);
        assert_eq!(s.theme, Theme::Ocean);
        key(&mut s, KeyCode::Esc);
        assert_eq!(s.theme, Theme::Ocean);

        // A filter with no match previews nothing and falls back to the commit.
        theme_command(&mut out, &mut s, "").unwrap();
        s.insert("zzz");
        assert!(s.entries().is_empty());
        assert_eq!(s.display_theme(), Theme::Ocean);
        for theme in [Theme::Default, Theme::Ocean, Theme::Mono] {
            assert_eq!(theme.prompt(false), None, "NO_COLOR never previews");
        }
    }

    #[test]
    fn help_panel_remembers_tab_and_row_and_takes_no_typing() {
        let general = vec![
            format!(
                "Lyon {} · 在终端读写代码、运行命令的编码助手",
                env!("CARGO_PKG_VERSION")
            ),
            "模型 slash-test · 推理 none · 思考 off".to_owned(),
            "工作目录 /tmp/lyon-help".to_owned(),
        ];
        let picker = Picker::help(
            HelpTab::General,
            general.clone(),
            help_lines(&State::default(), "/"),
            cheat_sheet(),
        );
        assert!(matches!(
            picker.kind,
            Pick::Help {
                tab: HelpTab::General,
                ..
            }
        ));
        let Pick::Help { tabs, .. } = &picker.kind else {
            panic!("help picker");
        };
        assert_eq!(tabs[0], general);
        assert_eq!(
            tabs[1].len(),
            COMMANDS.len(),
            "commands tab lists everything"
        );
        assert_eq!(tabs[2], cheat_sheet(), "shortcuts tab is the cheat sheet");
        let mut s = State {
            picker: Some(picker),
            ..State::default()
        };
        let tab = |s: &State| match &s.picker.as_ref().unwrap().kind {
            Pick::Help { tab, .. } => *tab,
            _ => panic!("help picker"),
        };
        // Logical rows: `entries()` wraps them by the terminal running the test.
        let row = |s: &State, at: usize| s.picker.as_ref().unwrap().items[at].label.clone();
        assert_eq!(tab(&s), HelpTab::General);
        assert_eq!(row(&s, 0), general[0]);
        assert!(
            s.candidates().is_empty(),
            "the panel replaces the slash menu"
        );

        // Left/Right/Tab switch tabs from the first row; Shift+Tab does not.
        key(&mut s, KeyCode::Down);
        key(&mut s, KeyCode::Down);
        assert_eq!(s.selected, 2);
        assert!(matches!(key(&mut s, KeyCode::Tab), Action::None));
        assert_eq!(tab(&s), HelpTab::Commands);
        assert_eq!(s.selected, 0, "a switch starts the tab from its first row");
        assert_eq!(row(&s, 0), "/help  本地命令帮助；/help 关键词 筛选");
        key(&mut s, KeyCode::Tab);
        assert_eq!(tab(&s), HelpTab::Shortcuts);
        assert_eq!(row(&s, 0), "快捷键");
        key(&mut s, KeyCode::Tab);
        assert_eq!(tab(&s), HelpTab::General, "Tab wraps back to general");
        key(&mut s, KeyCode::Left);
        assert_eq!(tab(&s), HelpTab::Shortcuts, "Left wraps to shortcuts");
        key(&mut s, KeyCode::Right);
        assert_eq!(tab(&s), HelpTab::General);
        s.key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
        assert_eq!(tab(&s), HelpTab::General, "Shift+Tab is not a tab switch");

        // Typing is ignored as in agy: no filter, no draft, and characters,
        // Backspace and Ctrl+U all leave the highlighted row alone.
        key(&mut s, KeyCode::Down);
        s.insert("zzz");
        key(&mut s, KeyCode::Char('z'));
        key(&mut s, KeyCode::Backspace);
        s.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(s.selected, 1);
        assert_eq!(s.picker.as_ref().unwrap().items.len(), general.len());
        assert!(s.picker.as_ref().unwrap().query.is_empty() && s.draft.is_empty());
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::None));
        assert!(
            s.picker.is_some(),
            "Enter neither runs nor closes the panel"
        );

        // Esc closes quietly and leaves the tab and row for the next `/help`.
        assert!(matches!(key(&mut s, KeyCode::Esc), Action::None));
        assert!(s.picker.is_none() && s.draft.is_empty() && s.history.is_empty());
        assert_eq!((s.help_tab, s.help_row), (HelpTab::General, 1));
        open_help(&mut s, None);
        assert_eq!(tab(&s), HelpTab::General);
        assert_eq!(s.selected, 1, "reopens on the remembered row");
        assert_eq!(
            row(&s, 0),
            general[0],
            "general is still the open tab's text"
        );
        // A remembered row past what the width wraps is clamped to the last row.
        s.help_row = usize::MAX;
        open_help(&mut s, None);
        let count = s.entries().len();
        assert!(matches!(key(&mut s, KeyCode::Char('z')), Action::None));
        assert_eq!(s.selected, count - 1);
        // Ctrl+C remembers too, and switching away and back starts from row zero.
        key(&mut s, KeyCode::Tab);
        key(&mut s, KeyCode::Down);
        s.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(s.picker.is_none());
        assert_eq!((s.help_tab, s.help_row), (HelpTab::Commands, 1));
        open_help(&mut s, None);
        assert_eq!(tab(&s), HelpTab::Commands);
        assert_eq!(s.selected, 1);
        key(&mut s, KeyCode::Right);
        key(&mut s, KeyCode::Left);
        assert_eq!((tab(&s), s.selected), (HelpTab::Commands, 0));
        assert_eq!(row(&s, 1), "/exit  退出");

        // The footer names the open tab at every width and with no room for rows.
        assert_eq!(
            help_hint(HelpTab::Commands, None, 61),
            "命令帮助 general [commands] shortcuts ←/→/Tab 切换 · Esc 返回"
        );
        assert_eq!(
            help_hint(HelpTab::Shortcuts, None, 23),
            "[shortcuts] ←/→/Tab 切换 · Esc 返回"
        );
        assert_eq!(
            help_hint(HelpTab::Commands, None, 60),
            "[commands] ←/→/Tab 切换 · Esc 返回"
        );
        let exit = [("/exit  退出".to_owned(), String::new())];
        assert_eq!(
            s.picker.as_ref().unwrap().hint(&exit, 0, 0, 0, 0),
            "[commands] · /exit  退出 · Esc 返回"
        );
        let entries = s.entries();
        assert!(
            s.picker
                .as_ref()
                .unwrap()
                .hint(&entries, 1, 6, 6, 0)
                .contains("[commands]")
        );

        let preview = help_general(None);
        assert_eq!(
            preview[0],
            format!(
                "Lyon {} · 在终端读写代码、运行命令的编码助手",
                env!("CARGO_PKG_VERSION")
            )
        );
        assert!(preview.iter().any(|line| line.contains("未连接")));
        assert!(preview.iter().any(|line| line.contains("预览模式")));
        assert!(
            !preview.iter().any(|line| line.contains("快捷键")),
            "? is live only"
        );
        assert_eq!(HelpTab::General.step(false), HelpTab::Shortcuts);
        assert_eq!(HelpTab::Shortcuts.step(true), HelpTab::General);
        assert_eq!(HelpTab::Commands.strip(), "general [commands] shortcuts");
    }

    #[test]
    fn thinking_notices_become_transcript_lines() {
        let mut out = Screen::new(Vec::new(), false);
        let mut status = String::new();
        let mut reply = Reply::default();
        for event in [
            Update::Thinking("让我".into()),
            Update::Thinking("看看\n第二行".into()),
            Update::Thought(std::time::Duration::from_millis(320).into()),
        ] {
            reply.update(&mut out, event, &mut status).unwrap();
        }
        let rendered = String::from_utf8(out.writer).unwrap();
        assert!(
            rendered.starts_with("▾ 思考 · 0.3s · ")
                && rendered.ends_with("tokens\r\n  让我看看\r\n  第二行\r\n"),
            "unexpected thought output: {rendered:?}"
        );
        assert_eq!(classify("◐ 写代码"), Notice::Line("◐ 写代码".into()));
        assert_eq!(classify("Working · 3s elapsed"), Notice::Ignore);
        assert_eq!(
            classify("Tool write_file completed"),
            Notice::Status("Tool write_file completed".into())
        );
        assert_eq!(
            classify("Compacting conversation"),
            Notice::Status("Compacting conversation".into())
        );
    }

    #[test]
    fn shift_tab_cycles_and_question_opens_the_cheat_sheet_only_live() {
        use crate::Execution;
        let back_tab = |s: &mut State| s.key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
        let question = |s: &mut State| s.key(KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE));
        assert!(next_mode(Execution::Auto) == Execution::AcceptEdits);
        assert!(next_mode(Execution::AcceptEdits) == Execution::Plan);
        assert!(next_mode(Execution::Plan) == Execution::Auto);
        assert_eq!(crate::label(Execution::AcceptEdits), "accept-edits");

        let mut preview = State::default();
        assert!(matches!(back_tab(&mut preview), Action::None));
        assert!(matches!(question(&mut preview), Action::None));
        assert_eq!(preview.draft, "?", "preview types the key");
        assert!(matches!(back_tab(&mut preview), Action::None));

        let mut s = State {
            live: true,
            ..State::default()
        };
        for _ in 0..3 {
            assert!(matches!(back_tab(&mut s), Action::CycleMode));
        }
        assert!(
            matches!(question(&mut s), Action::CheatSheet),
            "an empty draft opens the cheat sheet"
        );
        assert!(
            s.draft.is_empty() && s.cursor == 0,
            "the key is never typed"
        );
        assert!(
            matches!(
                s.key(KeyEvent::new(KeyCode::Char('?'), KeyModifiers::ALT)),
                Action::None
            ),
            "Alt+? is not the shortcut"
        );
        assert!(s.draft.is_empty(), "nor is it text");
        assert!(matches!(
            s.key(KeyEvent::new(KeyCode::Char('?'), KeyModifiers::CONTROL)),
            Action::None
        ));
        s.insert("ab");
        assert!(matches!(question(&mut s), Action::None));
        assert_eq!(s.draft, "ab?", "a non-empty draft takes `?` as text");
        assert!(
            matches!(back_tab(&mut s), Action::CycleMode),
            "no menu is open, so the mode still cycles"
        );
        s.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        s.insert("/he");
        assert_eq!(s.menu(), Some(Menu::Slash));
        assert!(matches!(back_tab(&mut s), Action::None), "the menu wins");
        assert!(matches!(question(&mut s), Action::None));
        assert_eq!(s.draft, "/he?");
        // A mention menu with no match is still a menu: Shift+Tab waits for it.
        let root = std::env::temp_dir().join(format!("lyon-backtab-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let mut mentioning = State {
            live: true,
            tools: Some(crate::tools::Tools::new(&root, false, false).unwrap()),
            ..State::default()
        };
        mentioning.insert("@nothing");
        let menu = mentioning.menu();
        assert!(matches!(menu, Some(Menu::Mention { .. })), "{menu:?}");
        assert_eq!(mentioning.count(&menu), 0);
        assert!(matches!(back_tab(&mut mentioning), Action::None));
        assert_eq!(mentioning.draft, "@nothing", "the draft is kept");
        drop(mentioning);
        std::fs::remove_dir_all(&root).unwrap();
        let (mut approving, _) = approval();
        assert!(matches!(back_tab(&mut approving), Action::None));
    }

    #[test]
    fn cheat_sheet_is_printed_as_dim_transcript_lines() {
        let rows = cheat_sheet();
        assert_eq!(rows[0], "快捷键");
        assert_eq!(
            rows[1],
            "Shift+Tab  切换执行模式 auto → accept-edits → plan"
        );
        assert_eq!(rows.len(), CHEAT_SHEET.len() + 1);
        for (keys, text) in CHEAT_SHEET {
            assert!(rows.contains(&format!("{keys}  {text}")), "{keys}");
        }
        for keys in ["Ctrl+R", "F6", "Tab", "PgUp/PgDn", "Ctrl+C", "@", "/"] {
            assert!(
                rows.iter().any(|row| row.starts_with(&format!("{keys}  "))),
                "{keys}"
            );
        }
        let mut out = Screen::new(Vec::new(), true);
        for text in cheat_sheet() {
            line(&mut out, &text).unwrap();
        }
        let text = String::from_utf8(out.writer).unwrap();
        assert!(text.starts_with("\x1b[2m· 快捷键\x1b[0m\r\n\x1b7\x1b[2m· Shift+Tab  切换"));
        assert!(text.contains("\x1b[2m· Ctrl+C  取消当前任务；空闲时退出\x1b[0m\r\n\x1b7"));
        assert_eq!(out.lines.len(), rows.len());
        assert!(out.lines.iter().all(|row| row.ends_with('\n')));
    }

    #[test]
    fn thinking_soft_wraps_without_copying_rails() {
        for width in [1usize, 6, 7, 10, 20, 40] {
            let mut out = Screen::new(Vec::new(), false);
            out.width = width;
            out.expanded = true;
            let mut reply = Reply::default();
            let mut status = String::new();
            let mut expected = String::new();
            for chunk in ["0123456789ABCDEFGHIJ", "KLMN", "\nz", "中中中中中中中中中中", "文",
                          "short", "ab\n", &"a".repeat(width*2+1), "x\n\ny", &"中".repeat(width),
                          &"🙂汉字 mixed".repeat(4), "end\n"] {
                reply.update(&mut out, Update::Thinking(chunk.into()), &mut status).unwrap();
                assert_eq!(status, "思考中");
                expected.push_str(chunk);
            }
            reply.finish(&mut out).unwrap();
            let body = String::from_utf8(out.writer).unwrap().replace("\r\n", "\n");
            let unindented: String = body
                .lines()
                .skip(1)
                .map(|l| l.strip_prefix("  ").unwrap_or(l))
                .collect::<Vec<_>>()
                .join("\n")
                + "\n";
            assert_eq!(unindented, expected, "{width}: {body:?}");
            assert!(!body.contains('│'));
            for line in expected.lines() {
                let (count, starts) = line_rows(line, width);
                assert_eq!(count.max(1), starts.len());
                for (i, &start) in starts.iter().enumerate() {
                    let segment = &line[start..starts.get(i+1).copied().unwrap_or(line.len())];
                    assert!(segment.width() <= width || segment.graphemes(true).count() == 1);
                }
            }
        }
    }

    #[test]
    fn copy_modes_targets_and_transports() {
        use serde_json::json;
        let mut out = Screen::new(Vec::new(), true);
        for cmd in ["off", "", "classic", "clean", "on", "status"] {
            assert_eq!(copy_mode(cmd), "完整复制排版：开");
            out.forget();
        }
        assert!(copy_mode("on status").contains("用法"));
        let raw = "intro\r\n```sh\r\n\tcmd  \r\n```\r\n";
        let msgs = [json!({"role":"assistant","content":raw,"lyon_thinking":"old"}),
            json!({"role":"user","content":"prompt"}),
            json!({"role":"assistant","lyon_thinking":"plan","tool_calls":[{}]}),
            json!({"role":"tool","content":"private"}),
            json!({"role":"assistant","lyon_thinking":"check  ","content":raw}),
            json!({"role":"assistant","content":"stopped","lyon_interruption":true})];
        for (arg, expected) in [("last",raw), ("",raw), ("code","\tcmd  "), ("thinking","check  "), ("all",&*format!("plan\n\ncheck  \n\n{raw}"))] {
            assert_eq!(copy_payload(&msgs, arg, true).unwrap(), expected);
        }
        assert_eq!(copy_payload(&msgs, "all", false).unwrap(),raw);
        for arg in ["thinking", "last code", "0", "+1"] { assert!(copy_payload(&msgs,arg,false).is_err()); }
        for bad in ["\x1b", "\x00", "\r", "\u{9b}"] {
            assert!(copy_payload(&[json!({"role":"assistant","content":format!("text{bad}")})],"last",true).is_err());
        }
        let mut sink = Vec::new();
        assert!(copy_to(&mut sink,raw,"off",true,true, |_| panic!()).is_err());
        copy_to(&mut sink,raw,"auto",true,true, |s| s == raw).unwrap();
        assert!(sink.is_empty());
        copy_to(&mut sink,"abc","auto",false,true, |_| panic!()).unwrap();
        assert!(sink.starts_with(b"\x1b]52;c;YWJj"));
        sink.clear();
        assert!(copy_to(&mut sink,&"a".repeat(74001),"auto",true,true, |_| false).is_err());
        assert!(sink.is_empty());
        copy_to(&mut sink,&"a".repeat(74000),"auto",true,true, |_| false).unwrap();
    }

    #[test]
    fn clean_partial_stream_does_not_save_on_pending_wrap() {
        let mut out = Screen::new(Vec::new(), true);
        out.width = 20;
        let mut reply = Reply::default();
        let chunk = "a".repeat(18);
        reply.write(&mut out, &chunk).unwrap();
        assert_eq!(out.column, 19);
        reply.write(&mut out, "b  ").unwrap();
        reply.write(&mut out, "c\n").unwrap();
        reply.finish(&mut out).unwrap();
        assert!(out.lines[1].ends_with('\n'));
        assert_eq!(strip_ansi_line(&out.lines[1]), format!("  {chunk}b  c"));
        assert!(String::from_utf8(out.writer).unwrap().contains("ab"));
    }

    #[test]
    fn clean_thought_header_before_unbroken_body() {
        let body = "Thinking about ".to_owned() + &"x".repeat(125);
        let mut out = Screen::new(Vec::new(), true);
        out.expanded = true;
        out.width = 20;
        let mut reply = Reply::default();
        let mut status = String::new();
        for c in body.chars() { reply.update(&mut out,Update::Thinking(c.to_string()),&mut status).unwrap(); }
        reply.update(&mut out, Update::Thought(std::time::Duration::from_millis(3200).into()), &mut status).unwrap();
        reply.finish(&mut out).unwrap();
        let ansi = regex::Regex::new("\x1b\\[[0-9;]*m").unwrap();
        let joined = out.lines.iter().cloned().collect::<String>();
        let plain = ansi.replace_all(&joined, "");
        assert!(
            plain.starts_with("▾ 思考 · 3.2s · ") && plain.ends_with(&format!("tokens\n  {body}\n")),
            "unexpected thought block: {plain:?}"
        );
    }

    #[test]
    fn copy_selects_the_nth_reply_and_rejects_bad_counts() {
        use serde_json::json;
        let usage = "用法：/copy [last|code|thinking|all|N|file [N]]";
        assert_eq!(copy_index("").unwrap(), 1);
        assert_eq!(copy_index(" 3 ").unwrap(), 3);
        for bad in ["0", "x", "-1", "1.5", "99999999999999999999999"] {
            assert_eq!(copy_index(bad).unwrap_err().to_string(), usage, "{bad}");
        }
        let messages = [
            json!({"role": "user", "content": "q1"}),
            json!({"role": "assistant", "content": "first"}),
            json!({"role": "user", "content": "q2"}),
            json!({"role": "assistant", "content": ""}),
            json!({"role": "assistant", "content": "middle"}),
            json!({"role": "assistant"}),
            json!({"role": "tool", "content": "not a reply"}),
            json!({"role": "assistant", "content": "last"}),
            json!({"role":"assistant","content":"正在检查…","tool_calls":[{"id":"step"}]}),
            json!({"role":"assistant","content":"工具执行后回合中止。","lyon_interruption":"cancelled"}),
            json!({"role":"assistant","content":"  \n"}),
        ];
        assert_eq!(nth_reply(&messages, 1), Some("last"));
        assert_eq!(nth_reply(&messages, 2), Some("middle"));
        assert_eq!(nth_reply(&messages, 3), Some("first"));
        assert_eq!(nth_reply(&messages, 4), None);
        assert_eq!(nth_reply(&[], 1), None);
        let raw = "\x1b[1m中文🙂\x1b[0m\r\n\r\n```py\n\tif x:\n    print('a  b')\n```\n| a | b |\n";
        assert_eq!(sanitize_paste(raw,true), "中文🙂\n\n```py\n\tif x:\n    print('a  b')\n```\n| a | b |\n");
    }

    /// The programs are `#!/bin/sh` scripts with an execute bit, run and killed as a
    /// Unix process: a Windows clipboard has none of these to try.
    #[cfg(unix)]
    #[test]
    fn local_copy_tries_each_program_in_order_and_gives_up_on_silent_ones() {
        use std::os::unix::fs::PermissionsExt as _;
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "lyon-clip-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&root).unwrap();
        let script = |name: &str, body: String| {
            let path = root.join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        };
        let text = "第一行\nsecond line ✓";
        let stored = root.join("stored");
        let store = script("store.sh", format!("cat > '{}'", stored.display()));
        let fail = script("fail.sh", "cat > /dev/null\nexit 3".to_owned());
        let pid_file = root.join("pid");
        let stuck = script(
            "stuck.sh",
            format!("echo $$ > '{}'\nexec sleep 5", pid_file.display()),
        );
        let serving = script("serving.sh", "cat > /dev/null\nexec sleep 5".to_owned());
        fn word(path: &Path) -> &str {
            path.to_str().unwrap()
        }
        let store = [word(&store)];
        let fail = [word(&fail)];
        let stuck = [word(&stuck)];
        let serving = [word(&serving)];
        let missing = ["/nonexistent/lyon-clip-nope"];

        assert_eq!(copy_with(&missing, text), Clip::Missing);
        assert_eq!(copy_with(&fail, text), Clip::Exited(false));
        assert_eq!(copy_with(&store, text), Clip::Exited(true));
        assert_eq!(std::fs::read_to_string(&stored).unwrap(), text);
        assert!(local_copy(text, &[&store]));
        assert!(!local_copy(text, &[&missing, &fail]), "nothing accepted it");
        std::fs::remove_file(&stored).unwrap();
        assert!(
            local_copy(text, &[&missing, &fail, &store]),
            "the next candidate is used after a failure"
        );
        assert_eq!(std::fs::read_to_string(&stored).unwrap(), text);

        let big = "x".repeat(70 * 1024);
        let started = std::time::Instant::now();
        assert_eq!(
            copy_with(&stuck, &big),
            Clip::Stuck,
            "a program that never reads its stdin is given up on"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(3),
            "{:?}",
            started.elapsed()
        );
        let pid = rustix::process::Pid::from_raw(
            std::fs::read_to_string(&pid_file)
                .unwrap()
                .trim()
                .parse::<i32>()
                .unwrap(),
        )
        .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while rustix::process::test_kill_process(pid).is_ok()
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            rustix::process::test_kill_process(pid).is_err(),
            "the program that never read its stdin was killed"
        );

        // A program that takes the text and keeps running serves the clipboard.
        assert_eq!(copy_with(&serving, text), Clip::Serving);
        assert!(local_copy(text, &[&serving]));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn terminal_title_follows_the_status_bar_only_once_enabled() {
        let mut out = Vec::new();
        let mut state = State {
            status: "思考中".into(),
            idle: "idle label".into(),
            ..State::default()
        };
        draw_title(&mut out, &mut state).unwrap();
        assert!(out.is_empty(), "off by default: nothing is written");
        state.title = true;
        draw_title(&mut out, &mut state).unwrap();
        assert_eq!(out, "\x1b]0;Lyon · 思考中\x07".as_bytes().to_vec());
        let first = out.len();
        draw_title(&mut out, &mut state).unwrap();
        assert_eq!(out.len(), first, "an unchanged status does not repeat");
        state.status.clear();
        draw_title(&mut out, &mut state).unwrap();
        assert!(out.ends_with("\x1b]0;Lyon · idle label\x07".as_bytes()));
        state.status = "⠋ 3s · 调用工具\x07];rm -rf /\x1b[2J\n\tline".into();
        draw_title(&mut out, &mut state).unwrap();
        let text = String::from_utf8(out.clone()).unwrap();
        assert_eq!(
            text.rsplit("\x1b]0;").next(),
            Some("Lyon · ⠋ 3s · 调用工具];rm -rf /[2J  line\x07"),
            "control codes cannot terminate or forge the sequence"
        );
        assert_eq!(text.matches('\x07').count(), 3, "one terminator per title");
        assert_eq!(text.matches("\x1b]0;").count(), 3);
        state.title = false;
        state.status = "changed again".into();
        draw_title(&mut out, &mut state).unwrap();
        assert_eq!(out.len(), text.len(), "nothing once off");
        assert_eq!(
            title_text(&"x".repeat(500)),
            format!("Lyon · {}", "x".repeat(500))
        );
        assert_eq!(
            clip(&title_text(&"中".repeat(500)), 200).width(),
            199,
            "seven prefix cells plus 96 double-width characters; one more overflows"
        );

        let mut screen = Screen::new(Vec::new(), true);
        let mut state = State::default();
        let usage = title_command(&mut screen, &mut state, "x", true)
            .unwrap_err()
            .to_string();
        assert_eq!(usage, "用法：/title on|off");
        title_command(&mut screen, &mut state, "", true).unwrap();
        assert!(!state.title);
        title_command(&mut screen, &mut state, "on", true).unwrap();
        assert!(state.title);
        state.status = "back".into();
        let (lines, column, written) = (screen.lines.len(), screen.column, screen.writer.len());
        draw_title(&mut screen, &mut state).unwrap();
        assert_eq!(
            (screen.lines.len(), screen.column),
            (lines, column),
            "titles bypass the screen: no row, no cursor move"
        );
        assert_eq!(
            &screen.writer[written..],
            "\x1b]0;Lyon · back\x07".as_bytes(),
            "the sequence goes straight to the terminal"
        );
        title_command(&mut screen, &mut state, "off", true).unwrap();
        assert!(!state.title && state.title_text.is_empty());
        // `line()` ends with a save-cursor; read the screen without it.
        let shown = |screen: &Screen<Vec<u8>>| {
            String::from_utf8(screen.writer.clone())
                .unwrap()
                .replace("\x1b7", "")
        };
        assert!(
            screen.writer[written + "\x1b]0;Lyon · back\x07".len()..].starts_with(b"\x1b]0;\x07"),
            "off clears the title the terminal is showing"
        );
        assert!(shown(&screen).ends_with("· 已关闭终端标题。\x1b[0m\r\n"));
        assert_eq!(shown(&screen).matches("\x1b]0;\x07").count(), 1);
        title_command(&mut screen, &mut state, "off", true).unwrap();
        assert_eq!(
            shown(&screen).matches("\x1b]0;\x07").count(),
            1,
            "nothing had been emitted since, so the title is not cleared again"
        );
        title_command(&mut screen, &mut state, "", true).unwrap();
        assert!(
            shown(&screen).ends_with("终端标题：off。用法：/title on|off\x1b[0m\r\n"),
            "the bare command reports the state"
        );
        title_command(&mut screen, &mut state, "on", true).unwrap();
        draw_title(&mut screen, &mut state).unwrap();
        assert!(
            screen.writer.ends_with("\x1b]0;Lyon · back\x07".as_bytes()),
            "on again re-emits after the clear"
        );

        let mut plain = Screen::new(Vec::new(), false);
        let mut state = State::default();
        assert_eq!(
            title_command(&mut plain, &mut state, "on", false)
                .unwrap_err()
                .to_string(),
            "纯文本模式不支持终端标题。"
        );
        assert!(!state.title && plain.writer.is_empty());
        draw_title(&mut plain, &mut state).unwrap();
        assert!(plain.writer.is_empty(), "plain mode never writes a title");
    }

    #[test]
    fn job_headlines_goal_prompt_and_titles() {
        assert_eq!(headline("第一行\t有制表符\r\n第二行"), "第一行 有制表符");
        assert_eq!(headline(&"长".repeat(70)), format!("{}…", "长".repeat(60)));
        assert_eq!(headline("  \n"), "");
        assert_eq!(session_title(" \n"), "新会话");
        assert_eq!(session_title("修复登录"), "修复登录");
        assert_eq!(
            Job::SideQuestion {
                prompt: "为什么不？\n后续".to_owned()
            }
            .headline(),
            "旁问：为什么不？"
        );
        assert_eq!(
            Job::Plan {
                id: "x".to_owned(),
                prompt: "设计缓存".to_owned(),
            }
            .headline(),
            "规划：设计缓存"
        );
        let review = Job::Review {
            id: String::new(),
            root: ".".into(),
        };
        assert_eq!(review.headline(), "审查当前改动");
        assert_eq!(review.label(), "审查中");
        let boost = Job::Boost {
            id: "x".to_owned(),
            prompt: crate::commands::boost_prompt("整理测试"),
            effort: None,
        };
        assert_eq!(
            boost.headline(),
            "推进：整理测试",
            "the task alone is the headline"
        );
        assert_eq!(boost.label(), "推进中");
        assert_eq!(Job::Compact { id: "x".to_owned() }.headline(), "压缩会话");
        let goal = goal_prompt("发布 1.0");
        assert!(goal.starts_with("【目标】发布 1.0\n"));
        assert_eq!(headline(&goal), "【目标】发布 1.0");
        assert_eq!(
            Job::Plan {
                id: String::new(),
                prompt: String::new(),
            }
            .label(),
            "规划中"
        );
        assert_eq!(
            Job::SideQuestion {
                prompt: String::new()
            }
            .label(),
            "旁问中"
        );
        assert_eq!(
            Job::Turn {
                id: String::new(),
                prompt: String::new()
            }
            .label(),
            "思考中"
        );
    }

    /// A loopback model that notes every request body and answers each with one plain
    /// assistant message, so a test can read what an engine sent.
    struct Recorder {
        url: String,
        bodies: std::sync::mpsc::Receiver<serde_json::Value>,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    impl Recorder {
        fn new() -> Self {
            use std::sync::atomic::{AtomicBool, Ordering};
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let url = format!("http://{}/v1", listener.local_addr().unwrap());
            let (send, bodies) = std::sync::mpsc::channel();
            let stop = std::sync::Arc::new(AtomicBool::new(false));
            let stopped = stop.clone();
            std::thread::spawn(move || {
                while !stopped.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((socket, _)) => {
                            let send = send.clone();
                            std::thread::spawn(move || record(socket, send));
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            std::thread::sleep(std::time::Duration::from_millis(2));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self { url, bodies, stop }
        }

        /// The next request body, within a generous deadline.
        fn body(&self) -> serde_json::Value {
            self.bodies
                .recv_timeout(std::time::Duration::from_secs(20))
                .unwrap()
        }

        /// The user message of the last turn in `body`.
        fn last_user(body: &serde_json::Value) -> &str {
            body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .rev()
                .find(|message| message["role"] == "user")
                .and_then(|message| message["content"].as_str())
                .unwrap()
        }
    }

    impl Drop for Recorder {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Reads one request off `socket`, hands its JSON body to `send`, and answers it.
    fn record(mut socket: std::net::TcpStream, send: std::sync::mpsc::Sender<serde_json::Value>) {
        use std::io::{Read, Write};
        socket
            .set_read_timeout(Some(std::time::Duration::from_secs(20)))
            .unwrap();
        let mut bytes = Vec::new();
        let header_end = loop {
            let mut buf = [0; 2048];
            let Ok(n) = socket.read(&mut buf) else {
                return;
            };
            if n == 0 {
                return;
            }
            bytes.extend_from_slice(&buf[..n]);
            if let Some(pos) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let header = String::from_utf8_lossy(&bytes[..header_end]);
        let length: usize = header
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse().unwrap())
            })
            .unwrap();
        while bytes.len() < header_end + length {
            let mut buf = [0; 2048];
            let Ok(n) = socket.read(&mut buf) else {
                return;
            };
            if n == 0 {
                return;
            }
            bytes.extend_from_slice(&buf[..n]);
        }
        let Ok(body) = serde_json::from_slice(&bytes[header_end..header_end + length]) else {
            return;
        };
        if send.send(body).is_err() {
            return;
        }
        let reply = serde_json::json!({
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "好的"}, "finish_reason": "stop"}]
        })
        .to_string();
        let _ = write!(
            socket,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
            reply.len()
        );
    }

    /// A directory below the temp dir for this test, named after what it holds.
    fn scratch(what: &str) -> std::path::PathBuf {
        let path =
            std::env::temp_dir().join(format!("lyon-terminal-{what}-{}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn swarm_queues_one_localized_turn_and_rejects_empty_or_full() -> Result<()> {
        assert_eq!(
            parse("/swarm task", COMMANDS),
            Some((Command::Swarm, "task"))
        );
        let root = scratch("swarm");
        let (rt, mut chat) =
            crate::commands::fixture_chat(&root, &root.join("sessions.db"), "http://127.0.0.1:1")?;
        let mut queue = std::collections::VecDeque::new();
        let mut out = Screen::new(Vec::new(), false);
        chat.settings.files.push("notes.txt".into());
        assert_eq!(
            swarm(&mut out, &mut chat, &mut BoundSchedule::new(), &mut queue, "  ")
                .unwrap_err()
                .to_string(),
            "用法：/swarm 任务"
        );
        for _ in 0..8 {
            queue.push_back(Job::Compact { id: "x".into() });
        }
        assert_eq!(
            swarm(&mut out, &mut chat, &mut BoundSchedule::new(), &mut queue, "task")
                .unwrap_err()
                .to_string(),
            "队列已满（8）"
        );
        assert!(chat.id.is_none() && !chat.settings.files.is_empty() && out.writer.is_empty());
        queue.clear();
        swarm(&mut out, &mut chat, &mut BoundSchedule::new(), &mut queue, " 整理测试 ")?;
        assert_eq!(std::str::from_utf8(&out.writer)?, "\r\n▎ 你    协作：整理测试\r\n");
        assert!(chat.settings.files.is_empty());
        assert_eq!(queue.len(), 1);
        let job = queue.pop_front().unwrap();
        assert_eq!(job.headline(), "整理测试");
        assert!(
            matches!(job, Job::Swarm { id, prompt } if Some(&id) == chat.id.as_ref()
                && prompt == crate::commands::swarm_prompt("整理测试"))
        );
        // Once a session is active, bare `/swarm` queues swarm mode for the current session.
        swarm(&mut out, &mut chat, &mut BoundSchedule::new(), &mut queue, "   ")?;
        assert_eq!(queue.len(), 1);
        let bare = queue.pop_front().unwrap();
        assert!(matches!(bare, Job::Swarm { id, prompt } if Some(&id) == chat.id.as_ref()
            && prompt.contains("delegate")));
        for language in crate::i18n::ALL {
            let _lang = crate::i18n::scoped(language);
            let prompt = crate::commands::swarm_prompt("task");
            assert!(
                prompt.starts_with("task\n")
                    && prompt.contains("delegate")
                    && prompt.contains("writable: true")
            );
        }
        drop(chat);
        drop(rt);
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn round40_boost_preserves_explicit_level() -> Result<()> {
        use crate::Effort::*;
        for (arg, level) in [("--effort xhigh task", XHigh), ("--effort=minimal task", Minimal),
                             ("--effort MAX task", Max), ("--effort off task", None)] {
            assert_eq!(parse_boost_args(arg)?, (Some(level), "task"));
        }
        assert!(parse_boost_args("--effort invalid task").is_err());
        assert_eq!(parse_boost_args("--effortless")?, (Option::None, "--effortless"));
        Ok(())
    }

    #[test]
    fn boost_without_a_task_shows_the_usage_and_with_one_queues_a_high_effort_turn() -> Result<()> {
        let root = scratch("boost");
        let (rt, mut chat) =
            crate::commands::fixture_chat(&root, &root.join("sessions.db"), "http://127.0.0.1:1")?;
        let mut queue = std::collections::VecDeque::new();
        let mut out = Screen::new(Vec::new(), false);
        for argument in ["", "   "] {
            boost(&mut out, &mut chat, &mut BoundSchedule::new(), &mut queue, argument)?;
        }
        assert!(
            queue.is_empty() && chat.id.is_none(),
            "the usage line queues nothing and opens no session"
        );
        assert_eq!(
            String::from_utf8(out.writer.clone())?,
            "· 用法：/boost [--effort none|minimal|low|medium|high|xhigh|max] <任务>\r\n· 用法：/boost [--effort none|minimal|low|medium|high|xhigh|max] <任务>\r\n"
        );

        boost(&mut out, &mut chat, &mut BoundSchedule::new(), &mut queue, " 整理测试 ")?;
        let rendered = String::from_utf8(out.writer.clone())?;
        assert!(
            rendered.contains("▎ 你    推进：整理测试\r\n")
                && rendered.contains("Prompt Cache"),
            "the task is shown and Prompt Cache preservation is noted: {rendered:?}"
        );
        let job = queue.pop_front().unwrap();
        assert!(
            matches!(&job, Job::Boost { id, prompt, effort: None } if *id == chat.id.as_deref().unwrap()
                && *prompt == crate::commands::boost_prompt("整理测试")),
            "{job:?}"
        );
        assert_eq!(
            chat.settings.effort,
            crate::Effort::None,
            "the session keeps its effort"
        );

        // A full queue refuses without touching the draft, like the other queued commands.
        let mut state = State::default();
        state.insert("草稿");
        for _ in 0..8 {
            queue.push_back(Job::Compact { id: "x".to_owned() });
        }
        let error = boost(&mut out, &mut chat, &mut BoundSchedule::new(), &mut queue, "再来").unwrap_err();
        assert_eq!(error.to_string(), "队列已满（8）");
        assert_eq!(state.draft, "草稿");
        drop(chat);
        drop(rt);
        std::fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn boost_turn_asks_for_high_effort_and_the_session_engine_keeps_its_own() -> Result<()> {
        let root = scratch("boost-effort");
        let recorder = Recorder::new();
        let (rt, mut chat) =
            crate::commands::fixture_chat(&root, &root.join("sessions.db"), &recorder.url)?;
        let mut queue = std::collections::VecDeque::new();
        let mut out = Screen::new(Vec::new(), false);
        boost(&mut out, &mut chat, &mut BoundSchedule::new(), &mut queue, "--effort high 整理测试")?;
        let warning = String::from_utf8(out.writer.clone())?;
        assert!(
            warning.contains("Prompt Cache") && warning.contains("--effort high"),
            "explicit --effort on Chat warns about cache invalidation: {warning:?}"
        );
        let job = queue.pop_front().unwrap();
        let id = chat.id.clone().unwrap();
        let mut active = start_job(&chat, job);
        rt.block_on(async {
            loop {
                tokio::select! {
                    result = &mut active.task => break result,
                    _ = active.events.recv() => (),
                    _ = active.notices.recv() => (),
                }
            }
        })??;

        let body = recorder.body();
        assert_eq!(body["reasoning_effort"], "high", "{body}");
        let sent = Recorder::last_user(&body);
        assert!(
            sent.starts_with("整理测试\n") && sent.contains("严格验证"),
            "{sent}"
        );
        assert_eq!(chat.settings.effort, crate::Effort::None);

        // The session's own engine was not touched: a plain turn carries no effort.
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let engine = chat.engine.clone();
        let plain = id.clone();
        rt.block_on(async {
            let turn = engine.turn(&plain, "普通消息", tx);
            tokio::pin!(turn);
            loop {
                tokio::select! {
                    result = &mut turn => break result,
                    _ = rx.recv() => (),
                }
            }
        })?;
        let body = recorder.body();
        assert_eq!(
            body.get("reasoning_effort"),
            None,
            "Effort::None sends no effort: {body}"
        );
        assert_eq!(Recorder::last_user(&body), "普通消息");
        drop(chat);
        drop(rt);
        std::fs::remove_dir_all(&root)?;
        Ok(())
    }

    /// `/boost` under an agent that fixes its own effort: the turn runs at that effort,
    /// as every turn of the agent does, and the line after the queued one says so, while
    /// the session's own effort is not touched. Without such an agent nothing is added.
    #[test]
    fn boost_under_an_agent_with_its_own_effort_says_where_the_turn_runs() -> Result<()> {
        let root = scratch("boost-agent");
        let recorder = Recorder::new();
        let (rt, mut chat) =
            crate::commands::fixture_chat(&root, &root.join("sessions.db"), &recorder.url)?;
        let mut queue = std::collections::VecDeque::new();
        let agent = |effort: Option<crate::Effort>| crate::agents::Agent {
            name: "careful".into(),
            description: String::new(),
            model: None,
            effort,
            permissions: None,
            max_tool_calls: None,
            timeout_secs: None,
            prompt: "Careful.".into(),
            origin: crate::agents::Origin::Project,
        };

        // Without an agent, and under one that inherits the effort: the usual line only.
        for active in [None, Some(agent(None))] {
            chat.settings.agent = active.clone();
            chat.engine = chat.engine.clone().with_agent(active);
            let mut out = Screen::new(Vec::new(), false);
            boost(&mut out, &mut chat, &mut BoundSchedule::new(), &mut queue, "整理测试")?;
            assert!(
                matches!(queue.pop_front(), Some(Job::Boost { effort: None, .. })),
                "queued as a cache-safe boost"
            );
            let s = String::from_utf8(out.writer)?;
            assert!(s.contains("▎ 你    推进：整理测试\r\n") && s.contains("Prompt Cache"), "{s:?}");
        }

        // An agent with `effort: low`: still a boost, with the line after naming the
        // effort the turn runs at; the session's own effort stays.
        chat.settings.effort = crate::Effort::Medium;
        let fixed = agent(Some(crate::Effort::Low));
        chat.settings.agent = Some(fixed.clone());
        chat.engine = chat.engine.clone().with_agent(Some(fixed));
        let mut out = Screen::new(Vec::new(), false);
        boost(&mut out, &mut chat, &mut BoundSchedule::new(), &mut queue, "整理测试")?;
        assert_eq!(
            String::from_utf8(out.writer)?,
            "\r\n▎ 你    推进：整理测试\r\n· 当前 Agent 固定 effort low，本次推进按 low 运行。\r\n"
        );
        let job = queue.pop_front();
        let id = chat.id.clone().unwrap();
        assert!(
            matches!(&job, Some(Job::Boost { id: job_id, prompt, effort: None }) if *job_id == id
                && *prompt == crate::commands::boost_prompt("整理测试")),
            "{job:?}"
        );
        assert_eq!(chat.settings.effort, crate::Effort::Medium);

        // The line tells the truth: the model is asked for the agent's effort, not high.
        let mut active = start_job(&chat, job.unwrap());
        rt.block_on(async {
            loop {
                tokio::select! {
                    result = &mut active.task => break result,
                    _ = active.events.recv() => (),
                    _ = active.notices.recv() => (),
                }
            }
        })??;
        assert_eq!(recorder.body()["reasoning_effort"], "low");
        assert_eq!(chat.settings.effort, crate::Effort::Medium);
        drop(chat);
        drop(rt);
        std::fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn menu_rows_pad_short_labels_and_separate_long_ones() {
        assert_eq!(
            row_text(" /list", "列出"),
            format!(" /list{}列出", " ".repeat(8))
        );
        assert_eq!(row_text("[/permissions]", "权限"), "[/permissions] 权限");
        assert_eq!(row_text("修复登录问题", "a1"), "修复登录问题  a1");
        assert_eq!(row_text("", "x"), format!("{}x", " ".repeat(14)));
    }

    #[test]
    fn picker_rows_are_drawn_in_the_menu_area() {
        let mut s = State {
            picker: Some(Picker::profiles(
                vec![
                    ("local".into(), "✓ 可连接".into()),
                    ("remote".into(), "✓ 可连接".into()),
                ],
                None,
            )),
            ..State::default()
        };
        let entries = s.entries();
        assert_eq!(
            entries.len(),
            2,
            "a picker without a query lists every profile"
        );
        let mut output = Vec::new();
        draw_rows(&mut output, &entries, 20, 0, true, Theme::Default, 64).unwrap();
        let text = String::from_utf8(output).unwrap();
        assert!(
            text.contains("[local]") && text.contains("✓ 可连接"),
            "{text:?}"
        );
        assert!(
            text.contains(" remote") && !text.contains("[remote]"),
            "{text:?}"
        );
        assert!(text.contains("\x1b[1;36m") && text.contains("\x1b[0m"));
        assert!(
            text.starts_with("\x1b[21;1H") && text.contains("\x1b[22;1H"),
            "rows start at `top`"
        );

        let mut mono = Vec::new();
        draw_rows(&mut mono, &entries, 20, 1, true, Theme::Mono, 64).unwrap();
        let text = String::from_utf8(mono).unwrap();
        assert!(text.contains("[remote]") && !text.contains("\x1b[1;36m"));

        let mut narrow = Vec::new();
        draw_rows(&mut narrow, &entries[..1], 20, 0, false, Theme::Default, 10).unwrap();
        let text = String::from_utf8(narrow).unwrap();
        assert!(
            text.ends_with("\x1b[21;1H\r\x1b[?7l[local]   \x1b[?7h\x1b[K") && !text.contains('✓'),
            "clipped to ten columns: {text:?}"
        );
    }

    fn approval() -> (
        State,
        tokio::sync::oneshot::Receiver<(crate::engine::Decision, &'static str)>,
    ) {
        let (reply, decision) = tokio::sync::oneshot::channel();
        let state = State {
            approval: Some(crate::engine::Approval {
                rule: None,
                once_only: false, sandbox_choice: SandboxChoice::None,
                name: "write_file".into(),
                summary: "Write src/sample.rs".into(),
                reply: crate::engine::ApprovalReply::new(reply),
            }),
            ..State::default()
        };
        (state, decision)
    }

    fn pending(sandbox_choice: SandboxChoice) -> crate::engine::Approval {
        let (reply, _decision) = tokio::sync::oneshot::channel();
        crate::engine::Approval {
            rule: None,
            once_only: false,
            sandbox_choice,
            name: "shell".into(),
            summary: "git push".into(),
            reply: crate::engine::ApprovalReply::new(reply),
        }
    }

    fn sandboxed(sandbox_choice: SandboxChoice) -> State {
        let mut state = State::default();
        state.open_approval(pending(sandbox_choice));
        state
    }

    fn required_footer(allow_session: bool) -> &'static str {
        if allow_session {
            rule_book::local(
                "↑↓ 选择 · Enter 确认 · 5 仅本次 · 6 本会话无沙箱 · Esc 拒绝",
                "↑↓ select · Enter confirm · 5 once · 6 session · Esc deny",
            )
        } else {
            rule_book::local(
                "↑↓ 选择 · Enter 确认 · 5 仅本次 · Esc 拒绝",
                "↑↓ select · Enter confirm · 5 once · Esc deny",
            )
        }
    }

    #[test]
    fn unsandboxed_requires_a_distinct_explicit_choice() {
        use crate::engine::Decision;
        let (mut s, _rx) = approval();
        let mut request = s.clear_approval().unwrap();
        request.once_only = true;
        request.sandbox_choice = SandboxChoice::Required { allow_session: false };
        s.open_approval(request);
        let hint = approval_view(&mut s, 80).unwrap().hint;
        let footer = approval_cells(&hint, 80, 2).concat().replace(' ', "");
        assert_eq!(
            footer.contains("全局自动批准保留可用沙箱"),
            crate::permissions::global_auto(),
            "{footer}"
        );
        assert_eq!(s.approval_selected, 1, "opens on 3. 拒绝");
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::Approve(Decision::Deny)));
        assert!(matches!(key(&mut s, KeyCode::Char('5')), Action::None));
        s.approval_opened_at = None;
        for c in "1246ya".chars() {
            assert!(matches!(key(&mut s, KeyCode::Char(c)), Action::None), "{c}");
        }
        key(&mut s, KeyCode::Up);
        assert_eq!(s.approval_selected, 0, "↑ wraps from Deny to 5. 无沙箱运行一次");
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::Approve(Decision::UnsandboxedOnce)));
        assert!(matches!(key(&mut s, KeyCode::Char('5')), Action::Approve(Decision::UnsandboxedOnce)));
    }

    #[test]
    fn required_hint_appends_the_global_auto_note_exactly_while_that_switch_is_on() {
        let note = rule_book::local(
            "（全局自动批准保留可用沙箱，仍遵守 deny、ask、计划和网络限制）",
            " (Global auto keeps available sandboxes. Deny, ask, plan and network rules still apply.)",
        );
        assert_eq!(note, global_auto_sandbox_note());
        let on = crate::permissions::global_auto();
        for (rule, once_only) in [(None, false), (Some("rule"), false), (None, true), (Some("rule"), true)] {
            for allow_session in [false, true] {
                let sandbox_choice = SandboxChoice::Required { allow_session };
                let hint = approval_hint(rule, once_only, sandbox_choice);
                assert_eq!(hint, format!("{}{}", required_footer(allow_session), if on { note } else { "" }));
                let rows = approval_plain("shell", "x", 80, rule, once_only, sandbox_choice);
                assert_eq!(rows.join(" ").ends_with(note), on, "{rows:?}");
            }
            assert_eq!(approval_hint(rule, once_only, SandboxChoice::Optional), required_footer(false), "the optional card has no 6");
            for other in [SandboxChoice::None, SandboxChoice::Optional] {
                assert!(!approval_hint(rule, once_only, other).contains(note), "{other:?}");
            }
        }
    }

    #[test]
    fn required_global_auto_note_stays_visible_at_eighty_columns() {
        let squashed = |text: &str| text.replace(' ', "");
        for lang in [crate::i18n::Lang::ZhCn, crate::i18n::Lang::ZhTw, crate::i18n::Lang::En] {
            let _guard = crate::i18n::scoped(lang);
            for allow_session in [false, true] {
                let hint = format!("{}{}", required_footer(allow_session), global_auto_sandbox_note());
                assert!(hint.width() <= 2 * 80, "{lang:?} session={allow_session}: {} cells", hint.width());
                for width in [80, 100, 120, 200] {
                    let rows = approval_cells(&hint, width, 2);
                    assert!(rows.len() <= 2 && rows.iter().all(|row| row.width() <= width), "width {width}: {rows:?}");
                    assert_eq!(squashed(&rows.concat()), squashed(&hint), "width {width}: {rows:?}");
                }
                let rows = approval_cells(&hint, 40, 2);
                let shown = rows.concat();
                assert!(shown.starts_with("↑↓") && shown.contains("Enter") && shown.contains("5 ") && shown.contains("Esc"), "{rows:?}");
                assert!(shown.width() <= 80 && rows.len() == 2, "{rows:?}");
            }
        }
    }

    #[test]
    fn shell_once_never_aliases_a_missing_persistent_choice() {
        use crate::engine::Decision;
        let (mut s, _rx) = approval();
        let request = s.approval.as_mut().unwrap();
        request.name = "shell".into();
        request.sandbox_choice = SandboxChoice::Optional;
        assert!(matches!(key(&mut s, KeyCode::Char('4')), Action::None));
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::Approve(Decision::Once)));
        key(&mut s, KeyCode::Up);
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::Approve(Decision::UnsandboxedOnce)));
        s.draft = "typing".into();
        assert!(matches!(key(&mut s, KeyCode::Char('5')), Action::Approve(Decision::UnsandboxedOnce)), "after the grace a draft withholds nothing");
        let mut request = s.clear_approval().unwrap();
        request.once_only = true;
        s.open_approval(request);
        assert_eq!(s.approval_selected, 1, "the draft makes the card open on Deny");
        key(&mut s, KeyCode::Down);
        assert!(s.approval_in_grace());
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::None));
        assert!(matches!(key(&mut s, KeyCode::Char('5')), Action::None));
        s.approval_opened_at = None;
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::Approve(Decision::UnsandboxedOnce)));
    }

    #[test]
    fn required_card_opens_on_deny_and_wraps_over_its_rows() {
        use crate::engine::Decision;
        for (allow_session, rows) in [(false, 2), (true, 3)] {
            let sandbox_choice = SandboxChoice::Required { allow_session };
            let mut s = sandboxed(sandbox_choice);
            let deny = rows - 1;
            assert_eq!(s.approval_selected, deny, "opens on its own Deny row");
            assert!(s.approval_in_grace());
            let choices = approval_choices(false, None, false, sandbox_choice);
            assert_eq!(choices.len(), rows, "{choices:?}");
            assert_eq!(choices[0].0, rule_book::local("5. 无沙箱运行一次", "5. Run once unsandboxed"));
            assert_eq!(choices[deny].0, crate::t!("3. 拒绝"));
            if allow_session {
                assert_eq!(choices[1].0, rule_book::local("6. 本会话无沙箱自动允许", "6. Allow unsandboxed this session"));
            }

            assert!(matches!(key(&mut s, KeyCode::Enter), Action::Approve(Decision::Deny)));
            for code in [KeyCode::Char('3'), KeyCode::Char('n'), KeyCode::Char('N'), KeyCode::Esc] {
                assert!(matches!(key(&mut s, code), Action::Approve(Decision::Deny)), "{code:?}");
            }
            for code in [KeyCode::Char('5'), KeyCode::Char('6')] {
                assert!(matches!(key(&mut s, code), Action::None), "{code:?} waits for the grace");
            }

            key(&mut s, KeyCode::Down);
            assert_eq!(s.approval_selected, 0, "↓ wraps from Deny to the first row");
            assert!(matches!(key(&mut s, KeyCode::Enter), Action::None), "Enter on a positive row waits for the grace");
            s.approval_selected = deny;
            let mut expected = deny;
            for _ in 0..rows {
                key(&mut s, KeyCode::Down);
                expected = (expected + 1) % rows;
                assert_eq!(s.approval_selected, expected, "↓");
            }
            assert_eq!(expected, deny, "a full turn ↓ returns to Deny");
            for _ in 0..rows {
                key(&mut s, KeyCode::Up);
                expected = (expected + rows - 1) % rows;
                assert_eq!(s.approval_selected, expected, "↑");
            }
            assert_eq!(expected, deny, "a full turn ↑ returns to Deny");
            assert!(s.approval_in_grace(), "↑/↓ never end the grace of a sandbox card");

            s.approval_opened_at = None;
            assert!(matches!(key(&mut s, KeyCode::Char('5')), Action::Approve(Decision::UnsandboxedOnce)));
            if allow_session {
                assert!(matches!(key(&mut s, KeyCode::Char('6')), Action::Approve(Decision::UnsandboxedSession)));
            } else {
                assert!(matches!(key(&mut s, KeyCode::Char('6')), Action::None), "6 is not offered");
            }
            s.approval_selected = 0;
            assert!(matches!(key(&mut s, KeyCode::Enter), Action::Approve(Decision::UnsandboxedOnce)));
            if allow_session {
                s.approval_selected = 1;
                assert!(matches!(key(&mut s, KeyCode::Enter), Action::Approve(Decision::UnsandboxedSession)));
            }
            s.approval_selected = deny;
            assert!(matches!(key(&mut s, KeyCode::Enter), Action::Approve(Decision::Deny)));
            for c in "124ya".chars() {
                assert!(matches!(key(&mut s, KeyCode::Char(c)), Action::None), "{c} is not a key of this card");
            }
            assert_eq!(s.approval_selected, deny, "no other key moves the highlight");
        }
    }

    #[test]
    fn required_card_with_a_draft_withholds_only_during_the_grace() {
        use crate::engine::Decision;
        for allow_session in [false, true] {
            let mut s = State::default();
            s.insert("git push");
            s.open_approval(pending(SandboxChoice::Required { allow_session }));
            let deny = 1 + usize::from(allow_session);
            assert_eq!(s.approval_selected, deny);
            assert!(s.approval_in_grace());
            key(&mut s, KeyCode::Up);
            assert_eq!(s.approval_selected, deny - 1, "↑ moves onto the last positive row");
            assert!(s.approval_in_grace());
            assert!(matches!(key(&mut s, KeyCode::Enter), Action::None));
            assert!(matches!(key(&mut s, KeyCode::Char('5')), Action::None));
            assert!(matches!(key(&mut s, KeyCode::Char('6')), Action::None));
            assert!(matches!(key(&mut s, KeyCode::Char('n')), Action::Approve(Decision::Deny)));
            s.approval_opened_at = None;
            assert_eq!(s.draft, "git push", "the draft is kept");
            let expected = if allow_session { Decision::UnsandboxedSession } else { Decision::UnsandboxedOnce };
            assert!(matches!(key(&mut s, KeyCode::Enter), Action::Approve(d) if d == expected));
            assert!(matches!(key(&mut s, KeyCode::Char('5')), Action::Approve(Decision::UnsandboxedOnce)));
            if allow_session {
                assert!(matches!(key(&mut s, KeyCode::Char('6')), Action::Approve(Decision::UnsandboxedSession)));
            } else {
                assert!(matches!(key(&mut s, KeyCode::Char('6')), Action::None));
            }
            key(&mut s, KeyCode::Down);
            assert_eq!(s.approval_selected, deny);
            assert!(matches!(key(&mut s, KeyCode::Enter), Action::Approve(Decision::Deny)));
        }
    }

    #[test]
    fn optional_card_keeps_its_grace_until_it_expires() {
        use crate::engine::Decision;
        let mut s = State::default();
        s.insert("typing");
        s.open_approval(pending(SandboxChoice::Optional));
        assert_eq!(s.approval_selected, 2, "opens on 3. 拒绝");
        key(&mut s, KeyCode::Down);
        assert_eq!(s.approval_selected, 3, "↓ moves from 3. 拒绝 to 5. 无沙箱运行一次");
        assert!(s.approval_in_grace(), "moving the highlight keeps the grace");
        for code in [KeyCode::Enter, KeyCode::Char('5'), KeyCode::Char('1'), KeyCode::Char('y')] {
            assert!(matches!(key(&mut s, code), Action::None), "{code:?} waits for the grace");
        }
        assert!(matches!(key(&mut s, KeyCode::Char('n')), Action::Approve(Decision::Deny)));
        s.approval_opened_at = None;
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::Approve(Decision::UnsandboxedOnce)));
        for (code, expected) in [
            (KeyCode::Char('5'), Decision::UnsandboxedOnce),
            (KeyCode::Char('1'), Decision::Once),
            (KeyCode::Char('2'), Decision::Session),
            (KeyCode::Char('y'), Decision::Once),
        ] {
            assert!(matches!(key(&mut s, code), Action::Approve(d) if d == expected), "{code:?}");
        }
        s.approval_selected = 0;
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::Approve(Decision::Once)));
    }

    #[test]
    fn moving_the_highlight_ends_the_grace_of_an_ordinary_card_only() {
        for (sandbox_choice, kept) in [
            (SandboxChoice::None, false),
            (SandboxChoice::Optional, true),
            (SandboxChoice::Required { allow_session: false }, true),
            (SandboxChoice::Required { allow_session: true }, true),
        ] {
            let mut s = State::default();
            s.insert("typing");
            s.open_approval(pending(sandbox_choice));
            assert!(s.approval_in_grace());
            key(&mut s, KeyCode::Down);
            assert_eq!(s.approval_in_grace(), kept, "{sandbox_choice:?}");
        }
    }

    #[test]
    fn a_panel_under_the_card_withholds_the_escalating_keys_only() {
        use crate::engine::Decision;
        for allow_session in [false, true] {
            let mut s = State::default();
            s.picker = Some(Picker::languages(crate::i18n::Lang::ZhCn));
            s.open_approval(pending(SandboxChoice::Required { allow_session }));
            s.approval_opened_at = None;
            assert!(matches!(key(&mut s, KeyCode::Char('5')), Action::None));
            assert!(matches!(key(&mut s, KeyCode::Char('6')), Action::None));
            s.approval_selected = 0;
            assert!(matches!(key(&mut s, KeyCode::Enter), Action::None));
            assert!(matches!(key(&mut s, KeyCode::Char('3')), Action::Approve(Decision::Deny)));
            s.approval_selected = usize::from(allow_session) + 1;
            assert!(matches!(key(&mut s, KeyCode::Enter), Action::Approve(Decision::Deny)));
        }
        let mut s = State::default();
        s.picker = Some(Picker::languages(crate::i18n::Lang::ZhCn));
        s.open_approval(crate::engine::Approval {
            rule: Some("shell(git push)".into()),
            ..pending(SandboxChoice::Optional)
        });
        s.approval_opened_at = None;
        assert!(matches!(key(&mut s, KeyCode::Char('4')), Action::None));
        assert!(matches!(key(&mut s, KeyCode::Char('5')), Action::None));
        assert!(matches!(key(&mut s, KeyCode::Char('1')), Action::Approve(Decision::Once)));
        assert!(matches!(key(&mut s, KeyCode::Char('2')), Action::Approve(Decision::Session)));
        s.approval_selected = 4;
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::None), "Enter on 5 waits for the panel");
        s.approval_selected = 0;
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::Approve(Decision::Once)));
    }

    #[test]
    fn rows_and_decisions_line_up_for_every_card() {
        use crate::engine::Decision;
        let digit = |decision: &Decision| {
            match decision {
                Decision::Once => "1.",
                Decision::Session => "2.",
                Decision::Deny => "3.",
                Decision::Always => "4.",
                Decision::UnsandboxedOnce => "5.",
                Decision::UnsandboxedSession => "6.",
            }
        };
        for sandbox_choice in [
            SandboxChoice::None,
            SandboxChoice::Optional,
            SandboxChoice::Required { allow_session: false },
            SandboxChoice::Required { allow_session: true },
        ] {
            for mcp in [false, true] {
                for rule in [None, Some("shell(git push)")] {
                    for once_only in [false, true] {
                        let choices = approval_choices(mcp, rule, once_only, sandbox_choice);
                        let decisions = approval_decisions(once_only, rule, sandbox_choice);
                        assert_eq!(choices.len(), decisions.len(), "{sandbox_choice:?} mcp={mcp} rule={rule:?} once={once_only}");
                        for ((label, _), decision) in choices.iter().zip(&decisions) {
                            assert!(label.starts_with(digit(decision)), "{label:?} is not the row of {decision:?}");
                        }
                        let mut s = State::default();
                        s.insert("x");
                        s.open_approval(crate::engine::Approval {
                            rule: rule.map(str::to_owned),
                            once_only,
                            ..pending(sandbox_choice)
                        });
                        let row = s.approval_selected;
                        assert_eq!(decisions[row], Decision::Deny, "{sandbox_choice:?} rule={rule:?} once={once_only}: a guarded card opens on its Deny row");
                        assert!(choices[row].0.starts_with("3."));
                        s.approval_opened_at = None;
                        assert!(matches!(key(&mut s, KeyCode::Enter), Action::Approve(Decision::Deny)));
                    }
                }
            }
        }
    }

    #[test]
    fn required_card_is_bilingual() {
        use crate::engine::Decision;
        for lang in [crate::i18n::Lang::ZhCn, crate::i18n::Lang::En] {
            let _guard = crate::i18n::scoped(lang);
            let mut s = sandboxed(SandboxChoice::Required { allow_session: true });
            let view = approval_view(&mut s, 80).unwrap();
            assert_eq!(view.actions.len(), 3);
            assert_eq!(view.actions[0].1, rule_book::local("可访问工作区外文件", "Can access files outside workspace"));
            assert_eq!(view.actions[1].0, rule_book::local("6. 本会话无沙箱自动允许", "6. Allow unsandboxed this session"));
            assert_eq!(view.actions[1].1, rule_book::local("本会话后续命令免逐条确认 · 仍遵守 deny/ask/plan", "Skip later prompts · deny/ask/plan still apply"));
            assert_eq!(view.actions[2].0, crate::t!("3. 拒绝"));
            let note = crate::permissions::global_auto().then(global_auto_sandbox_note).unwrap_or_default();
            assert_eq!(view.hint, format!("{}{note}", required_footer(true)));
            assert_eq!(approval_hint(None, false, SandboxChoice::Required { allow_session: false }), format!("{}{note}", required_footer(false)));
            assert_eq!(decision_note("shell", &Decision::UnsandboxedOnce), rule_book::local("已允许单次无沙箱运行", "Allowed once without sandbox"));
            assert_eq!(decision_note("shell", &Decision::UnsandboxedSession), rule_book::local("已允许本会话无沙箱运行", "Allowed unsandboxed for this session"));
            let plain = approval_plain("shell", "git push", 200, None, false, SandboxChoice::Required { allow_session: true });
            assert_eq!(plain.len(), 5, "{plain:?}");
            assert!(plain[1].starts_with(rule_book::local("5. 无沙箱运行一次", "5. Run once unsandboxed")));
            assert!(plain[2].starts_with(rule_book::local("6. 本会话无沙箱自动允许", "6. Allow unsandboxed this session")));
            assert!(plain[3].starts_with(crate::t!("3. 拒绝")));
            let plain = approval_plain("shell", "git push", 200, None, false, SandboxChoice::Required { allow_session: false });
            assert_eq!(plain.len(), 4, "{plain:?}");
            assert!(plain[2].starts_with(crate::t!("3. 拒绝")));
            assert!(plain.iter().all(|row| !row.contains('6')), "{plain:?}");
        }
    }

    #[test]
    fn approval_choices_match_the_available_grants() {
        use crate::engine::Decision;
        let (mut s, _rx) = approval();
        assert!(matches!(key(&mut s, KeyCode::Char('4')), Action::None));
        s.approval.as_mut().unwrap().rule = Some("write_file(src/sample.rs)".into());
        s.draft = "pending input".into();
        assert!(matches!(key(&mut s, KeyCode::Char('4')), Action::Approve(Decision::Always)), "after the grace a draft withholds no shortcut");
        s.draft.clear();
        key(&mut s, KeyCode::Up);
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::Approve(Decision::Always)));
        let (mut s, _rx) = approval();
        s.approval.as_mut().unwrap().once_only = true;
        for shortcut in ['2', '4', 'a'] {
            assert!(matches!(key(&mut s, KeyCode::Char(shortcut)), Action::None));
        }
        key(&mut s, KeyCode::Down);
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::Approve(Decision::Deny)));
    }

    #[test]
    fn approval_question_takes_arrows_enter_and_every_shortcut_on_any_page() {
        use crate::engine::Decision;
        let same =
            |a: &Decision, b: &Decision| std::mem::discriminant(a) == std::mem::discriminant(b);
        let (mut s, mut decision) = approval();
        s.draft = "kept".into();
        for code in [
            KeyCode::Tab,
            KeyCode::Backspace,
            KeyCode::Char(' '),
            KeyCode::Char('x'),
            KeyCode::Delete,
            KeyCode::Home,
            KeyCode::End,
            KeyCode::F(6),
        ] {
            assert!(matches!(key(&mut s, code), Action::None), "{code:?}");
        }
        assert!(
            matches!(
                s.key(KeyEvent::new_with_kind(
                    KeyCode::Char('y'),
                    KeyModifiers::NONE,
                    KeyEventKind::Repeat
                )),
                Action::None
            ),
            "a held key must not approve"
        );
        assert!(
            matches!(
                s.key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL)),
                Action::None
            ),
            "Ctrl+y is not an answer"
        );
        assert!(
            matches!(
                s.key(KeyEvent::new(KeyCode::Down, KeyModifiers::ALT)),
                Action::None
            ),
            "Alt+↓ is not a move"
        );
        assert!(
            matches!(
                s.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL)),
                Action::None
            ),
            "Ctrl+Enter is not an answer"
        );
        s.insert("typed meanwhile");
        s.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert_eq!(
            s.draft, "kept",
            "nothing typed or deleted reaches the draft"
        );
        assert!(s.approval.is_some() && s.approval_selected == 0);
        assert!(matches!(
            decision.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));

        // ↑/↓ cycle the highlight over the three rows and wrap at both ends; a
        // move answers nothing.
        for expected in [1, 2, 0] {
            assert!(matches!(key(&mut s, KeyCode::Down), Action::None));
            assert_eq!(s.approval_selected, expected);
        }
        key(&mut s, KeyCode::Up);
        assert_eq!(s.approval_selected, 2, "↑ wraps before the first row");
        assert!(s.approval.is_some() && s.draft == "kept");

        // Enter sends the highlighted row: the first one by default, the second
        // and third after ↓, the first again once ↓ wraps round.
        let answers = |s: &mut State, code: KeyCode, expected: &Decision| matches!(key(s, code), Action::Approve(d) if same(&d, expected));
        for (moves, expected) in [
            (0, Decision::Once),
            (1, Decision::Session),
            (2, Decision::Deny),
            (3, Decision::Once),
        ] {
            s.approval_selected = 0;
            for _ in 0..moves {
                key(&mut s, KeyCode::Down);
            }
            assert!(
                answers(&mut s, KeyCode::Enter, &expected),
                "{moves} ↓ then Enter"
            );
        }
        s.approval_selected = 0;
        key(&mut s, KeyCode::Up);
        assert!(
            answers(&mut s, KeyCode::Enter, &Decision::Deny),
            "↑ from the first row wraps to the last"
        );

        s.approval_selected = 0;
        s.approval_opened_at = Some(std::time::Instant::now());
        assert_eq!(s.draft, "kept");
        for code in [
            KeyCode::Char('y'),
            KeyCode::Char('Y'),
            KeyCode::Char('a'),
            KeyCode::Char('A'),
            KeyCode::Char('1'),
            KeyCode::Enter,
        ] {
            assert!(
                matches!(key(&mut s, code), Action::None),
                "{code:?} is withheld during the grace period"
            );
        }
        assert_eq!(s.approval_selected, 0, "'a' moves nothing during the grace period");
        for code in [
            KeyCode::Char('n'),
            KeyCode::Char('N'),
            KeyCode::Char('3'),
            KeyCode::Esc,
        ] {
            assert!(
                answers(&mut s, code, &Decision::Deny),
                "{code:?} denies during the grace period"
            );
        }
        assert!(s.approval_in_grace());
        assert!(matches!(key(&mut s, KeyCode::Char('2')), Action::None));
        assert_eq!(
            s.approval_selected, 1,
            "digit 2 highlights session-allow instead of authorizing during the grace period"
        );
        assert!(!s.approval_in_grace(), "the move shows the card was read");

        assert_eq!(s.draft, "kept", "a non-empty draft withholds nothing after the grace");
        for (code, expected) in [
            (KeyCode::Char('1'), Decision::Once),
            (KeyCode::Char('2'), Decision::Session),
            (KeyCode::Char('3'), Decision::Deny),
            (KeyCode::Char('y'), Decision::Once),
            (KeyCode::Char('Y'), Decision::Once),
            (KeyCode::Char('n'), Decision::Deny),
            (KeyCode::Char('N'), Decision::Deny),
            (KeyCode::Esc, Decision::Deny),
        ] {
            assert!(answers(&mut s, code, &expected), "{code:?}");
        }
        s.approval_selected = 0;
        assert!(matches!(key(&mut s, KeyCode::Char('a')), Action::None));
        assert_eq!(s.approval_selected, 1);
        assert!(answers(&mut s, KeyCode::Enter, &Decision::Session));

        // A long summary pages the header, never the answer: on page 0 every key
        // answers at once, and so it does on any later page.
        let (reply, mut long) = tokio::sync::oneshot::channel();
        s.approval = Some(crate::engine::Approval {
            rule: None,
            once_only: false, sandbox_choice: SandboxChoice::None,
            name: "shell".into(),
            summary: "x".repeat(5000),
            reply: crate::engine::ApprovalReply::new(reply),
        });
        s.approval_page = 0;
        s.approval_selected = 2;
        assert!(answers(&mut s, KeyCode::Char('y'), &Decision::Once));
        assert!(answers(&mut s, KeyCode::Enter, &Decision::Deny));
        assert!(answers(&mut s, KeyCode::Char('2'), &Decision::Session));
        assert_eq!(s.approval_page, 0, "nothing was paged to answer");
        for page in 1..=40 {
            assert!(matches!(key(&mut s, KeyCode::PageDown), Action::None));
            assert_eq!(s.approval_page, page);
        }
        assert!(s.approval.is_some() && s.approval_selected == 2);
        assert!(
            answers(&mut s, KeyCode::Enter, &Decision::Deny),
            "Enter still answers on the last page"
        );
        assert!(matches!(key(&mut s, KeyCode::PageUp), Action::None));
        assert_eq!(s.approval_page, 39);
        assert!(answers(&mut s, KeyCode::Char('n'), &Decision::Deny));
        assert!(matches!(key(&mut s, KeyCode::PageUp), Action::None));
        assert_eq!(s.approval_page, 38, "PgUp only moves the page");

        let sent = s.approval.take().unwrap().reply;
        assert!(sent.send(Decision::Once).is_ok());
        assert!(matches!(long.try_recv(), Ok((Decision::Once, "host_terminal"))));
        let (orphan, _) = approval();
        assert!(orphan.approval.unwrap().reply.send(Decision::Once).is_err());

        let mut s = State::default();
        key(&mut s, KeyCode::Char('y'));
        assert_eq!(s.draft, "y");
    }

    fn inline_list_text(bytes: &[u8]) -> String {
        let frame = std::str::from_utf8(bytes).unwrap().strip_suffix("\x1b[K").unwrap();
        frame.split("\r\n").map(|row| {
            row.strip_prefix("\r\x1b[?7l").unwrap().strip_suffix("\x1b[?7h").unwrap()
        }).collect::<Vec<_>>().join("\r\n")
    }

    #[test]
    fn approval_prompt_is_exact_and_wraps_when_plain_and_narrow() {
        assert_eq!(wrap("中文", 1), ["?", "?"]);
        let head = approval_head("write_file", "Write src/sample.rs");
        assert_eq!(head, "需要授权：write_file (Write src/sample.rs)");
        assert_eq!(
            approval_head("shell\nrm -rf /\t", "x\x1b[2J\ny"),
            "需要授权：shell rm -rf / (x[2J y)",
            "control codes and line breaks cannot forge a second line"
        );
        let wide = approval_plain("write_file", "Write src/sample.rs", 200, None, false, SandboxChoice::None);
        assert_eq!(
            wide,
            [
                "需要授权：write_file (Write src/sample.rs)",
                "1. 允许一次  本次放行该工具调用",
                "2. 本会话允许同类  本会话内自动放行同类工具",
                "3. 拒绝  拒绝本次调用",
                APPROVAL_HINT,
            ]
        );
        let squashed = |text: &str| text.replace(' ', "");
        let whole = format!(
            "{head} 1. 允许一次 本次放行该工具调用 2. 本会话允许同类 本会话内自动放行同类工具 3. 拒绝 拒绝本次调用 {APPROVAL_HINT}"
        );
        for width in [12, 24, 40, 47] {
            let rows = approval_plain("write_file", "Write src/sample.rs", width, None, false, SandboxChoice::None);
            assert_eq!(
                squashed(&rows.concat()),
                squashed(&whole),
                "width {width}: {rows:?}"
            );
            assert!(
                rows.iter()
                    .all(|row| row.width() <= width && !row.is_empty()),
                "width {width}: {rows:?}"
            );
        }
        let x = "x".repeat(50);
        let long = [
            "需要授权：",
            "shell",
            &format!("({}", "x".repeat(9)),
            &"x".repeat(10),
            &"x".repeat(10),
            &"x".repeat(10),
            &"x".repeat(10),
            "x)",
            "1.",
            "允许一次",
            "本次放行该",
            "工具调用",
            "2.",
            "本会话允许",
            "同类",
            "本会话内自",
            "动放行同类",
            "工具",
            "3. 拒绝",
            "拒绝本次调",
            "用",
            "↑↓ 选择 ·",
            "Enter 确认",
            "· 1/2/3 或",
            "y/a/n 快捷",
            "· Esc 拒绝",
        ]
        .join("\n");
        assert_eq!(
            approval_plain("shell", &x, 10, None, false, SandboxChoice::None).join("\n"),
            long,
            "a summary without spaces is split by cells, every row within the width"
        );
        for width in [30, 40, 47, 48, 80] {
            let rows = approval_cells(APPROVAL_HINT, width, 2);
            assert!(rows.len() <= 2, "width {width}: {rows:?}");
            assert!(
                rows.iter().all(|row| row.width() <= width),
                "width {width}: {rows:?}"
            );
            assert_eq!(
                squashed(&rows.concat()),
                squashed(APPROVAL_HINT),
                "width {width}: {rows:?}"
            );
        }
        for width in [24, 25] {
            let rows = approval_cells(APPROVAL_HINT, width, 2);
            assert_eq!(rows.len(), 2, "width {width}: {rows:?}");
            assert!(
                rows.iter().all(|row| row.width() <= width),
                "width {width}: {rows:?}"
            );
            assert!(
                squashed(APPROVAL_HINT).starts_with(&squashed(&rows.concat())),
                "only the end of the hint is clipped: {rows:?}"
            );
            assert!(
                rows.concat().contains("Enter")
                    && rows.concat().contains("y/a/n")
                    && rows.concat().contains("Esc"),
                "every key stays visible: {rows:?}"
            );
        }
        let tiny = approval_cells(APPROVAL_HINT, 10, 2);
        assert_eq!(
            tiny,
            ["↑↓ 选择 · ", "Enter 确认"],
            "clipped rows stay in bounds"
        );
        assert_eq!(
            approval_cells(APPROVAL_HINT, 80, 2),
            [APPROVAL_HINT],
            "a wide footer keeps the hint on one row"
        );
        assert_eq!(
            approval_cells(APPROVAL_HINT, 40, 2),
            ["↑↓ 选择 · Enter 确认 · 1/2/3 或 y/a/n", "快捷 · Esc 拒绝"],
            "whole words while they fit"
        );
        assert_eq!(
            approval_cells(APPROVAL_HINT, 24, 2),
            ["↑↓ 选择 · Enter 确认 · 1", "/2/3 或 y/a/n 快捷 · Esc"],
            "a narrow footer still shows every key"
        );
        assert_eq!(
            approval_cells(&format!("{APPROVAL_HINT}{APPROVAL_PAGES}"), 80, 2),
            [format!("{APPROVAL_HINT}{APPROVAL_PAGES}")],
            "the paging suffix fits a wide footer on the same row"
        );
        assert_eq!(
            approval_cells(&format!("{APPROVAL_HINT}{APPROVAL_PAGES}"), 40, 2),
            [
                "↑↓ 选择 · Enter 确认 · 1/2/3 或 y/a/n",
                "快捷 · Esc 拒绝 · PgUp/PgDn 查看完整",
            ]
        );
        assert_eq!(cells("中a", 2), ["中", "a"]);
        assert!(
            cells("中a", 0).is_empty(),
            "a wide character cannot fit one column"
        );
        assert_eq!(wrap("a  b", 3), ["a", "b"]);
        assert_eq!(
            decision_note("write_file", &crate::engine::Decision::Once),
            "已允许一次：write_file"
        );
        assert_eq!(
            decision_note("shell", &crate::engine::Decision::Session),
            "本会话允许同类：shell"
        );
        assert_eq!(
            decision_note("shell\x1b[2J", &crate::engine::Decision::Deny),
            "已拒绝：shell[2J"
        );

        // The view: one header page on screen, the running status below the hint,
        // and no paging suffix until the header has more than one page.
        let mut state = State::default();
        assert!(approval_view(&mut state, 80).is_none());
        let pending = |summary: &str| {
            let (reply, _) = tokio::sync::oneshot::channel();
            crate::engine::Approval {
                rule: None,
                once_only: false, sandbox_choice: SandboxChoice::None,
                name: "shell".into(),
                summary: summary.into(),
                reply: crate::engine::ApprovalReply::new(reply),
            }
        };
        state.status = "⠋ 3s · 调用工具".into();
        state.approval = Some(pending("echo ok"));
        let view = approval_view(&mut state, 100).unwrap();
        assert_eq!(view.page, "需要授权：shell (echo ok)");
        assert_eq!(view.hint, APPROVAL_HINT);
        assert_eq!(view.status, "⠋ 3s · 调用工具");
        assert_eq!(state.approval_page, 0);

        // Alternate mode: the header page and the three choices in the menu area,
        // the footer below it, the first row highlighted.
        let mut out = Screen::new(Vec::new(), true);
        approval_rows(&mut out, &view, true, Theme::Default, 24, 100).unwrap();
        let text = String::from_utf8(out.writer).unwrap();
        assert!(
            text.starts_with("\x1b[18;1H\r\x1b[?7l\x1b[1;33m需要授权：shell (echo ok)\x1b[0m\x1b[?7h\x1b[K"),
            "{text:?}"
        );
        assert!(
            text.contains("\x1b[19;1H\r\x1b[?7l\x1b[1;36m[1. 允许一次] 本次放行该工具调用\x1b[0m\x1b[?7h\x1b[K\x1b[20;1H\r\x1b[?7l 2. 本会话允许同类 本会话内自动放行同类工具\x1b[?7h\x1b[K\x1b[21;1H\r\x1b[?7l 3. 拒绝      拒绝本次调用\x1b[?7h\x1b[K"),
            "the first row highlighted, the other two plain: {text:?}"
        );
        assert!(
            text.ends_with(&format!(
                "\x1b[22;1H\r\x1b[?7l\x1b[2m{}\x1b[0m\x1b[?7h\x1b[K\x1b[23;1H\r\x1b[?7l\x1b[1m{APPROVAL_HINT}\x1b[0m\x1b[?7h\x1b[K\x1b[24;1H\r\x1b[?7l\x1b[2m⠋ 3s · 调用工具\x1b[0m\x1b[?7h\x1b[K\x1b[?25l",
                "─".repeat(100)
            )),
            "separator, hint on the input row, the running status on the status row, cursor hidden: {text:?}"
        );
        assert_eq!(text.matches("\x1b[1;36m").count(), 1, "{text:?}");
        assert!(
            !text.contains('›'),
            "no prompt or cursor while the question waits: {text:?}"
        );
        state.approval_selected = 1;
        let view = approval_view(&mut state, 100).unwrap();
        assert_eq!(view.selected, 1, "the view carries the highlighted row");
        let mut moved = Screen::new(Vec::new(), true);
        approval_rows(&mut moved, &view, true, Theme::Default, 24, 100).unwrap();
        let text = String::from_utf8(moved.writer).unwrap();
        assert!(
            text.contains("\x1b[19;1H\r\x1b[?7l 1. 允许一次  本次放行该工具调用\x1b[?7h\x1b[K\x1b[20;1H\r\x1b[?7l\x1b[1;36m[2. 本会话允许同类] 本会话内自动放行同类工具\x1b[0m\x1b[?7h\x1b[K\x1b[21;1H\r\x1b[?7l 3. 拒绝      拒绝本次调用\x1b[?7h\x1b[K"),
            "the highlight follows the selected row: {text:?}"
        );
        assert_eq!(text.matches("\x1b[1;36m").count(), 1, "{text:?}");
        state.approval_selected = 0;

        // Narrow: every row clips to the width and the hint takes both footer rows.
        let view = approval_view(&mut state, 30).unwrap();
        let keys = approval_cells(APPROVAL_HINT, 30, 2);
        assert_eq!(keys.len(), 2, "{keys:?}");
        let mut narrow = Screen::new(Vec::new(), true);
        approval_rows(&mut narrow, &view, true, Theme::Default, 24, 30).unwrap();
        let text = String::from_utf8(narrow.writer).unwrap();
        assert!(
            text.contains("\x1b[18;1H\r\x1b[?7l\x1b[1;33m需要授权：shell (echo ok)\x1b[0m\x1b[?7h\x1b[K\x1b[19;1H\r\x1b[?7l\x1b[1;36m[1. 允许一次] 本次放行该工具调\x1b[0m\x1b[?7h\x1b[K\x1b[20;1H\r\x1b[?7l 2. 本会话允许同类 本会话内自\x1b[?7h\x1b[K\x1b[21;1H\r\x1b[?7l 3. 拒绝      拒绝本次调用\x1b[?7h\x1b[K"),
            "rows clip to the width: {text:?}"
        );
        assert!(
            text.ends_with(&format!(
                "\x1b[22;1H\r\x1b[?7l\x1b[2m{}\x1b[0m\x1b[?7h\x1b[K\x1b[23;1H\r\x1b[?7l\x1b[1m{}\x1b[0m\x1b[?7h\x1b[K\x1b[24;1H\r\x1b[?7l\x1b[2m{}\x1b[0m\x1b[?7h\x1b[K\x1b[?25l",
                "─".repeat(30),
                keys[0],
                keys[1]
            )) && !text.contains("调用工具"),
            "the hint takes both footer rows when narrow: {text:?}"
        );

        // A terminal too small for the list draws the footer alone.
        let keys = approval_cells(APPROVAL_HINT, 10, 2);
        let mut small = Screen::new(Vec::new(), true);
        approval_rows(&mut small, &view, true, Theme::Default, 2, 10).unwrap();
        let text = String::from_utf8(small.writer).unwrap();
        assert_eq!(
            text,
            format!(
                "\x1b[1;1H\r\x1b[?7l\x1b[1m{}\x1b[0m\x1b[?7h\x1b[K\x1b[2;1H\r\x1b[?7l\x1b[2m{}\x1b[0m\x1b[?7h\x1b[K\x1b[?25l",
                keys[0], keys[1]
            ),
            "no list and no separator on a two-row terminal"
        );

        // A terminal with room for the header and one row shows the header and the
        // highlighted row; the keys still answer for every row.
        state.approval = Some(pending("echo ok"));
        state.approval_selected = 1;
        let view = approval_view(&mut state, 100).unwrap();
        let mut short = Screen::new(Vec::new(), true);
        approval_rows(&mut short, &view, true, Theme::Default, 7, 100).unwrap();
        let text = String::from_utf8(short.writer).unwrap();
        assert!(
            text.contains("\x1b[3;1H\r\x1b[?7l\x1b[1;33m需要授权：shell (echo ok)\x1b[0m\x1b[?7h\x1b[K\x1b[4;1H\r\x1b[?7l\x1b[1;36m[2. 本会话允许同类] 本会话内自动放行同类工具\x1b[0m\x1b[?7h\x1b[K\x1b[5;1H\r\x1b[?7l\x1b[2m")
                && !text.contains("允许一次"),
            "the header and the highlighted row above the footer: {text:?}"
        );

        // A long header pages: the suffix joins the hint and the status counts pages;
        // the page is clamped to the last one when the terminal narrows.
        let pages = cells(&approval_head("shell", &"x".repeat(5000)), 80);
        assert!(pages.len() > 40);
        state.approval = Some(pending(&"x".repeat(5000)));
        state.approval_page = 5;
        let view = approval_view(&mut state, 80).unwrap();
        assert_eq!(view.page, pages[5]);
        assert_eq!(view.hint, format!("{APPROVAL_HINT}{APPROVAL_PAGES}"));
        assert_eq!(view.status, format!("PgUp/PgDn 6/{}", pages.len()));
        state.approval_page = pages.len() + 3;
        let view = approval_view(&mut state, 80).unwrap();
        assert_eq!(state.approval_page, pages.len() - 1);
        assert_eq!(view.page, pages[pages.len() - 1]);
        assert_eq!(
            view.status,
            format!("PgUp/PgDn {}/{}", pages.len(), pages.len())
        );

        // NO_COLOR keeps the rows and the positioning, without any style.
        state.approval = Some(pending("echo ok"));
        state.approval_page = 0;
        state.approval_selected = 0;
        let view = approval_view(&mut state, 30).unwrap();
        let mut plain = Screen::new(Vec::new(), false);
        approval_rows(&mut plain, &view, false, Theme::Default, 24, 30).unwrap();
        let text = String::from_utf8(plain.writer).unwrap();
        assert!(
            text.contains(
                "\x1b[19;1H\r\x1b[?7l[1. 允许一次] 本次放行该工具调\x1b[?7h\x1b[K\x1b[20;1H\r\x1b[?7l 2. 本会话允许同类 本会话内自\x1b[?7h\x1b[K"
            ),
            "NO_COLOR keeps the row text: {text:?}"
        );
        assert!(
            !text.contains("\x1b[1;36m")
                && !text.contains("\x1b[1;33m")
                && !text.contains("\x1b[0m")
                && !text.contains("\x1b[1m")
                && !text.contains("\x1b[2m"),
            "NO_COLOR drops the styles and keeps only positioning: {text:?}"
        );

        // Inline mode: the same rows, one after another, ended by the status row;
        // the next redraw erases all of them and nothing but SGR codes are emitted.
        state.status.clear();
        state.approval = Some(pending("echo ok"));
        state.approval_selected = 2;
        let view = approval_view(&mut state, 100).unwrap();
        let mut inline = Screen::new(Vec::new(), true);
        inline.inline = true;
        approval_inline(&mut inline, &view, true, Theme::Default, 24, 100).unwrap();
        assert_eq!(
            view.status, "",
            "no running status leaves the status row empty"
        );
        let text = inline_list_text(&inline.writer);
        assert_eq!(
            text,
            format!(
                "\x1b[1;33m需要授权：shell (echo ok)\x1b[0m\r\n 1. 允许一次  本次放行该工具调用\r\n 2. 本会话允许同类 本会话内自动放行同类工具\r\n\x1b[1;36m[3. 拒绝]     拒绝本次调用\x1b[0m\r\n\x1b[2m{}\x1b[0m\r\n\x1b[1m{APPROVAL_HINT}\x1b[0m\r\n",
                "─".repeat(20)
            ),
            "the highlighted row follows `selected` and the status row is last: {text:?}"
        );
        assert!(inline.inline_drawn && inline.inline_up == 6);
        assert_eq!(
            inline.inline_row_widths,
            [25, 32, 43, 26, 20, APPROVAL_HINT.width(), 0],
            "every row is booked for a narrowing redraw, the empty status included"
        );
        for at in text.match_indices("\x1b[").map(|(at, _)| at) {
            let tail = &text[at + 2..];
            let end = tail
                .find(|c: char| !c.is_ascii_digit() && c != ';')
                .unwrap();
            assert_eq!(tail.as_bytes()[end], b'm', "only SGR codes: {text:?}");
        }
        inline.restore_at(inline.width, 24).unwrap();
        let erased = String::from_utf8(inline.writer).unwrap();
        assert!(
            erased.ends_with("\x1b[?25l\x1b[6A\x1b[1G\x1b[J"),
            "the next redraw erases exactly the six rows above the status: {erased:?}"
        );
        assert!(!inline.inline_drawn && inline.inline_up == 0);

        // A running status closes the prompt and is booked like the rows above it,
        // so a narrower terminal counts its wraps before erasing.
        state.status = "⠋ 2s · 调用工具: Write · 排队 0 · Ctrl+C 取消".into();
        let view = approval_view(&mut state, 100).unwrap();
        let mut running = Screen::new(Vec::new(), true);
        running.inline = true;
        approval_inline(&mut running, &view, true, Theme::Default, 24, 100).unwrap();
        let text = inline_list_text(&running.writer);
        assert!(
            text.ends_with(&format!(
                "\x1b[1m{APPROVAL_HINT}\x1b[0m\r\n\x1b[2m{}\x1b[0m",
                state.status
            )),
            "the status row is last: {text:?}"
        );
        assert_eq!(
            running.inline_row_widths,
            [25, 32, 43, 26, 20, APPROVAL_HINT.width(), state.status.width()],
            "the status row is booked after the hint: {:?}",
            running.inline_row_widths
        );
        assert!(
            running.inline_up == 6,
            "the status row still ends the prompt"
        );
    }

    const OPTIONS: [&str; 3] = ["方案 A：轻量", "方案 B：完整", "方案 C：延后"];
    const SINGLE_HINT: &str = "↑↓ 选择 · Enter 确认 · 1-3 快捷 · Esc 取消";

    fn question(
        multi: bool,
        options: &[&str],
    ) -> (State, tokio::sync::oneshot::Receiver<Option<String>>) {
        let (reply, answer) = tokio::sync::oneshot::channel();
        let state = State {
            question: Some(crate::engine::Question {
                question: "用哪个方案？".into(),
                options: options.iter().map(|option| (*option).to_owned()).collect(),
                multi,
                reply,
            }),
            question_checked: vec![false; options.len()],
            ..State::default()
        };
        (state, answer)
    }

    #[test]
    fn grapheme_backspace_in_question_search_picker_and_mcp_filter() {
        let (mut q, _reply) = question(false, &[]);
        key(&mut q, KeyCode::Enter);
        let mut search = State { search: Some(Search::default()), ..State::default() };
        let mut picker = State {
            picker: Some(Picker::sessions(vec![], None, &Default::default())),
            ..State::default()
        };
        let runtime = mcp_runtime();
        let mut mcp = mcp_panel(&runtime, Default::default(), vec![], true);
        for state in [&mut q, &mut search, &mut picker, &mut mcp] {
            state.insert("a👩‍⚕️");
            key(state, KeyCode::Backspace);
        }
        assert_eq!(q.question_input.as_deref(), Some("a"));
        assert_eq!(search.search.unwrap().query, "a");
        assert_eq!(picker.picker.unwrap().query, "a");
        assert_eq!(mcp.prompt().0, "a");
    }

    #[test]
    fn question_popup_single_takes_arrows_numbers_custom_and_esc() {
        use tokio::sync::oneshot::error::TryRecvError::Empty;
        let (mut s, mut answer) = question(false, &OPTIONS);
        s.draft = "kept".into();
        let typed = |s: &mut State, text: &str| {
            for c in text.chars() {
                key(s, KeyCode::Char(c));
            }
        };
        let answered = |s: &mut State, code: KeyCode, expected: Option<&str>| matches!(key(s, code), Action::Answer(a) if a.as_deref() == expected);

        // Keys that are no answer leave the question, the highlight and the draft
        // alone; a held or modified key is no answer either.
        for code in [
            KeyCode::Tab,
            KeyCode::Backspace,
            KeyCode::Delete,
            KeyCode::Home,
            KeyCode::End,
            KeyCode::Char(' '),
            KeyCode::Char('x'),
            KeyCode::Char('4'),
            KeyCode::Char('9'),
            KeyCode::F(6),
        ] {
            assert!(matches!(key(&mut s, code), Action::None), "{code:?}");
        }
        for event in [
            KeyEvent::new_with_kind(KeyCode::Char('1'), KeyModifiers::NONE, KeyEventKind::Repeat),
            KeyEvent::new(KeyCode::Char('2'), KeyModifiers::CONTROL),
            KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL),
            KeyEvent::new(KeyCode::Down, KeyModifiers::ALT),
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        ] {
            assert!(
                matches!(s.key(event), Action::None),
                "a held or modified key must not answer: {event:?}"
            );
        }
        assert!(s.question.is_some() && s.question_selected == 0 && s.draft == "kept");
        assert!(matches!(answer.try_recv(), Err(Empty)));
        s.insert("typed meanwhile");
        assert_eq!(s.draft, "kept", "nothing typed reaches the draft");

        // ↑/↓ cycle the highlight over the options and the custom row, wrapping at
        // both ends; a move answers nothing.
        for expected in [1, 2, 3, 0] {
            assert!(matches!(key(&mut s, KeyCode::Down), Action::None));
            assert_eq!(s.question_selected, expected);
        }
        key(&mut s, KeyCode::Up);
        assert_eq!(s.question_selected, 3, "↑ wraps before the first row");
        assert_eq!(
            s.question_rows()[3].0,
            format!("4. {QUESTION_CUSTOM}"),
            "the custom row is last"
        );

        // Enter sends the highlighted option.
        for (moves, expected) in [(0, OPTIONS[0]), (1, OPTIONS[1]), (2, OPTIONS[2])] {
            s.question_selected = 0;
            for _ in 0..moves {
                key(&mut s, KeyCode::Down);
            }
            assert!(
                answered(&mut s, KeyCode::Enter, Some(expected)),
                "{moves} ↓ then Enter"
            );
        }

        // The number of an option answers at once; the custom row has no shortcut.
        for (digit, expected) in [('1', OPTIONS[0]), ('2', OPTIONS[1]), ('3', OPTIONS[2])] {
            assert!(
                answered(&mut s, KeyCode::Char(digit), Some(expected)),
                "{digit}"
            );
        }
        assert!(matches!(key(&mut s, KeyCode::Char('4')), Action::None));
        assert!(s.question_input.is_none());

        // PgUp/PgDn only move the page of a long header, never the answer.
        key(&mut s, KeyCode::PageDown);
        key(&mut s, KeyCode::PageDown);
        key(&mut s, KeyCode::PageUp);
        assert_eq!(s.question_page, 1);
        assert!(s.question.is_some() && s.question_selected == 2);
        assert!(
            answered(&mut s, KeyCode::Enter, Some(OPTIONS[2])),
            "the page does not change what Enter sends"
        );

        // The custom row opens the input; list keys do nothing there, characters
        // build the answer, a paste lands in it and the draft is never touched.
        s.question_selected = 3;
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::None));
        assert_eq!(s.question_input.as_deref(), Some(""));
        assert!(matches!(answer.try_recv(), Err(Empty)));
        for code in [
            KeyCode::Up,
            KeyCode::Down,
            KeyCode::PageDown,
            KeyCode::Tab,
            KeyCode::Home,
        ] {
            assert!(matches!(key(&mut s, code), Action::None), "{code:?}");
        }
        assert_eq!(s.question_input.as_deref(), Some(""), "still empty");
        assert_eq!((s.question_selected, s.question_page), (3, 1));
        typed(&mut s, "都不要");
        s.insert(" pasted");
        assert_eq!(s.question_input.as_deref(), Some("都不要 pasted"));
        key(&mut s, KeyCode::Backspace);
        assert_eq!(s.question_input.as_deref(), Some("都不要 paste"));
        assert_eq!(s.draft, "kept", "Backspace edits the answer, not the draft");
        s.question_input = Some("  ".into());
        assert!(
            matches!(key(&mut s, KeyCode::Enter), Action::None),
            "whitespace alone submits nothing"
        );
        assert_eq!(s.question_input.as_deref(), Some("  "));

        // Esc leaves the input for the list without answering; the answer is sent
        // trimmed once Enter follows text.
        s.question_input = Some("draft answer".into());
        assert!(matches!(key(&mut s, KeyCode::Esc), Action::None));
        assert_eq!(s.question_input, None);
        assert!(s.question.is_some() && s.question_selected == 3);
        assert!(matches!(answer.try_recv(), Err(Empty)));
        key(&mut s, KeyCode::Enter);
        typed(&mut s, "  都不要  ");
        assert!(answered(&mut s, KeyCode::Enter, Some("都不要")));
        assert_eq!(s.question_input, None);

        // Esc in the list cancels; the display sends whichever it got.
        assert!(answered(&mut s, KeyCode::Esc, None));
        assert!(
            matches!(answer.try_recv(), Err(Empty)),
            "the key only decides"
        );
        let sent = s.question.take().unwrap().reply;
        assert!(sent.send(Some("方案 A".into())).is_ok());
        assert_eq!(answer.try_recv(), Ok(Some("方案 A".into())));
        let (orphan, _) = question(false, &OPTIONS);
        assert!(orphan.question.unwrap().reply.send(None).is_err());

        // Without a question the keys go to the draft.
        let mut s = State::default();
        key(&mut s, KeyCode::Char('y'));
        assert_eq!(s.draft, "y");
    }

    #[test]
    fn question_popup_multi_toggles_with_space_and_submits_checked() {
        use tokio::sync::oneshot::error::TryRecvError::Empty;
        let (mut s, mut answer) = question(true, &OPTIONS);
        s.draft = "kept".into();
        let checked = |s: &State, expected: &[bool]| s.question_checked == expected;
        let rows = |s: &State| {
            s.question_rows()
                .into_iter()
                .map(|(label, _)| label)
                .collect::<Vec<_>>()
        };
        let typed = |s: &mut State, text: &str| {
            for c in text.chars() {
                key(s, KeyCode::Char(c));
            }
        };
        assert_eq!(
            rows(&s),
            [
                "[ ] 1. 方案 A：轻量",
                "[ ] 2. 方案 B：完整",
                "[ ] 3. 方案 C：延后",
                "4. 自定义输入…"
            ]
        );
        assert_eq!(s.question_rows()[3].1, QUESTION_CUSTOM_NOTE);
        assert!(
            s.question_rows()[..3]
                .iter()
                .all(|(_, note)| note.is_empty())
        );

        // Enter with nothing checked submits nothing; the question stays.
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::None));
        assert!(s.question.is_some());

        // Space toggles the highlighted row and a digit toggles its option, whatever
        // is highlighted; the answer lists the checked options in their own order.
        assert!(matches!(key(&mut s, KeyCode::Char(' ')), Action::None));
        assert!(checked(&s, &[true, false, false]));
        assert!(matches!(key(&mut s, KeyCode::Char('3')), Action::None));
        assert!(checked(&s, &[true, false, true]));
        key(&mut s, KeyCode::Down);
        key(&mut s, KeyCode::Char(' '));
        assert!(checked(&s, &[true, true, true]));
        key(&mut s, KeyCode::Char(' '));
        assert!(checked(&s, &[true, false, true]));
        assert_eq!(
            rows(&s)[..3],
            [
                "[x] 1. 方案 A：轻量",
                "[ ] 2. 方案 B：完整",
                "[x] 3. 方案 C：延后"
            ]
        );
        assert!(matches!(answer.try_recv(), Err(Empty)));
        assert!(
            matches!(
                key(&mut s, KeyCode::Enter),
                Action::Answer(text) if text == Some("方案 A：轻量, 方案 C：延后".into())
            ),
            "the answer is the checked options joined with a comma"
        );

        // A custom answer becomes a checked row between the options and the custom
        // row; an option's own text checks that option instead.
        key(&mut s, KeyCode::Down);
        key(&mut s, KeyCode::Down);
        assert_eq!(s.question_selected, 3, "the custom row");
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::None));
        assert!(s.question_input.is_some());
        typed(&mut s, "都不要");
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::None));
        assert_eq!(s.question_input, None, "back in the list");
        assert_eq!(s.question_extras, [("都不要".to_owned(), true)]);
        assert_eq!(s.question_selected, 3, "the new row is the highlighted one");
        assert_eq!(
            rows(&s),
            [
                "[x] 1. 方案 A：轻量",
                "[ ] 2. 方案 B：完整",
                "[x] 3. 方案 C：延后",
                "[x] 都不要",
                "4. 自定义输入…"
            ]
        );
        key(&mut s, KeyCode::Down);
        assert_eq!(s.question_selected, 4, "the custom row moved down");
        assert!(
            matches!(key(&mut s, KeyCode::Char(' ')), Action::None),
            "Space opens the input on the custom row"
        );
        assert!(s.question_input.is_some());
        typed(&mut s, OPTIONS[1]);
        key(&mut s, KeyCode::Enter);
        assert!(
            checked(&s, &[true, true, true]),
            "an option's text checks it"
        );
        assert_eq!(s.question_extras.len(), 1);
        key(&mut s, KeyCode::Enter);
        assert!(s.question_input.is_some());
        typed(&mut s, "都不要");
        key(&mut s, KeyCode::Enter);
        assert_eq!(
            s.question_extras,
            [("都不要".to_owned(), true)],
            "the same answer again checks the existing row"
        );

        // The extra row toggles like an option and joins the answer after them.
        key(&mut s, KeyCode::Up);
        assert_eq!(s.question_selected, 3);
        key(&mut s, KeyCode::Char(' '));
        assert_eq!(s.question_extras, [("都不要".to_owned(), false)]);
        assert!(
            matches!(
                key(&mut s, KeyCode::Enter),
                Action::Answer(text) if text == Some("方案 A：轻量, 方案 B：完整, 方案 C：延后".into())
            ),
            "an unchecked custom answer is left out"
        );
        key(&mut s, KeyCode::Char(' '));
        for digit in ['1', '2', '3'] {
            key(&mut s, KeyCode::Char(digit));
        }
        assert!(
            matches!(key(&mut s, KeyCode::Enter), Action::Answer(text) if text == Some("都不要".into())),
            "a custom answer alone is the answer"
        );

        // ↑/↓ wrap over the options, the custom answer and the custom row.
        s.question_selected = 0;
        key(&mut s, KeyCode::Up);
        assert_eq!(s.question_selected, 4);
        for expected in 0..=4 {
            key(&mut s, KeyCode::Down);
            assert_eq!(s.question_selected, expected);
        }
        assert!(matches!(key(&mut s, KeyCode::Esc), Action::Answer(None)));
        assert!(matches!(answer.try_recv(), Err(Empty)));
        assert_eq!(s.draft, "kept");
    }

    #[test]
    fn question_popup_plain_wraps_and_inline_books_its_rows() {
        let options: Vec<String> = OPTIONS.iter().map(|option| (*option).to_owned()).collect();
        let custom_label = format!("4. {QUESTION_CUSTOM}");
        let custom = row_text(&custom_label, QUESTION_CUSTOM_NOTE);
        assert!(
            custom.starts_with(&custom_label) && custom.ends_with(QUESTION_CUSTOM_NOTE),
            "the custom row is its label, padded to the note column, then the note: {custom:?}"
        );
        assert_eq!(question_head("用哪个方案？"), "? 用哪个方案？");
        assert_eq!(
            question_head("用哪个方案？\n\x1b[2J\tx"),
            "? 用哪个方案？ [2J x",
            "control codes and line breaks cannot forge a second line"
        );
        assert_eq!(question_hint(false, 3, false), SINGLE_HINT);
        assert_eq!(
            question_hint(false, 9, false),
            "↑↓ 选择 · Enter 确认 · 1-9 快捷 · Esc 取消"
        );
        assert_eq!(question_hint(true, 3, false), QUESTION_HINT_MULTI);
        assert_eq!(question_hint(false, 3, true), QUESTION_HINT_INPUT);
        assert_eq!(
            question_plain("用哪个方案？", &options, false, 200),
            [
                "? 用哪个方案？",
                "1. 方案 A：轻量",
                "2. 方案 B：完整",
                "3. 方案 C：延后",
                &custom,
                SINGLE_HINT,
            ]
        );
        assert_eq!(
            question_plain("用哪个方案？", &options, true, 200),
            [
                "? 用哪个方案？",
                "[ ] 1. 方案 A：轻量",
                "[ ] 2. 方案 B：完整",
                "[ ] 3. 方案 C：延后",
                custom.as_str(),
                QUESTION_HINT_MULTI,
            ]
        );
        let squashed = |text: &str| text.replace(' ', "");
        let whole = format!(
            "? 用哪个方案？ 1. 方案 A：轻量 2. 方案 B：完整 3. 方案 C：延后 4. {QUESTION_CUSTOM} {QUESTION_CUSTOM_NOTE} {SINGLE_HINT}"
        );
        for width in [10, 12, 24, 40, 47] {
            let rows = question_plain("用哪个方案？", &options, false, width);
            assert_eq!(
                squashed(&rows.concat()),
                squashed(&whole),
                "width {width}: {rows:?}"
            );
            assert!(
                rows.iter()
                    .all(|row| row.width() <= width && !row.is_empty()),
                "width {width}: {rows:?}"
            );
        }
        assert_eq!(
            question_plain("用哪个方案？", &options, false, 10)[..3],
            ["?", "用哪个方案", "？"],
            "a header without spaces is split by cells, every row within the width"
        );

        // The view: the header page, the hint of the mode and the running status; the
        // input shows the typed text instead and never pages.
        let (mut state, _answer) = question(false, &OPTIONS);
        state.status = "⠋ 3s · 调用工具".into();
        state.question_selected = 1;
        let view = question_view(&mut state, 100).unwrap();
        assert_eq!(view.page, "? 用哪个方案？");
        assert_eq!(view.selected, 1);
        assert_eq!(view.hint, SINGLE_HINT);
        assert_eq!(view.status, "⠋ 3s · 调用工具");
        let (reply, _) = tokio::sync::oneshot::channel();
        state.question = Some(crate::engine::Question {
            question: "x".repeat(5000),
            options: options.clone(),
            multi: false,
            reply,
        });
        let pages = cells(&question_head(&"x".repeat(5000)), 80);
        assert!(pages.len() > 40);
        state.question_page = 5;
        let view = question_view(&mut state, 80).unwrap();
        assert_eq!(view.page, pages[5]);
        assert_eq!(view.hint, format!("{SINGLE_HINT}{APPROVAL_PAGES}"));
        assert_eq!(view.status, format!("PgUp/PgDn 6/{}", pages.len()));
        state.question_page = pages.len() + 3;
        let view = question_view(&mut state, 80).unwrap();
        assert_eq!(
            state.question_page,
            pages.len() - 1,
            "clamped to the last page"
        );
        assert_eq!(view.page, pages[pages.len() - 1]);
        state.question_input = Some("答案".into());
        let view = question_view(&mut state, 80).unwrap();
        assert_eq!(
            view.hint, QUESTION_HINT_INPUT,
            "the input carries no paging suffix"
        );
        assert_eq!(view.status, "> 答案");
        let mut none = State::default();
        assert!(question_view(&mut none, 100).is_none());

        // Alternate mode: the header page and the rows in the menu area, the footer
        // below it, the highlighted row marked.
        let (mut state, _answer) = question(false, &OPTIONS);
        state.status = "⠋ 3s · 调用工具".into();
        let view = question_view(&mut state, 100).unwrap();
        let items = state.question_rows();
        let mut out = Screen::new(Vec::new(), true);
        list_rows(&mut out, &view, &items, true, Theme::Default, 24, 100).unwrap();
        let text = String::from_utf8(out.writer).unwrap();
        assert!(
            text.starts_with("\x1b[17;1H\r\x1b[?7l\x1b[1;33m? 用哪个方案？\x1b[0m\x1b[?7h\x1b[K"),
            "{text:?}"
        );
        assert!(
            text.contains(&format!(
                "\x1b[18;1H\r\x1b[?7l\x1b[1;36m[1. 方案 A：轻量]\x1b[0m\x1b[?7h\x1b[K\x1b[19;1H\r\x1b[?7l 2. 方案 B：完整\x1b[?7h\x1b[K\x1b[20;1H\r\x1b[?7l 3. 方案 C：延后\x1b[?7h\x1b[K\x1b[21;1H\r\x1b[?7l {custom}\x1b[?7h\x1b[K"
            )),
            "the first row highlighted, the others plain, the custom row with its note: {text:?}"
        );
        assert!(
            text.ends_with(&format!(
                "\x1b[22;1H\r\x1b[?7l\x1b[2m{}\x1b[0m\x1b[?7h\x1b[K\x1b[23;1H\r\x1b[?7l\x1b[1m{SINGLE_HINT}\x1b[0m\x1b[?7h\x1b[K\x1b[24;1H\r\x1b[?7l\x1b[2m⠋ 3s · 调用工具\x1b[0m\x1b[?7h\x1b[K\x1b[?25l",
                "─".repeat(100)
            )),
            "separator, hint, status, cursor hidden: {text:?}"
        );
        assert_eq!(text.matches("\x1b[?7l").count(), 8, "every row disables autowrap: {text:?}");
        assert_eq!(
            text.matches("\x1b[?7h").count(),
            text.matches("\x1b[?7l").count(),
            "autowrap is restored after every row: {text:?}"
        );
        assert!(text.ends_with("\x1b[?7h\x1b[K\x1b[?25l"), "the last row restores autowrap: {text:?}");
        assert_eq!(text.matches("\x1b[1;36m").count(), 1, "{text:?}");
        assert!(
            !text.contains('›'),
            "no prompt while the question waits: {text:?}"
        );

        // A small terminal keeps the highlighted row visible.
        state.question_selected = 3;
        let view = question_view(&mut state, 100).unwrap();
        let mut short = Screen::new(Vec::new(), true);
        list_rows(&mut short, &view, &items, true, Theme::Default, 7, 100).unwrap();
        let text = String::from_utf8(short.writer).unwrap();
        assert!(
            text.contains(&format!(
                "\x1b[3;1H\r\x1b[?7l\x1b[1;33m? 用哪个方案？\x1b[0m\x1b[?7h\x1b[K\x1b[4;1H\r\x1b[?7l\x1b[1;36m{}\x1b[0m\x1b[?7h\x1b[K\x1b[5;1H\r\x1b[?7l\x1b[2m",
                row_text(&format!("[4. {QUESTION_CUSTOM}]"), QUESTION_CUSTOM_NOTE)
            )) && !text.contains("方案 A"),
            "the header and the highlighted row above the footer: {text:?}"
        );
        assert_eq!(text.matches("\x1b[?7l").count(), 5, "every short-window row disables autowrap: {text:?}");
        assert_eq!(
            text.matches("\x1b[?7h").count(),
            text.matches("\x1b[?7l").count(),
            "the short window restores autowrap after every row: {text:?}"
        );
        assert!(text.ends_with("\x1b[?7h\x1b[K\x1b[?25l"), "the short window ends with autowrap on: {text:?}");

        // Multi rows carry their boxes, the custom answers between options and the
        // custom row; NO_COLOR keeps the text and the positioning without a style.
        let (mut state, _answer) = question(true, &OPTIONS);
        state.question_checked = vec![true, false, true];
        state.question_extras = vec![("都不要".into(), false)];
        state.question_selected = 3;
        let view = question_view(&mut state, 100).unwrap();
        assert_eq!(view.hint, QUESTION_HINT_MULTI);
        let items = state.question_rows();
        assert_eq!(
            items
                .iter()
                .map(|(label, _)| label.as_str())
                .collect::<Vec<_>>(),
            [
                "[x] 1. 方案 A：轻量",
                "[ ] 2. 方案 B：完整",
                "[x] 3. 方案 C：延后",
                "[ ] 都不要",
                "4. 自定义输入…"
            ]
        );
        let mut plain = Screen::new(Vec::new(), false);
        list_rows(&mut plain, &view, &items, false, Theme::Default, 24, 30).unwrap();
        let text = String::from_utf8(plain.writer).unwrap();
        assert!(
            text.contains("\x1b[16;1H\r\x1b[?7l? 用哪个方案？\x1b[?7h\x1b[K\x1b[17;1H\r\x1b[?7l [x] 1. 方案 A：轻量\x1b[?7h\x1b[K\x1b[18;1H\r\x1b[?7l [ ] 2. 方案 B：完整\x1b[?7h\x1b[K\x1b[19;1H\r\x1b[?7l [x] 3. 方案 C：延后\x1b[?7h\x1b[K\x1b[20;1H\r\x1b[?7l[[ ] 都不要]\x1b[?7h\x1b[K\x1b[21;1H\r\x1b[?7l 4. 自定义输入… 输入自己的答案\x1b[?7h\x1b[K\x1b[22;1H\r\x1b[?7l──────────────────────────────\x1b[?7h\x1b[K\x1b[23;1H\r\x1b[?7l↑↓ 选择 · Space 勾选 · Enter\x1b[?7h\x1b[K\x1b[24;1H\r\x1b[?7l提交 · Esc 取消\x1b[?7h\x1b[K"),
            "NO_COLOR keeps the rows, the highlighted one bracketed: {text:?}"
        );
        assert_eq!(text.matches("\x1b[?7l").count(), 9, "every NO_COLOR row disables autowrap: {text:?}");
        assert_eq!(
            text.matches("\x1b[?7h").count(),
            text.matches("\x1b[?7l").count(),
            "NO_COLOR restores autowrap after every row: {text:?}"
        );
        assert!(text.ends_with("\x1b[?7h\x1b[K\x1b[?25l"), "NO_COLOR ends with autowrap on: {text:?}");
        assert!(
            !text.contains("\x1b[1;36m")
                && !text.contains("\x1b[1;33m")
                && !text.contains("\x1b[0m")
                && !text.contains("\x1b[1m")
                && !text.contains("\x1b[2m"),
            "NO_COLOR drops the styles and keeps only positioning: {text:?}"
        );

        // Inline mode: the same rows one after another, the status row last, booked
        // for the next redraw; only SGR codes are emitted.
        let (mut state, _answer) = question(false, &OPTIONS);
        state.question_selected = 1;
        let view = question_view(&mut state, 100).unwrap();
        let items = state.question_rows();
        let mut inline = Screen::new(Vec::new(), true);
        inline.inline = true;
        list_inline(&mut inline, &view, &items, true, Theme::Default, 24, 100).unwrap();
        assert_eq!(
            view.status, "",
            "no running status leaves the status row empty"
        );
        let text = inline_list_text(&inline.writer);
        assert_eq!(
            text,
            format!(
                "\x1b[1;33m? 用哪个方案？\x1b[0m\r\n 1. 方案 A：轻量\r\n\x1b[1;36m[2. 方案 B：完整]\x1b[0m\r\n 3. 方案 C：延后\r\n {custom}\r\n\x1b[2m{}\x1b[0m\r\n\x1b[1m{SINGLE_HINT}\x1b[0m\r\n",
                "─".repeat(20)
            ),
            "the highlighted row follows `selected`: {text:?}"
        );
        assert!(inline.inline_drawn && inline.inline_up == 7);
        assert_eq!(
            inline.inline_row_widths,
            [
                "? 用哪个方案？".width(),
                " 1. 方案 A：轻量".width(),
                "[2. 方案 B：完整]".width(),
                " 3. 方案 C：延后".width(),
                format!(" {custom}").width(),
                20,
                SINGLE_HINT.width(),
                0
            ],
            "every row is booked for a narrowing redraw, the empty status included"
        );
        for at in text.match_indices("\x1b[").map(|(at, _)| at) {
            let tail = &text[at + 2..];
            let end = tail
                .find(|c: char| !c.is_ascii_digit() && c != ';')
                .unwrap();
            assert_eq!(tail.as_bytes()[end], b'm', "only SGR codes: {text:?}");
        }
        inline.restore_at(inline.width, 24).unwrap();
        let erased = String::from_utf8(inline.writer).unwrap();
        assert!(
            erased.ends_with("\x1b[?25l\x1b[7A\x1b[1G\x1b[J"),
            "the next redraw erases exactly the seven rows above the status: {erased:?}"
        );
        assert!(!inline.inline_drawn && inline.inline_up == 0);

        // The plain transcript prints the row the highlight moved to, a toggle and a
        // custom answer, and the hint of the mode entered, instead of redrawing.
        let (mut state, _answer) = question(true, &OPTIONS);
        let noted = |out: &mut Screen<Vec<u8>>, state: &mut State, code: KeyCode| -> String {
            let before = (
                state.question_selected,
                state.question_rows(),
                state.question_input.clone(),
            );
            assert!(matches!(key(state, code), Action::None), "{code:?}");
            let written = out.writer.len();
            question_plain_note(out, state, before.0, &before.1, before.2.as_deref(), code)
                .unwrap();
            String::from_utf8(out.writer[written..].to_vec()).unwrap()
        };
        let mut plain = Screen::new(Vec::new(), false);
        assert_eq!(
            noted(&mut plain, &mut state, KeyCode::Down),
            "> [ ] 2. 方案 B：完整\r\n"
        );
        assert_eq!(
            noted(&mut plain, &mut state, KeyCode::Char(' ')),
            "> [x] 2. 方案 B：完整\r\n"
        );
        assert_eq!(
            noted(&mut plain, &mut state, KeyCode::Char('2')),
            "> [ ] 2. 方案 B：完整\r\n"
        );
        assert_eq!(
            noted(&mut plain, &mut state, KeyCode::PageDown),
            "",
            "paging prints nothing"
        );
        key(&mut state, KeyCode::Down);
        key(&mut state, KeyCode::Down);
        assert_eq!(state.question_selected, 3);
        assert_eq!(
            noted(&mut plain, &mut state, KeyCode::Enter),
            format!("{QUESTION_HINT_INPUT}\r\n"),
            "opening the input prints its hint"
        );
        assert_eq!(
            noted(&mut plain, &mut state, KeyCode::Char('都')),
            "",
            "typing is echoed in place"
        );
        assert_eq!(
            noted(&mut plain, &mut state, KeyCode::Esc),
            format!("{QUESTION_HINT_MULTI}\r\n"),
            "Esc discards the typed text: only the hint of the list returns"
        );
        assert!(state.question_extras.is_empty());
        key(&mut state, KeyCode::Enter);
        state.question_input = Some("都不要".into());
        assert_eq!(
            noted(&mut plain, &mut state, KeyCode::Enter),
            format!("> 都不要\r\n{QUESTION_HINT_MULTI}\r\n"),
            "a custom answer, then the hint of the list"
        );
        assert_eq!(
            noted(&mut plain, &mut state, KeyCode::Up),
            "> [ ] 3. 方案 C：延后\r\n"
        );

        // In the plain transcript the prompt line echoes the answer being typed in
        // place of the draft, and shows nothing while the list waits.
        state.question_input = Some("都不要".into());
        plain.width = 20;
        plain_input(&mut plain, &mut state).unwrap();
        assert!(
            plain.writer.ends_with("\r> 都不要".as_bytes()),
            "the answer replaces the prompt: {:?}",
            plain.writer
        );
        assert_eq!(plain.plain_draft, 2 + "都不要".width());
        state.question_input = None;
        plain_input(&mut plain, &mut state).unwrap();
        assert_eq!(plain.plain_draft, 0, "the echo is erased with the input");
        assert_eq!(state.draft, "");
    }

    #[test]
    fn mention_menu_completes_paths_and_dismisses_without_clearing() {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "lyon-mention-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("docs")).unwrap();
        for path in ["src/alpha.rs", "src/beryl.rs", "docs/read"] {
            std::fs::write(root.join(path), "x").unwrap();
        }
        let mut s = State {
            tools: Some(crate::tools::Tools::new(&root, false, false).unwrap()),
            ..State::default()
        };
        let tab = |s: &mut State| key(s, KeyCode::Tab);

        s.insert("@src/alpha.rs，继续");
        for _ in 0..6 {
            key(&mut s, KeyCode::Left);
        }
        tab(&mut s);
        assert_eq!(s.draft, "@src/alpha.rs，继续");
        assert_eq!(s.cursor, "@src/alpha.rs".len());
        key(&mut s, KeyCode::End);
        key(&mut s, KeyCode::Esc);
        key(&mut s, KeyCode::Esc);

        s.insert("请看@src/a");
        assert!(s.shown().is_some());
        assert!(matches!(s.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT)), Action::None));
        assert_eq!(s.draft, "请看@src/a\n");
        s.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        s.insert("请看@src/a");
        assert_eq!(
            s.menu(),
            Some(Menu::Mention {
                at: 6,
                query: "src/a".into()
            }),
            "CJK text before @ opens the menu without a space"
        );
        assert_eq!(s.entries(), [("@src/alpha.rs".to_owned(), String::new())]);
        assert!(matches!(tab(&mut s), Action::None));
        assert_eq!(s.draft, "请看@src/alpha.rs ");
        assert_eq!(s.cursor, s.draft.len());
        assert_eq!(s.menu(), None, "the trailing space ends the mention");
        assert_eq!(
            s.mentions.as_ref().unwrap().0,
            "src/a",
            "the walk is cached per query"
        );

        s.insert("@src/beryl.rs");
        assert!(
            matches!(key(&mut s, KeyCode::Enter), Action::Preview(t) if t == "请看@src/alpha.rs @src/beryl.rs")
        );
        s.insert("@src/be");
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::None));
        assert_eq!(s.draft, "@src/beryl.rs ");

        s.insert("@docs/r");
        assert!(matches!(tab(&mut s), Action::None));
        assert_eq!(s.draft, "@src/beryl.rs @docs/read ");

        s.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        s.insert("/read @src/a");
        assert_eq!(
            s.mention(),
            Some((6, "src/a".into())),
            "slash arguments complete too"
        );
        assert!(matches!(key(&mut s, KeyCode::Esc), Action::None));
        assert_eq!(s.draft, "/read @src/a");
        assert_eq!(s.menu(), None);
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::Preview(t) if t == "/read @src/a"));
        assert_eq!(s.history.last(), Some(&"/read @src/a".to_owned()));

        s.insert("@src/");
        assert_eq!(s.entries().len(), 2);
        key(&mut s, KeyCode::Down);
        assert_eq!(s.selected, 1);
        assert!(matches!(tab(&mut s), Action::None));
        assert_eq!(s.draft, "@src/beryl.rs ");
        s.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        s.insert("@");
        assert_eq!(
            s.entries(),
            [
                ("@docs/read".to_owned(), String::new()),
                ("@src/alpha.rs".to_owned(), String::new()),
                ("@src/beryl.rs".to_owned(), String::new())
            ],
            "an empty query lists everything, sorted"
        );
        assert!(matches!(
            s.key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE)),
            Action::None
        ));
        assert!(matches!(tab(&mut s), Action::None));
        assert_eq!(s.draft, "@docs/read ");

        s.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        s.insert("mail me@example.com");
        assert_eq!(s.menu(), None);
        s.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        s.insert("/he");
        assert_eq!(s.menu(), Some(Menu::Slash));
        assert_eq!(
            State {
                tools: None,
                ..State::default()
            }
            .mention(),
            None,
            "preview has no completion source"
        );

        for (draft, steps, expected, cursor) in [
            ("@src/a and more", 6, "@src/alpha.rs and more", 13),
            ("@src/a, x", 6, "@src/alpha.rs, x", 13),
            ("@src/a中文", 6, "@src/alpha.rs 中文", 14),
            ("@src/alpha.rsmore", 13, "@src/alpha.rs more", 14),
        ] {
            key(&mut s, KeyCode::End);
            s.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
            s.insert(draft);
            key(&mut s, KeyCode::Home);
            for _ in 0..steps {
                key(&mut s, KeyCode::Right);
            }
            assert!(s.menu().is_some(), "{draft}");
            assert!(matches!(tab(&mut s), Action::None), "{draft}");
            assert_eq!(s.draft, expected);
            assert_eq!(s.cursor, cursor, "{draft}");
        }
        assert!(matches!(
            s.key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)),
            Action::None
        ));
        assert!(matches!(key(&mut s, KeyCode::Backspace), Action::None));
        assert!(s.menu().is_some(), "editing brings the dismissed menu back");

        key(&mut s, KeyCode::End);
        s.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        s.insert("@src/a");
        for code in [KeyCode::Right, KeyCode::Left, KeyCode::Home, KeyCode::End] {
            key(&mut s, KeyCode::Home);
            key(&mut s, KeyCode::Right);
            assert_eq!(s.entries().len(), 3, "the cursor after @ lists every file");
            key(&mut s, KeyCode::Down);
            key(&mut s, KeyCode::Down);
            assert_eq!(s.selected, 2);
            key(&mut s, code);
            assert_eq!(s.selected, 0, "{code:?} restarts the @ selection");
        }
        assert!(matches!(tab(&mut s), Action::None));
        assert_eq!(s.draft, "@src/alpha.rs ");

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn shift_enter_edits_instead_of_accepting_completion() {
        let shift = KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT);
        for draft in ["/he", "/help", "/permissions mode", "/effort "] {
            let mut s = State::default();
            s.insert(draft);
            assert_eq!(s.shown(), Some(Menu::Slash), "{draft}");
            if draft.ends_with(' ') { key(&mut s, KeyCode::Down); }
            assert!(matches!(s.key(shift), Action::None));
            assert_eq!(s.draft, format!("{draft}\n"));
            assert_eq!(s.cursor, s.draft.len());
            assert!(s.history.is_empty() && s.shown().is_none() && !s.menu_navigated);
        }
        let mut s = State::default();
        s.insert("/he中文");
        key(&mut s, KeyCode::Left);
        assert!(matches!(s.key(shift), Action::None));
        assert_eq!(s.draft, "/he中\n文");
        assert_eq!(s.cursor, "/he中\n".len());
    }

    #[test]
    fn ctr42_handoff_preserves_history_and_completions_match() -> io::Result<()> {
        for pinned in [true, false] {
            let mut out = Screen::new(Vec::new(), true);
            out.set_mode(Mode::Inline);
            out.pinned_dock = pinned;
            clear_view(&mut out, &State::default(), None)?;
            prepare_live_page(&mut out)?;
            let frame = String::from_utf8(out.writer).unwrap();
            assert_eq!(frame.matches("\x1b[2K").count(), usize::from(out.rows));
            assert!(!frame.contains("\x1b[2J") && !frame.contains("\x1b[3J"));
        }
        let entries = |cmd: &str| SUBCOMMANDS.iter().find(|(c, _)| *c == cmd).unwrap().1
            .iter().map(|(sub, _)| *sub).collect::<std::collections::BTreeSet<_>>();
        assert_eq!(entries("/plugin"), entries("/plugins"));
        assert!(entries("/effort").contains("minimal"));
        for key in ["mode reset", "mode read-only", "mode full-access", "global status", "once cancel", "check shell "] {
            assert!(entries("/permissions").contains(key));
        }
        Ok(())
    }

    #[test]
    fn review_pages_the_transcript_and_any_key_returns_to_the_bottom() {
        let mut s = State {
            scrollable: true,
            ..State::default()
        };
        s.insert("/");
        assert!(matches!(key(&mut s, KeyCode::PageUp), Action::None));
        let size = page_size(terminal::size().map_or(24, |(_, rows)| rows));
        let last_page = (s.entries().len() - 1) / size * size;
        assert_eq!(
            s.selected, last_page,
            "the open slash menu pages first: its last page"
        );
        key(&mut s, KeyCode::Esc);
        let Action::Scroll(up) = key(&mut s, KeyCode::PageUp) else {
            panic!("PageUp reviews");
        };
        let Action::Scroll(down) = key(&mut s, KeyCode::PageDown) else {
            panic!("PageDown reviews");
        };
        assert!(up < 0 && down == -up);
        assert!(
            matches!(
                key(
                    &mut State {
                        scrollable: false,
                        ..State::default()
                    },
                    KeyCode::PageUp
                ),
                Action::None
            ),
            "inline and plain modes keep their native scrollback"
        );
        assert_eq!(
            s.draft, "/",
            "the first Esc hid the picker and kept the draft"
        );
        key(&mut s, KeyCode::Esc);
        key(&mut s, KeyCode::Esc);
        assert!(s.draft.is_empty(), "double Esc clears it");

        s.insert("hello");
        s.scroll = Some(4);
        assert!(matches!(key(&mut s, KeyCode::PageUp), Action::Scroll(_)));
        assert_eq!(s.scroll, Some(4), "paging keeps the review position");
        for code in [KeyCode::End, KeyCode::Esc] {
            s.scroll = Some(4);
            assert!(matches!(key(&mut s, code), Action::None));
            assert_eq!(s.scroll, None);
            assert_eq!(s.draft, "hello", "leaving the review never edits the draft");
        }
        s.scroll = Some(4);
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::Preview(t) if t == "hello"));
        assert_eq!(s.scroll, None);
        s.scroll = Some(4);
        key(&mut s, KeyCode::Char('中'));
        assert_eq!(s.scroll, None);
        assert_eq!(s.draft, "中");

        assert_eq!(scrolled(30, 21, None, -20), Some(0));
        assert_eq!(scrolled(30, 21, Some(0), 20), None);
        assert_eq!(scrolled(30, 21, None, -3), Some(6));
        assert_eq!(scrolled(30, 21, Some(6), 3), None);
        assert_eq!(scrolled(30, 21, Some(6), -3), Some(3));
        assert_eq!(
            scrolled(30, 21, Some(3), 100),
            None,
            "overshoot lands at the bottom"
        );
        assert_eq!(
            scrolled(30, 21, None, -100),
            Some(0),
            "overshoot stops at the oldest row"
        );
        assert_eq!(
            scrolled(5, 21, None, -20),
            None,
            "a short transcript cannot scroll"
        );
        assert_eq!(
            scrolled(21, 21, Some(0), -1),
            None,
            "a full single screen has no older rows"
        );

        let line = status_line("⠋ 3s · 调用工具 · 排队 0 · Ctrl+C 取消", SCROLL_HINT, 60);
        assert!(
            line.ends_with(SCROLL_HINT) && line.width() == 60,
            "{line:?}"
        );
        assert!(line.starts_with('⠋'));
        let narrow = status_line("abcdefghij", "↑ 回看中", 14);
        assert_eq!(narrow, "abcde ↑ 回看中");
        assert_eq!(
            status_line("abcdefghij", "↑ 回看中", 9),
            " ↑ 回看中",
            "the label yields first"
        );
        assert_eq!(status_line("", "就绪", 10), "      就绪");
        assert_eq!(
            status_line("标签", "就绪", 4),
            "就绪",
            "the right label wins when cramped"
        );
    }

    #[test]
    fn review_view_draws_buffered_rows_with_their_style_and_holds_new_text() {
        let mut out = Screen::new(Vec::new(), true);
        out.width = 10;
        for text in ["L01", "L02", "L03", "L04", "L05", "L06", "L07", "L08"] {
            transcript(&mut out, text).unwrap();
        }
        assert_eq!(transcript_rows(&out), 9, "eight lines plus the cursor row");
        assert_eq!(line_rows("abc\n", 10), (1, vec![0]));
        assert_eq!(line_rows("abc", 10), (1, vec![0]));
        assert_eq!(line_rows("", 10), (0, vec![0]));
        assert_eq!(line_rows("\n", 10), (1, vec![0]));
        assert_eq!(
            line_rows(&format!("{}\n", "a".repeat(23)), 10),
            (3, vec![0, 10, 20]),
            "wrapped rows start where the terminal would break"
        );

        out.writer.clear();
        draw_scroll(&mut out, 2, 8).unwrap();
        let text = String::from_utf8(out.writer.clone()).unwrap();
        assert_eq!(text.matches("\x1b[2K").count(), 5, "clear only the transcript");
        assert!(!text.contains("\x1b[J"));
        for (row, line) in ["L03", "L04", "L05", "L06", "L07"].iter().enumerate() {
            assert!(
                text.contains(&format!("\x1b[{};1H{line}", row + 1)),
                "{text:?}"
            );
        }
        for hidden in ["L01", "L02", "L08"] {
            assert!(
                !text.contains(hidden),
                "{hidden} is outside the reviewed rows: {text:?}"
            );
        }
        assert_eq!(
            out.column, 0,
            "reviewing leaves the transcript cursor alone"
        );

        let mut styled_out = Screen::new(Vec::new(), true);
        styled_out.width = 6;
        styled_out.append("\x1b[2m· 中文字太多啦\n").unwrap();
        styled_out.append("\x1b[1;36mT\x1b[0m plain\n").unwrap();
        let (count, starts) = line_rows("\x1b[2m· 中文字太多啦\n", 6);
        assert_eq!((count, starts), (3, vec![0, 13, 22]));
        draw_scroll(&mut styled_out, 0, 9).unwrap();
        let text = String::from_utf8(styled_out.writer).unwrap();
        assert!(text.contains("\x1b[1;1H\x1b[2m· 中文"), "{text:?}");
        assert!(
            text.contains("· 中文字太多啦\x1b[0m\x1b[4;1H"),
            "wrapped rows stay contiguous: {text:?}"
        );
        assert!(text.contains("\x1b[1;36mT\x1b[0m plain"), "{text:?}");
        assert_eq!(style_at("\x1b[1;36mabc\x1b[0mdef", 15), "\x1b[0m");
        assert_eq!(style_at("\x1b[1;36mabc\x1b[0mdef", 7), "\x1b[1;36m");
        assert_eq!(
            style_at("\x1b[2mfrom\x1b[0m", 7),
            "\x1b[2m",
            "only the escape's own m ends it"
        );
        assert_eq!(style_at("abcdef", 3), "");

        out.held = true;
        out.writer.clear();
        transcript(&mut out, "L09").unwrap();
        reply_save(&mut out);
        assert!(
            out.writer.is_empty(),
            "{}",
            String::from_utf8_lossy(&out.writer)
        );
        assert_eq!(out.lines.back().map(String::as_str), Some("L09\n"));
        assert_eq!(transcript_rows(&out), 10);
        assert_eq!(out.column, 0);
        out.held = false;
        transcript(&mut out, "L10").unwrap();
        assert!(
            String::from_utf8(out.writer.clone())
                .unwrap()
                .contains("L10\r\n")
        );

        let mut bounded = Screen::new(Vec::new(), true);
        for index in 0..TRANSCRIPT_MAX_LINES + 8 {
            bounded.append(&format!("{index}\n")).unwrap();
        }
        assert_eq!(bounded.lines.len(), TRANSCRIPT_MAX_LINES);
        assert_eq!(bounded.lines_bytes, bounded.lines.iter().map(String::len).sum::<usize>());
        assert_eq!(bounded.lines.front().map(String::as_str), Some("8\n"));
    }

    #[test]
    fn multi_turn_review_reaches_banner_and_preserves_clipped_anchor() {
        let mut out = Screen::new(Vec::new(), true);
        out.width = 80;
        let mut state = State::default();
        brand(&mut out,&state,None).unwrap();
        for i in 0..650 { out.append(&format!("user {i}\nanswer {i}\n")).unwrap(); }
        let top = scrolled(transcript_rows(&out),20,None,-2000).unwrap();
        assert_eq!((top,out.base),(0,0));
        out.writer.clear();
        draw_scroll(&mut out,top,FOOTER+20).unwrap();
        let view = String::from_utf8_lossy(&out.writer);
        assert!(view.contains(out.lines[0].trim_end()) && view.contains("user 0") && view.contains("answer 0"));
        out.forget();
        out.width = 20;
        let cmd = "curl ".to_owned()+&"x".repeat(135);
        out.append(&cmd).unwrap();
        out.append("\nafter\n").unwrap();
        out.writer.clear();
        draw_scroll(&mut out,0,FOOTER+7).unwrap();
        assert!(String::from_utf8_lossy(&out.writer).contains(&cmd));
        state.scroll = Some(2);
        out.held = true;
        out.writer.clear();
        resized(&mut out,&mut state,10,FOOTER+3,true).unwrap();
        assert_eq!(state.scroll,Some(4));
        let view = String::from_utf8_lossy(&out.writer);
        assert!(view.contains(&cmd[40..70]) && !view.contains(&cmd[40..71]) && !view.contains("after"));
        assert_eq!(line_row_count("e\u{301}👩‍💻中\n",3),2);
        out.append(&"a".repeat(TRANSCRIPT_MAX_BYTES)).unwrap();
        assert_eq!((out.lines_bytes,out.lines.len()),(TRANSCRIPT_MAX_BYTES,1));
        assert_eq!(out.evicted_rows,15);
        out.forget();
        assert_eq!(out.lines_bytes,0);
        assert_eq!(scrolled(15,10,Some(999),-1),Some(4));
    }

    fn reply_save(out: &mut Screen<Vec<u8>>) {
        out.save().unwrap();
    }
    #[test]
    fn language_picker_shows_all_languages_and_filters_by_code_or_name() {
        let picker = Picker::languages(crate::i18n::Lang::Ja);
        assert_eq!(picker.items.len(), 12);
        assert_eq!(picker.items[3].key, "ja");
        assert_eq!(picker.items[3].note, "当前");
        assert_eq!(picker.items[0].key, "zh-CN");
        assert!(picker.items[0].note.is_empty());
        let mut picker = Picker::languages(crate::i18n::Lang::ZhCn);
        picker.insert("日本語");
        assert_eq!(picker.matches(), vec![3]);
        assert_eq!(picker.chosen(0).unwrap().key, "ja");
        assert_eq!(picker.command("ja"), "/language ja");
        picker.query.clear();
        picker.insert("english");
        assert_eq!(picker.matches(), vec![2]);
        picker.query.clear();
        picker.insert("zh-tw");
        assert_eq!(picker.matches(), vec![1]);
    }

    #[test]
    fn language_command_switches_at_once_and_persists_to_the_config_file() {
        let root = std::env::temp_dir().join(format!("lyon-terminal-lang-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("language");
        let _guard = crate::i18n::scoped(crate::i18n::Lang::En);
        let mut out = Screen::new(Vec::new(), false);
        let mut state = State::default();
        let mut committed = None;
        language_command_with(&mut out, &mut state, " ja ", true, |lang| {
            committed = Some(lang);
            crate::platform::atomic_config(&file, format!("{}\n", lang.code()).as_bytes())
        })
        .unwrap();
        assert_eq!(committed, Some(crate::i18n::Lang::Ja));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "ja\n");
        let text = String::from_utf8(out.writer.clone()).unwrap();
        assert!(
            text.contains(
                "UI language switched to: ja · 日本語 (Japanese). Restart Lyon to apply across the full UI."
            ),
            "{text:?}"
        );

        let mut rejected = None;
        let mut out = Screen::new(Vec::new(), false);
        let error = language_command_with(&mut out, &mut state, "xx", true, |lang| {
            rejected = Some(lang);
            Ok(())
        })
        .unwrap_err()
        .to_string();
        assert_eq!(error, "unknown language: xx");
        assert_eq!(rejected, None, "an invalid code commits nothing");

        let blocker = root.join("blocker");
        std::fs::write(&blocker, b"x").unwrap();
        let invalid_path = blocker.join("language");
        let mut out = Screen::new(Vec::new(), false);
        language_command_with(&mut out, &mut state, "en", true, |lang| {
            crate::platform::atomic_config(&invalid_path, format!("{}\n", lang.code()).as_bytes())
        })
        .unwrap();
        let text = String::from_utf8(out.writer.clone()).unwrap();
        assert!(
            text.contains("UI language switched to: en"),
            "{text:?}"
        );
        assert!(text.contains("failed to save the language:"), "{text:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn language_command_confirms_in_the_previous_language_and_asks_for_a_restart() {
        let root = std::env::temp_dir().join(format!("lyon-terminal-lang-prev-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("language");
        let mut state = State::default();

        // en -> zh-CN: the commit flips the interface to zh-CN and saves it, yet the
        // notice is English, the language the user was reading, and asks for a restart.
        let mut committed = None;
        let mut out = Screen::new(Vec::new(), false);
        let mut reading = Some(crate::i18n::scoped(crate::i18n::Lang::En));
        let mut switched = None;
        language_command_with(&mut out, &mut state, "zh-CN", true, |lang| {
            committed = Some(lang);
            // What the real commit does: the interface flips before the closure returns,
            // so the notice can only be English if the language was captured before it.
            drop(reading.take());
            switched = Some(crate::i18n::scoped(lang));
            crate::platform::atomic_config(&file, format!("{}\n", lang.code()).as_bytes())
        })
        .unwrap();
        assert_eq!(committed, Some(crate::i18n::Lang::ZhCn));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "zh-CN\n");
        assert_eq!(crate::i18n::current(), crate::i18n::Lang::ZhCn);
        let text = String::from_utf8(out.writer.clone()).unwrap();
        assert!(
            text.contains(
                "UI language switched to: zh-CN · 简体中文 (Simplified Chinese). Restart Lyon to apply across the full UI."
            ),
            "{text:?}"
        );
        assert!(!text.contains("已切换界面语言"), "{text:?}");
        drop(switched.take());

        // zh-CN -> ja: the notice is Simplified Chinese, the previous language.
        let mut out = Screen::new(Vec::new(), false);
        let mut reading = Some(crate::i18n::scoped(crate::i18n::Lang::ZhCn));
        language_command_with(&mut out, &mut state, "ja", true, |lang| {
            committed = Some(lang);
            drop(reading.take());
            switched = Some(crate::i18n::scoped(lang));
            crate::platform::atomic_config(&file, format!("{}\n", lang.code()).as_bytes())
        })
        .unwrap();
        assert_eq!(committed, Some(crate::i18n::Lang::Ja));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "ja\n");
        assert_eq!(crate::i18n::current(), crate::i18n::Lang::Ja);
        let text = String::from_utf8(out.writer.clone()).unwrap();
        assert!(
            text.contains("已切换界面语言：ja · 日本語 (Japanese)。重启 Lyon 后全部界面生效。"),
            "{text:?}"
        );
        assert!(!text.contains("インターフェース言語"), "{text:?}");
        drop(switched.take());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn language_picker_enter_returns_the_language_command() {
        let mut state = State {
            picker: Some(Picker::languages(crate::i18n::Lang::ZhCn)),
            ..State::default()
        };
        state.insert("en");
        assert!(matches!(
            key(&mut state, KeyCode::Enter),
            Action::Preview(text) if text == "/language en"
        ));
    }

    #[test]
    fn core_ui_surfaces_follow_the_interface_language() {
        let _guard = crate::i18n::scoped(crate::i18n::Lang::En);
        assert_eq!(
            approval_head("read_file", "src/a\nb"),
            "authorization needed: read_file (src/a b)"
        );
        assert_eq!(
            decision_note("read_file", &crate::engine::Decision::Once),
            "allowed once: read_file"
        );
        assert_eq!(
            question_hint(false, 3, false),
            "↑↓ select · Enter confirm · 1-3 shortcut · Esc cancel"
        );
        assert_eq!(
            question_hint(true, 3, false),
            "↑↓ select · Space check · Enter submit · Esc cancel"
        );
        assert_eq!(
            question_hint(false, 3, true),
            "type an answer · Enter submit · Esc back"
        );
        let plain = approval_plain("read_file", "src/a", 80, None, false, SandboxChoice::None);
        assert!(plain[0].starts_with("authorization needed:"));
        assert!(plain.iter().any(|row| row.contains("1. Allow once")));
        let rows = cheat_sheet();
        assert_eq!(
            rows[0],
            crate::i18n::lookup(crate::i18n::Lang::En, "快捷键")
        );
        let picker = Picker::languages(crate::i18n::Lang::En);
        let entries = picker.entries();
        let hint = picker.hint(&entries, 1, 12, 10, 0);
        assert!(hint.starts_with("Language · select the interface language"));
    }

    #[test]
    fn approval_anti_hijack_blocks_bare_letters_and_grace_enter() {
        let mut s = State::default();
        s.insert("pl");
        let (reply, _rx) = tokio::sync::oneshot::channel();
        s.open_approval(crate::engine::Approval {
            rule: None,
            once_only: false, sandbox_choice: SandboxChoice::None,
            name: "write_file".into(),
            summary: "Write plan.md".into(),
            reply: crate::engine::ApprovalReply::new(reply),
        });
        assert_eq!(
            s.approval_selected, 2,
            "interrupted draft defaults highlight to Deny"
        );
        assert!(s.approval_in_grace());
        for code in [
            KeyCode::Char('a'),
            KeyCode::Char('y'),
            KeyCode::Char('1'),
            KeyCode::Enter,
        ] {
            assert!(
                matches!(key(&mut s, code), Action::None),
                "{code:?} ignored during grace period"
            );
        }
        assert_eq!(s.approval_selected, 2, "'a' moves nothing during the grace period");
        for code in [KeyCode::Char('n'), KeyCode::Char('3'), KeyCode::Esc] {
            assert!(
                matches!(key(&mut s, code), Action::Approve(crate::engine::Decision::Deny)),
                "{code:?} denies during the grace period"
            );
        }
        key(&mut s, KeyCode::Down);
        assert_eq!(s.approval_selected, 0);
        assert!(!s.approval_in_grace());
        assert!(matches!(
            key(&mut s, KeyCode::Enter),
            Action::Approve(crate::engine::Decision::Once)
        ));

        let mut s = State::default();
        s.insert("pl");
        s.open_approval(pending(SandboxChoice::None));
        assert_eq!(s.approval_selected, 2);
        s.approval_opened_at = Some(
            std::time::Instant::now()
                .checked_sub(std::time::Duration::from_secs(1))
                .unwrap(),
        );
        assert!(!s.approval_in_grace());
        assert!(matches!(
            key(&mut s, KeyCode::Char('y')),
            Action::Approve(crate::engine::Decision::Once)
        ));
        assert!(matches!(
            key(&mut s, KeyCode::Char('n')),
            Action::Approve(crate::engine::Decision::Deny)
        ));
        assert!(matches!(key(&mut s, KeyCode::Char('a')), Action::None));
        assert_eq!(s.approval_selected, 1, "'a' highlights session-allow");
        assert_eq!(s.draft, "pl", "nothing typed or deleted reaches the draft");
        assert!(matches!(
            key(&mut s, KeyCode::Enter),
            Action::Approve(crate::engine::Decision::Session)
        ));
    }

    #[test]
    fn bound_schedule_follows_first_message_before_next_key() -> Result<()> {
        let root = scratch("schedule-first");
        let (rt, mut chat) =
            crate::commands::fixture_chat(&root, &root.join("sessions.db"), "http://127.0.0.1:1")?;
        let mut sched = BoundSchedule::new();
        let before = ScheduleScope::of(&chat);
        assert!(before.session_id.is_none());
        sched.run(rt.handle(), "60 later", before.clone());
        sched.run(rt.handle(), "60 waiting", before.clone());
        sched.run(rt.handle(), "60 due", before.clone());
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        sched.inner.fired = rx;
        tx.send(2)?;
        sched.harvest_fired(&before);
        tx.send(3)?;

        get_or_create_session(&mut chat, &mut sched, "first")?;
        let current = ScheduleScope::of(&chat);
        sched.harvest_fired(&current);
        assert_eq!(sched.cancel_except(Some(&current)), 0);
        assert_eq!(sched.pop_matching(&current), Some((2, "waiting".into())));
        assert_eq!(sched.pop_matching(&current), Some((3, "due".into())));
        assert!(sched.pop_matching(&current).is_none());
        assert_eq!(sched.scopes.get(&1), Some(&current));
        drop((sched, chat, rt));
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn bound_schedule_does_not_follow_explicit_switch_from_anonymous() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let anonymous = ScheduleScope { session_id: None, workspace_root: "a".into() };
        for next in [
            Some(ScheduleScope { session_id: Some("other".into()), workspace_root: "a".into() }),
            Some(ScheduleScope { session_id: None, workspace_root: "b".into() }),
            None, // `/cd .` resets the workspace even if the path is unchanged.
        ] {
            let mut sched = BoundSchedule::new();
            sched.run(rt.handle(), "60 later", anonymous.clone());
            sched.pending.push((2, "waiting".into(), anonymous.clone()));
            assert_eq!(sched.cancel_except(next.as_ref()), 2);
            assert!(sched.next_deadline().is_none());
            assert!(!sched.has_pending());
        }
    }

    #[test]
    fn bound_schedule_cancels_tasks_when_session_or_workspace_changes() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut sched = BoundSchedule::new();
        let scope_a = ScheduleScope {
            session_id: Some("session-a".into()),
            workspace_root: std::path::PathBuf::from("/tmp/ws-a"),
        };
        let scope_b = ScheduleScope {
            session_id: Some("session-b".into()),
            workspace_root: std::path::PathBuf::from("/tmp/ws-a"),
        };
        let scope_cd = ScheduleScope {
            session_id: Some("session-a".into()),
            workspace_root: std::path::PathBuf::from("/tmp/ws-b"),
        };

        let out = sched.run(rt.handle(), "60 from-A", scope_a.clone());
        assert!(out.contains("#1"), "{out}");
        assert_eq!(sched.cancel_except(Some(&scope_b)), 1);
        assert_eq!(sched.cancel_except(Some(&scope_b)), 0);

        // Also test an already-fired pending prompt is dropped on /cd.
        sched.pending.push((99, "stale".into(), scope_a));
        assert_eq!(sched.cancel_except(Some(&scope_cd)), 1);
        assert!(sched.pop_matching(&scope_cd).is_none());
    }

    #[test]
    fn clear_question_resets_hidden_custom_input_so_paste_reaches_draft() {
        let (mut s, _rx) = question(false, &OPTIONS);
        // Select custom row and open custom input.
        s.question_selected = OPTIONS.len();
        key(&mut s, KeyCode::Enter);
        assert_eq!(s.question_input.as_deref(), Some(""));
        s.insert("abc");
        assert_eq!(s.question_input.as_deref(), Some("abc"));

        // Simulate Ctrl+C cancelling the running job and closing the question.
        s.clear_question();
        assert!(s.question.is_none());
        assert!(s.question_input.is_none());

        s.insert("new");
        s.insert("PASTE");
        assert_eq!(s.draft, "newPASTE");
    }

    #[test]
    fn manual_update_check_polls_asynchronously_without_blocking() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel::<String>();
        let mut update = StartupUpdate::ManualChecking(
            rt.spawn(async move { Ok(rx.await.unwrap_or_default()) }),
        );
        assert!(update.poll(rt.handle()).is_none());
        tx.send("当前已是最新版本".into()).unwrap();
        rt.block_on(tokio::task::yield_now());
        let result = update.poll(rt.handle()).unwrap().unwrap();
        assert_eq!(result, "当前已是最新版本");
        assert!(matches!(update, StartupUpdate::Done));
    }

    #[test]
    fn extension_panel_aliases_confirm_without_running_fuzzy_actions() {
        let mut s = State::default();
        s.insert("/plub");
        assert!(matches!(key(&mut s, KeyCode::Enter), Action::Run(Command::Local("/plugins"))));
        assert!(s.draft.is_empty());
        let mut s = State::default();
        s.insert("/plub");
        assert!(matches!(key(&mut s, KeyCode::Tab), Action::None));
        assert_eq!(s.draft.trim(), "/plugins");
        let mut s = State::default();
        s.insert("/clea");
        assert!(!matches!(key(&mut s, KeyCode::Enter), Action::Run(_)));
    }

    #[test]
    fn round46_permissions_arguments_do_not_autocomplete() {
        for arg in ["/permissions mode", "/permissions mode auto", "/permissions mode bad"] {
            let mut state = State::default();
            state.insert(arg);
            match key(&mut state, KeyCode::Enter) {
                Action::Preview(text) => assert_eq!(text, arg),
                _ => panic!("command altered before dispatch: {arg}"),
            }
        }
    }

    #[test]
    fn diagnostic_shortcuts_are_searchable_and_complete_to_runnable_commands() {
        for (query, command) in [("/vrbs", "/verbose"), ("/mcp doc", "/mcp doctor"),
                                 ("/autosafe", "/permissions mode autosafe")] {
            let mut s = State::default();
            s.insert(query);
            let position = s.entries().iter().position(|(name, _)| name == command).unwrap();
            s.complete_slash(position, false);
            assert_eq!(s.draft, command);
            assert!(matches!(s.resolve(command), Resolved::Builtin(..)));
            match key(&mut s, KeyCode::Enter) {
                Action::Run(Command::Local("/verbose")) => assert_eq!(command, "/verbose"),
                Action::Preview(text) => assert_eq!(text, command),
                _ => panic!("not executable: {command}"),
            }
        }
    }

    #[test]
    fn slash_fuzzy_matching_tab_space_and_hidden_menu_arrows() {
        let mut s = State::default();
        s.insert("/mdl");
        let names: Vec<String> = s.entries().into_iter().map(|(name, _)| name).collect();
        assert!(
            names.iter().any(|name| name == "/models"),
            "subsequence /mdl must match /models: {names:?}"
        );

        let mut s = State::default();
        s.insert("/ren");
        key(&mut s, KeyCode::Tab);
        assert_eq!(s.draft, "/rename ");
        s.insert("ABC");
        assert_eq!(s.draft, "/rename ABC");

        // No-arg command: Tab hides the menu, and Down does not reopen it.
        let mut s = State::default();
        s.insert("/exi");
        key(&mut s, KeyCode::Tab);
        assert_eq!(s.draft, "/exit");
        assert_eq!(s.shown(), None);
        key(&mut s, KeyCode::Down);
        assert_eq!(
            s.shown(),
            None,
            "arrow key must not reopen a hidden slash menu"
        );
    }

    #[test]
    fn loading_throttle_limits_redraw_frequency() {
        let mut throttle = LoadingThrottle::default();
        let t0 = std::time::Instant::now();
        assert!(throttle.should_redraw(true, t0));
        throttle.mark_drawn(true, t0);
        assert!(!throttle.should_redraw(true, t0 + std::time::Duration::from_millis(8)));
        assert!(!throttle.should_redraw(true, t0 + std::time::Duration::from_millis(50)));
        assert!(throttle.should_redraw(true, t0 + std::time::Duration::from_millis(100)));
        assert!(!throttle.should_redraw(false, t0 + std::time::Duration::from_millis(100)));
    }

    #[test]
    fn sanitize_paste_preserves_tab_normalizes_cr_and_strips_ansi() {
        let raw = "a\tb\rc\r\nd\x1b[31mred\x1b[0m\x1b]0;title\x07";
        assert_eq!(sanitize_paste(raw, true), "a\tb\nc\ndred");
        assert_eq!(sanitize_paste(raw, false), "abcdred");

        struct UnsupportedWriter;
        impl Write for UnsupportedWriter {
            fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
                Err(io::Error::new(io::ErrorKind::Unsupported, "unsupported"))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        assert!(!try_enable_bracketed_paste(&mut UnsupportedWriter).unwrap());
    }

    #[test]
    fn question_custom_input_stays_visible_in_narrow_window_and_inline_bounds_height() {
        let (mut state, _rx) = question(false, &OPTIONS);
        state.question_input = Some("abc".into());
        let view = question_view(&mut state, 22).unwrap();
        assert!(view.pinned_status);
        let items = state.question_rows();

        let mut alt = Screen::new(Vec::new(), true);
        list_rows(&mut alt, &view, &items, true, Theme::Default, 12, 22).unwrap();
        let alt_text = String::from_utf8(alt.writer).unwrap();
        assert!(
            alt_text.contains("> abc"),
            "custom answer must stay visible in narrow Alternate window: {alt_text:?}"
        );

        let mut inline = Screen::new(Vec::new(), true);
        inline.inline = true;
        list_inline(&mut inline, &view, &items, true, Theme::Default, 12, 22).unwrap();
        let inline_text = String::from_utf8(inline.writer).unwrap();
        assert!(
            inline_text.contains("> abc"),
            "custom answer must stay visible in narrow Inline window: {inline_text:?}"
        );

        // Inline mode bounds list height on short terminals.
        let many: Vec<&str> = vec!["1", "2", "3", "4", "5", "6", "7", "8", "9"];
        let (mut short_state, _rx2) = question(false, &many);
        short_state.question_selected = 7;
        let short_view = question_view(&mut short_state, 60).unwrap();
        let short_items = short_state.question_rows();
        let mut short_inline = Screen::new(Vec::new(), true);
        short_inline.inline = true;
        list_inline(
            &mut short_inline,
            &short_view,
            &short_items,
            true,
            Theme::Default,
            8,
            60,
        )
        .unwrap();
        // On an 8-row terminal, list_height(10, 8) = 3 => header + 2 visible items => inline_up = 2 + 3 = 5.
        assert_eq!(short_inline.inline_up, 5);
        let rendered = String::from_utf8(short_inline.writer).unwrap();
        assert!(
            rendered.contains("[8. 8]"),
            "highlighted row stays visible in bounded Inline window: {rendered:?}"
        );
        assert!(
            !rendered.contains("1. 1"),
            "off-window rows are not rendered in bounded Inline mode: {rendered:?}"
        );
    }

    #[test]
    fn resume_while_busy_cancels_old_turn_clears_queue_and_does_not_leak_events() -> Result<()> {
        let rt = crate::runtime()?;
        let root = std::env::temp_dir().join(format!(
            "lyon-resume-busy-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root)?;
        let store = crate::store::Store::open(&root.join("sessions.db"))?;
        let session_a = rt.block_on(store.create("Session A"))?;
        let session_b = rt.block_on(store.create("Session B"))?;
        let (expected_b, _) = rt.block_on(store.snapshot(&session_b))?;
        rt.block_on(store.save(
            &session_b,
            expected_b,
            &[
                serde_json::json!({"role": "user", "content": "hello from B"}),
                serde_json::json!({"role": "assistant", "content": "reply from B"}),
            ],
        ))?;

        // Bind a local listener that accepts a connection and holds it open so the
        // old turn genuinely stays in-flight until `resume_session` cancels it.
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let (accepted_tx, accepted_rx) = std::sync::mpsc::channel();
        let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            if let Ok((_stream, _)) = listener.accept() {
                let _ = accepted_tx.send(());
                let _ = stop_rx.recv();
            }
        });

        let settings = crate::Settings {
            overrides: crate::Overrides::default(),
            local: true,
            permissions: crate::permissions::Permissions::default(),
            session_policy: false,
            permission_cli: crate::permissions::Change::default(),
            root: root.clone(),
            tools: Some(crate::tools::Tools::new(&root, false, false)?),
            jobs: 2,
            schedule: crate::scheduler::Policy::fixed(2),
            compact_bytes: 1024,
            agents: 0,
            files: Vec::new(),
            effort: crate::Effort::None,
            execution: crate::Execution::Auto,
            thinking: true,
            model: crate::model::Model::new(&format!("http://{addr}/v1"), None, "fixture")?,
            agent: None,
            hooks: crate::hooks::Hooks::default(),
        };
        let mut chat = crate::Chat {
            preset: None,
            engine: settings.engine(&store)?,
            settings,
            store,
            id: Some(session_a.clone()),
            runtime: rt.handle().clone(),
        };

        let control = chat.engine.clone().cancellable_job();
        let (event_tx, events) = tokio::sync::mpsc::channel(16);
        event_tx
            .try_send(Update::Delta("STALE_OLD_TURN_EVENT".to_owned()))
            .unwrap();
        let (_notice_tx, notices) = tokio::sync::mpsc::channel(8);
        let (_approval_tx, approvals) = tokio::sync::mpsc::channel(8);
        let (_question_tx, questions) = tokio::sync::mpsc::channel(8);
        let cancelled_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag_task = std::sync::Arc::clone(&cancelled_flag);
        let task = rt.spawn({
            let engine = control.clone();
            let sid = session_a.clone();
            async move {
                let res = engine.turn(&sid, "slow task", event_tx).await;
                flag_task.store(true, std::sync::atomic::Ordering::SeqCst);
                res.map_err(|e| e.to_string())
            }
        });
        accepted_rx
            .recv_timeout(std::time::Duration::from_secs(3))
            .expect("old turn should connect and stay in-flight");
        assert!(!task.is_finished(), "old turn must still be running before /resume");

        let mut running = Some(Running {
            task,
            events,
            job: control,
            notices,
            approvals,
            questions,
            started: std::time::Instant::now(),
            status: "思考中".to_owned(),
        });
        let mut queue = std::collections::VecDeque::from([Job::Turn {
            id: session_a.clone(),
            prompt: "queued for A".to_owned(),
        }]);
        let mut reply = Reply::default();
        let mut state = State {
            status: "思考中".to_owned(),
            ..State::default()
        };
        let mut peer = SessionPeer::None;
        let mut out = Screen::new(Vec::new(), false);

        let mut background_runs = std::collections::HashMap::new();
        // Invalid session ID while busy must fail WITHOUT cancelling or parking the running task.
        let err = resume_session(
            &mut out,
            &mut chat,
            "nonexistent-session-id".to_owned(),
            &mut running,
            &mut queue,
            &mut background_runs,
            &mut reply,
            &mut state,
            &mut peer,
        );
        assert!(err.is_err());
        assert!(running.is_some());
        assert_eq!(queue.len(), 1);
        assert!(background_runs.is_empty());
        assert_eq!(chat.id.as_deref(), Some(session_a.as_str()));

        // Valid `/resume <session_b>` while busy parks session_a into background_runs WITHOUT
        // cancelling it, clears foreground running/queue, replays B, and leaks zero stale events.
        resume_session(
            &mut out,
            &mut chat,
            session_b.clone(),
            &mut running,
            &mut queue,
            &mut background_runs,
            &mut reply,
            &mut state,
            &mut peer,
        )?;

        assert_eq!(chat.id.as_deref(), Some(session_b.as_str()));
        assert!(running.is_none());
        assert!(queue.is_empty());
        assert!(state.status.is_empty());
        assert!(!cancelled_flag.load(std::sync::atomic::Ordering::SeqCst));
        assert!(background_runs.contains_key(&session_a));

        // Switching back via `/resume <session_a>` re-attaches the still-running task & queue.
        resume_session(
            &mut out,
            &mut chat,
            session_a.clone(),
            &mut running,
            &mut queue,
            &mut background_runs,
            &mut reply,
            &mut state,
            &mut peer,
        )?;
        assert_eq!(chat.id.as_deref(), Some(session_a.as_str()));
        assert!(running.is_some());
        assert_eq!(queue.len(), 1);
        assert!(background_runs.is_empty());
        // Switch back to B for the remaining assertions on rendered output, then cancel bg cleanly.
        resume_session(
            &mut out,
            &mut chat,
            session_b.clone(),
            &mut running,
            &mut queue,
            &mut background_runs,
            &mut reply,
            &mut state,
            &mut peer,
        )?;
        for (_, bg) in background_runs.drain() {
            if let Some(active) = bg.running { let _ = active.job.try_cancel(); }
        }

        let rendered = String::from_utf8(out.writer)?;
        assert!(
            rendered.contains("reply from B"),
            "resumed session history should be replayed: {rendered:?}"
        );
        assert!(
            rendered.contains(&session_b),
            "resumed confirmation should include target session id: {rendered:?}"
        );
        assert!(
            !rendered.contains("STALE_OLD_TURN_EVENT"),
            "stale events from cancelled turn must not leak into resumed session: {rendered:?}"
        );

        let _ = stop_tx.send(());
        let _ = server.join();
        let _ = std::fs::remove_dir_all(&root);
        Ok(())
    }

    /// A chat whose current session `a` holds `history`, with a turn in flight on it:
    /// the model's connection is accepted and held until `stop` is dropped, so the turn
    /// runs for as long as a test needs it to.
    struct BusyFixture {
        rt: tokio::runtime::Runtime,
        root: std::path::PathBuf,
        chat: crate::Chat,
        a: String,
        running: Option<Running>,
        cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
        stop: std::sync::mpsc::Sender<()>,
        server: std::thread::JoinHandle<()>,
    }

    impl BusyFixture {
        fn new(history: &[serde_json::Value]) -> Result<Self> {
            let rt = crate::runtime()?;
            let root = std::env::temp_dir().join(format!(
                "lyon-busy-fixture-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&root)?;
            let store = crate::store::Store::open(&root.join("sessions.db"))?;
            let a = rt.block_on(store.create("Session A"))?;
            let (expected, _) = rt.block_on(store.snapshot(&a))?;
            rt.block_on(store.save(&a, expected, history))?;
            let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
            let addr = listener.local_addr()?;
            let (accepted_tx, accepted_rx) = std::sync::mpsc::channel();
            let (stop, stop_rx) = std::sync::mpsc::channel::<()>();
            let server = std::thread::spawn(move || {
                if let Ok((_stream, _)) = listener.accept() {
                    let _ = accepted_tx.send(());
                    let _ = stop_rx.recv();
                }
            });
            let settings = crate::Settings {
                overrides: crate::Overrides::default(),
                local: true,
                permissions: crate::permissions::Permissions::default(),
                session_policy: false,
                permission_cli: crate::permissions::Change::default(),
                root: root.clone(),
                tools: Some(crate::tools::Tools::new(&root, false, false)?),
                jobs: 2,
                schedule: crate::scheduler::Policy::fixed(2),
                compact_bytes: 1024,
                agents: 0,
                files: Vec::new(),
                effort: crate::Effort::None,
                execution: crate::Execution::Auto,
                thinking: true,
                model: crate::model::Model::new(&format!("http://{addr}/v1"), None, "fixture")?,
                agent: None,
                hooks: crate::hooks::Hooks::default(),
            };
            let chat = crate::Chat {
                preset: None,
                engine: settings.engine(&store)?,
                settings,
                store,
                id: Some(a.clone()),
                runtime: rt.handle().clone(),
            };
            let control = chat.engine.clone().cancellable_job();
            let (event_tx, events) = tokio::sync::mpsc::channel(16);
            event_tx
                .try_send(Update::Delta("STALE_OLD_TURN_EVENT".to_owned()))
                .unwrap();
            let (_notice_tx, notices) = tokio::sync::mpsc::channel(8);
            let (_approval_tx, approvals) = tokio::sync::mpsc::channel(8);
            let (_question_tx, questions) = tokio::sync::mpsc::channel(8);
            let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let flag = std::sync::Arc::clone(&cancelled);
            let task = rt.spawn({
                let engine = control.clone();
                let sid = a.clone();
                async move {
                    let res = engine.turn(&sid, "slow task", event_tx).await;
                    flag.store(true, std::sync::atomic::Ordering::SeqCst);
                    res.map_err(|e| e.to_string())
                }
            });
            accepted_rx
                .recv_timeout(std::time::Duration::from_secs(3))
                .expect("the turn should connect and stay in flight");
            let running = Some(Running {
                task,
                events,
                job: control,
                notices,
                approvals,
                questions,
                started: std::time::Instant::now(),
                status: "思考中".to_owned(),
            });
            Ok(Self {
                rt,
                root,
                chat,
                a,
                running,
                cancelled,
                stop,
                server,
            })
        }

        fn queue(&self) -> std::collections::VecDeque<Job> {
            std::collections::VecDeque::from([Job::Turn {
                id: self.a.clone(),
                prompt: "queued for A".to_owned(),
            }])
        }

        fn finish(mut self) {
            if let Some(running) = self.running.take() {
                let _ = running.job.try_cancel();
                drop(running);
            }
            let _ = self.stop.send(());
            let _ = self.server.join();
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn workspace_agent_page_and_parked_runs56() -> Result<()> {
        use crate::agents::{Agent, Origin};
        let mut f = BusyFixture::new(&[])?;
        std::fs::create_dir(f.root.join("other"))?;
        let mut state = State { status: "old page".into(), scroll: Some(10), checklist: "old task".into(), ..Default::default() };
        let mut out = Screen::new(Vec::new(), true);
        out.width = 80;
        out.rows = 28;
        transcript(&mut out, "old text")?;
        let agent = Agent { name: "private".into(), description: String::new(), prompt: "private agent".into(),
            model: None, effort: None, permissions: None, max_tool_calls: None, timeout_secs: None, origin: Origin::Project };
        f.chat.settings.agent = Some(agent.clone());
        f.chat.engine = f.chat.engine.clone().with_agent(Some(agent));
        let mut parked = std::collections::HashMap::new();
        parked.insert(f.a.clone(), BackgroundRun { running: f.running.take(), queue: f.queue(), pending_approval: None,
            pending_question: None, notified_wait: false });
        for name in ["/cd", "/open", "/project", "/projects"] {
            let err = workspace_command(&mut out, &mut state, &mut f.chat, name, "other", false, &parked).unwrap_err();
            assert!(err.to_string().contains("/resume"));
            assert_eq!(parked[&f.a].queue.len(), 1);
            assert!(!parked[&f.a].running.as_ref().unwrap().task.is_finished());
        }
        let mut run = parked.remove(&f.a).unwrap();
        assert!(workspace_command(&mut out, &mut state, &mut f.chat, "/cd", "missing", false, &parked).is_err());
        assert_eq!(state.scroll, Some(10));
        assert!(f.chat.engine.agent().is_some());
        let active = run.running.take().unwrap();
        let _ = active.job.try_cancel();
        drop(active);
        workspace_command(&mut out, &mut state, &mut f.chat, "/cd", "other", false, &parked)?;
        assert!(state.status.is_empty() && state.scroll.is_none() && state.checklist.is_empty());
        assert!(f.chat.id.is_none() && f.chat.settings.agent.is_none() && f.chat.engine.agent().is_none());
        assert_eq!(f.chat.settings.root, f.root.join("other").canonicalize()?);
        f.finish();
        Ok(())
    }

    #[test]
    fn sm10_unowned_queue_blocks_new_before_creation() -> Result<()> {
        let mut f = BusyFixture::new(&[])?;
        f.chat.id = None;
        let mut queue = std::collections::VecDeque::from([Job::SideQuestion { prompt: "pending".into() }]);
        let before = f.rt.block_on(f.chat.store.list())?;
        let error = new_session(
            &mut Screen::new(Vec::new(), false), &mut f.chat, "B", &mut None, &mut queue,
            &mut std::collections::HashMap::new(), &mut Reply::default(), &mut State::default(),
            &mut SessionPeer::None,
        ).unwrap_err();
        assert!(error.to_string().contains("排队任务"));
        assert!(f.chat.id.is_none() && queue.len() == 1);
        assert_eq!(before, f.rt.block_on(f.chat.store.list())?);
        f.finish();
        Ok(())
    }

    #[test]
    fn sm10_parked_queue_survives_success_failure_and_cancellation() -> Result<()> {
        for outcome in ["success", "failure", "cancel"] {
            let mut f = BusyFixture::new(&[])?;
            let mut running = f.running.take();
            let active = running.as_mut().unwrap();
            active.task.abort();
            let _ = f.rt.block_on(&mut active.task);
            active.task = f.rt.spawn(async move {
                match outcome {
                    "success" => Ok(()),
                    "failure" => Err("failed once".to_owned()),
                    _ => std::future::pending().await,
                }
            });
            if outcome == "cancel" { active.task.abort(); }
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
            while !active.task.is_finished() {
                assert!(std::time::Instant::now() < deadline);
                std::thread::yield_now();
            }
            let mut queue = f.queue();
            queue.push_back(Job::Turn { id: f.a.clone(), prompt: "second".to_owned() });
            let mut parked = std::collections::HashMap::new();
            let mut out = Screen::new(Vec::new(), false);
            let mut reply = Reply::default();
            let mut state = State::default();
            let mut peer = SessionPeer::None;
            for pass in 0..2 {
                new_session(&mut out, &mut f.chat, "B", &mut running, &mut queue,
                    &mut parked, &mut reply, &mut state, &mut peer)?;
                assert!(running.is_none() && queue.is_empty());
                assert_eq!(poll_background_runs(&mut out, &f.chat, &mut parked)?, pass == 0);
                assert!(!poll_background_runs(&mut out, &f.chat, &mut parked)?);
                assert!(parked.contains_key(&f.a), "{outcome}, pass {pass}");
                assert!(!String::from_utf8_lossy(&out.writer).contains("已完成（/resume"));
                resume_session(&mut out, &mut f.chat, f.a.clone(), &mut running, &mut queue,
                    &mut parked, &mut reply, &mut state, &mut peer)?;
                assert!(running.is_none() && parked.is_empty());
                assert_eq!(queue.len(), 2);
                for (job, expected) in queue.iter().zip(["queued for A", "second"]) {
                    assert!(matches!(job, Job::Turn { id, prompt } if id == &f.a && prompt == expected));
                }
                // Switch again before the foreground loop can dequeue anything.
            }
            f.finish();
        }
        Ok(())
    }

    #[test]
    fn r46_new_and_fork_park_a_running_turn_and_reset_the_page() -> Result<()> {
        let mut f = BusyFixture::new(&[
            serde_json::json!({"role": "user", "content": "hello from A"}),
            serde_json::json!({"role": "assistant", "content": "reply from A"}),
        ])?;
        let a = f.a.clone();
        let mut running = f.running.take();
        let mut queue = f.queue();
        let mut background_runs = std::collections::HashMap::new();
        let mut reply = Reply::default();
        let mut state = State {
            status: "思考中".to_owned(),
            scroll: Some(3),
            checklist: "☐ stale task".to_owned(),
            ..State::default()
        };
        let mut peer = SessionPeer::None;
        let mut out = Screen::new(Vec::new(), true);
        out.width = 76;
        out.rows = 39;
        for text in ["STALE ROW 1", "STALE ROW 2"] {
            transcript(&mut out, text)?;
        }
        let short: String = a.chars().take(8).collect();

        // `/new` while busy: the session exists, the turn and its queue are parked
        // under the old one, the page opens on the new session's banner alone, and
        // the notices follow it.
        new_session(
            &mut out,
            &mut f.chat,
            "fresh",
            &mut running,
            &mut queue,
            &mut background_runs,
            &mut reply,
            &mut state,
            &mut peer,
        )?;
        let fresh = f.chat.id.clone().unwrap();
        assert_ne!(fresh, a);
        assert!(f.rt.block_on(f.chat.store.load(&fresh))?.is_empty());
        assert!(running.is_none() && queue.is_empty());
        assert!(background_runs.contains_key(&a));
        assert!(!f.cancelled.load(std::sync::atomic::Ordering::SeqCst));
        assert!(state.scroll.is_none() && state.status.is_empty() && state.checklist.is_empty());
        assert!(!out.held && out.column == 0);
        let mark = out.banner.as_ref().expect("the new page opens on a banner");
        assert_eq!((mark.start, mark.width), (0, 76));
        assert!(
            !out.lines.iter().any(|row| row.contains("STALE ROW")),
            "{:?}",
            out.lines
        );
        let rendered = String::from_utf8(out.writer.clone())?;
        assert!(rendered.contains("\x1b[2J"), "the alternate screen is cleared: {rendered:?}");
        let margin = format!("\x1b[1;{}r", out.rows - FOOTER);
        assert!(rendered.contains(&margin), "the prompt uses the screen height: {rendered:?}");
        assert!(rendered.contains(&crate::t!("新会话：{}", safe(&fresh))), "{rendered:?}");
        assert!(
            rendered.contains(&format!("原会话 {short} 已转入后台继续执行（输入 /resume {short} 可随时切回）")),
            "{rendered:?}"
        );
        assert!(!rendered.contains("STALE_OLD_TURN_EVENT"), "{rendered:?}");

        // `/fork` of the fresh, idle session replays nothing and parks nothing.
        out.writer.clear();
        fork_session(
            &mut out,
            &mut f.chat,
            "branch of fresh",
            &mut running,
            &mut queue,
            &mut background_runs,
            &mut reply,
            &mut state,
            &mut peer,
        )?;
        let branch = f.chat.id.clone().unwrap();
        assert_ne!(branch, fresh);
        assert!(f.rt.block_on(f.chat.store.load(&branch))?.is_empty());
        assert_eq!(background_runs.len(), 1, "an idle fork parks nothing");
        let rendered = String::from_utf8(out.writer.clone())?;
        assert!(rendered.contains(&crate::t!("已分叉会话：{}", safe(&branch))), "{rendered:?}");
        assert!(!rendered.contains("转入后台"), "{rendered:?}");

        // Back on A, the parked turn and its queue are re-attached.
        resume_session(
            &mut out,
            &mut f.chat,
            a.clone(),
            &mut running,
            &mut queue,
            &mut background_runs,
            &mut reply,
            &mut state,
            &mut peer,
        )?;
        assert!(running.is_some() && queue.len() == 1 && background_runs.is_empty());

        #[cfg(unix)]
        {
            let tools = crate::tools::Tools::new(&f.root, true, true)?.with_sandbox(crate::sandbox::SandboxPolicy::Off);
            let status = f.rt.block_on(f.chat.engine.start_fork_fixture(&a, &tools))?;
            assert!(status.contains("running"));
        }
        // `/fork` while busy: the committed snapshot of A is copied, the turn is parked
        // under A while A is still current, and the fork's page replays that snapshot.
        out.writer.clear();
        fork_session(
            &mut out,
            &mut f.chat,
            "",
            &mut running,
            &mut queue,
            &mut background_runs,
            &mut reply,
            &mut state,
            &mut peer,
        )?;
        let forked = f.chat.id.clone().unwrap();
        assert_ne!(forked, a);
        assert_eq!(f.chat.id.as_deref(), Some(forked.as_str()));
        let copied = f.rt.block_on(f.chat.store.load(&forked))?;
        assert_eq!(copied.len(), 2, "{copied:?}");
        assert_eq!(copied[1]["content"], "reply from A");
        let title = f.rt.block_on(f.chat.store.list())?.into_iter().find(|(id, _)| id == &forked).unwrap().1;
        assert_eq!(title, crate::t!("会话分支"));
        assert!(running.is_none() && queue.is_empty());
        assert!(background_runs.contains_key(&a));
        assert!(!f.cancelled.load(std::sync::atomic::Ordering::SeqCst));
        let mark = out.banner.as_ref().unwrap();
        assert_eq!((mark.start, mark.width), (0, 76));
        let rendered = String::from_utf8(out.writer.clone())?;
        assert!(rendered.contains("reply from A"), "{rendered:?}");
        assert!(rendered.contains(&crate::t!("已分叉会话：{}", safe(&forked))), "{rendered:?}");
        assert!(
            rendered.contains(&format!("原会话 {short} 已转入后台继续执行（输入 /resume {short} 可随时切回）")),
            "{rendered:?}"
        );
        assert!(!rendered.contains("STALE_OLD_TURN_EVENT"), "{rendered:?}");
        assert!(!rendered.contains("STALE ROW"), "{rendered:?}");

        #[cfg(unix)]
        {
            assert!(f.rt.block_on(f.chat.engine.drain_tasks(&forked)).is_empty());
            std::fs::write(f.root.join("resume56"), "go")?;
            let ended = f.rt.block_on(async {
                tokio::time::timeout(std::time::Duration::from_secs(5), f.chat.engine.drain_tasks(&a)).await
            })?;
            assert_eq!(ended.len(), 1);
            assert_eq!(ended[0]["exit_code"], 0);
            assert_eq!(std::fs::read_to_string(f.root.join("proof56"))?, "once\n");
        }
        // Without a current session there is nothing to fork, and nothing changes.
        f.chat.id = None;
        let error = fork_session(
            &mut out,
            &mut f.chat,
            "",
            &mut running,
            &mut queue,
            &mut background_runs,
            &mut reply,
            &mut state,
            &mut peer,
        )
        .unwrap_err();
        assert_eq!(error.to_string(), crate::t!("尚无当前会话"));
        assert!(f.chat.id.is_none() && background_runs.contains_key(&a));

        f.running = running;
        f.finish();
        Ok(())
    }

    #[test]
    fn inline_rows_restore_wrap_and_never_pad_status() {
        assert_eq!(inline_hint_text("● demo   ", "就绪 ", 238), "● demo  ·  就绪");
        for width in 0..80 {
            let line = inline_hint_text("● 中文 · 👩‍💻 ›   ", "就绪", width);
            assert!(line.width_cjk() <= width && !line.ends_with(' '));
        }
        let mut out = Screen::new(Vec::new(), true);
        out.inline = true;
        let mut state = State { checklist: "[2/2] ✓".into(), ..State::default() };
        for (keys, count) in [("", 3), ("👩‍💻", 1)] {
            state.insert(keys);
            draw_input_at(&mut out, &mut state, 240, 30).unwrap();
            let frame = String::from_utf8(std::mem::take(&mut out.writer)).unwrap();
            assert_eq!(frame.matches("\r\x1b[?7l").count(), count);
            assert_eq!(frame.matches("\x1b[?7h").count(), count);
            for row in frame.split("\x1b[?7l").skip(1) {
                let (body, end) = row.split_once("\x1b[?7h").unwrap();
                assert!(!body.contains(['\r', '\n']));
                assert!(end.starts_with("\r\n") || end.starts_with("\x1b[K"));
            }
        }
        assert_eq!(out.inline_cursor_col, 4);
    }

    #[test]
    fn inline_resize_flushes_once_and_bounds_move_on_height_loss() {
        for (clipped, rows, up) in [(true, 12, 1), (false, 12, 3), (false, 2, 1), (false, 1, 0)] {
            let mut out = Screen::new(io::BufWriter::new(Vec::new()), true);
            out.inline = true;
            out.clips_inline_rows = clipped;
            let mut state = State::default();
            state.insert(&"x".repeat(115));
            draw_input_at(&mut out, &mut state, 240, 30).unwrap();
            out.writer.get_mut().clear();
            resized(&mut out, &mut state, 50, rows, true).unwrap();
            let frame = std::str::from_utf8(out.writer.get_ref()).unwrap();
            let movement = if up == 0 { String::new() } else { format!("\x1b[{up}A") };
            assert_eq!(frame, format!("\x1b[?2026h\x1b[?25l{movement}\x1b[1G\x1b[J\x1b[?2026l"));
            assert!(!out.inline_drawn);
            out.writer.get_mut().clear();
            resized(&mut out, &mut state, 220, 20, true).unwrap();
            out.flush().unwrap();
            assert!(out.writer.get_ref().is_empty());
        }
    }

    #[test]
    fn inline_resize_clears_every_reflowed_row_at_the_bottom() {
        for widths in [&[200, 80, 50][..], &[200, 160, 120, 80, 200, 50]] {
            let mut out = Screen::new(Vec::new(), true);
            out.inline = true;
            out.inline_row = 21;
            let mut state = State { status: "s".repeat(165), ..State::default() };
            for pair in widths.windows(2) {
                let (old, new) = (pair[0], pair[1]);
                draw_input_at(&mut out, &mut state, old, 24).unwrap();
                let divider = inline_rule_width(usize::from(old - 2));
                assert_eq!(out.inline_row_widths, [divider, 2, usize::from(old - 2).min(165)]);
                let frame = String::from_utf8(std::mem::take(&mut out.writer)).unwrap();
                assert_eq!(frame.matches('─').count(), divider);
                let up = divider.div_ceil(usize::from(new));
                resized(&mut out, &mut state, new, 24, true).unwrap();
                let erase = String::from_utf8(std::mem::take(&mut out.writer)).unwrap();
                // From the prompt, this reaches the first physical rule row, not
                // the transcript above or the wrapped status below the cursor.
                assert!(erase.ends_with(&format!("\x1b[{up}A\x1b[1G\x1b[J\x1b[?2026l")), "{pair:?} {erase:?}");
                assert!(out.inline_row_widths.is_empty() && !out.inline_drawn);
                out.inline_row = 21;
            }
        }
    }

    #[test]
    fn clipped_initial_page_reframes_only_the_owned_banner() {
        let mut out = Screen::new(Vec::new(), true);
        out.inline = true;
        out.clips_initial_page = true;
        out.width = 200;
        out.rows = 24;
        let mut state = State::default();
        brand(&mut out, &state, None).unwrap();
        for cols in [80, 50, 120] {
            let old = out.width as u16;
            draw_input_at(&mut out, &mut state, old, 24).unwrap();
            let up = out.lines.len() + out.inline_up as usize;
            out.writer.clear();
            resized(&mut out, &mut state, cols, 24, true).unwrap();
            let frame = String::from_utf8(out.writer.clone()).unwrap();
            assert!(frame.contains(&format!("\x1b[{up}A\x1b[1G\x1b[J")));
            assert_eq!(frame.matches('╯').count(), 1);
            assert_eq!(out.banner.as_ref().unwrap().width, cols as usize);
        }
    }

    #[test]
    fn inline_resize_counts_only_the_prompt_prefix_and_an_exact_divider() {
        let mut out = Screen::new(Vec::new(), true);
        out.inline = true;
        let mut state = State { checklist: "短".repeat(12), ..State::default() };
        state.insert(&"x".repeat(115));
        draw_input_at(&mut out, &mut state, 200, 24).unwrap();
        assert_eq!(&out.inline_row_widths[..2], &[24, 117]);
        out.writer.clear();
        out.restore_at(50, 24).unwrap();
        assert!(out.writer.ends_with(b"\x1b[3A\x1b[1G\x1b[J"));
    }

    #[test]
    fn resize_alternate_replays_once_and_dividers_stay_off_the_margin() {
        let mut out = Screen::new(Vec::new(), true);
        let mut state = State::default();
        out.append("history\n").unwrap();
        for cols in [200, 80, 50, 200, 160, 120, 80, 2, 1] {
            out.writer.clear();
            resized(&mut out, &mut state, cols, 24, true).unwrap();
            draw_input_at(&mut out, &mut state, cols, 24).unwrap();
            let frame = String::from_utf8(out.writer.clone()).unwrap();
            let (_, page) = frame.split_once("\x1b[1;1H\x1b[J").unwrap();
            assert_eq!(page.matches('─').count(), usize::from(cols - 1));
            assert!(page.contains(&"─".repeat(usize::from(cols - 1))));
            assert_eq!(out.lines.len(), 1);
        }
    }

    #[test]
    fn inline_list_books_the_rule_and_both_hint_rows_before_shrink() {
        let (mut state, _answer) = question(false, &OPTIONS);
        let mut out = Screen::new(Vec::new(), true);
        out.inline = true;
        draw_input_at(&mut out, &mut state, 100, 24).unwrap();
        let widths = &out.inline_row_widths;
        assert!(widths.iter().all(|&w| w < 100));
        assert_eq!(widths[widths.len() - 3], inline_rule_width(98));
        let up: usize = widths.iter().map(|n| n.div_ceil(32).max(1)).sum::<usize>() - 1;
        out.restore_at(32, 24).unwrap();
        assert!(out.writer.ends_with(format!("\x1b[{up}A\x1b[1G\x1b[J").as_bytes()));
    }

    #[test]
    fn r46_banner_reflows_in_place_when_the_grid_changes() {
        let state = State::default();
        let mut out = Screen::new(Vec::new(), true);
        out.width = 76;
        brand(&mut out, &state, None).unwrap();
        {
            let mark = out.banner.as_ref().unwrap();
            assert_eq!((mark.start, mark.lines, mark.width), (0, 10, 76));
        }
        for text in ["L01", "L02"] {
            transcript(&mut out, text).unwrap();
        }
        assert_eq!(out.lines.len(), 12);
        assert!(!grid_changed(&out, u16::try_from(out.width).unwrap(), out.rows));
        assert!(grid_changed(&out, 160, out.rows), "a wider grid");
        assert!(grid_changed(&out, u16::try_from(out.width).unwrap(), 50), "a taller grid");
        assert!(grid_changed(&out, 0, 0), "a zero grid counts as one by one");

        // A wider grid draws the frame again in place; the rows after it keep theirs.
        out.reflow_banner(160);
        let mark = out.banner.as_ref().unwrap();
        assert_eq!((mark.start, mark.lines, mark.width), (0, 10, 160));
        assert_eq!(out.lines.len(), 12);
        let fresh = crate::render::banner(160, false, false, true, &mark.path, &mark.model, &mark.mode);
        for (row, expected) in out.lines.iter().zip(fresh.split_inclusive('\n')) {
            assert_eq!(row, expected);
            assert_eq!(line_rows(row, 160).0, 1, "{row:?}");
        }
        assert_eq!(out.lines.back().map(String::as_str), Some("L02\n"));
        // The same width again leaves everything as it is.
        let before = out.lines.iter().cloned().collect::<Vec<_>>();
        out.reflow_banner(160);
        assert_eq!(out.lines.iter().cloned().collect::<Vec<_>>(), before);
        // A narrower grid draws the frame narrower as well.
        out.reflow_banner(80);
        let mark = out.banner.as_ref().unwrap();
        assert_eq!(mark.width, 80);
        let fresh = crate::render::banner(80, false, false, true, &mark.path, &mark.model, &mark.mode);
        for (row, expected) in out.lines.iter().zip(fresh.split_inclusive('\n')) {
            assert_eq!(row, expected);
            assert_eq!(line_rows(row, 80).0, 1, "{row:?}");
        }
        assert_eq!(out.lines.len(), 12);

        // A banner the deque has evicted is not resurrected: the mark goes with it.
        out.forget();
        assert!(out.banner.is_none() && out.lines.is_empty() && out.base == 0);
        brand(&mut out, &state, None).unwrap();
        for index in 0..TRANSCRIPT_MAX_LINES + 8 {
            out.append(&format!("{index}\n")).unwrap();
        }
        assert!(out.banner.is_some(), "the mark waits for the reflow");
        out.reflow_banner(120);
        assert!(out.banner.is_none());
        assert_eq!(out.lines.len(), TRANSCRIPT_MAX_LINES);
        assert_eq!(out.lines.front().map(String::as_str), Some("8\n"));

        // A banner appended mid-row (not at a row start) has no mark to reflow.
        let mut plain = Screen::new(Vec::new(), true);
        plain.width = 76;
        plain.append("tail without newline").unwrap();
        brand(&mut plain, &state, None).unwrap();
        assert!(plain.banner.is_none());
        // A plain screen keeps no transcript to reflow.
        let mut colorless = Screen::new(Vec::new(), false);
        colorless.width = 76;
        brand(&mut colorless, &state, None).unwrap();
        assert!(colorless.banner.is_none() && colorless.lines.is_empty());
        assert!(String::from_utf8(colorless.writer).unwrap().lines().count() >= 9);
    }

    #[test]
    fn disable_mouse_capture_is_noop_until_enabled() {
        MOUSE_CAPTURE_ACTIVE.store(false, std::sync::atomic::Ordering::Relaxed);
        let mut buf = Vec::new();
        disable_mouse_capture(&mut buf).unwrap();
        assert!(buf.is_empty(), "must not issue DisableMouseCapture before EnableMouseCapture");
        queue_disable_mouse_capture(&mut buf).unwrap();
        assert!(buf.is_empty());

        enable_mouse_capture(&mut buf).unwrap();
        assert!(MOUSE_CAPTURE_ACTIVE.load(std::sync::atomic::Ordering::Relaxed));
        assert!(!buf.is_empty());

        buf.clear();
        disable_mouse_capture(&mut buf).unwrap();
        assert!(!MOUSE_CAPTURE_ACTIVE.load(std::sync::atomic::Ordering::Relaxed));
        assert!(!buf.is_empty());

        buf.clear();
        disable_mouse_capture(&mut buf).unwrap();
        assert!(buf.is_empty(), "second disable must be a no-op");
    }

    #[test]
    fn inline_footer_inplace_diff_avoids_clearing_unchanged_status_row() {
        let mut out = Screen::new(Vec::new(), true);
        out.inline = true;
        out.width = 120;
        out.rows = 30;
        let mut state = State {
            idle: "● business-gpt-6.3-astra · auto · high · 69406  │  sandbox: workspace-write 不可用 · /doctor".into(),
            ..State::default()
        };

        // First draw renders the full inline footer and primes the cache.
        draw_input_at(&mut out, &mut state, 120, 30).unwrap();
        assert!(out.inline_footer.is_some());
        out.writer.clear();

        // Identical redraw must emit zero bytes (no flicker on idle/no-op events).
        draw_input_at(&mut out, &mut state, 120, 30).unwrap();
        assert!(out.writer.is_empty(), "unchanged inline footer must emit 0 bytes");

        // Typing updates only the prompt row inside synchronized output — never
        // clears from cursor down and never touches the status bar text.
        state.insert("hello");
        draw_input_at(&mut out, &mut state, 120, 30).unwrap();
        let frame = String::from_utf8(std::mem::take(&mut out.writer)).unwrap();
        assert!(frame.starts_with("\x1b[?2026h") && frame.ends_with("\x1b[?2026l"), "{frame:?}");
        assert!(!frame.contains("\x1b[J"), "must not Clear(FromCursorDown): {frame:?}");
        assert!(!frame.contains("sandbox:"), "must not rewrite unchanged status line: {frame:?}");
        assert!(!frame.contains('─'), "must not rewrite unchanged divider: {frame:?}");
        assert!(frame.contains("hello"), "must update prompt row: {frame:?}");

        // Status change updates only the status row in place, leaving divider untouched.
        state.status = "⠋ 1s · 思考中".into();
        draw_input_at(&mut out, &mut state, 120, 30).unwrap();
        let frame = String::from_utf8(std::mem::take(&mut out.writer)).unwrap();
        assert!(frame.starts_with("\x1b[?2026h") && frame.ends_with("\x1b[?2026l"), "{frame:?}");
        assert!(!frame.contains("\x1b[J"), "must not Clear(FromCursorDown): {frame:?}");
        assert!(!frame.contains('─'), "must not rewrite unchanged divider: {frame:?}");
        assert!(frame.contains("思考中"), "must update status row: {frame:?}");
    }

    #[test]
    fn inline_cjk_ambiguous_slack_prevents_status_wrap() {
        let label = "● business-gpt-6.3-astra · auto · high · 69406  │  sandbox: workspace-write 不可用 · /doctor";
        let right = "就绪";
        for width in [60usize, 95, 119, 140] {
            let line = inline_hint_text(label, right, width);
            assert!(
                line.width_cjk() <= width,
                "CJK physical width {} exceeded {} for {:?}",
                line.width_cjk(),
                width,
                line
            );
        }
    }

    #[test]
    fn live_clean_tools_fold_then_replay_and_never_hide_failures() {
        use crate::progress::ToolStatus::*;
        let mut out = Screen::new(Vec::new(), true);
        assert!(!out.collapse_tools);
        out.collapse_tools = true;
        out.density = Density::Rich;
        out.width = 100;
        let mut reply = Reply::default();
        let mut status = String::new();
        for (n, result) in [Succeeded, Partial, Failed].into_iter().enumerate() {
            reply.update(&mut out, Update::ToolStart {
                call_id: None, name: "shell".into(), title: format!("check {n}"),
            }, &mut status).unwrap();
            reply.update(&mut out, Update::ToolEnd {
                call_id: None, name: "shell".into(), summary: format!("result {n}"),
                status: result, ok: result == Succeeded,
                elapsed: std::time::Duration::from_millis(1400), preview: vec![format!("note {n}")],
            }, &mut status).unwrap();
        }
        let text = strip_ansi_line(&out.lines.iter().cloned().collect::<String>());
        assert!(text.contains("● Bash(check 0)") && text.contains("✓ 1.4s"), "{text}");
        assert!(text.contains("! Bash(check 1)") && !text.contains("note 1"), "{text}");
        assert!(text.contains("✗ Bash(check 2)") && text.contains("note 2"), "{text}");
        toggle_verbose(&mut out).unwrap();
        let text = strip_ansi_line(&out.lines.iter().cloned().collect::<String>());
        assert!(text.contains("● check 0") && text.contains("  result 1") && text.contains("note 1"));
        assert!(out.lines.iter().any(|line| line.contains(&crate::render::paint("[ ! · 1.4s ]", 8, true))));
        let mut state = State::default();
        state.insert("/verbose");
        let Action::Preview(text) = key(&mut state, KeyCode::Enter) else { panic!() };
        assert!(matches!(state.resolve(&text), Resolved::Builtin(Command::Local("/verbose"), "")));
        density_command(&mut out, &mut state, "normal").unwrap();
        assert!(!out.verbose_tools);
    }

    #[test]
    fn fs_p1_005_verbose_reopen_replays_collapsed_tool_history() {
        let mut out = Screen::new(Vec::new(), true);
        out.collapse_tools = true;
        out.density = Density::Rich;
        out.width = 100;
        let mut reply = Reply::default();
        let mut status = String::new();
        reply.update(&mut out, Update::ToolStart {
            call_id: None, name: "shell".into(), title: "check".into(),
        }, &mut status).unwrap();
        reply.update(&mut out, Update::ToolEnd {
            call_id: None, name: "shell".into(), summary: "verbose-history-marker".into(),
            status: crate::progress::ToolStatus::Succeeded, ok: true,
            elapsed: std::time::Duration::from_millis(1400), preview: Vec::new(),
        }, &mut status).unwrap();
        toggle_verbose(&mut out).unwrap();
        let expanded = strip_ansi_line(&out.lines.iter().cloned().collect::<String>());
        assert_eq!(expanded.matches("verbose-history-marker").count(), 1, "{expanded:?}");
        toggle_verbose(&mut out).unwrap();
        toggle_verbose(&mut out).unwrap();
        let reopened = strip_ansi_line(&out.lines.iter().cloned().collect::<String>());
        assert_eq!(reopened.matches("verbose-history-marker").count(), 2, "{reopened:?}");
    }

    #[test]
    fn fs_p1_005_attached_turns_reset_history_and_verbose_toggles_replay() {
        use crate::progress::ToolStatus::*;
        let mut out = Screen::new(Vec::new(), true);
        out.collapse_tools = true;
        out.density = Density::Rich;
        out.width = 100;
        let mut state = State::default();
        let mut remote_busy = false;
        let mut remote_status = String::new();
        let mut reply = Reply::default();
        let mut status = String::new();
        let fresh = |out: &Screen<Vec<u8>>, seen: usize| {
            strip_ansi_line(&out.lines.iter().skip(seen).cloned().collect::<String>())
        };

        attached_remote_state(&mut out, &mut state, &mut remote_busy, &mut remote_status, "回复中".into(), true);
        reply.update(&mut out, Update::ToolStart {
            call_id: None, name: "shell".into(), title: "check".into(),
        }, &mut status).unwrap();
        reply.update(&mut out, Update::ToolEnd {
            call_id: None, name: "shell".into(), summary: "turn-one-marker".into(),
            status: Succeeded, ok: true,
            elapsed: std::time::Duration::from_millis(1400), preview: Vec::new(),
        }, &mut status).unwrap();
        attached_turn_done(&mut out, &mut reply).unwrap();
        remote_busy = false;

        attached_remote_state(&mut out, &mut state, &mut remote_busy, &mut remote_status, "回复中".into(), true);
        reply.update(&mut out, Update::ToolStart {
            call_id: None, name: "shell".into(), title: "check".into(),
        }, &mut status).unwrap();
        reply.update(&mut out, Update::ToolEnd {
            call_id: None, name: "shell".into(), summary: "turn-two-marker".into(),
            status: Partial, ok: false,
            elapsed: std::time::Duration::from_millis(1400), preview: Vec::new(),
        }, &mut status).unwrap();
        let seen = out.lines.len();
        toggle_verbose(&mut out).unwrap();
        let first = fresh(&out, seen);
        assert_eq!(first.matches("turn-two-marker").count(), 1, "{first:?}");
        assert!(!first.contains("turn-one-marker"), "old turn replayed: {first:?}");
        let seen = out.lines.len();
        toggle_verbose(&mut out).unwrap();
        toggle_verbose(&mut out).unwrap();
        let reopened = fresh(&out, seen);
        assert_eq!(reopened.matches("turn-two-marker").count(), 1, "{reopened:?}");
        assert!(!reopened.contains("turn-one-marker"), "old turn replayed after reopen: {reopened:?}");
        let marquee = out.lines.iter().rev()
            .find(|line| line.contains("Bash(check)"))
            .map(|line| strip_ansi_line(line))
            .unwrap();
        assert_eq!(marquee.matches('!').count(), 1, "{marquee:?}");
    }

    #[test]
    fn fs_p1_005_repeated_density_verbose_replays_only_on_transition() {
        let mut out = Screen::new(Vec::new(), true);
        out.collapse_tools = true;
        out.density = Density::Rich;
        out.width = 100;
        let mut state = State::default();
        let mut reply = Reply::default();
        let mut status = String::new();
        reply.update(&mut out, Update::ToolStart {
            call_id: None, name: "shell".into(), title: "check".into(),
        }, &mut status).unwrap();
        reply.update(&mut out, Update::ToolEnd {
            call_id: None, name: "shell".into(), summary: "density-marker".into(),
            status: crate::progress::ToolStatus::Succeeded, ok: true,
            elapsed: std::time::Duration::from_millis(1400), preview: Vec::new(),
        }, &mut status).unwrap();
        let fresh = |out: &Screen<Vec<u8>>, seen: usize| {
            strip_ansi_line(&out.lines.iter().skip(seen).cloned().collect::<String>())
        };
        let seen = out.lines.len();
        density_command(&mut out, &mut state, "verbose").unwrap();
        let first = fresh(&out, seen);
        assert!(out.verbose_tools);
        assert_eq!(first.matches("density-marker").count(), 1, "{first:?}");
        let seen = out.lines.len();
        density_command(&mut out, &mut state, "verbose").unwrap();
        let repeated = fresh(&out, seen);
        assert_eq!(repeated.matches("density-marker").count(), 0, "{repeated:?}");
        let seen = out.lines.len();
        density_command(&mut out, &mut state, "normal").unwrap();
        density_command(&mut out, &mut state, "verbose").unwrap();
        let transitioned = fresh(&out, seen);
        assert_eq!(transitioned.matches("density-marker").count(), 1, "{transitioned:?}");
    }

    #[test]
    fn folded_success_flushes_once_before_reply_text() {
        let mut out = Screen::new(Vec::new(), true);
        let mut reply = Reply::default();
        reply.tools.count = 3;
        reply.tools.elapsed = std::time::Duration::from_millis(2800);
        reply.update(&mut out, Update::Delta("answer\n".into()), &mut String::new()).unwrap();
        reply.finish(&mut out).unwrap();
        let text = strip_ansi_line(&out.lines.iter().cloned().collect::<String>());
        assert_eq!(text.matches("✓ 已完成 3 项检查 · 2.8s").count(), 1);
        assert!(text.find("/verbose").unwrap() < text.find("answer").unwrap());
    }

    #[test]
    fn review_marks_arriving_text_without_moving_the_viewport() {
        let mut out = Screen::new(Vec::new(), true);
        out.held = true;
        out.append("new line\n").unwrap();
        assert!(out.new_output && out.writer.is_empty());
    }

    #[test]
    fn idle_only_warns_about_unavailable_sandboxes() {
        for sandbox in ["workspace-write", "off", "read-only"] {
            assert_eq!(idle_status("model".into(), sandbox), "model");
        }
        for sandbox in ["沙箱不可用", "sandbox: unavailable"] {
            assert!(idle_status("model".into(), sandbox).ends_with(sandbox));
        }
    }

    #[test]
    fn parallel_tool_calls_pair_by_call_id_and_keep_status_until_all_finish() {
        let mut out = Screen::new(Vec::new(), false);
        out.width = 100;
        out.density = Density::Rich;
        let mut reply = Reply::default();
        let mut status = String::new();

        reply
            .update(
                &mut out,
                Update::ToolStart {
                    call_id: Some("c1".into()),
                    name: "read_file".into(),
                    title: "Read alpha.rs".into(),
                },
                &mut status,
            )
            .unwrap();
        reply
            .update(
                &mut out,
                Update::ToolStart {
                    call_id: Some("c2".into()),
                    name: "read_file".into(),
                    title: "Read beta.rs".into(),
                },
                &mut status,
            )
            .unwrap();
        assert!(status.contains("并行工具 (2)"), "status={status}");
        assert!(
            out.writer.is_empty(),
            "parallel headers wait to pair with their matching ToolEnd"
        );

        // Second tool finishes first: paired header+footer for c2, status stays on c1!
        reply
            .update(
                &mut out,
                Update::ToolEnd {
                    call_id: Some("c2".into()),
                    name: "read_file".into(),
                    summary: "Read beta.rs · 12 lines".into(),
                    status: crate::progress::ToolStatus::Succeeded,
                    ok: true,
                    elapsed: std::time::Duration::from_millis(9),
                    preview: Vec::new(),
                },
                &mut status,
            )
            .unwrap();
        assert!(
            status.contains("Read alpha.rs") && !status.contains("思考中"),
            "status must not revert to Thinking while c1 is still active: {status}"
        );

        // First tool finishes: paired header+footer for c1, status finally reverts to Thinking!
        reply
            .update(
                &mut out,
                Update::ToolEnd {
                    call_id: Some("c1".into()),
                    name: "read_file".into(),
                    summary: "Read alpha.rs · 8 lines".into(),
                    status: crate::progress::ToolStatus::Succeeded,
                    ok: true,
                    elapsed: std::time::Duration::from_millis(14),
                    preview: Vec::new(),
                },
                &mut status,
            )
            .unwrap();
        assert_eq!(status, crate::t!("思考中"));

        let rendered = String::from_utf8(out.writer).unwrap();
        let h2 = rendered.find("● Read beta.rs").unwrap();
        let t2 = rendered.find("  Read beta.rs").unwrap();
        let h1 = rendered.find("● Read alpha.rs").unwrap();
        let t1 = rendered.find("  Read alpha.rs").unwrap();
        assert!(h2 < t2 && t2 < h1 && h1 < t1, "must render paired头尾: {rendered}");
    }

    #[test]
    fn claude_code_esc_and_ctrl_c_semantics() {
        let mut s = State {
            live: true,
            ..State::default()
        };
        // Non-empty draft: first Ctrl+C clears draft & saves to history instead of exiting.
        s.insert("hello world");
        assert!(matches!(s.handle_ctrl_c_idle(), Action::None));
        assert!(s.draft.is_empty());
        assert_eq!(s.history.last().map(String::as_str), Some("hello world"));

        // Empty draft: first Ctrl+C warns, second Ctrl+C exits.
        assert!(matches!(s.handle_ctrl_c_idle(), Action::None));
        assert!(s.active_ephemeral_hint().unwrap().contains("Ctrl+C"));
        assert!(matches!(s.handle_ctrl_c_idle(), Action::Run(Command::Exit)));

        // Non-empty draft: first Esc warns, second Esc clears & saves to history.
        s.insert("draft two");
        assert!(matches!(key(&mut s, KeyCode::Esc), Action::None));
        assert_eq!(s.draft, "draft two");
        assert!(matches!(key(&mut s, KeyCode::Esc), Action::None));
        assert!(s.draft.is_empty());
        assert_eq!(s.history.last().map(String::as_str), Some("draft two"));

        // Empty draft: double Esc opens history recall.
        assert!(matches!(key(&mut s, KeyCode::Esc), Action::None));
        assert!(matches!(key(&mut s, KeyCode::Esc), Action::Run(Command::History)));
    }

    #[test]
    fn multiline_prompt_wraps_instead_of_horizontal_scrolling() {
        let long = "a".repeat(30);
        let wrapped = wrap_prompt_lines(&long, 30, 12, 6, None, false);
        assert_eq!(wrapped.lines.len(), 3, "30 chars at avail=10 wraps to 3 rows");
        assert!(wrapped.lines[0].starts_with("› "));
        assert!(wrapped.lines[1].starts_with("  "));
        assert_eq!(wrapped.cursor_row, 2);
        assert_eq!(wrapped.cursor_col, 12);
    }

    #[test]
    fn fs_p1_010_mouse_selection_clipboard_and_highlight_keep_grapheme_clusters() {
        let mut out = Screen::new(Vec::new(), true);
        out.width = 40;
        out.rows = 12;
        out.append("a中e\u{301}\u{2764}\u{fe0f}\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}z\n").unwrap();
        out.held = true;
        let anchors: Vec<TextAnchor> = (0..=9)
            .map(|col| screen_pos_to_anchor(&out, 0, col, 0).unwrap())
            .collect();
        // Display cells: a=0, 中=1-2, e+combining=3, VS16 heart=4-5, ZWJ family=6-7, z=8.
        assert_eq!(anchors[0].byte, 0);
        assert_eq!(anchors[1].byte, 1, "left edge of CJK");
        assert_eq!(anchors[2].byte, 4, "right edge of CJK");
        assert_eq!(anchors[3].byte, 4, "combining cluster starts at its base");
        assert_eq!(anchors[4].byte, 7, "right edge of combining cluster");
        assert_eq!(anchors[5].byte, 13, "right edge of VS16 heart stays whole");
        assert_eq!(anchors[6].byte, 13, "left edge of ZWJ family");
        assert_eq!(anchors[7].byte, 31, "right edge of ZWJ family");
        assert_eq!(anchors[8].byte, 31, "z starts after the family");
        assert_eq!(anchors[9].byte, 32, "end of line");

        let sel = |start: usize, end: usize| Selection {
            start: anchors[start],
            end: anchors[end],
            dragging: false,
        };
        assert_eq!(extract_selection_text(&out, sel(1, 3)), "中");
        assert_eq!(extract_selection_text(&out, sel(3, 4)), "e\u{301}");
        assert_eq!(extract_selection_text(&out, sel(4, 6)), "\u{2764}\u{fe0f}");
        assert_eq!(
            extract_selection_text(&out, sel(6, 8)),
            "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}"
        );
        assert_eq!(
            extract_selection_text(&out, sel(6, 7)),
            "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}",
            "dragging to the second cell of the ZWJ cluster keeps it whole"
        );
        let whole = "中e\u{301}\u{2764}\u{fe0f}\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}";
        assert_eq!(extract_selection_text(&out, sel(1, 8)), whole);

        out.writer.clear();
        draw_scroll_with_selection(&mut out, 0, 8, Some(sel(1, 8))).unwrap();
        let rendered = String::from_utf8(out.writer.clone()).unwrap();
        assert!(
            rendered.contains(&format!("a\x1b[7m{whole}\x1b[27mz")),
            "highlight split a grapheme cluster: {rendered:?}"
        );
        assert_eq!(rendered.matches("\x1b[7m").count(), 1, "{rendered:?}");

        let combining = "e\u{301}";
        assert_eq!(
            highlight_plain_span(combining, 1, combining.len()),
            format!("\x1b[7m{combining}\x1b[27m"),
            "highlight snapped into the middle of a combining cluster"
        );
        let family = "\u{1f468}\u{200d}\u{1f469}";
        assert_eq!(
            highlight_plain_span(family, 4, family.len()),
            format!("\x1b[7m{family}\x1b[27m"),
            "highlight snapped inside a ZWJ sequence"
        );
    }

    #[test]
    fn fs_p1_010_mouse_selection_maps_wide_clusters_across_soft_wrap() {
        let mut out = Screen::new(Vec::new(), true);
        out.width = 4;
        out.rows = 12;
        out.append("a中\u{2764}\u{fe0f}z\n").unwrap();
        out.held = true;
        assert_eq!(screen_pos_to_anchor(&out, 0, 1, 0).unwrap().byte, 1, "CJK starts after a");
        assert_eq!(screen_pos_to_anchor(&out, 0, 3, 0).unwrap().byte, 4, "right edge of row 0 is the heart start");
        assert_eq!(screen_pos_to_anchor(&out, 0, 0, 1).unwrap().byte, 4, "VS16 heart wraps to row 1");
        assert_eq!(screen_pos_to_anchor(&out, 0, 1, 1).unwrap().byte, 10, "right edge of heart is z");
        assert_eq!(screen_pos_to_anchor(&out, 0, 2, 1).unwrap().byte, 10, "z starts at column 2");
        assert_eq!(screen_pos_to_anchor(&out, 0, 3, 1).unwrap().byte, 11, "end of wrapped line");

        let sel = Selection {
            start: screen_pos_to_anchor(&out, 0, 1, 0).unwrap(),
            end: screen_pos_to_anchor(&out, 0, 2, 1).unwrap(),
            dragging: false,
        };
        assert_eq!(anchor_to_row(&out, sel.start), Some(0));
        assert_eq!(anchor_to_row(&out, sel.end), Some(1));
        assert_eq!(extract_selection_text(&out, sel), "中\u{2764}\u{fe0f}");
        out.writer.clear();
        draw_scroll_with_selection(&mut out, 0, 8, Some(sel)).unwrap();
        let rendered = String::from_utf8(out.writer.clone()).unwrap();
        assert!(
            rendered.contains("a\x1b[7m中\u{2764}\u{fe0f}\x1b[27mz"),
            "wrapped highlight or extraction split a wide cluster: {rendered:?}"
        );
    }

    #[test]
    fn fs_p2_g1_c07_alternate_drag_keeps_compact_prose_gutter_stable() {
        let mut out = Screen::new(Vec::new(), true);
        out.width = 40;
        out.rows = 12;
        out.held = true;
        out.lines.push_back(format!("{}hello中\n", crate::render::PROSE_GUTTER));
        out.row_cache.push_back(Default::default());

        out.writer.clear();
        draw_scroll_with_selection(&mut out, 0, 8, None).unwrap();
        let before = String::from_utf8(out.writer.clone()).unwrap();
        assert!(before.contains("\x1b[1;1Hhello中\x1b[0m"), "{before:?}");

        let start = screen_pos_to_anchor(&out, 0, 0, 0).unwrap();
        assert_eq!(start, TextAnchor { line_abs: 0, byte: 2 }, "mouse column 0 starts at visible prose");
        let collapsed = Selection { start, end: start, dragging: true };
        out.writer.clear();
        draw_scroll_with_selection(&mut out, 0, 8, Some(collapsed)).unwrap();
        let during = String::from_utf8(out.writer.clone()).unwrap();
        assert!(!during.contains("  hello"), "prose shifted right when the drag started: {during:?}");
        assert!(during.contains("\x1b[1;1Hhello中\x1b[0m"), "{during:?}");

        let end = screen_pos_to_anchor(&out, 0, 3, 0).unwrap();
        assert_eq!(end, TextAnchor { line_abs: 0, byte: 5 });
        let sel = Selection { start, end, dragging: false };
        assert_eq!(extract_selection_text(&out, sel), "hel");
        out.writer.clear();
        draw_scroll_with_selection(&mut out, 0, 8, Some(sel)).unwrap();
        let selected = String::from_utf8(out.writer.clone()).unwrap();
        assert!(
            selected.contains("\x1b[1;1H\x1b[7mhel\x1b[27mlo中\x1b[0m"),
            "selected prose kept the hidden gutter: {selected:?}"
        );

        let mut multi = Screen::new(Vec::new(), true);
        multi.width = 40;
        multi.rows = 12;
        multi.held = true;
        for text in ["hello", "world"] {
            multi.lines.push_back(format!("{}{text}\n", crate::render::PROSE_GUTTER));
            multi.row_cache.push_back(Default::default());
        }
        let start = screen_pos_to_anchor(&multi, 0, 0, 0).unwrap();
        let end = screen_pos_to_anchor(&multi, 0, 0, 1).unwrap();
        assert_eq!(end, TextAnchor { line_abs: 1, byte: 2 });
        let across = Selection { start, end, dragging: false };
        assert_eq!(extract_selection_text(&multi, across), "hello\n");
        multi.writer.clear();
        draw_scroll_with_selection(&mut multi, 0, 8, Some(across)).unwrap();
        let rendered = String::from_utf8(multi.writer.clone()).unwrap();
        assert!(rendered.contains("world\x1b[0m"), "{rendered:?}");
        assert!(!rendered.contains("  world"), "{rendered:?}");
    }

    #[test]
    fn fs_p2_g1_c07_return_live_gutter_selection_anchors_repaints_and_copies() {
        let mut out = Screen::new(Vec::new(), true);
        out.width = 40;
        out.rows = 12;
        out.lines.push_back(format!("{}hello\n", crate::render::PROSE_GUTTER));
        out.row_cache.push_back(Default::default());
        let mut state = State { scrollable: true, ..State::default() };

        // The live alternate view paints the prose gutter.
        out.writer.clear();
        repaint_at(&mut out, &mut state, 40, 12).unwrap();
        let live = String::from_utf8(out.writer.clone()).unwrap();
        assert!(live.contains("\x1b[0m  hello\r\n"), "live alternate view lost its gutter: {live:?}");

        // Actual live mouse down on column 2 (h) anchors on h, not on l.
        out.writer.clear();
        assert!(begin_mouse_selection(&mut out, &mut state, 12, 2, 0).unwrap());
        let start = state.selection.expect("live mouse down creates a selection").start;
        assert_eq!(start, TextAnchor { line_abs: 0, byte: 2 }, "col 2 of visible '  hello' must anchor on h");
        assert!(out.held);
        assert_eq!(state.scroll, Some(0));
        assert_eq!(state.scroll_anchor, Some(TextAnchor { line_abs: 0, byte: 0 }));
        assert!(!out.hides_gutter(), "live origin keeps the painted gutter policy");
        let during = String::from_utf8(out.writer.clone()).unwrap();
        assert!(!during.contains("\x1b[1;1Hhello"), "live prose shifted left when the drag began: {during:?}");
        assert!(during.contains("  hello"), "live gutter disappeared during the drag: {during:?}");

        let end = screen_pos_to_anchor(&out, 0, 5, 0).unwrap();
        assert_eq!(end, TextAnchor { line_abs: 0, byte: 5 }, "drag hit-testing keeps the live gutter policy");
        let sel = Selection { start, end, dragging: false };
        assert_eq!(extract_selection_text(&out, sel), "hel", "copy must use the originating live gutter policy");
        out.writer.clear();
        draw_scroll_with_selection(&mut out, 0, 8, Some(sel)).unwrap();
        let rendered = String::from_utf8(out.writer.clone()).unwrap();
        assert!(
            rendered.contains("\x1b[1;1H  \x1b[7mhel\x1b[27mlo\x1b[0m"),
            "live alternate gutter shifted or lost: {rendered:?}"
        );

        // Releasing a plain click leaves no selection but keeps the same live
        // held policy, so the row still does not jump left.
        out.writer.clear();
        draw_scroll_with_selection(&mut out, 0, 8, None).unwrap();
        let released = String::from_utf8(out.writer.clone()).unwrap();
        assert!(!released.contains("\x1b[1;1Hhello"), "plain click release shifted live prose: {released:?}");
        assert!(released.contains("\x1b[0m  hello"), "plain click release lost the live gutter: {released:?}");

        // Already-held compact history keeps hiding the display gutter.
        let mut compact = Screen::new(Vec::new(), true);
        compact.width = 40;
        compact.rows = 12;
        compact.held = true;
        compact.lines.push_back(format!("{}hello\n", crate::render::PROSE_GUTTER));
        compact.row_cache.push_back(Default::default());
        let start = screen_pos_to_anchor(&compact, 0, 0, 0).unwrap();
        let end = screen_pos_to_anchor(&compact, 0, 3, 0).unwrap();
        assert_eq!((start.byte, end.byte), (2, 5), "compact hit-testing still subtracts the gutter");
        let sel = Selection { start, end, dragging: false };
        assert_eq!(extract_selection_text(&compact, sel), "hel");
        compact.writer.clear();
        draw_scroll_with_selection(&mut compact, 0, 8, Some(sel)).unwrap();
        let compacted = String::from_utf8(compact.writer.clone()).unwrap();
        assert!(compacted.contains("\x1b[1;1H\x1b[7mhel\x1b[27mlo\x1b[0m"), "{compacted:?}");
        assert!(!compacted.contains("  hel"), "compact history painted the hidden gutter: {compacted:?}");
    }

    #[test]
    fn fs_p2_g1_c07_resize_live_exit_clears_selection_anchor_and_restores_compact_gutter() {
        let mut out = Screen::new(Vec::new(), true);
        out.width = 40;
        out.rows = 8;
        for i in 0..6 {
            let line = if i == 4 { format!("{}hello\n", crate::render::PROSE_GUTTER) } else { format!("line{i}\n") };
            out.lines.push_back(line);
            out.row_cache.push_back(Default::default());
        }
        let mut state = State { scrollable: true, ..State::default() };

        out.writer.clear();
        assert!(begin_mouse_selection(&mut out, &mut state, 8, 2, 2).unwrap(), "live mouse down starts review");
        let live_sel = state.selection.expect("live selection");
        assert_eq!(live_sel.start, TextAnchor { line_abs: 4, byte: 2 });
        assert_eq!(live_sel.end, live_sel.start);
        assert_eq!(state.scroll, Some(2));
        assert_eq!(state.scroll_anchor, Some(TextAnchor { line_abs: 2, byte: 0 }));
        assert!(!out.hides_gutter(), "live mouse down keeps the painted gutter");
        let live_frame = String::from_utf8(out.writer.clone()).unwrap();
        assert!(live_frame.contains("  hello"), "live mouse down shifted the gutter: {live_frame:?}");

        // Growing the grid until the transcript fits exits review to live.
        out.writer.clear();
        resized(&mut out, &mut state, 40, 12, true).unwrap();
        assert!(!out.held, "grow exits the held review view");
        assert_eq!(state.scroll, None);
        assert_eq!(state.selection, None, "resize-to-live left a stale selection");
        assert_eq!(state.scroll_anchor, None, "resize-to-live left a stale scroll anchor");
        let live_repaint = String::from_utf8(out.writer.clone()).unwrap();
        assert!(live_repaint.contains("  hello"), "live repaint lost the painted gutter: {live_repaint:?}");

        // Shrinking while live does not revive the stale review state.
        out.writer.clear();
        resized(&mut out, &mut state, 40, 8, true).unwrap();
        assert!(!out.held);
        assert_eq!(state.selection, None);
        assert_eq!(state.scroll_anchor, None);

        // PageUp re-enters review in compact history with the gutter hidden again.
        let Action::Scroll(up) = key(&mut state, KeyCode::PageUp) else { panic!("PageUp reviews transcript"); };
        assert!(up < 0);
        out.writer.clear();
        scroll_by_at(&mut out, &mut state, 8, up).unwrap();
        assert_eq!(state.scroll, Some(0));
        assert_eq!(state.selection, None, "compact re-entry should have no stale selection");
        assert_eq!(state.scroll_anchor, Some(TextAnchor { line_abs: 0, byte: 0 }));
        assert!(out.hides_gutter(), "PageUp re-entry restores compact gutter hiding");
        let review = String::from_utf8(out.writer.clone()).unwrap();
        assert!(review.contains("\x1b[5;1Hhello\x1b[0m"), "compact re-entry row: {review:?}");
        assert!(!review.contains("  hello"), "compact re-entry painted the gutter: {review:?}");
        assert_eq!(
            screen_pos_to_anchor(&out, 0, 0, 4).unwrap(),
            TextAnchor { line_abs: 4, byte: 2 },
            "compact hit-testing subtracts the restored gutter"
        );
    }

    #[test]
    fn fs_p1_010_styled_keycap_sgr_matches_clipped_viewport_selection_and_clipboard() {
        let styled = "abc1\x1b[31m\u{fe0f}\u{20e3}z";
        let mut out = Screen::new(Vec::new(), true);
        out.width = 4;
        out.rows = 12;
        out.held = true;
        out.lines.push_back(format!("{styled}\n"));
        out.row_cache.push_back(Default::default());
        assert_eq!(out.row_count(0), 2, "styled keycap wraps like plain grapheme cells");

        // A one-row clipped viewport at row 1 must show the whole keycap cluster and z.
        out.writer.clear();
        draw_scroll(&mut out, 1, FOOTER + 1).unwrap();
        let clipped = String::from_utf8(out.writer.clone()).unwrap();
        assert!(
            clipped.contains("\x1b[1;1H1\x1b[31m\u{fe0f}\u{20e3}z\x1b[0m"),
            "clipped row lost the styled keycap boundary: {clipped:?}"
        );
        assert!(!clipped.contains("abc"), "{clipped:?}");

        let start = screen_pos_to_anchor(&out, 1, 0, 0).unwrap();
        let end = screen_pos_to_anchor(&out, 1, 2, 0).unwrap();
        assert_eq!(start, TextAnchor { line_abs: 0, byte: 3 });
        assert_eq!(end, TextAnchor { line_abs: 0, byte: 10 });
        let sel = Selection { start, end, dragging: false };
        assert_eq!(extract_selection_text(&out, sel), "1\u{fe0f}\u{20e3}");
        out.writer.clear();
        draw_scroll_with_selection(&mut out, 1, FOOTER + 1, Some(sel)).unwrap();
        let highlighted = String::from_utf8(out.writer.clone()).unwrap();
        assert!(
            highlighted.contains("\x1b[1;1H\x1b[7m1\u{fe0f}\u{20e3}\x1b[27mz\x1b[0m"),
            "highlight did not match the clipped styled row: {highlighted:?}"
        );
    }

    #[test]
    fn alternate_selection_unwraps_soft_wraps_and_anchor_survives_streaming() {
        let mut out = Screen::new(Vec::new(), true);
        out.width = 20;
        out.rows = 12;
        out.append("first_long_logical_line_that_wraps_across_rows\n").unwrap();
        out.append("second_line\n").unwrap();
        let anchor = viewport_top_anchor(&out, 1).unwrap();
        assert_eq!(anchor.line_abs, 0);
        let sel = Selection {
            start: TextAnchor { line_abs: 0, byte: 0 },
            end: TextAnchor { line_abs: 1, byte: 6 },
            dragging: false,
        };
        assert_eq!(
            extract_selection_text(&out, sel),
            "first_long_logical_line_that_wraps_across_rows\nsecond"
        );
        // Appending more streaming lines keeps anchor mapped to the exact same visual row.
        out.append("streamed_later\n").unwrap();
        assert_eq!(anchor_to_row(&out, anchor), Some(1));
    }

    #[test]
    fn ctx_gauge_uses_actual_context_tokens_and_real_model_window() {
        let g = crate::ctx_gauge(50_000, crate::model::detect_capabilities(crate::model::Api::Chat, "business-gpt-6.3-astra").context_window).unwrap();
        assert!(g.contains("12%") && g.contains("50.0k/400.0k"), "{g}");
        let g2 = crate::ctx_gauge(64_000, crate::model::detect_capabilities(crate::model::Api::Chat, "deepseek-v4.1").context_window).unwrap();
        assert!(g2.contains("50%") && g2.contains("64.0k/128.0k"), "{g2}");
        assert!(crate::ctx_gauge(0, 200_000).is_none());
    }

    #[test]
    fn fs_p2_g1_c08_cells_preserves_text_and_graphemes_at_width_one() {
        assert_eq!(
            cells("中a", 1),
            ["?", "a"],
            "a wide grapheme at width one must not drop the remaining text"
        );
        assert_eq!(
            cells("👨‍👩‍👧‍👦a", 1),
            ["?", "a"],
            "the placeholder consumes one whole grapheme cluster"
        );
        assert_eq!(
            cells("e\u{301}a", 1),
            ["e\u{301}", "a"],
            "a combining sequence stays intact"
        );
        assert_eq!(
            cells("\t中", 1),
            ["?", "?"],
            "overwide tabs and wide graphemes each get one row"
        );
        assert_eq!(
            wrap("👨‍👩‍👧‍👦a", 1),
            ["?", "a"],
            "wrap consumes whole grapheme clusters too"
        );
        assert_eq!(cells("中a", 2), ["中", "a"], "ordinary wide output is unchanged");
        assert_eq!(cells("abc", 2), ["ab", "c"], "ordinary ASCII output is unchanged");
        assert!(cells("中a", 0).is_empty(), "zero width has no rows");
    }

    #[test]
    fn fs_p2_g1_c08_list_view_narrow_header_does_not_underflow() {
        let mut page = usize::MAX;
        let view = list_view("\tx", &mut page, 0, "hint", String::new(), 1, true);
        assert_eq!(view.page, "x", "usize::MAX clamps to the last page");
        assert_eq!(page, 1);
        let mut empty_page = 7;
        let empty = list_view("", &mut empty_page, 0, "hint", String::new(), 1, true);
        assert_eq!(empty.page, "");
        assert_eq!(empty_page, 0);
    }

    #[test]
    fn fs_p2_g1_c08_list_view_pages_tabs_and_prompts_at_width_one() {
        let mut page = 0;
        let first = list_view("\tx", &mut page, 0, "hint", String::new(), 1, true);
        assert_eq!(first.page, "?");
        assert_eq!(page, 0);
        assert_eq!(first.status, "PgUp/PgDn 1/2");
        page = page.saturating_add(1);
        let second = list_view("\tx", &mut page, 0, "hint", String::new(), 1, true);
        assert_eq!(second.page, "x");
        assert_eq!(page, 1);
        assert_eq!(second.status, "PgUp/PgDn 2/2");
        page = page.saturating_sub(1);
        let back = list_view("\tx", &mut page, 0, "hint", String::new(), 1, true);
        assert_eq!(back.page, "?");
        assert_eq!(page, 0);

        let mut narrow_page = 0;
        let narrow = list_view("xyz", &mut narrow_page, 0, "hint", String::new(), 1, true);
        assert_eq!(narrow.page, "x");
        assert!(narrow.page.width() <= 1, "actual width one must not emit two columns");
        let mut narrow_last = usize::MAX;
        let narrow_end = list_view("xyz", &mut narrow_last, 0, "hint", String::new(), 1, true);
        assert_eq!(narrow_end.page, "z");
        assert_eq!(narrow_last, 2);

        // Actual approval at width one pages through single-column rows;
        // normal widths keep the whole header on one page.
        let (mut approval_state, _decision) = approval();
        let approval_header = approval_head("write_file", "Write src/sample.rs");
        let approval_pages = cells(&approval_header, 1);
        assert!(approval_pages.len() > 1);
        assert!(approval_pages.iter().all(|row| row.width() <= 1));
        let view = approval_view(&mut approval_state, 1).unwrap();
        assert_eq!(view.page, approval_pages[0]);
        assert_eq!(approval_state.approval_page, 0);
        assert!(matches!(key(&mut approval_state, KeyCode::PageDown), Action::None));
        assert_eq!(approval_state.approval_page, 1, "PageDown reaches the next approval page");
        let view = approval_view(&mut approval_state, 1).unwrap();
        assert_eq!(view.page, approval_pages[1]);
        assert_eq!(view.status, format!("PgUp/PgDn 2/{}", approval_pages.len()));
        assert!(matches!(key(&mut approval_state, KeyCode::PageUp), Action::None));
        let view = approval_view(&mut approval_state, 1).unwrap();
        assert_eq!(approval_state.approval_page, 0);
        assert_eq!(view.page, approval_pages[0]);
        approval_state.approval_page = usize::MAX;
        let view = approval_view(&mut approval_state, 1).unwrap();
        assert_eq!(approval_state.approval_page, approval_pages.len() - 1);
        assert_eq!(view.page, approval_pages[approval_pages.len() - 1]);
        assert!(view.page.width() <= 1);
        let normal = approval_view(&mut approval_state, 100).unwrap();
        assert_eq!(approval_state.approval_page, 0);
        assert_eq!(normal.page, approval_header);

        // Actual question at width one pages through single-column rows;
        // normal widths keep the whole header on one page.
        let (mut question_state, _answer) = question(false, &[]);
        question_state.question.as_mut().unwrap().question = "abcd".into();
        let question_header = question_head("abcd");
        let question_pages = cells(&question_header, 1);
        assert!(question_pages.len() > 1);
        assert!(question_pages.iter().all(|row| row.width() <= 1));
        let view = question_view(&mut question_state, 1).unwrap();
        assert_eq!(view.page, question_pages[0]);
        assert_eq!(question_state.question_page, 0);
        assert!(matches!(key(&mut question_state, KeyCode::PageDown), Action::None));
        assert_eq!(question_state.question_page, 1, "PageDown reaches the next question page");
        let view = question_view(&mut question_state, 1).unwrap();
        assert_eq!(view.page, question_pages[1]);
        assert_eq!(view.status, format!("PgUp/PgDn 2/{}", question_pages.len()));
        assert!(matches!(key(&mut question_state, KeyCode::PageUp), Action::None));
        let view = question_view(&mut question_state, 1).unwrap();
        assert_eq!(question_state.question_page, 0);
        assert_eq!(view.page, question_pages[0]);
        question_state.question_page = usize::MAX;
        let view = question_view(&mut question_state, 1).unwrap();
        assert_eq!(question_state.question_page, question_pages.len() - 1);
        assert_eq!(view.page, question_pages[question_pages.len() - 1]);
        let normal = question_view(&mut question_state, 100).unwrap();
        assert_eq!(question_state.question_page, 0);
        assert_eq!(normal.page, question_header);
    }
}

#[cfg(test)]
mod display_torture {
    use super::*;
    const WIDTHS: [usize; 15] = [1,20,40,58,59,60,75,76,80,89,90,119,120,160,240];

    fn render(src: &str, width: usize, color: bool, step: usize) -> String {
        let mut md = Markdown::default();
        let mut out = String::new();
        let mut start = 0;
        for (n, (i, _)) in src.char_indices().enumerate() {
            if i > 0 && n % step == 0 {
                out += &md.push(&src[start..i], color, width);
                start = i;
            }
        }
        out += &md.push(&src[start..], color, width);
        out + &md.finish(width)
    }

    #[test]
    fn pinned_dock_and_live_task_panel_render_cleanly() {
        let mut out = Screen::new(Vec::new(), true);
        out.set_mode(Mode::Inline);
        out.pinned_dock = true;
        out.width = 80;
        out.rows = 24;
        let mut state = State {
            live: true,
            idle: "business-gpt-6.3-astra · high · ~ · auto".into(),
            ..State::default()
        };
        state.task_progress(&Update::TasksUpdated {
            tasks: vec![
                serde_json::json!({"status":"completed","text":"步骤一：调研代码"}),
                serde_json::json!({"status":"in_progress","text":"步骤二：修复 Dock"}),
                serde_json::json!({"status":"pending","text":"步骤三：跑全量回归"}),
            ],
            done: 1,
        });
        let panel = state.task_panel_lines(79, 7, true);
        assert_eq!(panel.len(), 4);
        assert!(strip_ansi_line(&panel[0]).contains("任务清单 · 1/3"));
        assert!(strip_ansi_line(&panel[1]).contains("✓ 步骤一：调研代码"));
        assert!(strip_ansi_line(&panel[2]).contains("▸ 步骤二：修复 Dock"));
        assert!(strip_ansi_line(&panel[3]).contains("○ 步骤三：跑全量回归"));

        // Short terminal (max_rows=3) with 4 steps where step 3 is in_progress MUST keep
        // the active `▸` step visible instead of truncating from the bottom.
        state.task_progress(&Update::TasksUpdated {
            tasks: vec![
                serde_json::json!({"status":"completed","text":"步骤一"}),
                serde_json::json!({"status":"completed","text":"步骤二"}),
                serde_json::json!({"status":"in_progress","text":"步骤三：当前执行"}),
                serde_json::json!({"status":"pending","text":"步骤四"}),
            ],
            done: 2,
        });
        let short_panel = state.task_panel_lines(79, 3, true);
        assert!(short_panel.len() <= 3, "exceeded max_rows=3: {short_panel:?}");
        assert!(
            short_panel.iter().any(|l| strip_ansi_line(l).contains("▸ 步骤三：当前执行")),
            "short terminal truncated active step: {short_panel:?}"
        );

        // AGY-style ephemeral clear: finishing a turn at 2/4 MUST unconditionally clear
        // the floating checklist so stale rows never hang above the prompt.
        let mut peer = SessionPeer::None;
        peer.finish_turn(&mut state, Vec::new());
        assert!(state.task_steps.is_empty() && state.checklist.is_empty() && !state.turn_active);

        // Re-populate for DECSTBM frame assertion below.
        state.task_progress(&Update::TasksUpdated {
            tasks: vec![
                serde_json::json!({"status":"completed","text":"步骤一：调研代码"}),
                serde_json::json!({"status":"in_progress","text":"步骤二：修复 Dock"}),
                serde_json::json!({"status":"pending","text":"步骤三：跑全量回归"}),
            ],
            done: 1,
        });

        draw_input_at(&mut out, &mut state, 80, 24).unwrap();
        let raw = String::from_utf8(out.writer).unwrap();
        assert!(raw.contains("\x1b[?2026h") && raw.contains("\x1b[?2026l"), "missing DEC 2026 sync");
        // 4 task panel rows + 3 footer rows = 7 dock rows -> scroll region 1..17
        assert!(raw.contains("\x1b[1;17r"), "missing primary-screen DECSTBM: {raw:?}");
        // Status bar locked strictly to physical bottom row 24 (1-indexed)
        assert!(raw.contains("\x1b[24;1H"), "status bar not pinned to row 24: {raw:?}");
        assert!(strip_ansi_line(&raw).contains("任务清单 · 1/3"));
        assert_eq!(state.menu_rows, 4);
    }

    #[test]
    fn banner_dock_status_and_model_cursor() {
        let mut state = State::default();
        state.task_progress(&Update::TasksUpdated {
            tasks: vec![serde_json::json!({"status":"in_progress","text":"检查 👩‍💻"})], done: 0,
        });
        let choice = || crate::profiles::ModelChoice { key: "p/中文".into(), profile: "p".into(), model: "中文".into(), ..Default::default() };
        assert_eq!(profile_picker(vec![choice(), choice()], None, None).items.len(), 1);
        for w in WIDTHS {
            for color in [true, false] {
                for sigil in [true, false] {
                    let b = crate::render::banner(w, sigil, false, color, &"/目录🙂".repeat(40), "模型", "plan");
                    for line in b.lines() { assert!(strip_ansi_line(line).width() <= w, "{w} {line}"); }
                }
                for row in [state.input_divider(w, color), State::default().input_divider(w, color), status_line("中文🙂", "就绪", w)] {
                    assert!(strip_ansi_line(&row).width() <= w, "{row}");
                }
                for (label, selected) in [("中文🙂", true), ("abc", false)] {
                    let (row, cells) = format_profile_row(label, "meta", selected, 10, color, Theme::Default, w);
                    let row = strip_ansi_line(&row);
                    assert_eq!(row.width(), cells);
                    assert!(cells <= w);
                    if w >= 20 {
                        assert_eq!(row.starts_with("› "), selected);
                        assert_eq!(row.split_once("meta").unwrap().0.width(), 14);
                    }
                }
            }
        }
    }

    #[test]
    fn stream_copy_and_wrap() {
        let shell = "printf '%s' \\\n  'copied'";
        let alerts = ["NOTE", "TIP", "IMPORTANT", "WARNING", "CAUTION"];
        let mut src = format!("# 标题\n---\n> quoted\n>\n```sh\n{shell}\n```\n- **粗体含 `code`**\nabcdefgh\tZ  \n[链接](https://example.com/m)\n");
        for a in alerts { src += &format!("> [!{a}] 注意\n"); }
        src += "| 名称 | 值 |\n| --- | ---: |\n| `a|b|c` | 123 |\n| 甲🙂 | 4 |\n";
        for w in WIDTHS {
            for color in [false, true] {
                let whole = render(&src, w, color, usize::MAX);
                for step in [1, 3, 11, 29] { assert_eq!(render(&src, w, color, step), whole); }
                let plain = strip_ansi_line(&whole);
                assert!(!plain.contains(['│', '`', '*', '\t', '\x1b']));
                for part in [shell, "abcdefgh  Z", "链接", "a|b|c", "甲🙂"] {
                    assert_eq!(plain.matches(part).count(), 1, "{w} {plain}");
                }
                let joined: String = plain.split_whitespace().collect();
                assert_eq!(joined.matches("粗体含code").count(), 1);
                for a in alerts { assert_eq!(plain.matches(a).count(), 1); }
                assert_eq!(whole.matches("\x1b]8;").count(), if color { 2 } else { 0 });
                for line in whole.lines() {
                    let text = strip_ansi_line(line);
                    assert!(!text.ends_with(' '), "{text:?}");
                    let (rows, starts) = line_rows(line, w);
                    assert_eq!(rows, line_row_count(&text, w));
                    for (i, &start) in starts.iter().enumerate() {
                        let row = strip_ansi_line(&line[start..starts.get(i+1).copied().unwrap_or(line.len())]);
                        assert!(row.width() <= w || (w == 1 && row.graphemes(true).count() == 1), "{w} {row}");
                    }
                }
            }
        }
        #[cfg(unix)]
        assert_eq!(std::process::Command::new("sh").args(["-c",shell]).output().unwrap().stdout, b"copied");
    }

    #[test]
    fn eight_columns_and_numeric_alignment() {
        let table = "|A|B|C|D|E|F|G|USD|\n|---|---|---|---|---|---|---|---:|\n|中文|🙂|c|d|e|f|`a|b|c`|123|\n|a|b|c|d|e|f|g|4|\n";
        for w in WIDTHS {
            let text = render(table, w, false, 1);
            if w <= 20 { assert!(text.contains("G: a|b|c") && text.contains("USD: 123"), "{text}"); }
            if w >= 76 {
                let rows: Vec<_> = text.lines().skip(2).map(|r| r.width()).collect();
                assert_eq!(rows.len(), 2);
                assert_eq!(rows[0], rows[1]);
                assert!(rows[0] < w);
            }
        }
    }

    #[test]
    fn thought_and_partial_tool_identity() {
        let mut out = Screen::new(Vec::new(), true);
        out.expanded = true;
        out.width = 100;
        out.collapse_tools = true;
        let mut reply = Reply::default();
        let mut status = String::new();
        for part in ["**A**", "**B**"] { reply.update(&mut out, Update::Thinking(part.into()), &mut status).unwrap(); }
        reply.finish(&mut out).unwrap();
        for id in ["a", "b"] {
            reply.update(&mut out, Update::ToolStart {call_id: Some(id.into()), name:"shell".into(), title:format!("tool-{id}")}, &mut status).unwrap();
        }
        for id in ["unknown", "b", "a"] {
            reply.update(&mut out, Update::ToolEnd {call_id:Some(id.into()), name:"shell".into(), summary:format!("done-{id}"), status:crate::progress::ToolStatus::Partial, ok:false, elapsed:Default::default(), preview:vec![]}, &mut status).unwrap();
        }
        assert!(reply.active_tools.is_empty());
        reply.finish(&mut out).unwrap();
        let text = || out.lines.iter().cloned().collect::<String>();
        assert!(strip_ansi_line(&text()).contains("Bash(tool-b)"));
        assert!(strip_ansi_line(&text()).contains("A\nB"));
        assert!(text().contains(&crate::render::paint("!", 8, true)));
        toggle_verbose(&mut out).unwrap();
        let text = strip_ansi_line(&out.lines.iter().cloned().collect::<String>());
        assert!(text.find("tool-b").unwrap() < text.find("tool-a").unwrap());
    }

    fn terminal53_voice_call(
        argument: &str,
        color: bool,
        state: &mut State,
        handle: &tokio::runtime::Handle,
    ) -> Result<(String, bool, bool)> {
        let mut out = Screen::new(Vec::new(), color);
        let mut rec = None;
        let mut stt = None;
        let mut live = false;
        let mut tick = 0;
        let mut install = VoiceInstall::default();
        handle_voice_local(
            &mut out,
            state,
            Path::new("."),
            handle,
            None,
            &mut rec,
            &mut stt,
            &mut live,
            &mut tick,
            &mut install,
            false,
            argument,
            color,
        )?;
        let output = String::from_utf8(out.writer.clone()).unwrap_or_default();
        Ok((output, rec.is_some(), install.task.is_some()))
    }

    fn terminal53_wait_install(rt: &tokio::runtime::Runtime, install: &VoiceInstall) {
        for _ in 0..1000 {
            if install.task.as_ref().is_none_or(tokio::task::JoinHandle::is_finished) {
                return;
            }
            rt.block_on(async { tokio::task::yield_now().await });
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        panic!("background voice install task did not finish");
    }

    fn voice_child_dirs(root: &Path) {
        for dir in [
            root.join("config/lyon-rust"),
            root.join("appdata/lyon-rust"),
            root.join("data"),
            root.join("cache"),
            root.join("state"),
            root.join("home"),
            root.join("localappdata"),
            root.join("tmp"),
            root.join("emptybin"),
        ] {
            let _ = std::fs::create_dir_all(dir);
        }
    }

    fn voice_child_command(test_name: &str, marker: &str, root: &Path, empty_path: bool) -> Result<std::process::Command> {
        let mut command = std::process::Command::new(std::env::current_exe()?);
        command
            .arg(test_name)
            .env(marker, root)
            .env("HOME", root.join("home"))
            .env("USERPROFILE", root.join("home"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env("XDG_STATE_HOME", root.join("state"))
            .env("APPDATA", root.join("appdata"))
            .env("LOCALAPPDATA", root.join("localappdata"))
            .env("TMPDIR", root.join("tmp"))
            .env("TEMP", root.join("tmp"))
            .env("TMP", root.join("tmp"))
            .env_remove("LYON_VOICE_URL")
            .env_remove("LYON_VOICE_KEY")
            .env_remove("LYON_VOICE_MODEL")
            .env_remove("LYON_VOICE_LANG")
            .env_remove("LYON_VOICE_BACKEND")
            .env_remove("LYON_VOICE_MIRROR")
            .env_remove("LYON_VOICE_SKIP_GITEE")
            .env_remove("LYON_TEST_VOICE_MISSING_KEY");
        if empty_path {
            command.env("PATH", root.join("emptybin"));
        }
        Ok(command)
    }

    fn voice_isolated_child(test_name: &str, marker: &str) -> Result<bool> {
        if std::env::var_os(marker).is_some() {
            return Ok(false);
        }
        let root = std::env::temp_dir().join(format!("lyon-{test_name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        voice_child_dirs(&root);
        let status = voice_child_command(test_name, marker, &root, true)?.status()?;
        let _ = std::fs::remove_dir_all(&root);
        assert!(status.success(), "{test_name} child exited with {status}");
        Ok(true)
    }

    fn voice_wait(timeout: std::time::Duration, mut ready: impl FnMut() -> bool) -> bool {
        let start = std::time::Instant::now();
        while start.elapsed() < timeout {
            if ready() { return true; }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        ready()
    }

    fn voice_staging(root: &Path) -> Vec<std::path::PathBuf> {
        let mut found = Vec::new();
        for dir in [root.join("runtime"), root.join("models")] {
            if let Ok(entries) = std::fs::read_dir(&dir) {
                for entry in entries.flatten() {
                    if entry.file_name().to_string_lossy().starts_with(".lyon-voice-staging-") {
                        found.push(entry.path());
                    }
                }
            }
        }
        found
    }

    fn voice_archive(root: &Path, files: &[(&str, &[u8])]) -> Result<Vec<u8>> {
        let work = root.join(format!("archive-{}", crate::platform::serial()));
        let src = work.join("src");
        std::fs::create_dir_all(&src)?;
        for (name, bytes) in files {
            let path = src.join(name);
            std::fs::create_dir_all(path.parent().unwrap())?;
            std::fs::write(&path, bytes)?;
        }
        let archive = work.join("fixture.tar.bz2");
        let made = std::process::Command::new("tar")
            .arg("-cjf")
            .arg(&archive)
            .arg("-C")
            .arg(&src)
            .arg(".")
            .output()?;
        assert!(
            made.status.success(),
            "tar -cjf: {}",
            String::from_utf8_lossy(&made.stderr)
        );
        Ok(std::fs::read(&archive)?)
    }

    fn voice_runtime_archive_parts() -> (&'static str, &'static str) {
        if cfg!(windows) {
            (
                "sherpa-onnx-v2.0.4-win-x64-shared-MD-MinSizeRel-no-tts.tar.bz2",
                "sherpa-onnx-v2.0.4-win-x64-shared-MD-MinSizeRel-no-tts",
            )
        } else if cfg!(target_os = "macos") {
            (
                "sherpa-onnx-v2.0.4-osx-universal2-shared-no-tts.tar.bz2",
                "sherpa-onnx-v2.0.4-osx-universal2-shared-no-tts",
            )
        } else if cfg!(target_arch = "aarch64") {
            (
                "sherpa-onnx-v2.0.4-linux-aarch64-shared-no-tts.tar.bz2",
                "sherpa-onnx-v2.0.4-linux-aarch64-shared-no-tts",
            )
        } else {
            (
                "sherpa-onnx-v2.0.4-linux-x64-shared-no-tts.tar.bz2",
                "sherpa-onnx-v2.0.4-linux-x64-shared-no-tts",
            )
        }
    }

    fn voice_mirror_archives(root: &Path) -> Result<Vec<(String, Vec<u8>)>> {
        let (runtime_archive, runtime_dir) = voice_runtime_archive_parts();
        let exe = if cfg!(windows) { "sherpa-onnx-offline.exe" } else { "sherpa-onnx-offline" };
        let mut runtime_files: Vec<(String, Vec<u8>)> = vec![(
            format!("{runtime_dir}/bin/{exe}"),
            b"fixture-runtime-exe".to_vec(),
        )];
        if cfg!(windows) {
            for name in ["onnxruntime.dll", "onnxruntime_providers_shared.dll"] {
                runtime_files.push((format!("{runtime_dir}/bin/{name}"), b"fixture-bin-dll".to_vec()));
                runtime_files.push((format!("{runtime_dir}/lib/{name}"), b"fixture-lib-dll".to_vec()));
            }
            for name in ["sherpa-onnx-c-api.dll", "sherpa-onnx-cxx-api.dll"] {
                runtime_files.push((format!("{runtime_dir}/lib/{name}"), b"fixture-api-dll".to_vec()));
            }
        } else if cfg!(target_os = "macos") {
            runtime_files.push((
                format!("{runtime_dir}/lib/libonnxruntime.1.17.1.dylib"),
                b"fixture-ort".to_vec(),
            ));
            runtime_files.push((
                format!("{runtime_dir}/lib/libsherpa-onnx-c-api.dylib"),
                b"fixture-api".to_vec(),
            ));
        } else {
            runtime_files.push((
                format!("{runtime_dir}/lib/libonnxruntime.so.1.17.1"),
                b"fixture-ort".to_vec(),
            ));
            runtime_files.push((
                format!("{runtime_dir}/lib/libsherpa-onnx-c-api.so"),
                b"fixture-api".to_vec(),
            ));
        }
        let refs: Vec<(&str, &[u8])> = runtime_files
            .iter()
            .map(|(name, bytes)| (name.as_str(), bytes.as_slice()))
            .collect();
        let runtime = voice_archive(root, &refs)?;

        let spec = crate::voice::find_native_spec("sensevoice-small").unwrap();
        let model_dir = spec.extracted_dir;
        let model_files: Vec<(String, Vec<u8>)> = vec![
            (format!("{model_dir}/model.int8.onnx"), b"fixture-model".to_vec()),
            (format!("{model_dir}/tokens.txt"), b"fixture-tokens".to_vec()),
        ];
        let refs: Vec<(&str, &[u8])> = model_files
            .iter()
            .map(|(name, bytes)| (name.as_str(), bytes.as_slice()))
            .collect();
        let model = voice_archive(root, &refs)?;
        Ok(vec![
            (runtime_archive.to_owned(), runtime),
            (spec.archive_name.to_owned(), model),
        ])
    }

    fn voice_loopback_mirror(
        root: &Path,
        hold_mid_transfer: bool,
    ) -> Result<(String, std::sync::Arc<std::sync::atomic::AtomicBool>, std::thread::JoinHandle<()>)> {
        use std::io::{Read, Write};
        let archives = std::sync::Arc::new(voice_mirror_archives(root)?);
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let address = listener.local_addr()?;
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_thread = stop.clone();
        let handle = std::thread::spawn(move || {
            while !stop_thread.load(std::sync::atomic::Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                        let mut buffer = [0u8; 4096];
                        let read = stream.read(&mut buffer).unwrap_or(0);
                        let request = String::from_utf8_lossy(&buffer[..read]);
                        let path = request
                            .lines()
                            .next()
                            .unwrap_or("")
                            .split_whitespace()
                            .nth(1)
                            .unwrap_or("/")
                            .trim_start_matches('/');
                        if let Some((_, body)) = archives.iter().find(|(name, _)| name == path) {
                            let head = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = stream.write_all(head.as_bytes());
                            let _ = stream.flush();
                            if hold_mid_transfer && body.len() > 1 {
                                let _ = stream.write_all(&body[..1]);
                                let _ = stream.flush();
                                let started = std::time::Instant::now();
                                while !stop_thread.load(std::sync::atomic::Ordering::SeqCst)
                                    && started.elapsed() < std::time::Duration::from_secs(15)
                                {
                                    std::thread::sleep(std::time::Duration::from_millis(10));
                                }
                            } else {
                                let _ = stream.write_all(body);
                            }
                        } else {
                            let _ = stream.write_all(
                                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            );
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Ok((format!("http://{address}"), stop, handle))
    }

    fn voice_loopback_mirror_logged(
        root: &Path,
        log_path: &Path,
    ) -> Result<(String, std::sync::Arc<std::sync::atomic::AtomicBool>, std::thread::JoinHandle<()>)> {
        use std::io::{Read, Write};
        let archives = std::sync::Arc::new(voice_mirror_archives(root)?);
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let address = listener.local_addr()?;
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_thread = stop.clone();
        let log_file = log_path.to_path_buf();
        let handle = std::thread::spawn(move || {
            while !stop_thread.load(std::sync::atomic::Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                        let mut buffer = [0u8; 4096];
                        let read = stream.read(&mut buffer).unwrap_or(0);
                        let request = String::from_utf8_lossy(&buffer[..read]);
                        let line = request.lines().next().unwrap_or("").to_owned();
                        if let Ok(mut log) = std::fs::OpenOptions::new()
                            .create(true)
                            .append(true)
                            .open(&log_file)
                        {
                            let _ = writeln!(log, "{line}");
                        }
                        let path = line
                            .split_whitespace()
                            .nth(1)
                            .unwrap_or("/")
                            .trim_start_matches('/');
                        if let Some((_, body)) = archives.iter().find(|(name, _)| name == path) {
                            let head = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = stream.write_all(head.as_bytes());
                            let _ = stream.flush();
                            let _ = stream.write_all(body);
                        } else {
                            let _ = stream.write_all(
                                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            );
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Ok((format!("http://{address}"), stop, handle))
    }

    fn terminal53_install_voice_fixture(model_id: &str) -> Result<()> {
        // Mirror the released archive layout (acceptance/win-runtime59.txt):
        // a top-level directory holding bin/sherpa-onnx-offline(.exe) plus the
        // shared runtime dependencies in bin/ and lib/.
        let voice_dir = crate::voice::voice_data_dir();
        let runtime_root = if cfg!(windows) {
            voice_dir.join("runtime/sherpa-onnx-v2.0.4-win-x64-shared-MD-MinSizeRel-no-tts")
        } else {
            voice_dir.join("runtime/sherpa-onnx-fixture")
        };
        let runtime_bin = runtime_root.join("bin");
        let runtime_lib = runtime_root.join("lib");
        std::fs::create_dir_all(&runtime_bin)?;
        std::fs::create_dir_all(&runtime_lib)?;
        let exe = if cfg!(windows) { "sherpa-onnx-offline.exe" } else { "sherpa-onnx-offline" };
        std::fs::write(runtime_bin.join(exe), b"fixture-runtime-exe")?;
        if cfg!(windows) {
            std::fs::write(runtime_bin.join("onnxruntime.dll"), b"fixture-runtime-lib")?;
            std::fs::write(runtime_lib.join("onnxruntime.dll"), b"fixture-runtime-lib")?;
            std::fs::write(runtime_lib.join("sherpa-onnx-c-api.dll"), b"fixture-runtime-lib")?;
            std::fs::write(runtime_lib.join("sherpa-onnx-cxx-api.dll"), b"fixture-runtime-lib")?;
        } else if cfg!(target_os = "macos") {
            std::fs::write(runtime_lib.join("libonnxruntime.dylib"), b"fixture-runtime-lib")?;
            std::fs::write(runtime_lib.join("libsherpa-onnx-c-api.dylib"), b"fixture-runtime-lib")?;
        } else {
            std::fs::write(runtime_lib.join("libonnxruntime.so"), b"fixture-runtime-lib")?;
            std::fs::write(runtime_lib.join("libsherpa-onnx-c-api.so"), b"fixture-runtime-lib")?;
        }
        let spec = crate::voice::find_native_spec(model_id).expect("known native model");
        let dir = voice_dir.join("models").join(spec.id);
        std::fs::create_dir_all(&dir)?;
        if spec.kind == "sensevoice" {
            std::fs::write(dir.join("model.int8.onnx"), b"fixture-model")?;
            std::fs::write(dir.join("tokens.txt"), b"fixture-tokens")?;
        } else {
            std::fs::write(dir.join("encoder.onnx"), b"fixture-encoder")?;
            std::fs::write(dir.join("decoder.onnx"), b"fixture-decoder")?;
            std::fs::write(dir.join("tokens.txt"), b"fixture-tokens")?;
        }
        assert!(
            voice_native_ready(model_id),
            "fixture for {model_id} must be genuinely ready with runtime and dependency files"
        );
        Ok(())
    }

    fn write_voice_profile(name: &str, base_url: &str, model: &str) -> Result<()> {
        let path = crate::profiles::config_path()?;
        std::fs::create_dir_all(path.parent().unwrap())?;
        let body = serde_json::json!({
            "default": name,
            "profiles": { name: {"base_url": base_url, "model": model} }
        });
        std::fs::write(&path, serde_json::to_vec_pretty(&body)?)?;
        assert!(
            crate::profiles::resolve_spec(name, None).is_ok(),
            "saved external profile fixture must resolve"
        );
        Ok(())
    }

    // Run the real picker, async install completion and atomic save in a private home.
    fn tri51_fixture(test: impl FnOnce(&tokio::runtime::Runtime, &Path) -> Result<()>) -> Result<()> {
        let thread = std::thread::current();
        let name = thread.name().expect("named test");
        let marker = "LYON_TEST_TRI51";
        if std::env::var_os(marker).is_none() {
            let root = std::env::temp_dir().join(format!("lyon-{}-{}", name.rsplit("::").next().unwrap(), std::process::id()));
            std::fs::create_dir(&root)?;
            voice_child_dirs(&root);
            let mut cmd = voice_child_command(name, marker, &root, true)?;
            if name.ends_with("runtime_key_not_persisted") {
                cmd.env("LYON_VOICE_KEY", "runtime-fixture").env("LYON_VOICE_URL", "https://runtime.invalid");
            }
            let result = cmd.args(["--exact", "--color=never"]).output();
            std::fs::remove_dir_all(&root)?;
            let result = result?;
            let output = String::from_utf8_lossy(&result.stdout);
            assert!(result.status.success() && output.contains("test result: ok. 1 passed;"), "{output}{}", String::from_utf8_lossy(&result.stderr));
            return Ok(());
        }
        let config = crate::voice::config_path().unwrap();
        std::fs::create_dir_all(config.parent().unwrap())?;
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
        test(&rt, &config)
    }

    fn tri51_previous() -> crate::voice::VoiceConfig {
        crate::voice::VoiceConfig { source: "local".into(), native_model: "sensevoice-small".into(), autosend: true, ..Default::default() }
    }

    fn tri51_complete(rt: &tokio::runtime::Runtime, ok: bool) -> Result<String> {
        let dir = crate::voice::voice_data_dir();
        let mut install = VoiceInstall::default();
        let result = if ok { Ok((dir.clone(), dir.clone(), dir)) } else { Err("fixture-download-error".into()) };
        install.start_test(rt.handle(), "whisper-base", result);
        terminal53_wait_install(rt, &install);
        let mut out = Screen::new(Vec::new(), true);
        assert!(poll_voice_install(&mut out, &mut install, rt.handle())?);
        let path = crate::voice::config_path().unwrap();
        let before = std::fs::metadata(&path).ok().map(|m| m.modified().unwrap());
        assert!(!poll_voice_install(&mut out, &mut install, rt.handle())?);
        assert_eq!(before, std::fs::metadata(&path).ok().map(|m| m.modified().unwrap()));
        Ok(String::from_utf8(out.writer)?)
    }

    fn tri51_command(rt: &tokio::runtime::Runtime, cmd: &str) -> Result<String> {
        let mut install = VoiceInstall::default();
        let text = terminal53_voice_install_call(cmd, &mut State::default(), rt.handle(), &mut install)?;
        assert!(install.pending().is_none(), "unexpected download: {text}");
        Ok(text)
    }

    #[test]
    fn tri51_first_time_failed_install_says_no_model_selected() -> Result<()> {
        tri51_fixture(|rt, path| {
            let text = tri51_complete(rt, false)?;
            assert!(text.contains("尚未配置语音模型") && !text.contains("已保留") && !path.exists(), "{text}");
            Ok(())
        })
    }

    #[test]
    fn tri51_configured_user_failure_keeps_naming_active_model() -> Result<()> {
        tri51_fixture(|rt, _| {
            terminal53_install_voice_fixture("sensevoice-small")?;
            tri51_previous().save()?;
            let text = tri51_complete(rt, false)?;
            assert!(text.contains("已保留原有语音配置：本地(sensevoice-small)") && text.contains("fixture-download-error"), "{text}");
            Ok(())
        })
    }

    #[test]
    fn tri51_use_local_failed_install_keeps_previous_model() -> Result<()> {
        tri51_fixture(|rt, path| {
            tri51_previous().save()?;
            let before = std::fs::read(path)?;
            assert!(tri51_complete(rt, false)?.contains("下载失败"));
            assert_eq!(std::fs::read(path)?, before);
            Ok(())
        })
    }

    #[cfg(unix)]
    fn tri51_block_save(installed_now: bool) -> Result<()> {
        tri51_fixture(|rt, path| {
            tri51_previous().save()?;
            let before = std::fs::read(path)?;
            let link = path.with_extension("hardlink");
            std::fs::hard_link(path, &link)?;
            terminal53_install_voice_fixture("whisper-base")?;
            let text = if installed_now { tri51_complete(rt, true)? } else { tri51_command(rt, "use-local whisper-base")? };
            assert!(text.contains("保存") && text.contains("sensevoice-small") && !text.contains('✓'), "{text}");
            assert_eq!(std::fs::read(path)?, before);
            assert_eq!(std::fs::read(link)?, before);
            assert_eq!(crate::voice::VoiceConfig::load(), tri51_previous());
            Ok(())
        })
    }

    #[cfg(unix)]
    #[test]
    fn tri51_use_local_ready_model_save_failure_restores_previous_model() -> Result<()> { tri51_block_save(false) }

    #[cfg(unix)]
    #[test]
    fn tri51_use_local_installed_then_save_failure_restores_previous_model() -> Result<()> { tri51_block_save(true) }

    #[test]
    fn tri51_use_local_successful_install_saves_once() -> Result<()> {
        tri51_fixture(|rt, _| {
            tri51_previous().save()?;
            terminal53_install_voice_fixture("whisper-base")?;
            let text = tri51_complete(rt, true)?;
            assert_eq!(text.matches('✓').count(), 1);
            let saved = crate::voice::VoiceConfig::load();
            assert!(saved.autosend && saved.native_model == "whisper-base");
            Ok(())
        })
    }

    #[test]
    fn tri51_use_local_installed_model_switches_without_download() -> Result<()> {
        tri51_fixture(|rt, _| {
            terminal53_install_voice_fixture("whisper-base")?;
            crate::voice::VoiceConfig { source: "external".into(), external_profile: "old".into(),
                backend: "external".into(), local_engine: "http".into(), ..tri51_previous() }.save()?;
            assert!(tri51_command(rt, "use-local whisper-base")?.contains("已切换"));
            assert_eq!(crate::voice::VoiceConfig::load(), local_voice_selection(&tri51_previous(), "whisper-base"));
            Ok(())
        })
    }

    #[test]
    fn tri51_use_local_rejects_unknown_model_without_changes() -> Result<()> {
        tri51_fixture(|rt, path| {
            tri51_previous().save()?;
            let before = std::fs::read(path)?;
            assert!(tri51_command(rt, "use-local nonexistent")?.contains("未知本地"));
            assert_eq!(std::fs::read(path)?, before);
            Ok(())
        })
    }

    #[test]
    fn tri51_voice_model_and_use_entries_produce_same_config() -> Result<()> {
        tri51_fixture(|rt, path| {
            terminal53_install_voice_fixture("whisper-base")?;
            write_voice_profile("work", "http://127.0.0.1:9/v1", "test-transcribe")?;
            for (target, command) in [("work", "use-external"), ("whisper-base", "use-local")] {
                tri51_previous().save()?;
                assert!(tri51_command(rt, &format!("model {target}"))?.contains('✓'));
                let via_model = std::fs::read(path)?;
                tri51_previous().save()?;
                assert!(tri51_command(rt, &format!("{command} {target}"))?.contains('✓'));
                assert_eq!(std::fs::read(path)?, via_model);
            }
            Ok(())
        })
    }

    #[test]
    fn tri51_voice_model_external_target_unresolvable_is_not_found() -> Result<()> {
        tri51_fixture(|rt, path| {
            tri51_previous().save()?;
            let before = std::fs::read(path)?;
            assert!(tri51_command(rt, "model missing-profile")?.contains("未找到"));
            assert!(tri51_command(rt, "use-external missing-profile")?.contains("无法"));
            assert_eq!(std::fs::read(path)?, before);
            Ok(())
        })
    }

    #[test]
    fn tri51_runtime_key_not_persisted() -> Result<()> {
        tri51_fixture(|_, path| {
            let mut cfg = crate::voice::VoiceConfig::load();
            assert!(!cfg.api_key.is_empty() && !cfg.base_url.is_empty());
            cfg.autosend = true;
            cfg.save()?;
            let data = std::fs::read_to_string(path)?;
            assert!(!data.contains("runtime-fixture") && !data.contains("runtime.invalid"));
            Ok(())
        })
    }

    #[test]
    fn terminal53_voice_config_ready_states() {
        use crate::voice::VoiceConfig;
        let ready = |id: &str| id == "sensevoice-small";
        assert!(!voice_config_ready_with(&VoiceConfig::default(), ready), "first-time needs a choice");
        let local = VoiceConfig { source: "local".into(), native_model: "sensevoice-small".into(), ..Default::default() };
        assert!(voice_config_ready_with(&local, ready));
        assert!(!voice_config_ready_with(&local, |_| false), "local without runtime/model is not ready");
        let failed = VoiceConfig { source: "local".into(), native_model: "whisper-base".into(), ..Default::default() };
        assert!(!voice_config_ready_with(&failed, ready), "a previous failed local choice is not ready");
        let external = VoiceConfig {
            source: "external".into(),
            external_profile: "work".into(),
            model: "gpt-4o-transcribe".into(),
            ..Default::default()
        };
        assert!(
            voice_config_ready_resolving(&external, |_| false, |cfg| cfg.external_profile == "work"),
            "external does not need a local install once its saved route resolves"
        );
        assert!(
            !voice_config_ready_resolving(&external, |_| false, |_| false),
            "a stale external profile that no longer resolves is not ready"
        );
        let broken = VoiceConfig { source: "external".into(), ..Default::default() };
        assert!(!voice_config_ready_with(&broken, ready), "external without a profile or address is not ready");
        let env = VoiceConfig { base_url: "http://127.0.0.1:1".into(), ..Default::default() };
        assert!(
            voice_config_ready_resolving(&env, |_| false, |cfg| !cfg.base_url.trim().is_empty()),
            "an env URL is ready without a profile"
        );
        let fr_sense = VoiceConfig {
            source: "local".into(),
            native_model: "sensevoice-small".into(),
            language: "fr".into(),
            ..Default::default()
        };
        let effective = crate::voice::preferred_native_model_id(&fr_sense);
        assert_ne!(effective, "sensevoice-small", "fr falls back to Whisper");
        assert!(
            voice_config_ready_resolving(&fr_sense, |id| id == effective, |_| false),
            "local readiness uses the effective preferred model for fr + SenseVoice"
        );
        assert!(
            !voice_config_ready_resolving(&fr_sense, |id| id == "sensevoice-small", |_| false),
            "an installed SenseVoice alone cannot make fr ready"
        );
    }

    #[test]
    fn terminal53_voice_config_picker_lists_builtins_and_connect_option() {
        use crate::voice::VoiceConfig;
        let cfg = VoiceConfig { source: "local".into(), native_model: "whisper-base".into(), ..Default::default() };
        let picker = voice_config_picker(&cfg, Some("whisper-turbo"));
        assert_eq!(picker.kind, Pick::Setting("/voice", "语音模型配置"));
        for id in ["sensevoice-small", "whisper-base", "whisper-turbo"] {
            let item = picker
                .items
                .iter()
                .find(|choice| choice.key == format!("use-local {id}"))
                .unwrap_or_else(|| panic!("{id} is selectable"));
            assert!(!item.label.is_empty());
        }
        assert!(
            picker.items.iter().find(|c| c.key == "use-local whisper-base").unwrap().note.contains("[当前]"),
            "the existing local selection is marked"
        );
        assert!(
            picker.items.iter().find(|c| c.key == "use-local whisper-turbo").unwrap().note.contains("后台下载中"),
            "the pending download is marked"
        );
        assert!(picker.items.iter().any(|c| c.key == "use-external __connect__"));
        let mut out = Screen::new(Vec::new(), false);
        let mut state = State::default();
        show_voice_config(&mut out, &mut state, &cfg, Some("whisper-turbo"), false).unwrap();
        let text = String::from_utf8(out.writer.clone()).unwrap();
        for needle in [
            "/voice use-local sensevoice-small",
            "/voice use-local whisper-base",
            "/voice use-local whisper-turbo",
            "外部语音模型（来自 /connect）",
            "后台正在下载",
            "当前 本地(whisper-base",
        ] {
            assert!(text.contains(needle), "{needle}: {text}");
        }
    }

    #[test]
    fn terminal53_voice_bare_command_only_opens_config() -> Result<()> {
        if voice_isolated_child("terminal53_voice_bare_command_only_opens_config", "LYON_TEST_TERMINAL53_CFG")? {
            return Ok(());
        }
        use crate::voice::VoiceConfig;
        let config = crate::voice::config_path().expect("isolated config path");
        std::fs::create_dir_all(config.parent().unwrap())?;
        terminal53_install_voice_fixture("sensevoice-small")?;
        write_voice_profile("work", "http://127.0.0.1:9/v1", "gpt-4o-transcribe")?;
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
        let handle = rt.handle().clone();
        let ready_local = VoiceConfig { source: "local".into(), native_model: "sensevoice-small".into(), ..Default::default() };
        assert!(voice_config_ready(&ready_local), "the nonempty fixture with runtime dependencies makes local ready");
        let external = VoiceConfig {
            source: "external".into(),
            external_profile: "work".into(),
            model: "gpt-4o-transcribe".into(),
            ..Default::default()
        };
        assert!(voice_config_ready(&external), "a saved external profile that resolves is ready");
        let failed_local = VoiceConfig { source: "local".into(), native_model: "whisper-base".into(), ..Default::default() };
        assert!(!voice_config_ready(&failed_local), "a missing local model is not ready");
        let cases: [(&str, Option<VoiceConfig>); 4] = [
            ("first", None),
            ("local", Some(ready_local)),
            ("external", Some(external)),
            ("failed", Some(failed_local)),
        ];
        for (name, cfg) in cases {
            match &cfg {
                Some(cfg) => cfg.save()?,
                None => {
                    let _ = std::fs::remove_file(&config);
                }
            }
            let before = std::fs::read(&config).ok();
            let mut state = State { live: true, ..Default::default() };
            let (_, recording, downloading) = terminal53_voice_call("", true, &mut state, &handle)?;
            assert!(!recording && !downloading, "{name}: bare /voice neither records nor downloads");
            let picker = state.picker.as_ref().expect("bare /voice opens the config picker");
            assert_eq!(picker.kind, Pick::Setting("/voice", "语音模型配置"), "{name}");
            assert!(picker.items.iter().any(|c| c.key == "use-local sensevoice-small"), "{name}");
            assert!(picker.items.iter().any(|c| c.key == "use-external __connect__"), "{name}");
            assert_eq!(std::fs::read(&config).ok(), before, "{name}: config untouched");

            let mut plain = State { live: true, ..Default::default() };
            let (text, recording, downloading) = terminal53_voice_call("", false, &mut plain, &handle)?;
            assert!(!recording && !downloading && plain.picker.is_none(), "{name}");
            assert!(text.contains("/voice use-local sensevoice-small"), "{name}: {text}");
            assert!(text.contains("外部语音模型（来自 /connect）"), "{name}: {text}");
            assert_eq!(std::fs::read(&config).ok(), before, "{name}: plain mode config untouched");

            let mut snapshot = State { snapshot: true, ..Default::default() };
            let (text, recording, downloading) = terminal53_voice_call("", true, &mut snapshot, &handle)?;
            assert!(!recording && !downloading && snapshot.picker.is_none(), "{name}: snapshot");
            assert!(text.contains("只读"), "{name}: {text}");
            assert_eq!(std::fs::read(&config).ok(), before, "{name}: snapshot config untouched");

            if matches!(name, "first" | "failed") {
                let mut state = State { live: true, ..Default::default() };
                let (_, recording, downloading) = terminal53_voice_call("record", true, &mut state, &handle)?;
                assert!(!recording && !downloading, "{name}: record does not start or download when unready");
                assert!(state.picker.is_some(), "{name}: record prompts configuration when unready");
                assert_eq!(std::fs::read(&config).ok(), before, "{name}: record leaves config untouched");
            }
        }
        let mut help = State::default();
        let (text, recording, downloading) = terminal53_voice_call("help", false, &mut help, &handle)?;
        assert!(!recording && !downloading);
        assert!(text.contains("Alt+V / F8") && text.contains("/voice live"), "{text}");
        let mut model = State { live: true, ..Default::default() };
        let (_, recording, downloading) = terminal53_voice_call("model", true, &mut model, &handle)?;
        assert!(!recording && !downloading, "/voice model only opens a picker");
        assert!(model.picker.is_some());

        // A saved external profile that no longer resolves must be rejected before capture.
        let _ = std::fs::remove_file(crate::profiles::config_path()?);
        let stale_external = VoiceConfig {
            source: "external".into(),
            external_profile: "work".into(),
            model: "gpt-4o-transcribe".into(),
            ..Default::default()
        };
        assert!(!voice_config_ready(&stale_external), "deleted profile is not a ready external route");
        stale_external.save()?;
        let before = std::fs::read(&config)?;
        let mut stale = State { live: true, ..Default::default() };
        let (text, recording, downloading) = terminal53_voice_call("record", true, &mut stale, &handle)?;
        assert!(!recording && !downloading && stale.picker.is_some(), "stale external route opens configuration before capture: {text}");
        assert!(!text.contains("开始语音录音"), "{text}");
        assert_eq!(std::fs::read(&config)?, before, "stale external route leaves config untouched");

        // Alt+V and F8 route to the record path; a genuinely ready local fixture passes readiness.
        let f8 = KeyEvent::new(KeyCode::F(8), KeyModifiers::NONE);
        let alt_v = KeyEvent::new(KeyCode::Char('v'), KeyModifiers::ALT);
        let plain_v = KeyEvent::new(KeyCode::Char('v'), KeyModifiers::NONE);
        assert!(voice_record_shortcut(&f8) && voice_record_shortcut(&alt_v));
        assert!(!voice_record_shortcut(&plain_v));
        let ready_local = VoiceConfig { source: "local".into(), native_model: "sensevoice-small".into(), ..Default::default() };
        assert!(voice_config_ready(&ready_local), "the ready fixture must pass the capture readiness check");
        ready_local.save()?;
        let mut ready = State { live: true, ..Default::default() };
        let (text, recording, downloading) = terminal53_voice_call("record", true, &mut ready, &handle)?;
        assert!(!downloading && ready.picker.is_none(), "ready config routes the shortcut to capture instead of configuration: {text}");
        assert!(!text.contains("尚未配置语音模型") && !text.contains("语音配置："), "{text}");
        let _ = recording;
        rt.shutdown_background();
        Ok(())
    }

    #[test]
    fn terminal53_voice_bare_command_during_transcription_opens_picker_and_keeps_job() -> Result<()> {
        if voice_isolated_child(
            "terminal53_voice_bare_command_during_transcription_opens_picker_and_keeps_job",
            "LYON_TEST_TERMINAL53_PENDING25",
        )? {
            return Ok(());
        }
        use crate::voice::VoiceConfig;
        let config = crate::voice::config_path().expect("isolated config path");
        std::fs::create_dir_all(config.parent().unwrap())?;
        write_voice_profile("work", "http://127.0.0.1:9/v1", "gpt-4o-transcribe")?;
        let old = VoiceConfig {
            source: "local".into(),
            native_model: "whisper-base".into(),
            ..Default::default()
        };
        old.save()?;
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
        let handle = rt.handle().clone();
        let gate = std::sync::Arc::new(tokio::sync::Notify::new());
        let waiting = gate.clone();
        let mut stt: Option<tokio::task::JoinHandle<Result<crate::voice::TranscriptionResult>>> = Some(handle.spawn(async move {
            waiting.notified().await;
            Ok(crate::voice::TranscriptionResult {
                text: "late".into(),
                raw_text: "late".into(),
                detected_language: "en".into(),
                backend_used: "test".into(),
                audio_ms: 0,
                stt_ms: 0,
                polished: false,
            })
        }));
        assert!(!stt.as_ref().unwrap().is_finished(), "transcription is active");
        let mut rec = None;
        let mut live = false;
        let mut tick = 0;
        let mut install = VoiceInstall::default();
        let mut state = State { live: true, ..Default::default() };
        let mut out = Screen::new(Vec::new(), true);
        handle_voice_local(
            &mut out,
            &mut state,
            Path::new("."),
            &handle,
            None,
            &mut rec,
            &mut stt,
            &mut live,
            &mut tick,
            &mut install,
            false,
            "",
            true,
        )?;
        let picker = state
            .picker
            .as_ref()
            .expect("bare /voice opens the picker during active transcription");
        assert_eq!(picker.kind, Pick::Setting("/voice", "语音模型配置"));
        assert!(
            stt.is_some() && !stt.as_ref().unwrap().is_finished(),
            "opening the picker must not interrupt the active transcription"
        );

        // Snapshot restriction stays first: no picker and no interruption.
        let mut snapshot = State { snapshot: true, ..Default::default() };
        let mut out = Screen::new(Vec::new(), true);
        handle_voice_local(
            &mut out,
            &mut snapshot,
            Path::new("."),
            &handle,
            None,
            &mut rec,
            &mut stt,
            &mut live,
            &mut tick,
            &mut install,
            false,
            "",
            true,
        )?;
        assert!(snapshot.picker.is_none(), "snapshot view stays read-only");
        assert!(String::from_utf8_lossy(&out.writer).contains("只读"));
        assert!(
            stt.is_some() && !stt.as_ref().unwrap().is_finished(),
            "snapshot command must not interrupt the active transcription"
        );

        // Selecting a new choice from the open picker still works while transcription is running.
        let (command, text) = terminal53_dispatch_voice_picker(
            &mut state,
            "use-external work",
            &handle,
            None,
            Path::new("."),
        )?;
        assert_eq!(command, "/voice use-external work");
        assert!(text.contains("已选用 /connect 外部语音模型"), "{text}");
        let saved = VoiceConfig::load();
        assert_eq!(saved.source, "external");
        assert_eq!(saved.external_profile, "work");
        assert_eq!(saved.model, "gpt-4o-transcribe");
        assert!(
            stt.is_some() && !stt.as_ref().unwrap().is_finished(),
            "choosing a new voice config must not interrupt the active transcription"
        );
        assert_eq!(state.draft, "", "picker selection with no draft leaves it empty");
        assert_eq!(state.history.last().map(String::as_str), Some("/voice use-external work"));
        if let Some(task) = stt.take() {
            task.abort();
        }
        drop(gate);
        rt.shutdown_background();
        Ok(())
    }

    #[test]
    fn terminal53_voice_install_rolls_back_and_ignores_stale_completion() -> Result<()> {
        if voice_isolated_child(
            "terminal53_voice_install_rolls_back_and_ignores_stale_completion",
            "LYON_TEST_TERMINAL53_INSTALL",
        )? {
            return Ok(());
        }
        use crate::voice::VoiceConfig;
        let config = crate::voice::config_path().expect("isolated config path");
        std::fs::create_dir_all(config.parent().unwrap())?;
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
        let handle = rt.handle().clone();
        let fake = std::path::PathBuf::from("/tmp/lyon-terminal53-fake-model");

        // Failure preserves the previous usable configuration.
        let old = VoiceConfig {
            source: "external".into(),
            external_profile: "work".into(),
            model: "gpt-4o-transcribe".into(),
            language: "ja".into(),
            autosend: true,
            ..Default::default()
        };
        old.save()?;
        let before = std::fs::read(&config)?;
        let mut out = Screen::new(Vec::new(), true);
        let mut install = VoiceInstall::default();
        install.start_test(&handle, "sensevoice-small", Err("模拟全部源失败".into()));
        terminal53_wait_install(&rt, &install);
        assert!(poll_voice_install(&mut out, &mut install, &handle)?);
        assert_eq!(std::fs::read(&config)?, before, "failure keeps the old config file");
        let text = String::from_utf8(out.writer.clone()).unwrap();
        assert!(text.contains("下载失败") && text.contains("已保留原有语音配置") && text.contains("输入 /voice"), "{text}");

        // Failure with no old config returns to selection without persisting a failed choice.
        let _ = std::fs::remove_file(&config);
        let mut out = Screen::new(Vec::new(), true);
        let mut install = VoiceInstall::default();
        install.start_test(&handle, "whisper-base", Err("模拟失败".into()));
        terminal53_wait_install(&rt, &install);
        assert!(poll_voice_install(&mut out, &mut install, &handle)?);
        assert!(VoiceConfig::load().needs_initial_setup(), "no failed selection is saved");
        let mut state = State { live: true, ..Default::default() };
        let (_, recording, downloading) = terminal53_voice_call("", true, &mut state, &handle)?;
        assert!(state.picker.is_some() && !recording && !downloading, "returns to selection");

        // Success commits only after install, preserving settings edited while waiting.
        let old = VoiceConfig {
            source: "local".into(),
            native_model: "whisper-base".into(),
            language: "zh".into(),
            ..Default::default()
        };
        old.save()?;
        let mut out = Screen::new(Vec::new(), true);
        let mut install = VoiceInstall::default();
        install.start_test(&handle, "sensevoice-small", Ok((fake.clone(), fake.clone(), fake.clone())));
        let mut edited = VoiceConfig::load();
        edited.language = "en".into();
        edited.autosend = true;
        edited.save()?;
        terminal53_wait_install(&rt, &install);
        assert!(poll_voice_install(&mut out, &mut install, &handle)?);
        let saved = VoiceConfig::load();
        assert_eq!(
            (saved.source.as_str(), saved.native_model.as_str(), saved.language.as_str(), saved.autosend),
            ("local", "sensevoice-small", "en", true),
            "the selection commits after install without clobbering other edits"
        );
        assert!(String::from_utf8(out.writer.clone()).unwrap().contains("已就绪"));

        // A stale completion cannot overwrite a newer selection.
        let mut out = Screen::new(Vec::new(), true);
        let mut install = VoiceInstall::default();
        install.start_test(&handle, "sensevoice-small", Ok((fake.clone(), fake.clone(), fake.clone())));
        terminal53_wait_install(&rt, &install);
        install.start_test(&handle, "whisper-turbo", Ok((fake.clone(), fake.clone(), fake.clone())));
        terminal53_wait_install(&rt, &install);
        assert!(poll_voice_install(&mut out, &mut install, &handle)?);
        assert_eq!(VoiceConfig::load().native_model, "whisper-turbo", "old task never overwrites the new model");

        // Cancelling for an external switch discards even a finished old task.
        let mut install = VoiceInstall::default();
        install.start_test(&handle, "sensevoice-small", Ok((fake.clone(), fake.clone(), fake.clone())));
        terminal53_wait_install(&rt, &install);
        install.cancel();
        let before = std::fs::read(&config)?;
        let mut out = Screen::new(Vec::new(), true);
        assert!(!poll_voice_install(&mut out, &mut install, &handle)?);
        assert_eq!(std::fs::read(&config)?, before, "cancelled task does not save");
        rt.shutdown_background();
        Ok(())
    }

    #[test]
    fn terminal53_voice_local_selection_matches_preferred_model() -> Result<()> {
        if voice_isolated_child(
            "terminal53_voice_local_selection_matches_preferred_model",
            "LYON_TEST_VOICE_PREFERRED25",
        )? {
            return Ok(());
        }
        use crate::voice::VoiceConfig;
        let config = crate::voice::config_path().expect("isolated config path");
        std::fs::create_dir_all(config.parent().unwrap())?;
        terminal53_install_voice_fixture("sensevoice-small")?;
        terminal53_install_voice_fixture("whisper-base")?;
        assert!(voice_native_ready("sensevoice-small") && voice_native_ready("whisper-base"));
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
        let handle = rt.handle().clone();
        let cfg = VoiceConfig {
            source: "local".into(),
            native_model: "sensevoice-small".into(),
            language: "fr".into(),
            ..Default::default()
        };
        cfg.save()?;
        let effective = crate::voice::preferred_native_model_id(&cfg).to_owned();
        assert_eq!(effective, "whisper-base", "fr falls back from SenseVoice to Whisper-Base");
        assert!(voice_config_ready(&cfg), "the effective preferred model fixture is ready");

        // Selecting SenseVoice under fr commits and reports the effective preferred model.
        let mut state = State { live: true, ..Default::default() };
        let (text, recording, downloading) = terminal53_voice_call("use-local sensevoice-small", true, &mut state, &handle)?;
        assert!(!recording && !downloading, "a ready effective model must not start a download: {text}");
        assert!(
            text.contains(&format!("[{effective}]")) && text.contains("已切换"),
            "local selection reports the effective preferred model: {text}"
        );
        assert!(!text.contains("[sensevoice-small]"), "selection must not report the non-effective model: {text}");
        let saved = VoiceConfig::load();
        assert_eq!(saved.native_model, effective, "saved local selection matches effective preferred model");
        assert_eq!(saved.language, "fr");
        assert!(voice_config_ready(&saved));

        // Install success while language is fr must also publish the effective preferred model.
        let fake = std::path::PathBuf::from("/tmp/lyon-voice-pref-fixture");
        let mut out = Screen::new(Vec::new(), true);
        let mut install = VoiceInstall::default();
        install.start_test(&handle, "sensevoice-small", Ok((fake.clone(), fake.clone(), fake.clone())));
        terminal53_wait_install(&rt, &install);
        assert!(poll_voice_install(&mut out, &mut install, &handle)?);
        let saved = VoiceConfig::load();
        assert_eq!(saved.native_model, effective, "install success normalizes to effective preferred model");
        assert!(voice_config_ready(&saved));
        let text = String::from_utf8(out.writer.clone()).unwrap();
        assert!(
            text.contains(&format!("[{effective}]")) && text.contains("已就绪"),
            "install success reports the effective preferred model: {text}"
        );
        assert!(!text.contains("[sensevoice-small]"), "success must not claim the non-effective model: {text}");

        // If the effective model is missing, a SenseVoice success must not publish a mismatch.
        std::fs::remove_dir_all(crate::voice::voice_data_dir().join("models/whisper-base"))?;
        let before = std::fs::read(&config)?;
        let mut out = Screen::new(Vec::new(), true);
        let mut install = VoiceInstall::default();
        install.start_test(&handle, "sensevoice-small", Ok((fake.clone(), fake.clone(), fake.clone())));
        terminal53_wait_install(&rt, &install);
        assert!(poll_voice_install(&mut out, &mut install, &handle)?);
        assert_eq!(std::fs::read(&config)?, before, "unready effective model leaves previous config");
        let text = String::from_utf8(out.writer.clone()).unwrap();
        assert!(!text.contains("已就绪") && text.contains("whisper-base"), "mismatch does not publish success: {text}");
        rt.shutdown_background();
        Ok(())
    }

    #[test]
    fn terminal53_voice_install_switches_to_saved_external_profile() -> Result<()> {
        if voice_isolated_child(
            "terminal53_voice_install_switches_to_saved_external_profile",
            "LYON_TEST_VOICE_ROLLBACK25",
        )? {
            return Ok(());
        }
        use crate::voice::VoiceConfig;
        let config = crate::voice::config_path().expect("isolated config path");
        std::fs::create_dir_all(config.parent().unwrap())?;
        write_voice_profile("work", "http://127.0.0.1:9/v1", "gpt-4o-transcribe")?;
        let old = VoiceConfig {
            source: "local".into(),
            native_model: "whisper-base".into(),
            language: "fr".into(),
            ..Default::default()
        };
        old.save()?;
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
        let handle = rt.handle().clone();
        let fake = std::path::PathBuf::from("/tmp/lyon-voice-rollback-fixture");
        let gate = std::sync::Arc::new(tokio::sync::Notify::new());
        let mut install = VoiceInstall::default();
        install.start_test_gated(&handle, "sensevoice-small", gate.clone(), Ok((fake.clone(), fake.clone(), fake.clone())));
        assert_eq!(install.pending(), Some("sensevoice-small"), "controlled local install is in flight");
        assert!(!install.task.as_ref().unwrap().is_finished());

        // Switching to a saved external profile cancels the in-flight install and saves the route.
        let mut out = Screen::new(Vec::new(), true);
        let mut state = State { live: true, ..Default::default() };
        let mut rec = None;
        let mut stt = None;
        let mut live = false;
        let mut tick = 0;
        handle_voice_local(
            &mut out,
            &mut state,
            Path::new("."),
            &handle,
            None,
            &mut rec,
            &mut stt,
            &mut live,
            &mut tick,
            &mut install,
            false,
            "use-external work",
            true,
        )?;
        let text = String::from_utf8(out.writer.clone()).unwrap();
        assert!(text.contains("已选用 /connect 外部语音模型"), "{text}");
        assert!(install.pending().is_none(), "switching external cancels the in-flight local install");
        let saved = VoiceConfig::load();
        assert_eq!(saved.source, "external");
        assert_eq!(saved.external_profile, "work");
        assert_eq!(saved.model, "gpt-4o-transcribe");
        assert!(voice_config_ready(&saved), "the saved external route resolves");

        // The aborted local task cannot publish after release.
        gate.notify_waiters();
        let before = std::fs::read(&config)?;
        let mut out = Screen::new(Vec::new(), true);
        assert!(!poll_voice_install(&mut out, &mut install, &handle)?);
        assert_eq!(std::fs::read(&config)?, before, "cancelled in-flight install does not overwrite external");

        // Even a stale completion carrying the old generation must not overwrite the saved external profile.
        let stale_generation = install.generation.wrapping_sub(1);
        let fake_task = fake.clone();
        install.target = Some("sensevoice-small".into());
        install.task = Some(handle.spawn(async move {
            (stale_generation, "sensevoice-small".into(), Ok((fake_task.clone(), fake_task.clone(), fake_task)))
        }));
        terminal53_wait_install(&rt, &install);
        let mut out = Screen::new(Vec::new(), true);
        assert!(!poll_voice_install(&mut out, &mut install, &handle)?);
        assert_eq!(std::fs::read(&config)?, before, "stale completion leaves external config untouched");
        let saved = VoiceConfig::load();
        assert_eq!((saved.source.as_str(), saved.external_profile.as_str()), ("external", "work"));
        rt.shutdown_background();
        Ok(())
    }

    fn terminal53_voice_install_call(
        argument: &str,
        state: &mut State,
        handle: &tokio::runtime::Handle,
        install: &mut VoiceInstall,
    ) -> Result<String> {
        terminal53_voice_install_call_active(argument, state, handle, install, None)
    }

    fn terminal53_voice_install_call_active(
        argument: &str,
        state: &mut State,
        handle: &tokio::runtime::Handle,
        install: &mut VoiceInstall,
        active_model: Option<crate::model::Model>,
    ) -> Result<String> {
        let mut out = Screen::new(Vec::new(), true);
        let mut rec = None;
        let mut stt = None;
        let mut live = false;
        let mut tick = 0;
        handle_voice_local(
            &mut out,
            state,
            Path::new("."),
            handle,
            active_model,
            &mut rec,
            &mut stt,
            &mut live,
            &mut tick,
            install,
            false,
            argument,
            true,
        )?;
        Ok(String::from_utf8(out.writer.clone()).unwrap_or_default())
    }

    fn terminal53_dispatch_voice_picker(
        state: &mut State,
        picker_key: &str,
        handle: &tokio::runtime::Handle,
        active_model: Option<crate::model::Model>,
        root: &Path,
    ) -> Result<(String, String)> {
        let picker = state.picker.as_ref().expect("voice picker is open");
        assert!(picker.query.is_empty(), "picker query is empty for direct selection");
        let choice = picker
            .items
            .iter()
            .position(|item| item.key == picker_key)
            .unwrap_or_else(|| panic!("picker choice {picker_key} is available"));
        state.selected = choice;
        let Action::Preview(command) = state.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)) else {
            panic!("selecting a voice choice previews its command");
        };
        let argument = match state.resolve(&command) {
            Resolved::Builtin(Command::Local("/voice"), argument) => argument.to_owned(),
            _ => panic!("picker command {command} resolves through /voice"),
        };
        let mut out = Screen::new(Vec::new(), true);
        let mut rec = None;
        let mut stt = None;
        let mut live = false;
        let mut tick = 0;
        let mut install = VoiceInstall::default();
        handle_voice_local(
            &mut out,
            state,
            root,
            handle,
            active_model,
            &mut rec,
            &mut stt,
            &mut live,
            &mut tick,
            &mut install,
            false,
            &argument,
            true,
        )?;
        Ok((command, String::from_utf8(out.writer.clone()).unwrap_or_default()))
    }

    #[test]
    fn terminal53_voice_production_transfer_switches_to_saved_external() -> Result<()> {
        let marker = "LYON_TEST_VOICE_PRODUCTION25";
        if std::env::var_os(marker).is_none() {
            let root = std::env::temp_dir().join(format!("lyon-voice-production-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            voice_child_dirs(&root);
            let (mirror, stop, server) = voice_loopback_mirror(&root, true)?;
            let status = {
                let mut command = voice_child_command(
                    "terminal53_voice_production_transfer_switches_to_saved_external",
                    marker,
                    &root,
                    false,
                )?;
                command.env("LYON_VOICE_MIRROR", &mirror).env("LYON_VOICE_SKIP_GITEE", "1");
                command.status()?
            };
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
            let _ = server.join();
            let _ = std::fs::remove_dir_all(&root);
            assert!(status.success(), "production downloader child exited with {status}");
            return Ok(());
        }
        use crate::voice::VoiceConfig;
        let config = crate::voice::config_path().expect("isolated config path");
        std::fs::create_dir_all(config.parent().unwrap())?;
        write_voice_profile("work", "http://127.0.0.1:9/v1", "gpt-4o-transcribe")?;
        let old = VoiceConfig {
            source: "local".into(),
            native_model: "whisper-base".into(),
            language: "auto".into(),
            ..Default::default()
        };
        old.save()?;
        assert!(!voice_native_ready("sensevoice-small"), "no preinstalled runtime or model");
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
        let handle = rt.handle().clone();
        let mut state = State { live: true, ..Default::default() };
        let mut install = VoiceInstall::default();
        let text = terminal53_voice_install_call("use-local sensevoice-small", &mut state, &handle, &mut install)?;
        assert!(text.contains("正在后台下载本地原生语音小模型"), "{text}");
        assert_eq!(install.pending(), Some("sensevoice-small"), "production downloader started via /voice");
        let voice_dir = crate::voice::voice_data_dir();
        assert!(
            voice_wait(std::time::Duration::from_secs(10), || {
                voice_staging(&voice_dir).iter().any(|dir| {
                    std::fs::metadata(dir.join("download.tar.bz2")).is_ok_and(|meta| meta.len() > 0)
                })
            }),
            "loopback production download did not start transferring: {:?}",
            voice_staging(&voice_dir)
        );
        // Switch to the saved external profile while the real downloader is transferring.
        let text = terminal53_voice_install_call("use-external work", &mut state, &handle, &mut install)?;
        assert!(text.contains("已选用 /connect 外部语音模型"), "{text}");
        assert!(install.pending().is_none(), "external switch cancels the production install");
        let saved = VoiceConfig::load();
        assert_eq!(
            (saved.source.as_str(), saved.external_profile.as_str(), saved.model.as_str()),
            ("external", "work", "gpt-4o-transcribe")
        );
        assert!(voice_config_ready(&saved), "saved external route remains ready");
        assert!(
            voice_wait(std::time::Duration::from_secs(5), || voice_staging(&voice_dir).is_empty()),
            "aborted production download left staging behind: {:?}",
            voice_staging(&voice_dir)
        );
        assert!(!voice_native_ready("sensevoice-small"), "aborted transfer must not publish a local model");
        let before = std::fs::read(&config)?;
        let mut out = Screen::new(Vec::new(), true);
        assert!(!poll_voice_install(&mut out, &mut install, &handle)?);
        std::thread::sleep(std::time::Duration::from_millis(150));
        assert_eq!(std::fs::read(&config)?, before, "external config persists after the stale completion");
        assert_eq!(VoiceConfig::load().source, "external");
        rt.shutdown_background();
        Ok(())
    }

    #[test]
    fn terminal53_voice_production_install_completes_then_switches_external() -> Result<()> {
        let marker = "LYON_TEST_VOICE_PRODUCTION_DONE25";
        if std::env::var_os(marker).is_none() {
            let root = std::env::temp_dir().join(format!("lyon-voice-production-done-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            voice_child_dirs(&root);
            let (mirror, stop, server) = voice_loopback_mirror(&root, false)?;
            let status = {
                let mut command = voice_child_command(
                    "terminal53_voice_production_install_completes_then_switches_external",
                    marker,
                    &root,
                    false,
                )?;
                command.env("LYON_VOICE_MIRROR", &mirror).env("LYON_VOICE_SKIP_GITEE", "1");
                command.status()?
            };
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
            let _ = server.join();
            let _ = std::fs::remove_dir_all(&root);
            assert!(status.success(), "production downloader child exited with {status}");
            return Ok(());
        }
        use crate::voice::VoiceConfig;
        let config = crate::voice::config_path().expect("isolated config path");
        std::fs::create_dir_all(config.parent().unwrap())?;
        write_voice_profile("work", "http://127.0.0.1:9/v1", "gpt-4o-transcribe")?;
        let old = VoiceConfig {
            source: "local".into(),
            native_model: "whisper-base".into(),
            language: "auto".into(),
            ..Default::default()
        };
        old.save()?;
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
        let handle = rt.handle().clone();
        let mut state = State { live: true, ..Default::default() };
        let mut install = VoiceInstall::default();
        let text = terminal53_voice_install_call("use-local sensevoice-small", &mut state, &handle, &mut install)?;
        assert!(text.contains("正在后台下载本地原生语音小模型"), "{text}");
        assert!(
            voice_wait(std::time::Duration::from_secs(20), || {
                install.task.as_ref().is_some_and(tokio::task::JoinHandle::is_finished)
            }),
            "production loopback download/unpack did not finish"
        );
        let voice_dir = crate::voice::voice_data_dir();
        assert!(voice_staging(&voice_dir).is_empty(), "successful install leaves no staging: {:?}", voice_staging(&voice_dir));
        assert!(voice_native_ready("sensevoice-small"), "production archive published the real runtime and model files");
        assert_eq!(VoiceConfig::load().source, "local", "finished task has not been polled yet");
        // Switch to the saved external profile before the completed local result is published.
        let text = terminal53_voice_install_call("use-external work", &mut state, &handle, &mut install)?;
        assert!(text.contains("已选用 /connect 外部语音模型"), "{text}");
        assert!(install.pending().is_none());
        let saved = VoiceConfig::load();
        assert_eq!(
            (saved.source.as_str(), saved.external_profile.as_str()),
            ("external", "work"),
            "the completed local result is discarded when switching to the saved external profile"
        );
        let before = std::fs::read(&config)?;
        let mut out = Screen::new(Vec::new(), true);
        assert!(!poll_voice_install(&mut out, &mut install, &handle)?);
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert_eq!(std::fs::read(&config)?, before, "stale completed install cannot overwrite the external profile");
        assert!(voice_staging(&voice_dir).is_empty());
        rt.shutdown_background();
        Ok(())
    }

    #[test]
    fn terminal53_voice_external_route_validation() -> Result<()> {
        if voice_isolated_child("terminal53_voice_external_route_validation", "LYON_TEST_VOICE_ROUTE25")? {
            return Ok(());
        }
        use crate::voice::VoiceConfig;
        let config = crate::voice::config_path().expect("isolated config path");
        std::fs::create_dir_all(config.parent().unwrap())?;
        let write_profiles = |profiles: serde_json::Value, default: &str| -> Result<()> {
            let body = serde_json::json!({"default": default, "profiles": profiles});
            std::fs::write(&config.with_file_name("profiles.json"), serde_json::to_vec_pretty(&body)?)?;
            Ok(())
        };
        let work = serde_json::json!({"base_url": "http://127.0.0.1:9/v1", "model": "gpt-4o-transcribe"});
        let fallback = serde_json::json!({"base_url": "http://127.0.0.1:8/v1", "model": "fallback-model"});
        write_profiles(serde_json::json!({"work": work.clone(), "fallback": fallback.clone()}), "fallback")?;
        let external = VoiceConfig {
            source: "external".into(),
            external_profile: "work".into(),
            model: "gpt-4o-transcribe".into(),
            ..Default::default()
        };
        assert!(crate::voice::voice_external_route_ready(&external));
        assert!(voice_config_ready(&external));

        // Removing the saved work profile while another default exists must not fall back to it.
        write_profiles(serde_json::json!({"fallback": fallback}), "fallback")?;
        assert!(!crate::voice::voice_external_route_ready(&external), "deleted saved work is not ready while default fallback exists");
        assert!(!voice_config_ready(&external));
        external.save()?;
        let before = std::fs::read(&config)?;
        let mut state = State { live: true, ..Default::default() };
        let mut install = VoiceInstall::default();
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
        let handle = rt.handle().clone();
        let text = terminal53_voice_install_call("record", &mut state, &handle, &mut install)?;
        assert!(state.picker.is_some(), "deleted saved work must open configuration before capture: {text}");
        assert!(!text.contains("开始语音录音"), "{text}");
        assert_eq!(std::fs::read(&config)?, before, "deleted saved work config untouched");

        // A malformed saved profile URL is rejected.
        let malformed = serde_json::json!({"base_url": "not a url", "model": "gpt-4o-transcribe"});
        write_profiles(serde_json::json!({"work": malformed}), "work")?;
        assert!(!crate::voice::voice_external_route_ready(&external), "malformed saved profile URL is not ready");
        assert!(!voice_config_ready(&external));
        // A malformed explicit endpoint override is rejected too.
        let bad_url = VoiceConfig { base_url: "not a url".into(), source: "external".into(), ..Default::default() };
        assert!(!crate::voice::voice_external_route_ready(&bad_url), "malformed direct endpoint URL is not ready");
        assert!(!voice_config_ready(&bad_url));
        rt.shutdown_background();
        Ok(())
    }

    #[test]
    fn terminal53_voice_external_preflight_preserves_config_and_pending() -> Result<()> {
        if voice_isolated_child(
            "terminal53_voice_external_preflight_preserves_config_and_pending",
            "LYON_TEST_VOICE_PREFLIGHT25",
        )? {
            return Ok(());
        }
        use crate::voice::VoiceConfig;
        let config = crate::voice::config_path().expect("isolated config path");
        std::fs::create_dir_all(config.parent().unwrap())?;
        let profiles = config.with_file_name("profiles.json");
        let write_profiles = |profiles_value: serde_json::Value| -> Result<()> {
            let body = serde_json::json!({
                "default": "chat",
                "last_profile": "chat",
                "profiles": profiles_value
            });
            std::fs::write(&profiles, serde_json::to_vec_pretty(&body)?)?;
            Ok(())
        };
        let chat = serde_json::json!({"base_url": "http://127.0.0.1:1/v1", "model": "chat-model"});
        // `work` is deleted while a chat default exists; resolve_spec would silently fall back to chat.
        write_profiles(serde_json::json!({"chat": chat.clone()}))?;
        let old = VoiceConfig {
            source: "local".into(),
            native_model: "whisper-base".into(),
            language: "auto".into(),
            autosend: true,
            ..Default::default()
        };
        old.save()?;
        let before = std::fs::read(&config)?;
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
        let handle = rt.handle().clone();
        let fake = std::path::PathBuf::from("/tmp/lyon-voice-preflight-fixture");
        let gate = std::sync::Arc::new(tokio::sync::Notify::new());
        let mut install = VoiceInstall::default();
        install.start_test_gated(&handle, "sensevoice-small", gate.clone(), Ok((fake.clone(), fake.clone(), fake.clone())));
        assert_eq!(install.pending(), Some("sensevoice-small"));
        assert!(!install.task.as_ref().unwrap().is_finished());

        let mut state = State { live: true, ..Default::default() };
        let text = terminal53_voice_install_call("use-external work", &mut state, &handle, &mut install)?;
        assert!(text.contains("无法从 /connect 解析外部语音模型") && !text.contains("已选用"), "{text}");
        assert_eq!(std::fs::read(&config)?, before, "deleted work preserves voice.json");
        assert_eq!(install.pending(), Some("sensevoice-small"), "deleted work preserves the pending install");
        assert!(!install.task.as_ref().unwrap().is_finished(), "pending install was not cancelled");

        let text = terminal53_voice_install_call("model work", &mut state, &handle, &mut install)?;
        assert!(text.contains("未找到本地或 /connect 语音模型") && !text.contains("已选用"), "{text}");
        assert_eq!(std::fs::read(&config)?, before, "`/voice model work` preserves voice.json");
        assert_eq!(install.pending(), Some("sensevoice-small"), "`/voice model work` preserves the pending install");
        assert!(!install.task.as_ref().unwrap().is_finished(), "`/voice model work` did not cancel the install");

        // A saved profile whose credential is missing stays visible in metadata display
        // but fails the strict preflight before selection/capture/rearm.
        let credential = serde_json::json!({
            "base_url": "http://127.0.0.1:2/v1",
            "model": "gpt-4o-transcribe",
            "key_env": "LYON_TEST_VOICE_MISSING_KEY"
        });
        write_profiles(serde_json::json!({"chat": chat, "cred": credential}))?;
        let cred = VoiceConfig {
            source: "external".into(),
            external_profile: "cred".into(),
            model: "gpt-4o-transcribe".into(),
            ..Default::default()
        };
        assert!(voice_config_ready(&cred), "metadata-only display still sees the saved profile");
        assert!(!crate::voice::voice_external_route_available(&cred), "missing credential fails strict preflight");
        assert!(!voice_capture_ready(&cred, None), "missing credential blocks capture/rearm");
        let text = terminal53_voice_install_call("use-external cred", &mut state, &handle, &mut install)?;
        assert!(text.contains("无法从 /connect 解析外部语音模型") && !text.contains("已选用"), "{text}");
        assert_eq!(std::fs::read(&config)?, before, "missing credential preserves voice.json");
        assert_eq!(install.pending(), Some("sensevoice-small"), "missing credential preserves the pending install");
        let text = terminal53_voice_install_call("model cred", &mut state, &handle, &mut install)?;
        assert!(text.contains("未找到本地或 /connect 语音模型") && !text.contains("已选用"), "{text}");
        assert_eq!(install.pending(), Some("sensevoice-small"));

        cred.save()?;
        let cred_before = std::fs::read(&config)?;
        let mut state = State { live: true, ..Default::default() };
        let (text, recording, downloading) = terminal53_voice_call("record", true, &mut state, &handle)?;
        assert!(!recording && !downloading, "Alt+V/F8 capture is blocked by missing credential: {text}");
        assert!(state.picker.is_some(), "missing credential opens configuration before capture: {text}");
        assert!(!text.contains("开始语音录音"), "{text}");
        assert_eq!(std::fs::read(&config)?, cred_before);
        let mut live_state = State { live: true, ..Default::default() };
        let (text, recording, downloading) = terminal53_voice_call("live on", true, &mut live_state, &handle)?;
        assert!(!recording && !downloading, "continuous voice does not start without a usable credential: {text}");
        assert!(live_state.picker.is_some(), "missing credential opens configuration for live mode: {text}");
        assert_eq!(std::fs::read(&config)?, cred_before);
        assert!(voice_record_shortcut(&KeyEvent::new(KeyCode::F(8), KeyModifiers::NONE)));
        assert!(voice_record_shortcut(&KeyEvent::new(KeyCode::Char('v'), KeyModifiers::ALT)));
        assert!(!voice_capture_ready_with(&cred, |_| false, |_| false, false));
        rt.shutdown_background();
        Ok(())
    }

    #[test]
    fn terminal53_voice_strict_resolution_ignores_chat_default() -> Result<()> {
        let marker = "LYON_TEST_VOICE_STRICT25";
        if voice_isolated_child("terminal53_voice_strict_resolution_ignores_chat_default", marker)? {
            return Ok(());
        }
        use crate::voice::VoiceConfig;
        let config = crate::voice::config_path().expect("isolated config path");
        std::fs::create_dir_all(config.parent().unwrap())?;
        let root = std::path::PathBuf::from(std::env::var_os(marker).expect("isolated root"));
        let key_path = root.join("work-key");
        std::fs::write(&key_path, b"sk-work-fixture\n")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600))?;
        }
        let profiles = serde_json::json!({
            "default": "chat",
            "last_profile": "chat",
            "last_model": "work/gpt-4o-transcribe",
            "profiles": {
                "chat": {
                    "base_url": "http://127.0.0.1:1/v1",
                    "model": "gpt-4o-transcribe",
                    "key_env": "LYON_TEST_VOICE_MISSING_KEY"
                },
                "work": {
                    "base_url": "http://127.0.0.1:2/v1",
                    "model": "gpt-4o-transcribe",
                    "key_file": key_path.to_string_lossy()
                }
            }
        });
        std::fs::write(config.with_file_name("profiles.json"), serde_json::to_vec_pretty(&profiles)?)?;
        let old = VoiceConfig {
            source: "local".into(),
            native_model: "whisper-base".into(),
            language: "auto".into(),
            ..Default::default()
        };
        old.save()?;
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
        let handle = rt.handle().clone();
        let fake = std::path::PathBuf::from("/tmp/lyon-voice-strict-fixture");
        let gate = std::sync::Arc::new(tokio::sync::Notify::new());
        let mut install = VoiceInstall::default();
        install.start_test_gated(&handle, "sensevoice-small", gate.clone(), Ok((fake.clone(), fake.clone(), fake.clone())));
        let mut state = State { live: true, ..Default::default() };
        let text = terminal53_voice_install_call("use-external work/gpt-4o-transcribe", &mut state, &handle, &mut install)?;
        assert!(text.contains("已选用 /connect 外部语音模型"), "strict resolution must succeed: {text}");
        assert!(text.contains("work/gpt-4o-transcribe") && text.contains("gpt-4o-transcribe"), "{text}");
        let saved = VoiceConfig::load();
        assert_eq!(saved.source, "external");
        assert_eq!(saved.external_profile, "work/gpt-4o-transcribe");
        assert_eq!(saved.model, "gpt-4o-transcribe", "the strict resolved model name is saved directly");
        assert_eq!(saved.backend, "auto");
        assert!(install.pending().is_none(), "valid selection cancels the pending local install");
        rt.shutdown_background();
        Ok(())
    }

    #[test]
    fn terminal53_voice_explicit_local_backend_ignores_stale_external() -> Result<()> {
        if voice_isolated_child(
            "terminal53_voice_explicit_local_backend_ignores_stale_external",
            "LYON_TEST_VOICE_LOCALMODE25",
        )? {
            return Ok(());
        }
        use crate::voice::VoiceConfig;
        let config = crate::voice::config_path().expect("isolated config path");
        std::fs::create_dir_all(config.parent().unwrap())?;
        let profiles = serde_json::json!({
            "default": "chat",
            "profiles": {
                "chat": {"base_url": "http://127.0.0.1:1/v1", "model": "chat-model"},
                "work": {
                    "base_url": "http://127.0.0.1:2/v1",
                    "model": "gpt-4o-transcribe",
                    "key_env": "LYON_TEST_VOICE_MISSING_KEY"
                }
            }
        });
        std::fs::write(config.with_file_name("profiles.json"), serde_json::to_vec_pretty(&profiles)?)?;
        terminal53_install_voice_fixture("sensevoice-small")?;
        let cfg = VoiceConfig {
            source: "external".into(),
            external_profile: "work".into(),
            model: "gpt-4o-transcribe".into(),
            base_url: "http://127.0.0.1:1/v1".into(),
            api_key: "env:LYON_TEST_VOICE_MISSING_KEY".into(),
            backend: "local".into(),
            language: "auto".into(),
            ..Default::default()
        };
        cfg.save()?;
        assert!(voice_config_ready(&cfg), "metadata display still sees the external profile");
        assert!(!crate::voice::voice_external_route_available(&cfg), "stale external credential is unavailable");
        assert!(
            voice_capture_ready_with(&cfg, |_| true, |_| false, false),
            "explicit local backend ignores stale external credentials when local assets are ready"
        );
        assert!(voice_capture_ready(&cfg, None));
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
        let handle = rt.handle().clone();
        let before = std::fs::read(&config)?;
        let mut state = State { live: true, ..Default::default() };
        let (text, recording, downloading) = terminal53_voice_call("record", true, &mut state, &handle)?;
        assert!(!recording && !downloading, "capture does not start with no capture backend: {text}");
        assert!(state.picker.is_none(), "explicit local ready config must not open configuration: {text}");
        assert!(!text.contains("语音配置：") && !text.contains("尚未配置语音模型"), "{text}");
        assert!(!text.contains("无法从 /connect"), "{text}");
        let mut live_state = State { live: true, ..Default::default() };
        let (text, recording, downloading) = terminal53_voice_call("live on", true, &mut live_state, &handle)?;
        assert!(!recording && !downloading, "live mode does not prompt a stale external route: {text}");
        assert!(live_state.picker.is_none(), "explicit local ready config re-arms past the external preflight: {text}");
        assert!(!text.contains("语音配置：") && !text.contains("无法从 /connect"), "{text}");
        assert_eq!(std::fs::read(&config)?, before);
        assert!(voice_record_shortcut(&KeyEvent::new(KeyCode::F(8), KeyModifiers::NONE)));
        rt.shutdown_background();
        Ok(())
    }

    #[test]
    fn terminal53_voice_preferred_respects_explicit_turbo_for_fr() -> Result<()> {
        if voice_isolated_child("terminal53_voice_preferred_respects_explicit_turbo_for_fr", "LYON_TEST_VOICE_TURBO25")? {
            return Ok(());
        }
        use crate::voice::VoiceConfig;
        let config = crate::voice::config_path().expect("isolated config path");
        std::fs::create_dir_all(config.parent().unwrap())?;
        terminal53_install_voice_fixture("whisper-base")?;
        assert!(voice_native_ready("whisper-base"));
        assert!(!voice_native_ready("whisper-turbo"), "explicit Turbo is absent while Base is installed");
        let cfg = VoiceConfig {
            source: "local".into(),
            native_model: "whisper-turbo".into(),
            language: "fr".into(),
            ..Default::default()
        };
        assert_eq!(
            crate::voice::preferred_native_model_id(&cfg),
            "whisper-turbo",
            "fr honors the explicit Turbo choice even when absent instead of silently using Base"
        );
        assert!(!voice_config_ready(&cfg), "absent explicit Turbo is not ready despite installed Base");
        cfg.save()?;
        let before = std::fs::read(&config)?;
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
        let handle = rt.handle().clone();
        let mut state = State { live: true, ..Default::default() };
        let (text, recording, downloading) = terminal53_voice_call("record", true, &mut state, &handle)?;
        assert!(!recording && !downloading, "absent explicit Turbo does not record or download implicitly: {text}");
        assert!(state.picker.is_some(), "absent explicit Turbo prompts configuration: {text}");
        assert_eq!(std::fs::read(&config)?, before);
        rt.shutdown_background();
        Ok(())
    }

    #[test]
    fn terminal53_voice_at_qualified_route_resolves_and_stays_ready() -> Result<()> {
        let marker = "LYON_TEST_VOICE_AT25";
        if voice_isolated_child("terminal53_voice_at_qualified_route_resolves_and_stays_ready", marker)? {
            return Ok(());
        }
        use crate::voice::VoiceConfig;
        let config = crate::voice::config_path().expect("isolated config path");
        std::fs::create_dir_all(config.parent().unwrap())?;
        let root = std::path::PathBuf::from(std::env::var_os(marker).expect("isolated root"));
        let key_path = root.join("work-key");
        std::fs::write(&key_path, b"sk-work-fixture\n")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600))?;
        }
        let profiles = serde_json::json!({
            "default": "other",
            "profiles": {
                "other": {"base_url": "http://127.0.0.1:1/v1", "model": "work/gpt-4o"},
                "work": {
                    "base_url": "http://127.0.0.1:2/v1",
                    "model": "gpt-4o",
                    "key_file": key_path.to_string_lossy()
                }
            }
        });
        std::fs::write(config.with_file_name("profiles.json"), serde_json::to_vec_pretty(&profiles)?)?;
        let resolved = crate::voice::voice_resolve_external_route("@work/gpt-4o").expect("explicit qualifier resolves");
        assert_eq!(resolved.name, "gpt-4o");
        let cfg = VoiceConfig {
            source: "external".into(),
            external_profile: "@work/gpt-4o".into(),
            model: "gpt-4o".into(),
            ..Default::default()
        };
        assert!(crate::voice::voice_external_route_ready(&cfg), "saved @profile/model route is ready");
        assert!(crate::voice::voice_external_route_available(&cfg), "saved @profile/model route is available");
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
        let handle = rt.handle().clone();
        let mut state = State { live: true, ..Default::default() };
        let mut install = VoiceInstall::default();
        for argument in ["use-external @work/gpt-4o", "model @work/gpt-4o"] {
            let text = terminal53_voice_install_call(argument, &mut state, &handle, &mut install)?;
            assert!(text.contains("已选用 /connect 外部语音模型"), "{argument}: {text}");
            let saved = VoiceConfig::load();
            assert_eq!(saved.source, "external");
            assert_eq!(saved.external_profile, "@work/gpt-4o");
            assert_eq!(saved.model, "gpt-4o");
            assert!(voice_config_ready(&saved), "saved @profile/model route stays ready after selection");
            assert!(voice_capture_ready(&saved, None), "saved @profile/model route is capture-ready");
        }
        rt.shutdown_background();
        Ok(())
    }

    #[test]
    fn terminal53_voice_capture_follows_local_http_and_multimodal_routes() -> Result<()> {
        if voice_isolated_child(
            "terminal53_voice_capture_follows_local_http_and_multimodal_routes",
            "LYON_TEST_VOICE_ROUTES25",
        )? {
            return Ok(());
        }
        use crate::voice::VoiceConfig;
        let config = crate::voice::config_path().expect("isolated config path");
        std::fs::create_dir_all(config.parent().unwrap())?;
        let profiles = serde_json::json!({
            "default": "chat",
            "profiles": {
                "chat": {"base_url": "http://127.0.0.1:1/v1", "model": "chat-model"},
                "work": {
                    "base_url": "http://127.0.0.1:2/v1",
                    "model": "gpt-4o-transcribe",
                    "key_env": "LYON_TEST_VOICE_MISSING_KEY"
                }
            }
        });
        std::fs::write(config.with_file_name("profiles.json"), serde_json::to_vec_pretty(&profiles)?)?;
        assert!(!voice_native_ready("sensevoice-small"), "no sherpa assets are installed");

        // Explicit local HTTP STT is capture-ready without sherpa assets or external keys.
        let mut http_cfg = VoiceConfig {
            source: "external".into(),
            external_profile: "work".into(),
            model: "gpt-4o-transcribe".into(),
            api_key: "env:LYON_TEST_VOICE_MISSING_KEY".into(),
            backend: "local".into(),
            local_engine: "http".into(),
            local_http_url: "http://127.0.0.1:9/v1/audio/transcriptions".into(),
            language: "auto".into(),
            ..Default::default()
        };
        assert!(!crate::voice::voice_external_route_available(&http_cfg));
        assert!(crate::voice::voice_local_capture_ready(&http_cfg), "local HTTP route is configured");
        assert!(voice_capture_ready(&http_cfg, None), "capture readiness follows local HTTP STT");
        assert!(voice_capture_ready_with(&http_cfg, |_| true, |_| false, false));
        http_cfg.save()?;
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
        let handle = rt.handle().clone();
        let mut state = State { live: true, ..Default::default() };
        let mut install = VoiceInstall::default();
        let text = terminal53_voice_install_call("record", &mut state, &handle, &mut install)?;
        assert!(state.picker.is_none(), "local HTTP capture preflight passes without sherpa assets: {text}");
        assert!(!text.contains("语音配置：") && !text.contains("无法从 /connect"), "{text}");
        http_cfg.local_http_url.clear();
        assert!(!voice_capture_ready(&http_cfg, None), "missing local HTTP URL is not ready");

        // Explicit local HTTP with empty source/base_url bypasses the setup gate and
        // actually transcribes through the normalized " HTTP " route on loopback.
        let stt_listener = rt.block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
        let stt_addr = stt_listener.local_addr()?;
        let stt_app = axum::Router::new().route(
            "/v1/audio/transcriptions",
            axum::routing::post(|| async {
                (
                    axum::http::StatusCode::OK,
                    axum::Json(serde_json::json!({"text": "LOOPBACK-HTTP-STT", "language": "en"})),
                )
            }),
        );
        let stt_server = rt.spawn(async move {
            let _ = axum::serve(stt_listener, stt_app).await;
        });
        let empty_http = VoiceConfig {
            source: String::new(),
            base_url: String::new(),
            backend: "local".into(),
            local_engine: " HTTP ".into(),
            local_http_url: format!("http://{stt_addr}/v1/audio/transcriptions"),
            language: "en".into(),
            ..Default::default()
        };
        assert!(voice_capture_ready(&empty_http, None), "explicit local HTTP follows actual route before setup gate");
        assert!(crate::voice::voice_local_capture_ready(&empty_http));
        let sr = 16_000usize;
        let mut samples = vec![0i16; sr];
        for i in 0..sr {
            let t = i as f32 / sr as f32;
            let voice = 0.25 * (2.0 * std::f32::consts::PI * 440.0 * t).sin();
            let rumble = 0.05 * (2.0 * std::f32::consts::PI * 30.0 * t).sin();
            samples.push(((voice + rumble) * 32767.0) as i16);
        }
        samples.extend(std::iter::repeat_n(0i16, sr));
        let transcribed = rt.block_on(crate::voice::transcribe_pcm(
            samples,
            &empty_http,
            None,
            None,
        ))?;
        assert_eq!(transcribed.text, "LOOPBACK-HTTP-STT", "actual loopback HTTP STT route ran");
        assert_eq!(transcribed.backend_used, "local-http");
        let unconfigured_auto = VoiceConfig {
            source: String::new(),
            base_url: String::new(),
            backend: "auto".into(),
            local_engine: " HTTP ".into(),
            local_http_url: format!("http://{stt_addr}/v1/audio/transcriptions"),
            ..Default::default()
        };
        assert!(
            !voice_capture_ready(&unconfigured_auto, None),
            "unconfigured auto remains gated even with a local HTTP endpoint configured"
        );
        stt_server.abort();

        // Multimodal backend follows the active chat model, not external voice keys or sherpa.
        let mut mm_cfg = VoiceConfig {
            source: "external".into(),
            external_profile: "work".into(),
            model: "gpt-4o-transcribe".into(),
            api_key: "env:LYON_TEST_VOICE_MISSING_KEY".into(),
            backend: "multimodal".into(),
            language: "auto".into(),
            ..Default::default()
        };
        let model = crate::model::Model::new("http://127.0.0.1:1/v1", Some("sk-test".into()), "gpt-4o-audio")?;
        assert!(!voice_capture_ready(&mm_cfg, None), "multimodal capture needs an active chat model");
        assert!(voice_capture_ready(&mm_cfg, Some(&model)), "multimodal capture uses the active chat model");
        assert!(voice_capture_ready_with(&mm_cfg, |_| false, |_| false, true));
        let empty_mm = VoiceConfig {
            source: String::new(),
            base_url: String::new(),
            backend: "multimodal".into(),
            ..Default::default()
        };
        assert!(!voice_capture_ready(&empty_mm, None));
        assert!(
            voice_capture_ready(&empty_mm, Some(&model)),
            "explicit multimodal follows actual route before setup gate"
        );
        mm_cfg.save()?;
        let mut state = State { live: true, ..Default::default() };
        let mut install = VoiceInstall::default();
        let text = terminal53_voice_install_call_active("record", &mut state, &handle, &mut install, Some(model))?;
        assert!(state.picker.is_none(), "multimodal capture preflight passes without voice keys or sherpa: {text}");
        assert!(!text.contains("语音配置：") && !text.contains("无法从 /connect"), "{text}");
        mm_cfg.backend = "auto".into();
        assert!(!voice_capture_ready(&mm_cfg, None), "auto backend with stale external route and no local assets is not ready");
        rt.shutdown_background();
        Ok(())
    }

    #[test]
    fn fs_p1_050_trust_revoke_refreshes_catalog_and_agent() -> Result<()> {
        let marker = "LYON_TEST_TRUST50";
        if voice_isolated_child("fs_p1_050_trust_revoke_refreshes_catalog_and_agent", marker)? {
            return Ok(());
        }
        let root = std::path::PathBuf::from(std::env::var_os(marker).expect("isolated root"));
        let workspace = root.join("workspace");
        let config_root = crate::platform::config_root()?;
        let global_commands = config_root.join("commands");
        let global_agents = config_root.join("agents");
        let project_commands = workspace.join(".lyon/commands");
        let project_agents = workspace.join(".lyon/agents");
        for dir in [&global_commands, &global_agents, &project_commands, &project_agents] {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(
            global_commands.join("shared.md"),
            "---\ndescription: global command\n---\nGLOBAL-CMD $ARGUMENTS\n",
        )?;
        std::fs::write(
            project_commands.join("shared.md"),
            "---\ndescription: project command\n---\nPROJECT-CMD $ARGUMENTS\n",
        )?;
        std::fs::write(
            global_agents.join("writer.md"),
            "---\ndescription: global agent\n---\nGLOBAL-PROMPT\n",
        )?;
        std::fs::write(
            project_agents.join("writer.md"),
            "---\ndescription: project agent\n---\nPROJECT-PROMPT\n",
        )?;
        std::fs::write(
            config_root.join("trusted.json"),
            serde_json::to_vec(&vec![workspace.canonicalize()?])?,
        )?;
        let tools = crate::tools::Tools::new(&workspace, false, false)?;
        let mut state = State {
            live: true,
            tools: Some(tools.clone()),
            catalog: Catalog::load(&workspace, Some(&tools)),
            ..Default::default()
        };
        let (_rt, mut chat) =
            crate::commands::fixture_chat(&workspace, &workspace.join("sessions.db"), "http://127.0.0.1:1")?;
        let project_dir = tools.open_dir(".lyon/agents")?;
        let agents = crate::agents::load(crate::agents::global_dir().ok().as_deref(), Some(&project_dir))?;
        let active = agents.into_iter().find(|agent| agent.name == "writer").expect("project writer");
        assert_eq!(active.prompt, "PROJECT-PROMPT");
        chat.settings.agent = Some(active.clone());
        chat.engine = chat.engine.clone().with_agent(Some(active));
        let prompt = |state: &State, text: &str| match state.resolve(text) {
            Resolved::Custom(command, argument) => command.prompt(argument),
            Resolved::Skill(..) | Resolved::Builtin(..) | Resolved::Unknown(..) => {
                panic!("{text} did not resolve to a custom command")
            }
        };
        assert_eq!(prompt(&state, "/shared 任务"), "PROJECT-CMD 任务");
        assert_eq!(chat.engine.agent().expect("project agent active").prompt, "PROJECT-PROMPT");

        // Revoking trust must immediately refresh the cached command catalog and
        // re-read the selected agent (the global same-name definition now wins).
        let mut out = Screen::new(Vec::new(), true);
        handle_trust_command(&mut out, &mut chat, &mut state, "revoke", false)?;
        let text = String::from_utf8(out.writer).unwrap();
        assert!(text.contains("未信任工作区"), "{text}");
        assert_eq!(
            prompt(&state, "/shared 任务"),
            "GLOBAL-CMD 任务",
            "trust revoke invalidates the cached same-name project command immediately"
        );
        assert_eq!(
            chat.engine.agent().expect("global same-name agent selected").prompt,
            "GLOBAL-PROMPT",
            "trust revoke refreshes the selected agent"
        );
        assert_eq!(chat.settings.agent.as_ref().expect("settings agent refreshed").prompt, "GLOBAL-PROMPT");

        // Allowing trust again refreshes both back to the project definitions.
        let mut out = Screen::new(Vec::new(), true);
        handle_trust_command(&mut out, &mut chat, &mut state, "allow", false)?;
        let text = String::from_utf8(out.writer).unwrap();
        assert!(text.contains("已信任工作区"), "{text}");
        assert_eq!(prompt(&state, "/shared 任务"), "PROJECT-CMD 任务");
        assert_eq!(chat.engine.agent().expect("project agent active again").prompt, "PROJECT-PROMPT");

        // A failed revoke (corrupt trust file) still tightens state; refresh must
        // invalidate the cached project command and agent despite returning Err.
        std::fs::write(config_root.join("trusted.json"), "not json")?;
        let mut out = Screen::new(Vec::new(), true);
        assert!(handle_trust_command(&mut out, &mut chat, &mut state, "revoke", false).is_err());
        assert_eq!(prompt(&state, "/shared 任务"), "GLOBAL-CMD 任务");
        assert_eq!(chat.engine.agent().expect("global agent after failed revoke").prompt, "GLOBAL-PROMPT");
        Ok(())
    }

    #[test]
    fn fs_p1_050_permissions_panel_trust_grant_refreshes_next_model_request() -> Result<()> {
        let marker = "LYON_TEST_TRUST_PANEL50";
        if voice_isolated_child(
            "fs_p1_050_permissions_panel_trust_grant_refreshes_next_model_request",
            marker,
        )? {
            return Ok(());
        }
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        };
        let root = std::path::PathBuf::from(std::env::var_os(marker).expect("isolated root"));
        let workspace = root.join("workspace");
        let config_root = crate::platform::config_root()?;
        let global_agents = config_root.join("agents");
        let project_agents = workspace.join(".lyon/agents");
        let global_commands = config_root.join("commands");
        let project_commands = workspace.join(".lyon/commands");
        for dir in [&global_agents, &project_agents, &global_commands, &project_commands] {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(
            global_agents.join("shared.md"),
            "---\ndescription: global agent\nmodel: global-agent-model\n---\nGLOBAL-INSTRUCTION\n",
        )?;
        std::fs::write(
            project_agents.join("shared.md"),
            "---\ndescription: project agent\nmodel: project-agent-model\n---\nPROJECT-ACTIVE\n",
        )?;
        std::fs::write(
            global_commands.join("shared.md"),
            "---\ndescription: global command\n---\nGLOBAL-CMD $ARGUMENTS\n",
        )?;
        std::fs::write(
            project_commands.join("shared.md"),
            "---\ndescription: project command\n---\nPROJECT-CMD $ARGUMENTS\n",
        )?;
        std::fs::write(config_root.join("trusted.json"), "[]")?;

        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let seen = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let seen_thread = seen.clone();
        let stopped = stop.clone();
        let server = std::thread::spawn(move || {
            while !stopped.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut socket, _)) => {
                        let _ = socket.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                        let mut bytes = Vec::new();
                        let mut end = None;
                        while end.is_none() {
                            let mut buf = [0u8; 1024];
                            match socket.read(&mut buf) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => {
                                    bytes.extend_from_slice(&buf[..n]);
                                    if let Some(pos) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                                        end = Some(pos + 4);
                                    }
                                }
                            }
                        }
                        let Some(end) = end else { continue };
                        let header = String::from_utf8_lossy(&bytes[..end]).to_string();
                        let length = header
                            .lines()
                            .find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        while bytes.len() < end + length {
                            let mut buf = [0u8; 1024];
                            match socket.read(&mut buf) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => bytes.extend_from_slice(&buf[..n]),
                            }
                        }
                        if bytes.len() >= end + length
                            && let Ok(body) = serde_json::from_slice::<serde_json::Value>(&bytes[end..end + length])
                        {
                            seen_thread.lock().unwrap().push(body);
                        }
                        let body = serde_json::json!({
                            "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}]
                        })
                        .to_string();
                        let _ = write!(
                            socket,
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        let profiles = serde_json::json!({
            "default": "global-agent-model",
            "profiles": {
                "global-agent-model": {"base_url": format!("http://{addr}/v1"), "model": "global-agent-model"},
                "project-agent-model": {"base_url": format!("http://{addr}/v1"), "model": "project-agent-model"}
            }
        });
        std::fs::write(config_root.join("profiles.json"), serde_json::to_vec_pretty(&profiles)?)?;
        let tools = crate::tools::Tools::new(&workspace, false, false)?;
        let (_rt, mut chat) =
            crate::commands::fixture_chat(&workspace, &workspace.join("db"), &format!("http://{addr}/v1"))?;
        let mut state = State {
            live: true,
            tools: Some(tools.clone()),
            catalog: Catalog::load(&workspace, Some(&tools)),
            ..Default::default()
        };
        let prompt = |state: &State, text: &str| match state.resolve(text) {
            Resolved::Custom(command, argument) => command.prompt(argument),
            _ => panic!("{text} did not resolve to a custom command"),
        };
        assert_eq!(prompt(&state, "/shared 任务"), "GLOBAL-CMD 任务");
        crate::commands::execute(&mut chat, "/agents", "shared", false)?;
        assert_eq!(
            chat.settings.agent.as_ref().expect("global same-name agent selected").prompt,
            "GLOBAL-INSTRUCTION"
        );
        let id = chat.runtime.block_on(chat.store.create("trust-panel"))?;
        chat.id = Some(id.clone());
        // Prewarm the old model/prompt request path before the trust grant.
        let (tx, _rx) = tokio::sync::mpsc::channel::<crate::progress::Event>(64);
        chat.runtime.block_on(chat.engine.turn(&id, "before grant", tx))?;
        let first = seen.lock().unwrap().last().cloned().expect("prewarm request happened");
        assert_eq!(first["model"], "global-agent-model", "prewarm uses the cached global agent model");
        assert!(
            first.pointer("/messages/0/content").and_then(|v| v.as_str()).is_some_and(|s| s.contains("GLOBAL-INSTRUCTION")),
            "prewarm uses the global agent prompt: {first}"
        );

        // Save Project permissions through the actual permissions panel: that grants
        // trust, returns Action::Permissions, and must refresh catalog and agent.
        state.permissions = Some(PermissionPanel::open(&chat));
        state.permissions.as_mut().unwrap().edit = Some(Scope::Project);
        state.selected = 1;
        let action = state.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let Action::Permissions(permissions, notice, session) = action else {
            panic!("permissions panel project save returns Action::Permissions");
        };
        assert!(crate::permissions::trusted(&workspace)?);
        let mut out = Screen::new(Vec::new(), true);
        apply_permissions_action(&mut out, &mut chat, &mut state, permissions, &notice, session)?;
        assert_eq!(prompt(&state, "/shared 任务"), "PROJECT-CMD 任务");
        assert_eq!(
            chat.settings.agent.as_ref().expect("project same-name agent refreshed").prompt,
            "PROJECT-ACTIVE",
            "cached global same-name agent is replaced by the trusted project definition"
        );
        assert_eq!(chat.engine.agent().expect("engine agent refreshed").prompt, "PROJECT-ACTIVE");
        assert_eq!(chat.engine.model().name, "project-agent-model", "engine model follows the refreshed agent");

        // The next real model request carries the refreshed project model and prompt,
        // not the cached global model/prompt from the prewarm request.
        let (tx, _rx) = tokio::sync::mpsc::channel::<crate::progress::Event>(64);
        chat.runtime.block_on(chat.engine.turn(&id, "after grant", tx))?;
        let requests = seen.lock().unwrap().clone();
        assert_eq!(requests.len(), 2, "one prewarm and one post-grant request");
        let next = requests.last().expect("model request happened");
        assert_eq!(next["model"], "project-agent-model", "next request uses the refreshed project agent model");
        assert_ne!(next["model"], first["model"], "post-grant model differs from the prewarmed cached model");
        let system = next
            .pointer("/messages/0/content")
            .and_then(|value| value.as_str())
            .expect("system message present");
        assert!(system.contains("PROJECT-ACTIVE"), "next request uses project agent: {system}");
        assert!(!system.contains("GLOBAL-INSTRUCTION"), "cached global agent leaked into next request: {system}");
        stop.store(true, Ordering::Relaxed);
        let _ = server.join();
        Ok(())
    }
    #[test]
    fn terminal53_voice_auto_prefers_ready_native_then_http_without_mirror() -> Result<()> {
        let marker = "LYON_TEST_VOICE_AUTO25";
        if std::env::var_os(marker).is_none() {
            use std::io::{Read, Write};
            use std::net::TcpListener;
            use std::sync::{
                Arc,
                atomic::{AtomicBool, Ordering},
            };
            let root = std::env::temp_dir().join(format!("lyon-voice-auto-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            voice_child_dirs(&root);
            let log_path = root.join("mirror.log");
            let listener = TcpListener::bind("127.0.0.1:0")?;
            let mirror_url = format!("http://{}", listener.local_addr()?);
            listener.set_nonblocking(true)?;
            let stop = Arc::new(AtomicBool::new(false));
            let stopped = stop.clone();
            let log_thread = log_path.clone();
            let server = std::thread::spawn(move || {
                while !stopped.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let mut buf = [0u8; 1024];
                            let n = stream.read(&mut buf).unwrap_or(0);
                            let line = String::from_utf8_lossy(&buf[..n]).lines().next().unwrap_or("").to_owned();
                            if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(&log_thread) {
                                let _ = writeln!(file, "{line}");
                            }
                            let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(std::time::Duration::from_millis(2));
                        }
                        Err(_) => break,
                    }
                }
            });
            let status = {
                let mut command = voice_child_command(
                    "terminal53_voice_auto_prefers_ready_native_then_http_without_mirror",
                    marker,
                    &root,
                    true,
                )?;
                command
                    .env("LYON_VOICE_MIRROR", &mirror_url)
                    .env("LYON_VOICE_SKIP_GITEE", "1")
                    .status()?
            };
            stop.store(true, Ordering::Relaxed);
            let _ = server.join();
            let mirror_requests = std::fs::read_to_string(&log_path).unwrap_or_default();
            let _ = std::fs::remove_dir_all(&root);
            assert!(status.success(), "auto child exited with {status}");
            assert!(mirror_requests.trim().is_empty(), "auto recording touched mirror: {mirror_requests:?}");
            return Ok(());
        }
        use crate::voice::VoiceConfig;
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        let root = std::path::PathBuf::from(std::env::var_os(marker).expect("isolated root"));
        let mirror_log = root.join("mirror.log");
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
        let listener = rt.block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
        let addr = listener.local_addr()?;
        let http_hits = Arc::new(AtomicUsize::new(0));
        async fn stt_handler(
            hits: axum::extract::State<Arc<AtomicUsize>>,
        ) -> (axum::http::StatusCode, axum::Json<serde_json::Value>) {
            hits.0.fetch_add(1, Ordering::SeqCst);
            (
                axum::http::StatusCode::OK,
                axum::Json(serde_json::json!({"text": "AUTO-HTTP-OK", "language": "en"})),
            )
        }
        let stt_app = axum::Router::new()
            .route("/v1/audio/transcriptions", axum::routing::post(stt_handler))
            .with_state(http_hits.clone());
        let stt_server = rt.spawn(async move {
            let _ = axum::serve(listener, stt_app).await;
        });
        let sr = 16_000usize;
        let speech = || {
            let mut samples = vec![0i16; sr];
            for i in 0..sr {
                let t = i as f32 / sr as f32;
                let voice = 0.25 * (2.0 * std::f32::consts::PI * 440.0 * t).sin();
                let rumble = 0.05 * (2.0 * std::f32::consts::PI * 30.0 * t).sin();
                samples.push(((voice + rumble) * 32767.0) as i16);
            }
            samples.extend(std::iter::repeat_n(0i16, sr));
            samples
        };
        let cfg = VoiceConfig {
            source: String::new(),
            base_url: String::new(),
            backend: "local".into(),
            local_engine: "auto".into(),
            local_http_url: format!("http://{addr}/v1/audio/transcriptions"),
            language: "en".into(),
            ..Default::default()
        };
        assert!(voice_capture_ready(&cfg, None), "auto local HTTP is ready before setup gate");
        let first = rt.block_on(crate::voice::transcribe_pcm(speech(), &cfg, None, None))?;
        assert_eq!(first.text, "AUTO-HTTP-OK");
        assert_eq!(first.backend_used, "local-http");
        assert_eq!(http_hits.load(Ordering::SeqCst), 1);
        assert!(
            std::fs::read_to_string(&mirror_log).unwrap_or_default().trim().is_empty(),
            "auto HTTP fallback must not request the mirror: {:?}",
            std::fs::read_to_string(&mirror_log)
        );

        // Ready native assets are tried before the existing HTTP endpoint.
        // The fixture runtime is a POSIX shell script, so this half only runs on Unix;
        // Windows still covers the HTTP fallback above without touching the mirror.
        #[cfg(unix)]
        {
            terminal53_install_voice_fixture("sensevoice-small")?;
            let voice_dir = crate::voice::voice_data_dir();
            let runtime_root = voice_dir.join("runtime/sherpa-onnx-fixture");
            let exe = runtime_root.join("bin/sherpa-onnx-offline");
            std::fs::write(&exe, "#!/bin/sh\nprintf '{\"text\":\"AUTO-NATIVE-OK\",\"lang\":\"en\"}\\n'\n")?;
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755))?;
            }
            assert!(voice_native_ready("sensevoice-small"));
            let second = rt.block_on(crate::voice::transcribe_pcm(speech(), &cfg, None, None))?;
            assert_eq!(second.text, "AUTO-NATIVE-OK", "ready native model wins in auto order");
            assert_eq!(second.backend_used, "native:sensevoice-small");
            assert_eq!(http_hits.load(Ordering::SeqCst), 1, "native success skips HTTP");
            let file_wav = crate::voice::encode_wav(&speech(), sr as u32);
            let from_file = rt.block_on(crate::voice::transcribe_audio_bytes(
                &file_wav,
                "speech.wav",
                "audio/wav",
                1000,
                &cfg,
                None,
                None,
            ))?;
            assert_eq!(from_file.text, "AUTO-NATIVE-OK", "ready native wins for explicit audio files in auto");
            assert_eq!(from_file.backend_used, "native:sensevoice-small");
            assert_eq!(http_hits.load(Ordering::SeqCst), 1, "native file success skips HTTP");
            assert_eq!(std::fs::read_to_string(&mirror_log).unwrap_or_default().trim(), "");
        }
        stt_server.abort();
        rt.shutdown_background();
        Ok(())
    }

    #[test]
    fn terminal53_voice_audio_path_provisions_native_while_microphone_stays_download_free() -> Result<()> {
        let marker = "LYON_TEST_VOICE_AUDIO_PROVISION25";
        if std::env::var_os(marker).is_none() {
            let root = std::env::temp_dir().join(format!("lyon-voice-audio-provision-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            voice_child_dirs(&root);
            let (mirror, stop, server) = voice_loopback_mirror(&root, false)?;
            let status = {
                let mut command = voice_child_command(
                    "terminal53_voice_audio_path_provisions_native_while_microphone_stays_download_free",
                    marker,
                    &root,
                    false,
                )?;
                command.env("LYON_VOICE_MIRROR", &mirror).env("LYON_VOICE_SKIP_GITEE", "1");
                command.status()?
            };
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
            let _ = server.join();
            let _ = std::fs::remove_dir_all(&root);
            assert!(status.success(), "audio provisioning child exited with {status}");
            return Ok(());
        }
        use crate::voice::VoiceConfig;
        let root = std::path::PathBuf::from(std::env::var_os(marker).expect("isolated root"));
        let cfg = VoiceConfig {
            source: "local".into(),
            native_model: "sensevoice-small".into(),
            backend: "local".into(),
            local_engine: "auto".into(),
            language: "en".into(),
            ..Default::default()
        };
        let config = crate::voice::config_path().expect("isolated config path");
        std::fs::create_dir_all(config.parent().unwrap())?;
        cfg.save()?;
        assert!(!voice_native_ready("sensevoice-small"), "no native assets are installed");
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
        let handle = rt.handle().clone();
        let sr = 16_000usize;
        let speech = || {
            let mut samples = vec![0i16; sr];
            for i in 0..sr {
                let t = i as f32 / sr as f32;
                let voice = 0.25 * (2.0 * std::f32::consts::PI * 440.0 * t).sin();
                let rumble = 0.05 * (2.0 * std::f32::consts::PI * 30.0 * t).sin();
                samples.push(((voice + rumble) * 32767.0) as i16);
            }
            samples.extend(std::iter::repeat_n(0i16, sr));
            samples
        };

        // Microphone capture in auto stays download-free when native assets are missing.
        let mic = rt.block_on(crate::voice::transcribe_pcm(speech(), &cfg, None, None));
        assert!(mic.is_err(), "auto microphone capture without a ready local route fails");
        assert!(!voice_native_ready("sensevoice-small"), "microphone path downloaded native assets");
        assert!(crate::voice::sherpa_bin_path().is_none(), "microphone path downloaded the runtime");
        let saved = std::fs::read(&config)?;

        // Explicit /voice <audio-path> keeps legacy auto provisioning.
        std::fs::write(root.join("speech.wav"), crate::voice::encode_wav(&speech(), sr as u32))?;
        let mut out = Screen::new(Vec::new(), true);
        let mut state = State { live: true, ..Default::default() };
        let mut rec = None;
        let mut stt = None;
        let mut live = false;
        let mut tick = 0;
        let mut install = VoiceInstall::default();
        handle_voice_local(
            &mut out,
            &mut state,
            root.as_path(),
            &handle,
            None,
            &mut rec,
            &mut stt,
            &mut live,
            &mut tick,
            &mut install,
            false,
            "speech.wav",
            true,
        )?;
        let task = stt.expect("explicit /voice <audio-path> starts a transcription task");
        let _ = rt.block_on(task);
        assert!(
            voice_native_ready("sensevoice-small"),
            "explicit /voice <audio-path> must provision the native model in auto"
        );
        assert_eq!(std::fs::read(&config)?, saved, "audio path provisioning leaves the voice config untouched");
        let voice_dir = crate::voice::voice_data_dir();
        assert!(
            voice_staging(&voice_dir).is_empty(),
            "audio provisioning leaves no staging: {:?}",
            voice_staging(&voice_dir)
        );
        rt.shutdown_background();
        Ok(())
    }

    #[test]
    fn terminal53_voice_audio_path_auto_uses_working_http_before_mirror_download() -> Result<()> {
        let marker = "LYON_TEST_VOICE_AUDIO_HTTP25";
        if std::env::var_os(marker).is_none() {
            let root = std::env::temp_dir().join(format!("lyon-voice-audio-http-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            voice_child_dirs(&root);
            let log_path = root.join("mirror.log");
            let (mirror, stop, server) = voice_loopback_mirror_logged(&root, &log_path)?;
            let status = {
                let mut command = voice_child_command(
                    "terminal53_voice_audio_path_auto_uses_working_http_before_mirror_download",
                    marker,
                    &root,
                    false,
                )?;
                command.env("LYON_VOICE_MIRROR", &mirror).env("LYON_VOICE_SKIP_GITEE", "1");
                command.status()?
            };
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
            let _ = server.join();
            let mirror_requests = std::fs::read_to_string(&log_path).unwrap_or_default();
            let _ = std::fs::remove_dir_all(&root);
            assert!(status.success(), "audio HTTP child exited with {status}");
            assert!(
                mirror_requests.trim().is_empty(),
                "explicit /voice <audio-path> touched the mirror before working HTTP: {mirror_requests:?}"
            );
            return Ok(());
        }
        use crate::voice::VoiceConfig;
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        let root = std::path::PathBuf::from(std::env::var_os(marker).expect("isolated root"));
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
        let handle = rt.handle().clone();
        let listener = rt.block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
        let addr = listener.local_addr()?;
        let http_hits = Arc::new(AtomicUsize::new(0));
        async fn stt_handler(
            hits: axum::extract::State<Arc<AtomicUsize>>,
        ) -> (axum::http::StatusCode, axum::Json<serde_json::Value>) {
            hits.0.fetch_add(1, Ordering::SeqCst);
            (
                axum::http::StatusCode::OK,
                axum::Json(serde_json::json!({"text": "AUDIO-HTTP-OK", "language": "en"})),
            )
        }
        let app = axum::Router::new()
            .route("/v1/audio/transcriptions", axum::routing::post(stt_handler))
            .with_state(http_hits.clone());
        let server = rt.spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let cfg = VoiceConfig {
            source: "local".into(),
            native_model: "sensevoice-small".into(),
            backend: "local".into(),
            local_engine: "auto".into(),
            local_http_url: format!("http://{addr}/v1/audio/transcriptions"),
            language: "en".into(),
            ..Default::default()
        };
        let config = crate::voice::config_path().expect("isolated config path");
        std::fs::create_dir_all(config.parent().unwrap())?;
        cfg.save()?;
        let saved = std::fs::read(&config)?;
        assert!(!voice_native_ready("sensevoice-small"), "no native assets are installed");
        let sr = 16_000usize;
        let mut samples = vec![0i16; sr];
        for i in 0..sr {
            let t = i as f32 / sr as f32;
            let voice = 0.25 * (2.0 * std::f32::consts::PI * 440.0 * t).sin();
            let rumble = 0.05 * (2.0 * std::f32::consts::PI * 30.0 * t).sin();
            samples.push(((voice + rumble) * 32767.0) as i16);
        }
        samples.extend(std::iter::repeat_n(0i16, sr));
        std::fs::write(root.join("speech.wav"), crate::voice::encode_wav(&samples, sr as u32))?;
        let mut out = Screen::new(Vec::new(), true);
        let mut state = State { live: true, ..Default::default() };
        let mut rec = None;
        let mut stt = None;
        let mut live = false;
        let mut tick = 0;
        let mut install = VoiceInstall::default();
        handle_voice_local(
            &mut out,
            &mut state,
            root.as_path(),
            &handle,
            None,
            &mut rec,
            &mut stt,
            &mut live,
            &mut tick,
            &mut install,
            false,
            "speech.wav",
            true,
        )?;
        let task = stt.expect("explicit /voice <audio-path> starts a transcription task");
        let result = rt.block_on(task)??;
        assert_eq!(result.text, "AUDIO-HTTP-OK");
        assert_eq!(result.backend_used, "local-http");
        assert_eq!(http_hits.load(Ordering::SeqCst), 1);
        assert!(
            !voice_native_ready("sensevoice-small"),
            "working file-path HTTP must run before any missing-native provisioning"
        );
        assert!(crate::voice::sherpa_bin_path().is_none());
        assert!(voice_staging(&crate::voice::voice_data_dir()).is_empty());
        assert_eq!(std::fs::read(&config)?, saved, "HTTP file transcription leaves config untouched");
        server.abort();
        rt.shutdown_background();
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn terminal53_voice_microphone_never_provisions_when_native_assets_vanish() -> Result<()> {
        let marker = "LYON_TEST_VOICE_VANISH25";
        if std::env::var_os(marker).is_none() {
            let root = std::env::temp_dir().join(format!("lyon-voice-vanish-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            voice_child_dirs(&root);
            let (mirror, stop, server) = voice_loopback_mirror(&root, false)?;
            let status = {
                let mut command = voice_child_command(
                    "terminal53_voice_microphone_never_provisions_when_native_assets_vanish",
                    marker,
                    &root,
                    false,
                )?;
                command.env("LYON_VOICE_MIRROR", &mirror).env("LYON_VOICE_SKIP_GITEE", "1");
                command.status()?
            };
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
            let _ = server.join();
            let _ = std::fs::remove_dir_all(&root);
            assert!(status.success(), "asset-vanish child exited with {status}");
            return Ok(());
        }
        use crate::voice::VoiceConfig;
        let cfg = VoiceConfig {
            source: "local".into(),
            native_model: "sensevoice-small".into(),
            backend: "local".into(),
            local_engine: "auto".into(),
            language: "en".into(),
            ..Default::default()
        };
        let config = crate::voice::config_path().expect("isolated config path");
        std::fs::create_dir_all(config.parent().unwrap())?;
        cfg.save()?;
        terminal53_install_voice_fixture("sensevoice-small")?;
        let voice_dir = crate::voice::voice_data_dir();
        let runtime_dir = voice_dir.join("runtime/sherpa-onnx-fixture");
        let ws = runtime_dir.join("bin/sherpa-onnx-offline-websocket-server");
        let script = format!(
            "#!/bin/sh\nrm -rf '{}' '{}'\nexit 1\n",
            voice_dir.join("runtime").display(),
            voice_dir.join("models").display()
        );
        std::fs::write(&ws, script)?;
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&ws, std::fs::Permissions::from_mode(0o755))?;
        }
        assert!(voice_native_ready("sensevoice-small"), "native assets exist before capture starts");
        assert!(crate::voice_daemon::sherpa_ws_server_path().is_some());
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
        let sr = 16_000usize;
        let mut samples = vec![0i16; sr];
        for i in 0..sr {
            let t = i as f32 / sr as f32;
            let voice = 0.25 * (2.0 * std::f32::consts::PI * 440.0 * t).sin();
            let rumble = 0.05 * (2.0 * std::f32::consts::PI * 30.0 * t).sin();
            samples.push(((voice + rumble) * 32767.0) as i16);
        }
        samples.extend(std::iter::repeat_n(0i16, sr));
        let result = rt.block_on(crate::voice::transcribe_pcm(samples, &cfg, None, None));
        assert!(result.is_err(), "capture fails once native assets vanish mid-call");
        assert!(
            !voice_native_ready("sensevoice-small"),
            "microphone path must not re-download native assets after they vanish"
        );
        assert!(crate::voice::sherpa_bin_path().is_none(), "runtime was not re-provisioned");
        assert!(crate::voice::native_model_dir("sensevoice-small").is_none(), "model was not re-provisioned");
        assert!(voice_staging(&voice_dir).is_empty(), "no staging left after vanished assets");
        rt.shutdown_background();
        Ok(())
    }

    #[test]
    fn terminal53_voice_whisper_cli_requires_executable() -> Result<()> {
        if voice_isolated_child(
            "terminal53_voice_whisper_cli_requires_executable",
            "LYON_TEST_VOICE_WHISPER25",
        )? {
            return Ok(());
        }
        use crate::voice::VoiceConfig;
        let root = std::path::PathBuf::from(std::env::var_os("LYON_TEST_VOICE_WHISPER25").expect("isolated root"));
        let model = root.join("ggml-model.bin");
        std::fs::write(&model, b"model")?;
        let cfg = VoiceConfig {
            source: String::new(),
            base_url: String::new(),
            backend: "local".into(),
            local_engine: " Whisper-CLI ".into(),
            local_model_path: model.to_string_lossy().into_owned(),
            ..Default::default()
        };
        assert!(
            !crate::voice::voice_local_capture_ready(&cfg),
            "model file without a whisper-cli executable is not ready"
        );
        assert!(!voice_capture_ready(&cfg, None), "capture preflight requires the executable");
        let config = crate::voice::config_path().expect("isolated config path");
        std::fs::create_dir_all(config.parent().unwrap())?;
        cfg.save()?;
        let before = std::fs::read(&config)?;
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
        let handle = rt.handle().clone();
        let mut state = State { live: true, ..Default::default() };
        let (text, recording, downloading) = terminal53_voice_call("record", true, &mut state, &handle)?;
        assert!(!recording && !downloading, "missing executable does not start capture: {text}");
        assert!(state.picker.is_some(), "missing executable prompts configuration: {text}");
        assert_eq!(std::fs::read(&config)?, before);
        let bin_dir = root.join("emptybin");
        let exe = bin_dir.join(if cfg!(windows) { "whisper-cli.exe" } else { "whisper-cli" });
        std::fs::write(&exe, b"fixture-whisper-cli\n")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755))?;
        }
        assert!(
            crate::voice::voice_local_capture_ready(&cfg),
            "model file plus executable whisper-cli is ready"
        );
        assert!(voice_capture_ready(&cfg, None));
        rt.shutdown_background();
        Ok(())
    }

    #[test]
    fn terminal53_voice_completion_fills_draft_not_picker_query() -> Result<()> {
        use crate::voice::{TranscriptionResult, VoiceConfig};
        let result = TranscriptionResult {
            text: "dictated words".into(),
            raw_text: "dictated words".into(),
            detected_language: "en".into(),
            backend_used: "test".into(),
            audio_ms: 1200,
            stt_ms: 42,
            polished: false,
        };

        // Live completion with autosend off while the voice picker is open.
        let mut state = State {
            live: true,
            draft: "existing".into(),
            cursor: "existing".len(),
            selected: 2,
            ..Default::default()
        };
        let mut picker = voice_config_picker(&VoiceConfig::default(), None);
        picker.query = "whisper".into();
        state.picker = Some(picker);
        let snapshot = |state: &State| {
            let picker = state.picker.as_ref().expect("picker present");
            (picker.kind.clone(), picker.query.clone(), picker.items.clone(), picker.subtitle.clone())
        };
        let before = snapshot(&state);
        apply_live_voice_transcription(&mut state, &result, "✓ 语音识别");
        assert_eq!(state.draft, "existing dictated words", "live completion appends to the draft");
        assert_eq!(state.cursor, state.draft.len());
        assert_eq!(state.selected, 2, "picker selection survives completion");
        assert_eq!(snapshot(&state), before, "picker and its query stay unchanged");
        assert!(
            state.ephemeral_hint.as_ref().is_some_and(|(hint, _)| hint.contains("按 Enter 发送")),
            "live completion still sets its hint"
        );

        // Preview completion with autosend off while the voice picker is open.
        let mut preview = State { live: true, ..Default::default() };
        let mut picker = voice_config_picker(&VoiceConfig::default(), None);
        picker.query = "local".into();
        preview.picker = Some(picker);
        preview.selected = 1;
        let preview_before = snapshot(&preview);
        apply_preview_voice_transcription(&mut preview, &result);
        assert_eq!(preview.draft, "dictated words", "preview completion fills the draft");
        assert_eq!(preview.selected, 1);
        assert_eq!(snapshot(&preview), preview_before, "preview picker and its query stay unchanged");
        assert!(
            preview.ephemeral_hint.as_ref().is_some_and(|(hint, _)| hint.contains("已填入输入框")),
            "preview completion still sets its hint"
        );
        Ok(())
    }

    #[test]
    fn terminal53_voice_escape_dismisses_picker_before_canceling_stt() -> Result<()> {
        use crate::voice::{TranscriptionResult, VoiceConfig};
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
        let handle = rt.handle().clone();
        let gate = std::sync::Arc::new(tokio::sync::Notify::new());
        let waiting = gate.clone();
        let mut stt: Option<tokio::task::JoinHandle<Result<TranscriptionResult>>> = Some(handle.spawn(async move {
            waiting.notified().await;
            Ok(TranscriptionResult {
                text: "late".into(),
                raw_text: "late".into(),
                detected_language: "en".into(),
                backend_used: "test".into(),
                audio_ms: 0,
                stt_ms: 0,
                polished: false,
            })
        }));
        let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        let mut state = State { live: true, ..Default::default() };
        let mut picker = voice_config_picker(&VoiceConfig::default(), None);
        picker.query = "model".into();
        state.picker = Some(picker);
        state.selected = 1;
        assert!(
            !voice_esc_cancels(&state, true, &esc),
            "Esc with the voice picker open dismisses the picker first"
        );
        let action = state.key(esc);
        assert!(matches!(action, Action::None));
        assert!(state.picker.is_none(), "voice picker dismissed");
        assert!(
            stt.is_some() && !stt.as_ref().unwrap().is_finished(),
            "pending transcription survives picker dismissal"
        );

        // Without a picker, Esc keeps its normal cancel behavior.
        assert!(voice_esc_cancels(&state, true, &esc));
        if voice_esc_cancels(&state, true, &esc)
            && let Some(task) = stt.take()
        {
            task.abort();
        }
        assert!(stt.is_none(), "Esc without a picker cancels pending transcription");
        assert!(!voice_esc_cancels(&State::default(), false, &esc), "idle Esc is unchanged");

        // Normal autosend conditions are preserved.
        let autosend = VoiceConfig { autosend: true, ..Default::default() };
        assert!(voice_completion_autosends(&autosend, false, false, false));
        assert!(!voice_completion_autosends(&autosend, false, true, false), "busy blocks autosend");
        assert!(!voice_completion_autosends(&autosend, false, false, true), "attached peer blocks autosend");
        assert!(voice_completion_autosends(&VoiceConfig::default(), true, false, false), "live mode autosends");
        assert!(!voice_completion_autosends(&VoiceConfig::default(), false, false, false), "autosend off inserts");
        drop(gate);
        rt.shutdown_background();
        Ok(())
    }

    #[test]
    fn terminal53_voice_picker_selection_preserves_draft_cursor_history_after_completion() -> Result<()> {
        if voice_isolated_child(
            "terminal53_voice_picker_selection_preserves_draft_cursor_history_after_completion",
            "LYON_TEST_VOICE_SELECT_DONE25",
        )? {
            return Ok(());
        }
        use crate::voice::{TranscriptionResult, VoiceConfig};
        let config = crate::voice::config_path().expect("isolated config path");
        std::fs::create_dir_all(config.parent().unwrap())?;
        terminal53_install_voice_fixture("sensevoice-small")?;
        write_voice_profile("work", "http://127.0.0.1:9/v1", "gpt-4o-transcribe")?;
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
        let handle = rt.handle().clone();
        let result = |text: &str| TranscriptionResult {
            text: text.into(),
            raw_text: text.into(),
            detected_language: "en".into(),
            backend_used: "test".into(),
            audio_ms: 100,
            stt_ms: 10,
            polished: false,
        };

        // Live completion: transcript is already in the draft while the picker is open.
        let mut live = State { live: true, history: vec!["older".into()], ..Default::default() };
        live.picker = Some(voice_config_picker(&VoiceConfig::default(), None));
        apply_live_voice_transcription(&mut live, &result("live transcript"), "✓ badge");
        assert_eq!(live.draft, "live transcript");
        live.cursor = 5;
        let (command, _) = terminal53_dispatch_voice_picker(
            &mut live,
            "use-local sensevoice-small",
            &handle,
            None,
            Path::new("."),
        )?;
        assert_eq!(command, "/voice use-local sensevoice-small");
        assert_eq!(live.draft, "live transcript", "live selection keeps the completed draft");
        assert_eq!(live.cursor, 5, "live selection keeps the draft cursor");
        assert_eq!(
            live.history,
            vec!["older".to_owned(), "/voice use-local sensevoice-small".to_owned()],
            "history keeps old entries and records the chosen command"
        );
        let saved = VoiceConfig::load();
        assert_eq!((saved.source.as_str(), saved.native_model.as_str()), ("local", "sensevoice-small"));

        // Preview completion: selection takes the same actual key + command path.
        let mut preview = State {
            draft: "preview base".into(),
            cursor: "preview base".len(),
            history: vec!["preview-old".into()],
            ..Default::default()
        };
        preview.picker = Some(voice_config_picker(&VoiceConfig::default(), None));
        apply_preview_voice_transcription(&mut preview, &result("dictation"));
        assert_eq!(preview.draft, "preview base dictation");
        preview.cursor = 4;
        let (command, _) = terminal53_dispatch_voice_picker(
            &mut preview,
            "use-external work",
            &handle,
            None,
            Path::new("."),
        )?;
        assert_eq!(command, "/voice use-external work");
        assert_eq!(preview.draft, "preview base dictation", "preview selection keeps the completed draft");
        assert_eq!(preview.cursor, 4, "preview selection keeps the draft cursor");
        assert_eq!(
            preview.history,
            vec!["preview-old".to_owned(), "/voice use-external work".to_owned()],
            "preview history keeps old entries and records the chosen command"
        );
        let saved = VoiceConfig::load();
        assert_eq!(
            (saved.source.as_str(), saved.external_profile.as_str(), saved.model.as_str()),
            ("external", "work", "gpt-4o-transcribe")
        );
        rt.shutdown_background();
        Ok(())
    }

    #[test]
    fn terminal53_voice_picker_selection_preserves_draft_cursor_history_after_cancellation() -> Result<()> {
        if voice_isolated_child(
            "terminal53_voice_picker_selection_preserves_draft_cursor_history_after_cancellation",
            "LYON_TEST_VOICE_SELECT_CANCEL25",
        )? {
            return Ok(());
        }
        use crate::voice::{TranscriptionResult, VoiceConfig};
        let config = crate::voice::config_path().expect("isolated config path");
        std::fs::create_dir_all(config.parent().unwrap())?;
        terminal53_install_voice_fixture("sensevoice-small")?;
        write_voice_profile("work", "http://127.0.0.1:9/v1", "gpt-4o-transcribe")?;
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
        let handle = rt.handle().clone();
        let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        let pending = |handle: &tokio::runtime::Handle| {
            let gate = std::sync::Arc::new(tokio::sync::Notify::new());
            let waiting = gate.clone();
            let task: tokio::task::JoinHandle<Result<TranscriptionResult>> = handle.spawn(async move {
                waiting.notified().await;
                Ok(TranscriptionResult {
                    text: "late".into(),
                    raw_text: "late".into(),
                    detected_language: "en".into(),
                    backend_used: "test".into(),
                    audio_ms: 0,
                    stt_ms: 0,
                    polished: false,
                })
            });
            (gate, task)
        };

        // Live cancellation: Esc dismisses the picker first, next Esc cancels the STT job.
        let (gate, task) = pending(&handle);
        let mut stt = Some(task);
        let mut live = State {
            live: true,
            draft: "kept live draft".into(),
            cursor: 4,
            history: vec!["before-cancel".into()],
            ..Default::default()
        };
        live.picker = Some(voice_config_picker(&VoiceConfig::default(), None));
        assert!(!voice_esc_cancels(&live, true, &esc));
        assert!(matches!(live.key(esc), Action::None));
        assert!(live.picker.is_none());
        assert!(stt.is_some() && !stt.as_ref().unwrap().is_finished());
        assert!(voice_esc_cancels(&live, true, &esc));
        if let Some(task) = stt.take() {
            task.abort();
        }
        assert!(stt.is_none());
        let mut out = Screen::new(Vec::new(), true);
        let mut rec = None;
        let mut live_mode = false;
        let mut tick = 0;
        let mut install = VoiceInstall::default();
        handle_voice_local(
            &mut out,
            &mut live,
            Path::new("."),
            &handle,
            None,
            &mut rec,
            &mut stt,
            &mut live_mode,
            &mut tick,
            &mut install,
            false,
            "",
            true,
        )?;
        assert!(live.picker.is_some(), "bare /voice reopens the picker after cancellation");
        let (command, _) = terminal53_dispatch_voice_picker(
            &mut live,
            "use-local sensevoice-small",
            &handle,
            None,
            Path::new("."),
        )?;
        assert_eq!(command, "/voice use-local sensevoice-small");
        assert_eq!(live.draft, "kept live draft");
        assert_eq!(live.cursor, 4);
        assert_eq!(
            live.history,
            vec!["before-cancel".to_owned(), "/voice use-local sensevoice-small".to_owned()]
        );

        // Preview cancellation: Esc cancels pending STT, then the reopened picker selection.
        let (gate2, task2) = pending(&handle);
        let mut stt = Some(task2);
        let mut preview = State {
            draft: "kept preview draft".into(),
            cursor: 5,
            history: vec!["preview-before".into()],
            ..Default::default()
        };
        assert!(voice_esc_cancels(&preview, true, &esc));
        if voice_esc_cancels(&preview, true, &esc)
            && let Some(task) = stt.take()
        {
            task.abort();
        }
        assert!(stt.is_none());
        let mut out = Screen::new(Vec::new(), true);
        let mut rec = None;
        let mut live_mode = false;
        let mut tick = 0;
        let mut install = VoiceInstall::default();
        handle_voice_local(
            &mut out,
            &mut preview,
            Path::new("."),
            &handle,
            None,
            &mut rec,
            &mut stt,
            &mut live_mode,
            &mut tick,
            &mut install,
            false,
            "",
            true,
        )?;
        assert!(preview.picker.is_some());
        let (command, _) = terminal53_dispatch_voice_picker(
            &mut preview,
            "use-external work",
            &handle,
            None,
            Path::new("."),
        )?;
        assert_eq!(command, "/voice use-external work");
        assert_eq!(preview.draft, "kept preview draft");
        assert_eq!(preview.cursor, 5);
        assert_eq!(
            preview.history,
            vec!["preview-before".to_owned(), "/voice use-external work".to_owned()]
        );
        let saved = VoiceConfig::load();
        assert_eq!(saved.external_profile, "work");
        drop(gate);
        drop(gate2);
        rt.shutdown_background();
        Ok(())
    }

}
