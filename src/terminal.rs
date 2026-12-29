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
#[cfg(not(windows))]
mod unix_input;

use crate::engine::SandboxChoice;
use crate::commands_catalog::{Catalog, CustomCommand};
use crate::progress::Event as Update;

use crate::render::{ColorTier, Density, Markdown, clip, styled};
use crate::{Result, clean as safe, history};
use connect::{Connect, Outcome, Polled};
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
    ("/later", &["/followup"]),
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
    Steer,
    FollowUp,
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
    (Command::Queue, "/queue", "查看转向与排队；/queue steer [n] 提升为转向；/queue clear 清空"),
    (Command::Steer, "/steer", "运行中转向：/steer <新指令> | mode one|all | clear"),
    (Command::FollowUp, "/later", "排队独立跟进回合（Alt+Enter / Ctrl+Enter）：/later <任务>"),
    (Command::FollowUp, "/followup", "排队独立跟进回合（同 /later）：/followup <任务>"),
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
    QueueFollowUp(String),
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
    ("/steer", &[
        ("mode one", "逐条生效模式（默认，每次检查点注入 1 条转向）"),
        ("mode all", "合并生效模式（每次检查点合并注入全部待生效转向）"),
        ("clear", "清空待生效的运行中转向队列"),
    ]),
    ("/queue", &[
        ("steer", "将队首或第 N 条排队任务提升为当前回合转向：/queue steer [n]"),
        ("clear", "清空排队与待生效转向队列"),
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
    for (j, cell) in dp[0].iter_mut().enumerate() { *cell = j; }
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
                        let word = self.skill_word(index).unwrap_or(skill.dir.as_str());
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
            | Command::FollowUp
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
            | Command::Steer
            | Command::FollowUp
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
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code != KeyCode::Enter {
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
            // Alt+Enter / Ctrl+Enter queues an independent outer follow-up turn.
            KeyCode::Enter
                if key
                    .modifiers
                    .intersects(KeyModifiers::ALT | KeyModifiers::CONTROL) =>
            {
                self.selected = 0;
                self.completed = false;
                self.menu_navigated = false;
                if self.draft.trim().is_empty() {
                    return Action::None;
                }
                self.remember();
                let text = std::mem::take(&mut self.draft);
                self.cursor = 0;
                return Action::QueueFollowUp(text);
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

    fn steerable_prompt(&self) -> Option<String> {
        match self {
            Self::Turn { prompt, .. }
            | Self::Swarm { prompt, .. }
            | Self::Plan { prompt, .. }
            | Self::Boost { prompt, .. } => Some(prompt.clone()),
            Self::Compact { .. } | Self::SideQuestion { .. } | Self::Review { .. } => None,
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
    /// The engine's completion notice: released through the gate at once, so the
    /// last pending fact never outlives the turn.
    Finished,
    Ignore,
}

fn classify(notice: &str) -> Notice {
    if notice.starts_with('✗') { return Notice::Line(safe(notice).trim_end().to_owned()); }
    let notice = safe(notice).replace(['\n', '\t'], " ");
    if notice.starts_with(['☐', '◐', '☑']) {
        Notice::Line(notice.trim_end().to_owned())
    } else if notice.starts_with("Finished after") {
        Notice::Finished
    } else if notice.starts_with("Working ·") {
        Notice::Ignore
    } else { Notice::Status(notice) }
}

fn next_turn_id() -> String {
    static NEXT_TURN_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    format!("turn_{}", NEXT_TURN_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
}

struct Running {
    turn_id: String,
    job: crate::engine::Engine,
    task: tokio::task::JoinHandle<std::result::Result<(), String>>,
    events: tokio::sync::mpsc::Receiver<Update>,
    notices: tokio::sync::mpsc::Receiver<String>,
    approvals: tokio::sync::mpsc::Receiver<crate::engine::Approval>,
    questions: tokio::sync::mpsc::Receiver<crate::engine::Question>,
    started: std::time::Instant,
    status: String,
    /// Per-turn identity and ordering for every event this host publishes.
    envelope: crate::progress::Envelope,
    task_id: String,
    /// Transcript announcements fire only on a changed fact; the timer redraws alone.
    gate: crate::progress::StatusGate,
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
        let steer_pending = self.job.steering().counts().0;
        if steer_pending > 0 {
            if crate::i18n::current() == crate::i18n::Lang::En {
                format!(
                    "{} {}s · {} · steer {} · queued {} · Ctrl+C cancel",
                    spinner(elapsed),
                    elapsed.as_secs(),
                    self.status,
                    steer_pending,
                    queued
                )
            } else {
                format!(
                    "{} {}s · {} · 转向 {} · 排队 {} · Ctrl+C 取消",
                    spinner(elapsed),
                    elapsed.as_secs(),
                    self.status,
                    steer_pending,
                    queued
                )
            }
        } else {
            crate::t!("{} {}s · {} · 排队 {} · Ctrl+C 取消", spinner(elapsed), elapsed.as_secs(), self.status, queued)
        }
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
    chat.start_wakeups();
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
    // End the canceled turn's thought thread after its flush, so the next
    // turn opens a fresh header (same order as a completed turn).
    if discard_tools { attached_turn_done(out, reply)?; } else { reply.finish(out)?; }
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
    // The prompt row opens the task (seq 1) under the session's envelope; the job
    // that runs it continues the same envelope, so its first event is seq 2.
    let head = chat.open_turn(&prompt_copy);
    queue_job(out, chat, schedule, queue, text, |id, prompt| Job::Turn { id, prompt })?;
    sync_session_peer(peer, chat.id.as_deref(), &chat.runtime, out)?;
    if let SessionPeer::Host { broker, .. } = peer {
        if let Some(task_id) = head.task_id {
            broker.publish_stamped(crate::broker::WireEvent::Prompt { text: prompt_copy }, &task_id, head.task_seq);
        } else {
            broker.publish(crate::broker::WireEvent::Prompt { text: prompt_copy });
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SteerOutcome {
    Accepted,
    Closed,
    Failed,
}

fn admit_remote_steer(
    running: Option<&Running>,
    turn_id: &str,
    prompt: String,
    source: Option<lyon_contracts::steering::SteeringSource>,
    priority: Option<lyon_contracts::steering::SteeringPriority>,
    mode: Option<lyon_contracts::steering::DeliveryMode>,
    responder: &crate::broker::SteerResponder,
) -> Option<lyon_contracts::steering::SteerHttpResponse> {
    responder.admit_and_respond(|| {
        let explicit_turn = turn_id != "active";
        let Some(active) = running else {
            if explicit_turn {
                return lyon_contracts::steering::SteerHttpResponse {
                    status: 409,
                    accepted: false,
                    item_id: None,
                    queue_depth: None,
                    fallback: None,
                    error: Some(format!("turn {turn_id} is not active or has already finished")),
                };
            }
            return lyon_contracts::steering::SteerHttpResponse {
                status: 410,
                accepted: false,
                item_id: None,
                queue_depth: None,
                fallback: Some("queue_next_turn".to_owned()),
                error: Some("no active turn".to_owned()),
            };
        };
        if explicit_turn && active.turn_id != turn_id {
            return lyon_contracts::steering::SteerHttpResponse {
                status: 409,
                accepted: false,
                item_id: None,
                queue_depth: Some(active.job.steering().counts().0 as u32),
                fallback: None,
                error: Some(format!(
                    "turn_id mismatch: active={} requested={turn_id}",
                    active.turn_id
                )),
            };
        }
        if active.task.is_finished() || active.job.steering().is_closed() {
            if explicit_turn {
                return lyon_contracts::steering::SteerHttpResponse {
                    status: 409,
                    accepted: false,
                    item_id: None,
                    queue_depth: None,
                    fallback: None,
                    error: Some(format!("turn {turn_id} has already finished")),
                };
            }
            return lyon_contracts::steering::SteerHttpResponse {
                status: 410,
                accepted: false,
                item_id: None,
                queue_depth: None,
                fallback: Some("queue_next_turn".to_owned()),
                error: Some(crate::engine::steering::STEER_CLOSED_ERR.to_owned()),
            };
        }
        if let Some(m) = mode {
            active
                .job
                .set_steer_mode(crate::engine::DeliveryMode::from_contract(m));
        }
        let src = source
            .map(crate::engine::SteeringSource::from_contract)
            .unwrap_or(crate::engine::SteeringSource::Broker);
        let prio = priority
            .map(crate::engine::SteeringPriority::from_contract)
            .unwrap_or(crate::engine::SteeringPriority::UserSteer);
        match active.job.steering().push_with_priority(prompt, prio, src) {
            Ok(item) => {
                let pending = active.job.steering().counts().0;
                lyon_contracts::steering::SteerHttpResponse {
                    status: 200,
                    accepted: true,
                    item_id: Some(item.id),
                    queue_depth: Some(pending as u32),
                    fallback: None,
                    error: None,
                }
            }
            Err(err) if err == crate::engine::steering::STEER_CLOSED_ERR => {
                if explicit_turn {
                    lyon_contracts::steering::SteerHttpResponse {
                        status: 409,
                        accepted: false,
                        item_id: None,
                        queue_depth: None,
                        fallback: None,
                        error: Some(format!("turn {turn_id} has already finished")),
                    }
                } else {
                    lyon_contracts::steering::SteerHttpResponse {
                        status: 410,
                        accepted: false,
                        item_id: None,
                        queue_depth: None,
                        fallback: Some("queue_next_turn".to_owned()),
                        error: Some(err.to_owned()),
                    }
                }
            }
            Err(err) => {
                let pending = active.job.steering().counts().0;
                lyon_contracts::steering::SteerHttpResponse {
                    status: 409,
                    accepted: false,
                    item_id: None,
                    queue_depth: Some(pending as u32),
                    fallback: None,
                    error: Some(err.to_owned()),
                }
            }
        }
    })
}

fn submit_steer(
    out: &mut Screen<impl Write>,
    state: &mut State,
    running: Option<&Running>,
    peer: &mut SessionPeer,
    text: String,
    source: crate::engine::SteeringSource,
    restore_draft_on_err: bool,
) -> Result<SteerOutcome> {
    if let Some(active) = running {
        match active.job.steer(text.clone(), source) {
            Ok(_) => {
                let pending = active.job.steering().counts().0;
                let msg = if crate::i18n::current() == crate::i18n::Lang::En {
                    format!("↪ Queued mid-turn steer (pending {pending}): {}", headline(&text))
                } else {
                    format!("↪ 已加入运行中转向（待生效 {pending}）：{}", headline(&text))
                };
                line(out, &msg)?;
                return Ok(SteerOutcome::Accepted);
            }
            Err(err) if err == crate::engine::steering::STEER_CLOSED_ERR => {
                // Active turn already closed its final checkpoint; caller falls back to next-turn enqueue.
                return Ok(SteerOutcome::Closed);
            }
            Err(err) => {
                if restore_draft_on_err {
                    state.draft = text;
                    state.cursor = state.draft.len();
                }
                failure(out, &format!("转向队列已满或无效（{err}）"))?;
                return Ok(SteerOutcome::Failed);
            }
        }
    }
    if let SessionPeer::Attached { client, remote_busy, .. } = peer
        && *remote_busy
    {
        match client.steer(text.clone()) {
            crate::broker::SteerPostResult::Accepted => {
                let msg = if crate::i18n::current() == crate::i18n::Lang::En {
                    format!("↪ Sent mid-turn steer to host: {}", headline(&text))
                } else {
                    format!("↪ 已向宿主发送运行中转向：{}", headline(&text))
                };
                line(out, &msg)?;
                return Ok(SteerOutcome::Accepted);
            }
            crate::broker::SteerPostResult::Closed => {
                return Ok(SteerOutcome::Closed);
            }
            crate::broker::SteerPostResult::Unsupported => {
                if restore_draft_on_err {
                    state.draft = text;
                    state.cursor = state.draft.len();
                }
                let msg = if crate::i18n::current() == crate::i18n::Lang::En {
                    "Host version does not support mid-turn /steer (HTTP 404); use Alt+Enter or /later to queue a follow-up."
                } else {
                    "宿主版本较旧，不支持运行中转向（HTTP 404）；可用 Alt+Enter 或 /later 排队跟进。"
                };
                line(out, msg)?;
                return Ok(SteerOutcome::Failed);
            }
            crate::broker::SteerPostResult::Rejected
            | crate::broker::SteerPostResult::Disconnected => {
                if restore_draft_on_err {
                    state.draft = text;
                    state.cursor = state.draft.len();
                }
                failure(out, crate::t!("宿主拒绝转向请求或连接已断开；输入已保留，请稍后重试。"))?;
                return Ok(SteerOutcome::Failed);
            }
        }
    }
    Ok(SteerOutcome::Closed)
}

fn promote_queued_to_steer(
    queue: &mut std::collections::VecDeque<Job>,
    index_1based: usize,
    steer_fn: impl FnOnce(String) -> std::result::Result<(), String>,
) -> std::result::Result<(usize, String), String> {
    if queue.is_empty() {
        return Err(crate::t!("队列为空，没有可提升的跟进任务。").to_owned());
    }
    if index_1based == 0 || index_1based > queue.len() {
        return Err(format!("排队编号超出范围（1..={}）。", queue.len()));
    }
    let idx = index_1based - 1;
    let prompt = queue[idx]
        .steerable_prompt()
        .ok_or_else(|| "该排队项不支持提升为转向（仅普通对话 / /plan / /swarm / /boost 可提升）。".to_owned())?;
    steer_fn(prompt.clone())?;
    queue.remove(idx);
    Ok((index_1based, prompt))
}

/// Preserves previously accepted mid-turn steers when a turn exits before consuming them.
/// Inserts them ahead of later outer follow-ups in priority/FIFO order without ever
/// dropping or truncating existing queued items, even when `queue.len() >= 8`.
fn preserve_accepted_steers(
    queue: &mut std::collections::VecDeque<Job>,
    session_id: &str,
    leftovers: Vec<crate::engine::SteeringItem>,
) -> Vec<String> {
    let mut preserved = Vec::with_capacity(leftovers.len());
    for item in leftovers.into_iter().rev() {
        preserved.push(item.text.clone());
        queue.push_front(Job::Turn {
            id: session_id.to_owned(),
            prompt: item.text,
        });
    }
    preserved.reverse();
    preserved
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

/// Shift+Tab (`Action::CycleMode`): the next execution mode, a fresh status
/// line and no unsent preset, which belonged to the mode just left.
fn cycle_mode(out: &mut Screen<impl Write>, chat: &mut crate::Chat, state: &mut State) -> Result<()> {
    chat.settings.select_execution(next_mode(chat.settings.execution));
    chat.engine = chat.engine.clone().options(&chat.settings);
    chat.preset = None;
    state.status.clear();
    state.idle = crate::idle_label(Some(chat));
    line(out, &crate::t!("已切换模式：{}", crate::label(chat.settings.execution)))?;
    Ok(())
}

/// `/goal <目标>`: the goal is queued as one turn like `/plan`; the `-f` files
/// the engine already holds for it are consumed exactly once.
fn goal(
    out: &mut Screen<impl Write>,
    chat: &mut crate::Chat,
    schedule: &mut BoundSchedule,
    queue: &mut std::collections::VecDeque<Job>,
    argument: &str,
) -> Result<()> {
    let task = argument.trim();
    if task.is_empty() { return Err(crate::t!("用法：/goal 目标").into()); }
    if queue.len() >= 8 { return Err(crate::t!("队列已满（8）").into()); }
    let id = get_or_create_session(chat, schedule, task)?;
    user_line(out, &crate::t!("目标：{task}", task = task))?;
    chat.settings.files.clear();
    queue.push_back(Job::Turn { id, prompt: goal_prompt(task) });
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
    let spec = crate::model::detect_effort_spec(model.effective_api(), &model.name, Some(&model.endpoint_scope()), &model.account_scope());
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
        } else if prefix == "default" && rest.split_whitespace().next().is_some_and(|s| s.contains('/')) {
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
        let outcome = crate::commands::schedule(&mut self.inner, runtime, trimmed);
        match &outcome {
            crate::commands::ScheduleOutcome::Added { id, .. } => {
                self.scopes.insert(*id, scope);
            }
            crate::commands::ScheduleOutcome::Cancelled { id, .. } => {
                self.scopes.remove(id);
            }
            crate::commands::ScheduleOutcome::Missing { id, .. } => {
                let before = self.pending.len();
                self.pending.retain(|(pending_id, _, pending_scope)| {
                    pending_id != id || pending_scope != &scope
                });
                if self.pending.len() < before {
                    return crate::commands::cancelled_text(*id);
                }
            }
            crate::commands::ScheduleOutcome::Listed(_) | crate::commands::ScheduleOutcome::Usage(_) => {}
        }
        outcome.text().to_owned()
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
/// running, the new model is handed off to apply at the next request boundary rather
/// than splitting an in-flight response.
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
    if running { line(out, crate::t!("已切换模型。新模型将在当前请求结束后的下一个请求边界生效，当前请求不会中途截断。按 Ctrl+C 可取消当前任务。"))?; }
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
        if connect::is_discovery_auth_error(&error) {
            failure(
                out,
                &crate::t!(
                    "鉴权失败（{error}）：API Key 无效或与接口地址不匹配，按 Esc 返回重填。",
                    error = error
                ),
            )?;
        } else {
            failure(out, &crate::t!("发现模型失败：{error}；可直接输入模型 ID 保存。", error = error))?;
        }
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
    #[cfg(not(windows))]
    let mut input = unix_input::Input::default();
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
    let mut voice_rec_tts_epoch: u64 = crate::voice_daemon::tts_epoch();
    let mut voice_stt_tts_epoch: u64 = voice_rec_tts_epoch;
    let mut voice_stt: Option<tokio::task::JoinHandle<Result<crate::voice::TranscriptionResult>>> = None;
    let mut voice_preview: Option<PendingVoiceTick> = None;
    let mut voice_partial = String::new();
    let mut voice_draft_base: Option<String> = None;
    let mut voice_gate = VoiceTranscriptGate::default();
    let mut voice_stt_token: u64 = 0;
    let mut voice_last_preview = std::time::Instant::now();
    // Streaming session: clauses frozen on VAD pauses + live tail preview.
    let mut voice_stream = crate::voice::StreamSession::default();
    let mut voice_stream_on = false;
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
        let mut remote_cancel = false;
        if let SessionPeer::Host { broker, pending_approval_id, pending_question_id } = &mut peer {
            while let Some(cmd) = broker.try_recv() {
                match cmd {
                    crate::broker::RemoteCommand::Submit { prompt } => {
                        close_menu(&mut out, &mut state)?;
                        out.restore()?;
                        reply.finish(&mut out)?;
                        if queue.len() < 8 {
                            let prompt_copy = prompt.clone();
                            let head = chat.open_turn(&prompt_copy);
                            queue_job(&mut out, chat, &mut schedule, &mut queue, prompt, |id, prompt| {
                                Job::Turn { id, prompt }
                            })?;
                            if let Some(task_id) = head.task_id {
                                broker.publish_stamped(
                                    crate::broker::WireEvent::Prompt { text: prompt_copy },
                                    &task_id,
                                    head.task_seq,
                                );
                            } else {
                                broker.publish(crate::broker::WireEvent::Prompt { text: prompt_copy });
                            }
                            redraw = true;
                        }
                    }
                    crate::broker::RemoteCommand::Steer {
                        turn_id,
                        prompt,
                        source,
                        priority,
                        mode,
                        reply: steer_reply,
                    } => {
                        if steer_reply.is_closed() {
                            continue;
                        }
                        close_menu(&mut out, &mut state)?;
                        out.restore()?;
                        reply.finish(&mut out)?;
                        if let Some(resp) = admit_remote_steer(
                            running.as_ref(),
                            &turn_id,
                            prompt.clone(),
                            source,
                            priority,
                            mode,
                            &steer_reply,
                        ) {
                            if resp.accepted {
                                if let Some(active) = &running {
                                    let pending = active.job.steering().counts().0;
                                    let msg = format!("↪ 远端转向已加入（待生效 {pending}）：{}", headline(&prompt));
                                    line(&mut out, &msg)?;
                                    state.status = active.status_label(queue.len());
                                    broker.publish(crate::broker::WireEvent::State {
                                        status: state.status.clone(),
                                        queued: queue.len(),
                                        busy: true,
                                    });
                                    redraw = true;
                                }
                            } else if resp.status == 409 && let Some(err) = resp.error {
                                let msg = format!("转向请求被拒绝：{err}");
                                failure(&mut out, &msg)?;
                                broker.publish(crate::broker::WireEvent::Error { text: msg });
                            }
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
                            Some(&chat.settings.model.endpoint_scope()),
                            &chat.settings.model.account_scope(),
                        );
                        if spec.is_configurable() {
                            chat.settings.effort = spec.clamp(effort);
                            chat.settings.model.explicit_off = effort == crate::Effort::None;
                            chat.engine = chat.engine.clone().options(&chat.settings);
                            state.idle = idle_status(crate::idle_label(Some(chat)), &chat.settings.sandbox_status());
                            redraw = true;
                        }
                    }
                    // A remote `Cancel` takes the same path as the local Ctrl+C:
                    // the turn's pending thought header and tool batch, the page's
                    // turn state and the board all end with the turn, and the
                    // host publishes `TurnDone` exactly once.
                    crate::broker::RemoteCommand::Cancel => {
                        remote_cancel = true;
                        break;
                    }
                }
            }
        }
        if remote_cancel {
            cancel_turn(&mut out, chat, &mut running, &mut reply, &mut state, &mut peer, true)?;
            redraw = true;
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
                    crate::broker::WireEvent::Subagents { snapshots, queued } => {
                        redraw |= state.activity.sync_agents(&snapshots, queued);
                        redraw |= state.board.update(snapshots.clone());
                        redraw |= state.board.set_queued(queued);
                        let titles = snapshots
                            .iter()
                            .filter(|s| s.status == "running")
                            .map(|s| s.role.clone())
                            .collect();
                        redraw |= state.set_running_agent_titles(titles);
                        let counts = (
                            queued,
                            snapshots.iter().filter(|s| s.status == "done").count(),
                        );
                        redraw |= state.agent_counts != counts;
                        state.agent_counts = counts;
                    }
                    crate::broker::WireEvent::State { status, queued: _, busy } => {
                        attached_remote_state(&mut out, &mut state, remote_busy, remote_status, status, busy);
                    }
                    crate::broker::WireEvent::ApprovalRequested { id, name, summary, rule, once_only, sandbox_choice } => {
                        *pending_approval_id = Some(id);
                        to_bottom(&mut out, &mut state)?;
                        if sandbox_choice.is_required() {
                            state.clear_approval();
                            line(&mut out, rule_book::local("请在主终端确认无沙箱运行", "Review this unsandboxed command in the host terminal"))?;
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
                        state.activity.clear_tools();
                        state.set_running_agent_titles(Vec::new());
                        state.agent_counts = (0, 0);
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
            state.board = board::Board::default();
            state.activity.clear_tools();
            state.set_running_agent_titles(Vec::new());
            state.agent_counts = (0, 0);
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
                    Notice::Status(status) => {
                        // Status text is the local timer/status label: always kept for the
                        // redraw, never broadcast as a semantic event on its own. The
                        // transcript announcement goes through the gate below, which sees
                        // the full label (status, tool, queue) on every loop pass.
                        active.status = status.clone();
                    }
                    Notice::Finished => {
                        // Completion is a fact of its own and never waits for the
                        // interval; whatever was pending is dropped with the turn.
                        if let Some(fact) = active.gate.poll(std::time::Instant::now(), &notice, true)
                            && notes.last() != Some(&fact)
                        {
                            notes.push(fact);
                        }
                    }
                    Notice::Ignore => (),
                }
            }
            // The gate is the only path from status text to the transcript. It is
            // polled on every pass with the label currently on screen (status, tool
            // and queue, without the timer or spinner): a changed fact inside the
            // quiet interval is held and the tick on a later pass releases it, so a
            // pending fact can never stay silent. An unchanged fact is silent.
            if !finished {
                let label = active.status_label(queue.len());
                if let Some(fact) = active.gate.poll(std::time::Instant::now(), &label, false)
                    && notes.last() != Some(&fact)
                {
                    notes.push(fact);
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
                        let stamp = active.envelope.stamp();
                        broker.publish_stamped(crate::broker::WireEvent::Progress(event.clone()), &active.task_id, stamp.task_seq);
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
                // A finished turn ends its thought thread too: the next turn's first
                // `Thinking` opens a new header instead of continuing the old one
                // silently (or hiding it behind the previous turn's header).
                attached_turn_done(&mut out, &mut reply)?;
                let mut active = running.take().unwrap();
                let mut history = Vec::new();
                let elapsed_secs = active.started.elapsed().as_secs_f64();
                match chat.runtime.block_on(&mut active.task) {
                    Ok(Ok(())) => {
                        history = active.job.agent_snapshots();
                        let spoken_reply = reply.take_spoken();
                        let vcfg = crate::voice::VoiceConfig::load();
                        if vcfg.speak_replies && !spoken_reply.is_empty() {
                            if voice_live {
                                if let Some(rec) = voice_rec.take() {
                                    rec.cancel();
                                }
                                cancel_voice_streaming(&mut voice_stream_on, &mut voice_stream, &mut voice_partial, &mut voice_preview);
                                restore_voice_draft_base(&mut state, &mut voice_draft_base);
                            }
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
                        let footer = if history.is_empty() { footer } else {
                            let n = history.len();
                            let suffix = if crate::i18n::current() == crate::i18n::Lang::En {
                                format!(" · {n} subagents (Ctrl+A)")
                            } else {
                                format!(" · 子代理 {n} (Ctrl+A)")
                            };
                            // Keep the rule line first; the suffix joins the stats line.
                            match footer.rsplit_once('\n') {
                                Some((rule, stats)) => format!("{rule}\n{stats}{suffix}"),
                                None => format!("{footer}{suffix}"),
                            }
                        };
                        let footer=crate::render::paint(&footer,1,out.color);
                        transcript(&mut out,&footer)?;
                        }
                    }
                    Ok(Err(error)) => peer.report_error(&mut out, error)?,
                    Err(error) => peer.report_error(&mut out, error.to_string())?,
                }
                peer.finish_turn(&mut state, history);
                let leftovers = active.job.steering().close_and_drain_remaining();
                if !leftovers.is_empty() {
                    let seed = leftovers[0].text.clone();
                    if let Ok(id) = get_or_create_session(chat, &mut schedule, &seed) {
                        let preserved = preserve_accepted_steers(&mut queue, &id, leftovers);
                        for prompt in preserved {
                            user_line(&mut out, &prompt)?;
                            if let SessionPeer::Host { broker, .. } = &peer {
                                broker.publish(crate::broker::WireEvent::Prompt { text: prompt });
                            }
                        }
                    }
                }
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
        let is_attached = matches!(peer, SessionPeer::Attached { .. });
        if let Some(active) = &running {
            let counts = active.job.agent_counts();
            let snaps = active.job.agent_snapshots();
            redraw |= state.activity.sync_agents(&snaps, counts.0);
            redraw |= state.board.update(snaps.clone());
            redraw |= state.board.set_queued(counts.0);
            if state.turn_active && state.activity.has_subagents() {
                // Elapsed times and counts must keep ticking while agents are live.
                redraw = true;
            }
            if let SessionPeer::Host { broker, .. } = &peer
                && broker.publish_subagents(&snaps, counts.0)
            {
                redraw = true;
            }
        } else if !is_attached {
            state.activity.sync_agents(&[], 0);
            if let SessionPeer::Host { broker, .. } = &peer {
                broker.publish_subagents(&[], 0);
            }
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
        if !is_attached {
            let titles = running.as_ref().map(|active| active.job.running_agent_titles()).unwrap_or_default();
            redraw |= state.set_running_agent_titles(titles);
            let counts = running.as_ref().map(|active| active.job.agent_counts()).unwrap_or_default();
            redraw |= counts != state.agent_counts;
            state.agent_counts = counts;
        }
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
        // A stream cannot outlive its recorder. Disabling live mode (or any other
        // path that drops the recorder outside the capture loop) must reset the
        // streaming session and abort its pending preview here, otherwise the next
        // recording inherits stale clauses and cursor offsets.
        if voice_stream_orphaned(voice_rec.is_some(), voice_stream_on) {
            cancel_voice_streaming(&mut voice_stream_on, &mut voice_stream, &mut voice_partial, &mut voice_preview);
            restore_voice_draft_base(&mut state, &mut voice_draft_base);
            input_changed = true;
        }
        if let Some(ref rec) = voice_rec {
            if !voice_stream_on {
                voice_stream_on = true;
                if voice_draft_base.is_none() {
                    voice_draft_base = Some(state.draft.clone());
                }
                voice_rec_tts_epoch = crate::voice_daemon::tts_epoch();
                voice_stream = crate::voice::StreamSession::default();
            }
            if let Some(err) = rec.failed() {
                if let Some(r) = voice_rec.take() { r.cancel(); }
                voice_gate.cancel();
                cancel_voice_streaming(&mut voice_stream_on, &mut voice_stream, &mut voice_partial, &mut voice_preview);
                restore_voice_draft_base(&mut state, &mut voice_draft_base);
                voice_live = false;
                if running.is_none() { state.status.clear(); }
                out.restore()?;
                failure(&mut out, &err)?;
                redraw = true;
            } else if rec.auto_stopped() {
                let r = voice_rec.take().unwrap();
                voice_partial.clear();
                voice_stream_on = false;
                let cfg = crate::voice::VoiceConfig::load();
                let model = chat.engine.model();
                let ws = chat.settings.root.clone();
                match r.finish() {
                    Ok(samples) if voice_stop_action(voice_stream.committed_count(), voice_preview.is_some()) == VoiceStopAction::FinalizeStream => {
                        state.status = format!("◌ 正在收尾语音识别 [{}]… (Esc 取消)", cfg.lang_badge());
                        let cfg2 = cfg.clone();
                        let pending = voice_preview.take();
                        let session = std::mem::take(&mut voice_stream);
                        voice_stt_tts_epoch = voice_rec_tts_epoch;
                        voice_stt_token = voice_gate.issue();
                        voice_stt = Some(chat.runtime.spawn(async move {
                            voice_stream_finish(session, pending, samples, cfg2, Some(model), Some(ws)).await
                        }));
                    }
                    Ok(samples) => {
                        state.status = format!("◌ 正在极速识别语音 [{}]… (Esc 取消)", cfg.lang_badge());
                        cancel_voice_streaming(&mut voice_stream_on, &mut voice_stream, &mut voice_partial, &mut voice_preview);
                        voice_stt_tts_epoch = voice_rec_tts_epoch;
                        voice_stt_token = voice_gate.issue();
                        voice_stt = Some(chat.runtime.spawn(async move {
                            crate::voice::transcribe_pcm(samples, &cfg, Some(&model), Some(&ws)).await
                        }));
                    }
                    Err(e) => {
                        voice_gate.cancel();
                        cancel_voice_streaming(&mut voice_stream_on, &mut voice_stream, &mut voice_partial, &mut voice_preview);
                        restore_voice_draft_base(&mut state, &mut voice_draft_base);
                        if running.is_none() { state.status.clear(); }
                        out.restore()?;
                        failure(&mut out, &e.to_string())?;
                    }
                }
                redraw = true;
            } else {
                // Harvest a completed streaming tick (~100-350ms warm daemon): the
                // session comes back with the step, a frozen clause starts its
                // Layer 2 polish task, and the live preview feeds barge-in.
                if voice_preview.as_ref().is_some_and(|(task, _)| task.is_finished()) {
                    let (task, _guard) = voice_preview.take().unwrap();
                    if let Ok((session, step)) = chat.runtime.block_on(task) {
                        voice_stream = session;
                        if let Some(step) = step {
                            if let Some(failed) = step.fallback {
                                // A clause the warm path gave up on: the full engine
                                // fills its placeholder in the background.
                                let cfg = crate::voice::VoiceConfig::load();
                                let handle = spawn_clause_fallback(chat.runtime.clone(), failed.pcm.clone(), &cfg, Some(&chat.engine.model()), Some(&chat.settings.root));
                                voice_stream.attach_fallback_with_audio(failed.index, handle, failed.pcm);
                            }
                            if let Some(clause) = step.committed_now {
                                voice_partial = voice_stream.committed_text();
                                apply_voice_live_draft(&mut state, voice_draft_base.as_deref(), &voice_partial);
                                let cfg = crate::voice::VoiceConfig::load();
                                let active_model = chat.engine.model();
                                if crate::voice::polish_allowed(&cfg, &active_model)
                                    && let Ok(client) = active_model
                                        .configure_client(
                                            reqwest::Client::builder()
                                                .timeout(std::time::Duration::from_secs(30)),
                                        )
                                        .build()
                                {
                                    let model = active_model;
                                    let ws = chat.settings.root.clone();
                                    let epoch = crate::voice::current_policy_epoch();
                                    let h = chat.runtime.spawn(async move {
                                        crate::voice::polish_clause_async_at(&client, &model, &clause, &cfg, Some(&ws), epoch).await
                                    });
                                    voice_stream.attach_polish(Some(h));
                                }
                            } else if let Some(partial) = step.preview {
                                // Instant barge-in detection on live partial stream!
                                if matches!(crate::desktop::match_reflex(&partial), Some(crate::desktop::ReflexIntent::BargeInStop))
                                    && (running.is_some() || peer.remote_busy() || crate::voice_daemon::is_speaking())
                                {
                                    crate::voice_daemon::stop_speaking();
                                    if running.is_some() || peer.remote_busy() {
                                        cancel_turn(&mut out, chat, &mut running, &mut reply, &mut state, &mut peer, true)?;
                                    }
                                    if let Some(r) = voice_rec.take() { r.cancel(); }
                                    cancel_voice_streaming(&mut voice_stream_on, &mut voice_stream, &mut voice_partial, &mut voice_preview);
                                    restore_voice_draft_base(&mut state, &mut voice_draft_base);
                                    out.restore()?;
                                    line(&mut out, "⚡ 语音打断：已立即停止当前任务与播报。")?;
                                    redraw = true;
                                    continue;
                                }
                                // The uncommitted tail is its own clause: join it like one, so an
                                // English committed clause and an English partial never glue
                                // together (`maximum` + `value` must stay two words).
                                voice_partial = crate::voice::join_clauses(&[voice_stream.committed_text(), partial]);
                                apply_voice_live_draft(&mut state, voice_draft_base.as_deref(), &voice_partial);
                            }
                        }
                    }
                }
                // Real-time streaming: every PREVIEW_INTERVAL_MS only the
                // uncommitted tail is decoded (warm daemon, non-blocking); a
                // VAD pause or a max-length clause freezes the text and
                // advances the cursor so it is never decoded again. The decode
                // runs as a task so this loop (and its barge-in handling) never
                // blocks on it; the session travels with the task and comes
                // back when it is harvested above.
                let cfg = crate::voice::VoiceConfig::load();
                if cfg.streaming_subtitles
                    && voice_preview.is_none()
                    && voice_last_preview.elapsed() >= std::time::Duration::from_millis(crate::voice::PREVIEW_INTERVAL_MS)
                    && let Some((_, tail)) = rec.snapshot_pcm_from(voice_stream.cursor(), 0)
                {
                    voice_last_preview = std::time::Instant::now();
                    let pcfg = cfg.clone();
                    let mut session = std::mem::take(&mut voice_stream);
                    // `voice_stream` is a fresh default until the task is harvested;
                    // nothing reads it in between (the stop paths wait for the task).
                    voice_preview = Some(spawn_voice_preview(&chat.runtime, async move {
                        let step = session.tick(&tail, |pcm| async move {
                            crate::voice_daemon::preview_partial_warm(&pcm, crate::voice::SAMPLE_RATE, &pcfg).await
                        }).await;
                        (session, step)
                    }));
                }
                voice_tick = voice_tick.wrapping_add(1);
                let secs = rec.elapsed_ms() as f32 / 1000.0;
                let vu = crate::voice::vu_meter(rec.level(), voice_tick);
                let mode_tag = if voice_live { "LIVE" } else { "录音中" };
                let sub_snip = if voice_partial.is_empty() {
                    String::new()
                } else {
                    let tail: String = voice_partial.chars().rev().take(48).collect::<String>().chars().rev().collect();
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
            if !voice_gate.accepts(voice_stt_token) {
                if running.is_none() { state.status.clear(); }
            } else {
            restore_voice_draft_base(&mut state, &mut voice_draft_base);
            if running.is_none() { state.status.clear(); }
            let cfg = crate::voice::VoiceConfig::load();
            let mut voice_enqueued = false;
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
                    // A transcript with missing clauses is incomplete: acting on
                    // it (a desktop reflex) or sending it without the user reading
                    // the notice would act on speech that was never heard. The
                    // text goes to the draft for confirmation instead.
                    let incomplete = res.notice.is_some();
                    let overlapped_tts = voice_live
                        && voice_capture_overlapped_tts(
                            voice_stt_tts_epoch,
                            crate::voice_daemon::tts_epoch(),
                        );
                    let reflex = if voice_reflex_allowed_for_capture(&cfg, voice_live, incomplete, overlapped_tts) {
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
                            cancel_voice_streaming(&mut voice_stream_on, &mut voice_stream, &mut voice_partial, &mut voice_preview);
                            restore_voice_draft_base(&mut state, &mut voice_draft_base);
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
                                        if voice_live {
                                            if let Some(rec) = voice_rec.take() {
                                                rec.cancel();
                                            }
                                            cancel_voice_streaming(&mut voice_stream_on, &mut voice_stream, &mut voice_partial, &mut voice_preview);
                                            restore_voice_draft_base(&mut state, &mut voice_draft_base);
                                        }
                                        crate::voice_daemon::speak_async(&outcome.summary);
                                    }
                                }
                                Err(e) => failure(&mut out, &format!("反射执行失败（{}）：{e}", res.text))?,
                            }
                        }
                        None if overlapped_tts => {
                            // Unconditionally discard captures overlapping reply TTS regardless
                            // of text length (never trigger reflex, busy steer, idle autosend, or draft).
                        }
                        None => {
                            let turn_busy = running.is_some() || peer.remote_busy();
                            let tts_speaking = crate::voice_daemon::is_speaking();
                            let echo_ms = if tts_speaking {
                                Some(0)
                            } else {
                                crate::voice_daemon::ms_since_tts_stop()
                            };
                            if voice_live && turn_busy && !incomplete {
                                crate::voice_daemon::stop_speaking();
                                if voice_live_should_steer(voice_live, turn_busy, incomplete, overlapped_tts, &res.text, echo_ms) {
                                    out.restore()?;
                                    let shown = res.notice.as_deref().map(|n| format!("{} {n}", res.text)).unwrap_or_else(|| res.text.clone());
                                    line(&mut out, &format!("{badge} · 🎙 {shown}"))?;
                                    match submit_steer(
                                        &mut out,
                                        &mut state,
                                        running.as_ref(),
                                        &mut peer,
                                        res.text.clone(),
                                        crate::engine::SteeringSource::Voice,
                                        false,
                                    )? {
                                        SteerOutcome::Accepted => {
                                            if let Some(active) = &running {
                                                state.status = active.status_label(queue.len());
                                            }
                                        }
                                        SteerOutcome::Closed => {
                                            enqueue(&mut out, &mut state, chat, &mut schedule, &mut queue, &mut peer, res.text)?;
                                            voice_enqueued = true;
                                        }
                                        SteerOutcome::Failed => {}
                                    }
                                }
                            } else if voice_idle_should_autosend(
                                &cfg,
                                voice_live,
                                running.is_some(),
                                peer.is_attached(),
                                incomplete,
                                &res.text,
                                tts_speaking,
                                overlapped_tts,
                                echo_ms,
                            ) {
                                out.restore()?;
                                let shown = res.notice.as_deref().map(|n| format!("{} {n}", res.text)).unwrap_or_else(|| res.text.clone());
                                line(&mut out, &format!("{badge} · {shown}"))?;
                                enqueue(&mut out, &mut state, chat, &mut schedule, &mut queue, &mut peer, res.text)?;
                                voice_enqueued = true;
                            } else if !(voice_live && (tts_speaking || overlapped_tts || is_voice_echo_artifact(&res.text, echo_ms))) {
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
            // In continuous `/voice live` mode, immediately rearm mic (idle or busy) when TTS
            // is silent and past the acoustic echo-guard window so continuous mid-turn voice
            // steering works for multiple consecutive instructions without falling back to draft.
            if voice_live_can_rearm(
                voice_live,
                voice_rec.is_some(),
                voice_stt.is_some(),
                state.has_modal_or_menu(),
                crate::voice_daemon::is_speaking(),
                crate::voice_daemon::ms_since_tts_stop(),
            ) {
                if voice_capture_ready(&cfg, Some(&chat.engine.model()))
                    && let Ok(rec) = crate::voice::LiveRecorder::start(&cfg)
                {
                    voice_tick = 0;
                    cancel_voice_streaming(&mut voice_stream_on, &mut voice_stream, &mut voice_partial, &mut voice_preview);
                    restore_voice_draft_base(&mut state, &mut voice_draft_base);
                    voice_rec = Some(rec);
                } else {
                    voice_live = false;
                }
            }
            redraw = true;
            if voice_enqueued {
                input_changed = true;
                continue;
            }
            }
        }
        // Continuous `/voice live` auto-rearm (both busy mid-turn steering and idle) once TTS
        // finishes and the acoustic echo-guard window clears.
        if voice_live_can_rearm(
            voice_live,
            voice_rec.is_some(),
            voice_stt.is_some(),
            state.has_modal_or_menu(),
            crate::voice_daemon::is_speaking(),
            crate::voice_daemon::ms_since_tts_stop(),
        ) {
            let cfg = crate::voice::VoiceConfig::load();
            if !voice_capture_ready(&cfg, Some(&chat.engine.model())) {
                voice_live = false;
            } else if let Ok(rec) = crate::voice::LiveRecorder::start(&cfg) {
                voice_tick = 0;
                cancel_voice_streaming(&mut voice_stream_on, &mut voice_stream, &mut voice_partial, &mut voice_preview);
                restore_voice_draft_base(&mut state, &mut voice_draft_base);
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
                && !state.update.prompting()
                && !state.board.active()
                && !state.activity.has_subagents();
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
        input.guard(state.approval.is_some() || state.question.is_some() || state.update.prompting());
        let Some(event) = input.next(wait)? else {
            continue;
        };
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
            // stops/restarts it or opens another recording. Enter finishes, Esc cancels
            // the recording or a pending transcription, unless a dialog owns the key.
            Event::Key(key)
                if voice_capture_key_action(&state, &key, voice_rec.is_some(), voice_stt.is_some()).is_some() =>
            {
                let outcome = handle_voice_key_event(
                    &mut state,
                    &key,
                    &mut voice_rec,
                    voice_stt.is_some(),
                    &mut voice_draft_base,
                    &mut voice_gate,
                );
                match outcome {
                    VoiceKeyOutcome::Consumed | VoiceKeyOutcome::NotHandled => {}
                    VoiceKeyOutcome::CancelledRecording => {
                        crate::voice_daemon::stop_speaking();
                        cancel_voice_streaming(&mut voice_stream_on, &mut voice_stream, &mut voice_partial, &mut voice_preview);
                        voice_live = false;
                        if running.is_none() { state.status.clear(); }
                        out.restore()?;
                        line(&mut out, "已取消语音录音（已退出连续语音模式）。")?;
                        input_changed = true;
                    }
                    VoiceKeyOutcome::CancelledTranscription => {
                        if let Some(t) = voice_stt.take() { t.abort(); }
                        if running.is_none() { state.status.clear(); }
                        out.restore()?;
                        line(&mut out, "已取消语音识别。")?;
                        input_changed = true;
                    }
                    VoiceKeyOutcome::FinishFailed(e) => {
                        crate::voice_daemon::stop_speaking();
                        cancel_voice_streaming(&mut voice_stream_on, &mut voice_stream, &mut voice_partial, &mut voice_preview);
                        if running.is_none() { state.status.clear(); }
                        out.restore()?;
                        failure(&mut out, &e)?;
                        input_changed = true;
                    }
                    VoiceKeyOutcome::Finished { samples, token } => {
                        crate::voice_daemon::stop_speaking();
                        let cfg = crate::voice::VoiceConfig::load();
                        let model = chat.engine.model();
                        let ws = chat.settings.root.clone();
                        if voice_stop_action(voice_stream.committed_count(), voice_preview.is_some()) == VoiceStopAction::FinalizeStream {
                            state.status = format!("◌ 正在收尾语音识别 [{}]… (Esc 取消)", cfg.lang_badge());
                            let cfg2 = cfg.clone();
                            let pending = voice_preview.take();
                            let session = std::mem::take(&mut voice_stream);
                            voice_stt_tts_epoch = voice_rec_tts_epoch;
                            voice_stt_token = token;
                            voice_stt = Some(chat.runtime.spawn(async move {
                                voice_stream_finish(session, pending, samples, cfg2, Some(model), Some(ws)).await
                            }));
                        } else {
                            state.status = format!("◌ 正在高精度识别语音 [{}]… (Esc 取消)", cfg.lang_badge());
                            cancel_voice_streaming(&mut voice_stream_on, &mut voice_stream, &mut voice_partial, &mut voice_preview);
                            voice_stt_tts_epoch = voice_rec_tts_epoch;
                            voice_stt_token = token;
                            voice_stt = Some(chat.runtime.spawn(async move {
                                crate::voice::transcribe_pcm(samples, &cfg, Some(&model), Some(&ws)).await
                            }));
                        }
                        input_changed = true;
                    }
                }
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
                if matches!(
                    voice_key_route(voice_rec.is_some(), voice_stt.is_some(), &state, &key),
                    Some(VoiceKeyRoute::StartRecording)
                ) =>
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
                    voice_gate.cancel();
                    cancel_voice_streaming(&mut voice_stream_on, &mut voice_stream, &mut voice_partial, &mut voice_preview);
                    restore_voice_draft_base(&mut state, &mut voice_draft_base);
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
                    voice_gate.cancel();
                    restore_voice_draft_base(&mut state, &mut voice_draft_base);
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
                if let Some(approval) = state.approval.as_ref()
                    && !color
                    && state.approval_selected != highlighted
                {
                    // The plain transcript cannot redraw the list, so the row the
                    // highlight moved to is printed instead.
                    let choices = approval_choices(
                        approval.name.starts_with("mcp__"),
                        approval.rule.as_deref(),
                        approval.once_only,
                        approval.sandbox_choice,
                    );
                    transcript(&mut out, &format!("> {}", choices[state.approval_selected].0))?;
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
                    cycle_mode(&mut out, chat, &mut state)?;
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
                Action::QueueFollowUp(text) => {
                    return enqueue(&mut out, &mut state, chat, &mut schedule, &mut queue, &mut peer, text);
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
                            let body = expand_skill_turn(chat, skill, argument);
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
                Action::Preview(text) if !text.trim().is_empty() => {
                    if running.is_some() || peer.remote_busy() {
                        match submit_steer(
                            &mut out,
                            &mut state,
                            running.as_ref(),
                            &mut peer,
                            text.clone(),
                            crate::engine::SteeringSource::Terminal,
                            true,
                        )? {
                            SteerOutcome::Accepted => {
                                if let Some(active) = &running {
                                    state.status = active.status_label(queue.len());
                                }
                                return Ok(());
                            }
                            SteerOutcome::Failed => return Ok(()),
                            SteerOutcome::Closed => {}
                        }
                    }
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
                Command::Clear => clear_view(&mut out, &mut state, Some(chat))?,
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
                Command::Goal => goal(&mut out, chat, &mut schedule, &mut queue, &argument)?,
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
                    let steered_cleared = running
                        .as_ref()
                        .map(|active| active.job.steering().clear_steer())
                        .unwrap_or(0);
                    if steered_cleared > 0 {
                        line(
                            &mut out,
                            &format!("已清空转向（{steered_cleared} 项）与排队（{count} 项）。"),
                        )?;
                    } else {
                        line(&mut out, &crate::t!("已清空排队（{count} 项）。", count = count))?;
                    }
                }
                Command::Queue
                    if argument.eq_ignore_ascii_case("steer")
                        || argument
                            .split_whitespace()
                            .next()
                            .is_some_and(|w| w.eq_ignore_ascii_case("steer")) =>
                {
                    if running.is_none() && !peer.remote_busy() {
                        return Err("当前没有运行中的任务，无法将排队项提升为转向。".into());
                    }
                    let idx = match argument.split_whitespace().nth(1) {
                        None => 1usize,
                        Some(raw) => raw
                            .parse::<usize>()
                            .map_err(|_| "用法：/queue steer [编号（默认 1）]")?,
                    };
                    let (promoted_idx, prompt) = promote_queued_to_steer(&mut queue, idx, |prompt| {
                        if let Some(active) = &running {
                            active
                                .job
                                .steer(prompt, crate::engine::SteeringSource::Terminal)
                                .map(|_| ())
                                .map_err(|e| e.to_owned())
                        } else if let SessionPeer::Attached { client, .. } = &mut peer {
                            match client.steer(prompt) {
                                crate::broker::SteerPostResult::Accepted => Ok(()),
                                crate::broker::SteerPostResult::Closed => {
                                    Err("当前宿主回合已收尾，无法提升为转向。".to_owned())
                                }
                                crate::broker::SteerPostResult::Unsupported => {
                                    Err("宿主版本较旧，不支持运行中转向（HTTP 404）。".to_owned())
                                }
                                crate::broker::SteerPostResult::Rejected
                                | crate::broker::SteerPostResult::Disconnected => {
                                    Err("宿主拒绝转向请求或连接已断开。".to_owned())
                                }
                            }
                        } else {
                            Err("当前没有运行中的任务。".to_owned())
                        }
                    })?;
                    if let Some(active) = &running {
                        state.status = active.status_label(queue.len());
                    }
                    line(
                        &mut out,
                        &format!("↪ 已将排队 #{promoted_idx} 提升为运行中转向：{}", headline(&prompt)),
                    )?;
                }
                Command::Queue => {
                    let steer_items = running
                        .as_ref()
                        .map(|active| active.job.steering().snapshot())
                        .unwrap_or_default();
                    let steer_only: Vec<_> = steer_items
                        .into_iter()
                        .filter(|item| item.priority > crate::engine::SteeringPriority::FollowUp)
                        .collect();
                    if !steer_only.is_empty() {
                        let mode = running
                            .as_ref()
                            .map(|a| a.job.steering().mode().as_str())
                            .unwrap_or("one");
                        line(&mut out, &format!("待生效转向 {} 项（模式 {mode}）：", steer_only.len()))?;
                        for (index, item) in steer_only.iter().enumerate() {
                            line(
                                &mut out,
                                &format!("  S{}. [{}] {}", index + 1, item.source.as_str(), headline(&item.text)),
                            )?;
                        }
                    }
                    if queue.is_empty() {
                        if steer_only.is_empty() {
                            line(&mut out, crate::t!("队列为空。"))?;
                        }
                    } else {
                        line(&mut out, &crate::t!("排队 {} 项：", queue.len()))?;
                        for (index, job) in queue.iter().enumerate() {
                            line(&mut out, &format!("{}. {}", index + 1, job.headline()))?;
                        }
                    }
                }
                Command::Steer => {
                    let arg = argument.trim();
                    if arg.is_empty() {
                        let mode = running
                            .as_ref()
                            .map(|a| a.job.steering().mode())
                            .unwrap_or_else(|| chat.engine.steering().mode());
                        let pending = running
                            .as_ref()
                            .map(|a| a.job.steering().counts().0)
                            .unwrap_or(0);
                        line(
                            &mut out,
                            &format!(
                                "转向模式：{} · 待生效转向 {} 项 · 用法：/steer <新指令> | /steer mode one|all | /steer clear",
                                mode.as_str(),
                                pending
                            ),
                        )?;
                    } else if arg.eq_ignore_ascii_case("clear") {
                        let cleared = running
                            .as_ref()
                            .map(|a| a.job.steering().clear_steer())
                            .unwrap_or(0);
                        line(&mut out, &format!("已清空待生效转向（{cleared} 项）。"))?;
                    } else if let Some(rest) = arg
                        .strip_prefix("mode")
                        .or_else(|| arg.strip_prefix("MODE"))
                        .filter(|r| r.is_empty() || r.starts_with(char::is_whitespace))
                    {
                        let raw = rest.trim();
                        if raw.is_empty() {
                            let mode = running
                                .as_ref()
                                .map(|a| a.job.steering().mode())
                                .unwrap_or_else(|| chat.engine.steering().mode());
                            line(&mut out, &format!("当前转向模式：{}（可选 one | all）", mode.as_str()))?;
                        } else if let Some(mode) = crate::engine::DeliveryMode::parse(raw) {
                            chat.engine.set_steer_mode(mode);
                            if let Some(active) = &running {
                                active.job.set_steer_mode(mode);
                            }
                            line(&mut out, &format!("已切换转向投递模式：{}", mode.as_str()))?;
                        } else {
                            return Err("用法：/steer mode one|all".into());
                        }
                    } else if running.is_some() || peer.remote_busy() {
                        match submit_steer(
                            &mut out,
                            &mut state,
                            running.as_ref(),
                            &mut peer,
                            arg.to_owned(),
                            crate::engine::SteeringSource::Terminal,
                            false,
                        )? {
                            SteerOutcome::Accepted => {
                                if let Some(active) = &running {
                                    state.status = active.status_label(queue.len());
                                }
                            }
                            SteerOutcome::Closed => {
                                enqueue(&mut out, &mut state, chat, &mut schedule, &mut queue, &mut peer, arg.to_owned())?;
                            }
                            SteerOutcome::Failed => {}
                        }
                    } else {
                        enqueue(&mut out, &mut state, chat, &mut schedule, &mut queue, &mut peer, arg.to_owned())?;
                    }
                }
                Command::FollowUp => {
                    let task = argument.trim();
                    if task.is_empty() {
                        return Err("用法：/later <跟进任务>（或 Alt+Enter / Ctrl+Enter）".into());
                    }
                    enqueue(&mut out, &mut state, chat, &mut schedule, &mut queue, &mut peer, task.to_owned())?;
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

fn clear_view(out: &mut Screen<impl Write>, state: &mut State, chat: Option<&crate::Chat>) -> io::Result<()> {
    // The scrolled viewport, a text selection and a held page all belong to the
    // transcript being cleared; nothing of it may survive onto the new page.
    state.scroll = None;
    state.scroll_anchor = None;
    state.selection = None;
    out.held = false;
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

/// Ends a turn on the screen: flushes the open thought, text and tool batch,
/// then clears the thought thread so the next turn's first `Thinking` opens a
/// new header rather than continuing (and hiding behind) the previous one.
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

fn mouse_enabled_for(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_some_and(|v| v != std::ffi::OsStr::new("0"))
}

fn mouse_enabled() -> bool { mouse_enabled_for(std::env::var_os("LYON_RUST_MOUSE").as_deref()) }

/// Alternate full-screen mode supports autonomous mouse drag selection, auto-copy,
/// and wheel scroll, so mouse capture stays enabled unless `LYON_RUST_MOUSE=0`.
fn alt_mouse_enabled_for(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_none_or(|v| v != std::ffi::OsStr::new("0"))
}

fn alt_mouse_enabled() -> bool { alt_mouse_enabled_for(std::env::var_os("LYON_RUST_MOUSE").as_deref()) }

/// On Windows, `crossterm::event::DisableMouseCapture` fails with
/// `"Initial console modes not set"` if `EnableMouseCapture` was never called
/// in this process. Tracking activation keeps startup, `/copy-mode`, suspend,
/// and exit safe across Windows consoles while preserving Unix behavior.
///
/// Disabling while inactive is a successful no-op. A failed operation leaves the
/// recorded state untouched so callers observe the error and can retry: a failed
/// enable never authorizes a later disable, and a failed disable keeps ownership.
/// Repeated enables still issue the command, resetting the terminal's mouse modes.
/// Queued command acceptance is not proof of a successful subsequent flush.
fn mouse_capture_transition(
    active: &std::sync::atomic::AtomicBool,
    enable: bool,
    operation: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    use std::sync::atomic::Ordering;
    if !enable && !active.load(Ordering::Relaxed) { return Ok(()); }
    operation()?;
    active.store(enable, Ordering::Relaxed);
    Ok(())
}

fn enable_mouse_capture(out: &mut impl Write) -> io::Result<()> {
    mouse_capture_transition(&MOUSE_CAPTURE_ACTIVE, true, || execute!(out, EnableMouseCapture))
}

fn disable_mouse_capture(out: &mut impl Write) -> io::Result<()> {
    mouse_capture_transition(&MOUSE_CAPTURE_ACTIVE, false, || execute!(out, DisableMouseCapture))
}

fn queue_enable_mouse_capture(out: &mut impl Write) -> io::Result<()> {
    mouse_capture_transition(&MOUSE_CAPTURE_ACTIVE, true, || queue!(out, EnableMouseCapture))
}

fn queue_disable_mouse_capture(out: &mut impl Write) -> io::Result<()> {
    mouse_capture_transition(&MOUSE_CAPTURE_ACTIVE, false, || queue!(out, DisableMouseCapture))
}

#[cfg(test)]
mod mouse_capture_tests {
    use super::*;
    use std::{ffi::OsStr, io::{self, Write}, sync::atomic::{AtomicBool, Ordering}};

    const ENABLE: &[u8] = b"<enable>";
    const DISABLE: &[u8] = b"<disable>";

    // State tests inject plain writes through the production transition helper:
    // crossterm's mouse commands bypass the writer for console APIs on Windows, so
    // ANSI writer coverage is gated to Unix instead of touching a real console here.
    struct ScriptedWriter {
        bytes: Vec<u8>,
        fail_write: Option<io::ErrorKind>,
        fail_flush: Option<io::ErrorKind>,
        flushes: usize,
    }

    impl ScriptedWriter {
        fn new() -> Self {
            Self { bytes: Vec::new(), fail_write: None, fail_flush: None, flushes: 0 }
        }
    }

    impl Write for ScriptedWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if let Some(kind) = self.fail_write.take() {
                return Err(io::Error::new(kind, "injected write failure"));
            }
            self.bytes.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.flushes += 1;
            if let Some(kind) = self.fail_flush.take() {
                return Err(io::Error::new(kind, "injected flush failure"));
            }
            Ok(())
        }
    }

    fn step(
        active: &AtomicBool,
        enable: bool,
        queued: bool,
        out: &mut ScriptedWriter,
        trace: &mut Vec<&'static str>,
    ) -> io::Result<()> {
        mouse_capture_transition(active, enable, || {
            trace.push(match (enable, queued) {
                (true, false) => "enable",
                (false, false) => "disable",
                (true, true) => "queue-enable",
                (false, true) => "queue-disable",
            });
            out.write_all(if enable { ENABLE } else { DISABLE })?;
            if !queued { out.flush()?; }
            Ok(())
        })
    }

    #[test]
    fn b31_mouse_capture_normal_enable_disable_disable_is_idempotent() {
        let active = AtomicBool::new(false);
        let mut out = ScriptedWriter::new();
        let mut trace = Vec::new();

        step(&active, true, false, &mut out, &mut trace).unwrap();
        assert!(active.load(Ordering::Relaxed));
        assert_eq!(out.bytes, ENABLE);
        assert_eq!(out.flushes, 1);

        step(&active, false, false, &mut out, &mut trace).unwrap();
        assert!(!active.load(Ordering::Relaxed));
        assert_eq!(out.bytes, [ENABLE, DISABLE].concat());
        assert_eq!(out.flushes, 2);

        step(&active, false, false, &mut out, &mut trace).unwrap();
        assert!(!active.load(Ordering::Relaxed));
        assert_eq!(out.bytes, [ENABLE, DISABLE].concat());
        assert_eq!(out.flushes, 2);
        assert_eq!(trace, ["enable", "disable"], "an inactive disable issues nothing");
    }

    #[test]
    fn b31_mouse_capture_boundaries_cold_inactive_repeated_cleanup_and_combinations() {
        let active = AtomicBool::new(false);
        let mut out = ScriptedWriter::new();
        let mut trace = Vec::new();

        // Cold inactive cleanup: immediate and queued disables succeed as no-ops.
        step(&active, false, false, &mut out, &mut trace).unwrap();
        step(&active, false, true, &mut out, &mut trace).unwrap();
        assert!(out.bytes.is_empty() && trace.is_empty() && out.flushes == 0 && !active.load(Ordering::Relaxed));

        // Repeated enable keeps issuing the command; repeated cleanup disables once.
        step(&active, true, false, &mut out, &mut trace).unwrap();
        let first_enable = std::mem::take(&mut out.bytes);
        step(&active, true, true, &mut out, &mut trace).unwrap();
        assert_eq!(first_enable, ENABLE);
        assert_eq!(out.bytes, first_enable, "repeated enable preserves the command");
        assert_eq!(out.flushes, 1, "queued enable must not flush");
        out.bytes.clear();
        for queued in [false, true, false] {
            step(&active, false, queued, &mut out, &mut trace).unwrap();
        }
        assert_eq!(trace, ["enable", "queue-enable", "disable"]);
        assert_eq!(out.bytes, DISABLE, "only the first cleanup emits a command");
        assert!(!active.load(Ordering::Relaxed));

        // Immediate/queued combinations share the same transition state.
        for (enable_queued, disable_queued) in [(false, true), (true, false), (true, true)] {
            active.store(false, Ordering::Relaxed);
            trace.clear();
            let mut combo = ScriptedWriter::new();
            step(&active, true, enable_queued, &mut combo, &mut trace).unwrap();
            assert!(active.load(Ordering::Relaxed));
            assert_eq!(combo.bytes, ENABLE);
            assert_eq!(combo.flushes, usize::from(!enable_queued));
            combo.bytes.clear();
            step(&active, false, disable_queued, &mut combo, &mut trace).unwrap();
            assert!(!active.load(Ordering::Relaxed));
            assert_eq!(combo.bytes, DISABLE);
            assert_eq!(combo.flushes, usize::from(!enable_queued) + usize::from(!disable_queued));
            assert_eq!(trace.len(), 2);
        }
    }

    #[test]
    fn b31_mouse_capture_failed_enable_keeps_inactive_and_error_kind() {
        let active = AtomicBool::new(false);
        let mut out = ScriptedWriter::new();
        let mut trace = Vec::new();

        out.fail_write = Some(io::ErrorKind::PermissionDenied);
        let error = step(&active, true, false, &mut out, &mut trace).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(!active.load(Ordering::Relaxed), "failed enable must not activate capture");
        assert!(out.bytes.is_empty());
        assert_eq!(out.flushes, 0);
        assert_eq!(trace, ["enable"]);

        // A failed enable must not authorize a later disable.
        step(&active, false, false, &mut out, &mut trace).unwrap();
        assert_eq!(trace, ["enable"]);
        assert!(out.bytes.is_empty());

        // Queued write failure leaves the same inactive state.
        out.fail_write = Some(io::ErrorKind::BrokenPipe);
        let error = step(&active, true, true, &mut out, &mut trace).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
        assert!(!active.load(Ordering::Relaxed));
        assert!(out.bytes.is_empty());
        assert_eq!(trace, ["enable", "queue-enable"]);

        // Flush failure after a successful write still leaves capture inactive.
        out.fail_flush = Some(io::ErrorKind::WouldBlock);
        let error = step(&active, true, false, &mut out, &mut trace).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        assert!(!active.load(Ordering::Relaxed), "unflushed enable must not activate capture");
        assert_eq!(out.bytes, ENABLE, "the command was written before the flush failed");
        assert_eq!(out.flushes, 1);
        assert_eq!(trace, ["enable", "queue-enable", "enable"]);

        out.bytes.clear();
        step(&active, true, false, &mut out, &mut trace).unwrap();
        assert!(active.load(Ordering::Relaxed));
        assert_eq!(out.bytes, ENABLE);
        assert_eq!(out.flushes, 2);
    }

    #[test]
    fn b31_mouse_capture_immediate_disable_failures_retain_ownership_and_retry() {
        let active = AtomicBool::new(false);
        let mut out = ScriptedWriter::new();
        let mut trace = Vec::new();
        step(&active, true, false, &mut out, &mut trace).unwrap();
        out.bytes.clear();

        // Write failure on immediate disable: original error kind, ownership retained.
        out.fail_write = Some(io::ErrorKind::PermissionDenied);
        let error = step(&active, false, false, &mut out, &mut trace).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(active.load(Ordering::Relaxed), "failed disable must retain ownership");
        assert!(out.bytes.is_empty());
        let flushes = out.flushes;
        step(&active, false, false, &mut out, &mut trace).unwrap();
        assert!(!active.load(Ordering::Relaxed));
        assert_eq!(out.bytes, DISABLE);
        assert_eq!(out.flushes, flushes + 1);
        assert_eq!(trace, ["enable", "disable", "disable"]);

        // Flush failure on immediate disable: write accepted, ownership retained, retry works.
        step(&active, true, false, &mut out, &mut trace).unwrap();
        out.bytes.clear();
        out.fail_flush = Some(io::ErrorKind::BrokenPipe);
        let error = step(&active, false, false, &mut out, &mut trace).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
        assert!(active.load(Ordering::Relaxed), "unflushed disable must retain ownership");
        assert_eq!(out.bytes, DISABLE);
        step(&active, false, false, &mut out, &mut trace).unwrap();
        assert!(!active.load(Ordering::Relaxed));
        assert_eq!(out.bytes, [DISABLE, DISABLE].concat());
    }

    #[test]
    fn b31_mouse_capture_queued_disable_failure_retains_ownership_and_retry() {
        let active = AtomicBool::new(false);
        let mut out = ScriptedWriter::new();
        let mut trace = Vec::new();
        step(&active, true, false, &mut out, &mut trace).unwrap();
        out.bytes.clear();

        // Queued write failure: original error kind, ownership retained.
        out.fail_write = Some(io::ErrorKind::BrokenPipe);
        let error = step(&active, false, true, &mut out, &mut trace).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
        assert!(active.load(Ordering::Relaxed), "failed queued disable must retain ownership");
        assert!(out.bytes.is_empty());
        assert_eq!(out.flushes, 1, "queued disable must not flush");

        // Retrying the queued disable succeeds and releases ownership.
        step(&active, false, true, &mut out, &mut trace).unwrap();
        assert!(!active.load(Ordering::Relaxed));
        assert_eq!(out.bytes, DISABLE);
        assert_eq!(out.flushes, 1);
        assert_eq!(trace, ["enable", "queue-disable", "queue-disable"]);
    }

    #[test]
    fn b31_mouse_capture_queued_disable_acceptance_is_separate_from_flush_failure() {
        let active = AtomicBool::new(false);
        let mut out = ScriptedWriter::new();
        let mut trace = Vec::new();
        step(&active, true, false, &mut out, &mut trace).unwrap();
        out.bytes.clear();
        let flushes = out.flushes;

        // Queued acceptance only proves the bytes were written; it never flushes.
        out.fail_flush = Some(io::ErrorKind::BrokenPipe);
        step(&active, false, true, &mut out, &mut trace).unwrap();
        assert!(!active.load(Ordering::Relaxed), "accepted queued disable releases ownership");
        assert_eq!(out.bytes, DISABLE);
        assert_eq!(out.flushes, flushes, "queued disable must not flush");

        // The deferred flush failure still surfaces afterwards with its original kind.
        let error = out.flush().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
        assert_eq!(out.flushes, flushes + 1);
        out.flush().unwrap();
    }

    #[test]
    fn b31_mouse_capture_policy() {
        let unset = None;
        let zero = Some(OsStr::new("0"));
        let one = Some(OsStr::new("1"));
        // Inline menus capture the mouse only when explicitly enabled.
        assert!(!mouse_enabled_for(unset));
        assert!(!mouse_enabled_for(zero));
        assert!(mouse_enabled_for(one));
        // Alternate full-screen mode captures the mouse unless opted out.
        assert!(alt_mouse_enabled_for(unset));
        assert!(!alt_mouse_enabled_for(zero));
        assert!(alt_mouse_enabled_for(one));
        // Suspend/resume restores capture only for scrollable alternate screens.
        assert!(!tty::resume_mouse_capture_for(false, alt_mouse_enabled_for(one)));
        assert!(tty::resume_mouse_capture_for(true, alt_mouse_enabled_for(unset)));
        assert!(!tty::resume_mouse_capture_for(true, alt_mouse_enabled_for(zero)));
    }
}

fn repaint(out: &mut Screen<impl Write>, state: &mut State) -> io::Result<()> {
    let (columns, rows) = terminal::size().unwrap_or((out.width as u16, out.rows));
    repaint_at(out, state, columns.max(1), rows.max(1))
}

// Use one grid for erasure, the scroll region and the replay, even during a drag.
static FRAME_BUDGET: std::sync::OnceLock<std::sync::Mutex<lyon_tui::FrameBudgetTracker>> =
    std::sync::OnceLock::new();

#[allow(dead_code)]
pub(crate) fn frame_budget_p95_ms() -> f64 {
    FRAME_BUDGET
        .get_or_init(|| std::sync::Mutex::new(lyon_tui::FrameBudgetTracker::with_capacity(128)))
        .lock()
        .map(|t| t.p95_us() as f64 / 1000.0)
        .unwrap_or(0.0)
}

fn repaint_at(out: &mut Screen<impl Write>, state: &mut State, columns: u16, rows: u16) -> io::Result<()> {
    let _frame_t0 = std::time::Instant::now();
    struct FrameGuard(std::time::Instant);
    impl Drop for FrameGuard {
        fn drop(&mut self) {
            if let Ok(mut tracker) = FRAME_BUDGET
                .get_or_init(|| std::sync::Mutex::new(lyon_tui::FrameBudgetTracker::with_capacity(128)))
                .lock()
            {
                tracker.record(self.0.elapsed());
            }
        }
    }
    let _frame_guard = FrameGuard(_frame_t0);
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
    if color && !out.inline && (state.scroll.is_some() || state.selection.is_some()) {
        let scroll = state.scroll;
        let mut anchor = scroll.and_then(|top| state.scroll_anchor
            .or_else(|| viewport_top_anchor(out, top.saturating_sub(out.evicted_rows))));
        let old_banner = out.banner.as_ref().map(|m| (m.start, m.lines));
        out.reflow_banner(width);
        if let Some((start, old_lines)) = old_banner {
            let new_lines = out.banner.as_ref().map_or(old_lines, |m| m.lines);
            if new_lines != old_lines {
                let rebase = |a: &mut TextAnchor| {
                    let end = start.saturating_add(old_lines);
                    if a.line_abs >= end {
                        a.line_abs = a.line_abs.saturating_sub(old_lines).saturating_add(new_lines);
                    } else if a.line_abs > start {
                        a.line_abs = start;
                        a.byte = 0;
                    }
                };
                if let Some(a) = anchor.as_mut() { rebase(a); }
                if let Some(sel) = state.selection.as_mut() {
                    rebase(&mut sel.start);
                    rebase(&mut sel.end);
                }
            }
        }
        out.width = width;
        out.evicted_rows = 0;
        out.dirty = false;
        let avail = usize::from(rows.saturating_sub(FOOTER));
        if scroll.is_some() {
            let new_top = anchor.and_then(|a| anchor_to_row(out, a)).unwrap_or(0);
            if let Some(next) = scrolled(transcript_rows(out), avail, Some(new_top), 0) {
                state.scroll = Some(next);
                state.scroll_anchor = viewport_top_anchor(out, next);
                out.held = true;
                set_scroll_bottom(&mut out.writer, rows.saturating_sub(FOOTER))?;
                return draw_scroll_with_selection(out, next, rows, state.selection);
            }
        }
        state.selection = state.selection.filter(|s| s.start != s.end && selection_valid(out, *s));
        if let Some(selection) = state.selection {
            state.scroll = None;
            state.scroll_anchor = None;
            out.held = false;
            if avail > 0 {
                let top = transcript_rows(out).saturating_sub(avail);
                set_scroll_bottom(&mut out.writer, rows.saturating_sub(FOOTER))?;
                draw_scroll_with_selection(out, top, rows, Some(selection))?;
                if !out.color { return plain_input(out, state); }
                draw_title(out, state)?;
                return draw_input_at(out, state, cols.max(1), rows.max(1));
            }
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
        let text = state.status_text();
        let status = clip(&text, out.width.saturating_sub(1));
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
    let full = match state.activity.subagent_summary_badge() {
        Some(badge) if !full.contains(&badge) => format!("{full} · {badge}"),
        _ => full,
    };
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
            // Subagent tool calls are tracked authoritatively via `sync_agents`; a wrapper
            // row here would only duplicate the per-agent rows.
            crate::progress::Event::ToolStart { call_id, name, title }
                if name != "subagent" =>
            {
                self.activity.on_tool_start(call_id.as_deref(), name, title);
                true
            }
            crate::progress::Event::ToolEnd { call_id, name, status, elapsed, summary, .. }
                if name != "subagent" =>
            {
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

    /// Bottom status text with the persistent subagent badge appended, so the count stays
    /// visible regardless of terminal height or dock mode.
    fn status_text(&self) -> String {
        let badge = self.activity.subagent_summary_badge();
        match (badge, self.status.is_empty()) {
            (Some(badge), true) => badge,
            (Some(badge), false) if !self.status.contains(&badge) => {
                format!("{} · {badge}", self.status)
            }
            (Some(_), false) => self.status.clone(),
            (None, _) => self.status.clone(),
        }
    }
    fn input_divider(&self, width: usize, color: bool) -> String {
        const DOT: &str = " · ";
        const SEP: &str = "  /  ";
        let total = self.running_agent_titles.len();
        // Always prioritize live running subagents in the divider even when a task checklist is active.
        let (queued, completed) = self.agent_counts;
        let failed = self.activity.subagent_counts().3;
        let done_in_activity = self.activity.subagent_counts().2;
        let completed = completed.max(done_in_activity);
        if total == 0 {
            if queued + completed + failed == 0 {
                if !self.checklist.is_empty() {
                    return styled(clip(&self.checklist, width).trim_end(), "1", color);
                }
                return styled(&"─".repeat(width), "2", color);
            }
            // Nothing running, but the turn still has queued/finished agents to report.
            let dot = styled(DOT, "2", color);
            let mut parts = vec![format!("{}{dot}0 running", styled("Agents", "1", color))];
            if queued > 0 {
                parts.push(format!("{queued} queued"));
            }
            parts.push(format!("{completed} done"));
            if failed > 0 {
                parts.push(format!("{failed} failed"));
            }
            return styled(clip(&parts.join(DOT), width), "1", color);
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
        let extra = {
            let mut extra = String::new();
            if queued > 0 {
                extra.push_str(&format!("{DOT}{queued} queued"));
            }
            extra.push_str(&format!("{DOT}{completed} done"));
            if failed > 0 {
                extra.push_str(&format!("{DOT}{failed} failed"));
            }
            extra
        };
        if queued + completed + failed > 0 && width >= header + extra.width() + 2 {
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
    } else if entries.is_empty() && state.status_text().is_empty() {
        (state.idle.clone(), crate::i18n::text("就绪"))
    } else if let Some((name, _)) = entries.get(state.selected) {
        (format!("[{name}]"), "")
    } else { (state.status_text(), "") }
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
    let status = state.status_text();
    let mut view = list_view(
        &approval_head(&approval.name, &approval.summary),
        &mut state.approval_page,
        state.approval_selected,
        &approval_hint(approval.rule.as_deref(), approval.once_only, approval.sandbox_choice),
        safe(&status),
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
    let status_text = state.status_text();
    let status = match &state.question_input {
        Some(text) => format!("> {text}"),
        None => safe(&status_text),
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
    let mut pos = 0usize;
    while pos < plain.len() {
        let (bytes, cells) = cell_at(&plain[pos..], col, w);
        if col > 0 && cells > 0 && col + cells > w {
            subrow += 1;
            col = 0;
        }
        if subrow == target_subrow && col >= target_col { return pos; }
        if subrow > target_subrow { return pos; }
        col += cells;
        pos += bytes;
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
    let mut pos = 0usize;
    while pos < plain.len() {
        let (bytes, cells) = cell_at(&plain[pos..], col, w);
        if col > 0 && cells > 0 && col + cells > w {
            subrow += 1;
            col = 0;
        }
        if pos >= target { break; }
        col += cells;
        pos += bytes;
    }
    Some(row + subrow)
}

fn selection_valid<W: Write>(out: &Screen<W>, sel: Selection) -> bool {
    let valid = |anchor: &TextAnchor| {
        anchor.line_abs.checked_sub(out.base).is_some_and(|idx| {
            idx < out.lines.len() && anchor.byte <= plain_line(&out.lines[idx]).len()
        })
    };
    valid(&sel.start) && valid(&sel.end)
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

#[cfg_attr(not(test), allow(dead_code))]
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

impl Drop for VoiceInstall {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

struct AbortOnDrop(Option<tokio::task::AbortHandle>);

impl AbortOnDrop {
    fn new<T>(task: &tokio::task::JoinHandle<T>) -> Self {
        Self(Some(task.abort_handle()))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(abort) = self.0.take() {
            abort.abort();
        }
    }
}

fn local_voice_selection(previous: &crate::voice::VoiceConfig, id: &str) -> crate::voice::VoiceConfig {
    crate::voice::VoiceConfig {
        schema_version: crate::voice::VOICE_SCHEMA_VERSION,
        source: "local".into(), native_model: id.into(), model: id.into(), backend: "local".into(),
        local_engine: "native".into(), external_profile: String::new(),
        base_url: String::new(), api_key: String::new(),
        local_model_path: String::new(), local_http_url: String::new(), ..previous.clone()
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

/// Abandons the streaming side of a recording on every cancellation path
/// (Esc, Ctrl+C, barge-in, recorder failure, leaving `/voice live`, re-arm in
/// live mode): the in-flight preview task, which owns the session, is aborted,
/// the partial subtitle is dropped, the session is replaced by a fresh one and
/// the on-flag cleared, so the next recording inherits no committed clause,
/// cursor, VAD state or pending preview from the cancelled capture.
fn cancel_voice_streaming(
    stream_on: &mut bool,
    stream: &mut crate::voice::StreamSession,
    partial: &mut String,
    preview: &mut Option<PendingVoiceTick>,
) {
    if let Some((p, _guard)) = preview.take() {
        p.abort();
    }
    stream.abort_all_tasks();
    partial.clear();
    *stream = crate::voice::StreamSession::default();
    *stream_on = false;
}

/// Whether the streaming state belongs to a capture that no longer has a
/// recorder (live mode switched off from `/voice`, a barge-in, a failed device):
/// it must then be reset here, or the next recording inherits its clauses and
/// cursor offsets. A recorder always implies its stream is current.
fn voice_stream_orphaned(rec_present: bool, stream_on: bool) -> bool {
    stream_on && !rec_present
}

/// How a stopped recorder's audio is finalized. The stream is kept when it holds
/// anything a plain decode would lose: a frozen clause or a preview still in
/// flight; otherwise the whole recording goes through the full engine once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VoiceStopAction {
    FinalizeStream,
    FinalizePlain,
}

fn voice_stop_action(committed: usize, preview_pending: bool) -> VoiceStopAction {
    if committed > 0 || preview_pending {
        VoiceStopAction::FinalizeStream
    } else {
        VoiceStopAction::FinalizePlain
    }
}

/// Final text of a streaming session: the tail past the committed cursor is
/// decoded once, then Layer 2 polish is awaited within budget. Falls back to
/// the full-buffer transcription when streaming produced nothing usable.
type PendingVoiceTick = (
    tokio::task::JoinHandle<(crate::voice::StreamSession, Option<crate::voice::StreamStep>)>,
    AbortOnDrop,
);

fn spawn_voice_preview<F>(runtime: &tokio::runtime::Handle, future: F) -> PendingVoiceTick
where
    F: std::future::Future<Output = (crate::voice::StreamSession, Option<crate::voice::StreamStep>)>
        + Send
        + 'static,
{
    let task = runtime.spawn(future);
    let guard = AbortOnDrop::new(&task);
    (task, guard)
}

/// Upper bound on one full-engine decode during finalization. The streaming
/// session and the retries are already bounded; without this a decoder that
/// never exits would hold the final result (and the whole-buffer fallback after
/// it) open indefinitely, and the child would outlive a cancelled caller.
const FINAL_DECODE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Finalizes a streamed capture. `pending` is the streaming tick that was in
/// flight when the recorder stopped: it owns the session and may hold a frozen
/// clause, so it is awaited rather than dropped. The uncommitted tail is taken
/// from the freshest full recording (everything after the last committed sample,
/// including audio that arrived after the last VAD tick), decoded once, and a
/// tail that held speech but produced nothing under the warm preview is decoded
/// again with the full engine instead of being dropped. The final clause gets
/// its Layer 2 polish task like every clause before it.
async fn voice_stream_finish(
    mut session: crate::voice::StreamSession,
    pending: Option<PendingVoiceTick>,
    samples: Vec<i16>,
    cfg: crate::voice::VoiceConfig,
    model: Option<crate::model::Model>,
    ws: Option<std::path::PathBuf>,
) -> Result<crate::voice::TranscriptionResult> {
    let started = std::time::Instant::now();
    if let Some((task, _guard)) = pending
        && let Ok((returned, step)) = task.await {
            session = returned;
            if let Some(step) = step {
                if let Some(failed) = step.fallback {
                    let index = failed.index;
                    session.attach_fallback_with_audio(index, spawn_clause_fallback(tokio::runtime::Handle::current(), failed.pcm.clone(), &cfg, model.as_ref(), ws.as_deref()), failed.pcm);
                }
                if let Some(clause) = step.committed_now {
                    session.attach_polish(spawn_clause_polish(model.as_ref(), &clause, &cfg, ws.as_deref()));
                }
            }
        }
    let pcfg = cfg.clone();
    let uncommitted = samples.get(session.cursor()..).unwrap_or_default().to_vec();
    // Set when the full-engine re-decode of a failed warm tail itself failed
    // (typically a sub-250 ms voiced tail): the committed clauses stand as the
    // result and the whole-buffer fallback below is not retried for the same audio.
    let mut tail_fallback_failed = false;
    let mut retry_failures = 0usize;
    if !uncommitted.is_empty() {
        match session
            .finish(&uncommitted, |pcm| {
                let pcfg = pcfg.clone();
                async move { crate::voice_daemon::preview_partial_warm(&pcm, crate::voice::SAMPLE_RATE, &pcfg).await }
            })
            .await
        {
            crate::voice::FinishOutcome::Clause(clause) => {
                session.attach_polish(spawn_clause_polish(model.as_ref(), &clause, &cfg, ws.as_deref()));
            }
            crate::voice::FinishOutcome::Clauses(clauses) => {
                // Several clauses buffered after the last tick: each gets its own polish task.
                let handles = clauses.iter().map(|c| spawn_clause_polish(model.as_ref(), c, &cfg, ws.as_deref())).collect();
                session.attach_polishes(handles);
            }
            crate::voice::FinishOutcome::DecodeFailed { start, samples: len, committed } => {
                // Speech in the tail but no warm decode: re-decode from the failed
                // clause to the end of the buffer with the full engine, so the later
                // pending clauses and the final tail are not lost either. The
                // clauses drained before the failure are already committed in the
                // session and get their async polish slots like any other clause.
                session.attach_polishes(committed.iter().map(|c| spawn_clause_polish(model.as_ref(), c, &cfg, ws.as_deref())).collect());
                let tail = uncommitted.get(start..).filter(|t| t.len() >= len).unwrap_or(&uncommitted).to_vec();
                let tail_decode = tokio::time::timeout(FINAL_DECODE_TIMEOUT, crate::voice::transcribe_pcm(tail.clone(), &cfg, model.as_ref(), ws.as_deref()));
                match tail_decode.await.unwrap_or_else(|_| Err("识别超时".into())) {
                    Ok(res) => {
                        let text = crate::voice::filter_hallucination(&res.text).unwrap_or(res.text);
                        if !text.trim().is_empty() {
                            session.push_final_clause(&text, uncommitted.len());
                        }
                    }
                    // A voiced tail shorter than 250 ms (or any other conditioning
                    // failure) must not discard the clauses committed so far; the
                    // missing speech is reported below, and the error only surfaces
                    // when nothing at all was recognized.
                    Err(e) if session.committed_count() == 0 => return Err(e),
                    Err(_) => {
                        tail_fallback_failed = true;
                        retry_failures += 1;
                    }
                }
            }
            crate::voice::FinishOutcome::Nothing => {}
        }
    }
    let raw = session.committed_text();
    // Fallback clauses are essential: each gets its own bounded wait (they do not
    // compete with the optional polish budget), and any audio still undecoded is
    // transcribed again below, whatever else was already recognized: a short tail
    // clause must not be silently dropped because an earlier clause succeeded. The
    // retries share one more bounded budget so a stuck engine cannot stall the finish.
    // Each retry lands back in its own clause (`restore_clause`), so speech decoded
    // late keeps its place in the transcript instead of being appended at the end.
    let (polished, undecoded) = session.resolve_with(std::time::Duration::from_millis(2_500), std::time::Duration::from_millis(4_000)).await;
    let changed = polished != raw;
    let retry_by = std::time::Instant::now() + std::time::Duration::from_millis(4_000);
    for (attempted, (index, pcm)) in undecoded.iter().enumerate() {
        let left = retry_by.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            retry_failures += undecoded.len() - attempted;
            break;
        }
        match tokio::time::timeout(left, crate::voice::transcribe_pcm(pcm.clone(), &cfg, model.as_ref(), ws.as_deref())).await {
            Ok(Ok(res)) => {
                let extra = crate::voice::filter_hallucination(&res.text).unwrap_or(res.text);
                session.restore_clause(*index, &extra);
            }
            outcome => {
                // The retry produced no text (engine refusal, deadline or an
                // empty decode): the fallback task left running for this clause
                // is the last chance for its audio. A finished one is harvested
                // at once; a running one gets the remaining retry time, so speech
                // it recognized is not discarded together with the failed retry.
                let exhausted = outcome.is_err();
                let late = match session.take_fallback_task(*index) {
                    Some(task) if task.is_finished() => task.await.ok().flatten(),
                    Some(task) => {
                        let mut abort = AbortOnDrop::new(&task);
                        let left = retry_by.saturating_duration_since(std::time::Instant::now());
                        if left.is_zero() {
                            // Nothing to wait with, but the task is not lost: it
                            // is parked back so a later retry or resolve can get it.
                            abort.disarm();
                            session.park_fallback_task(*index, Some(task));
                            None
                        } else {
                            tokio::time::timeout(left, task).await.ok().and_then(|joined| joined.ok()).flatten()
                        }
                    }
                    None => None,
                };
                let late = late
                    .map(|text| crate::voice::filter_hallucination(&text).unwrap_or(text))
                    .filter(|text| !text.trim().is_empty());
                if let Some(text) = late {
                    session.restore_clause(*index, &text);
                } else {
                    retry_failures += if exhausted { undecoded.len() - attempted } else { 1 };
                    if exhausted {
                        break;
                    }
                }
            }
        }
    }
    tail_fallback_failed |= retry_failures > 0;
    let final_text = session.committed_text();
    let changed = changed || final_text != polished;
    let text = crate::voice::filter_hallucination(&final_text).unwrap_or(final_text.clone());
    let short = text.chars().filter(|c| !c.is_whitespace()).count() < 2;
    if short && !tail_fallback_failed {
        // The whole-buffer decode must hold real text: a result whose only content
        // was filler (removed by the local polish) is a failure, not a transcript.
        // Like every other engine call in this finish it is bounded: a hung
        // decoder surfaces as a failure instead of holding finalization open.
        let res = tokio::time::timeout(FINAL_DECODE_TIMEOUT, crate::voice::transcribe_pcm(samples, &cfg, model.as_ref(), ws.as_deref()))
            .await
            .map_err(|_| "语音识别失败：识别超时".to_owned())??;
        if res.text.trim().is_empty() {
            return Err("语音识别失败：没有识别到任何语音".into());
        }
        return Ok(res);
    }
    // Nothing recognizable came out of the whole capture: that is a failure,
    // not a transcript. A result whose only content is the diagnostic would be
    // auto-submitted by live mode and read back as if it were speech.
    let notice = (retry_failures > 0).then(|| format!("〔有 {retry_failures} 句未能识别〕"));
    if text.trim().is_empty() {
        let reason = notice.as_deref().unwrap_or("没有识别到任何语音");
        return Err(format!("语音识别失败：{reason}").into());
    }
    Ok(crate::voice::TranscriptionResult {
        text,
        raw_text: final_text,
        detected_language: cfg.lang_badge().to_owned(),
        backend_used: "local".into(),
        audio_ms: (samples.len() as f64 / (crate::voice::SAMPLE_RATE as f64 / 1000.0)) as u32,
        stt_ms: started.elapsed().as_millis() as u32,
        polished: changed,
        notice,
    })
}

/// Decodes a clause the warm path could not handle with the full engine, in the
/// background, for the placeholder `StreamStep::fallback` left in the session.
/// `None` (no model, or no usable text) keeps the placeholder empty. `runtime` is
/// the handle of the runtime that owns the task: the terminal loop is synchronous
/// and has no runtime entered, so `tokio::spawn` would panic there.
fn spawn_clause_fallback(
    runtime: tokio::runtime::Handle,
    pcm: Vec<i16>,
    cfg: &crate::voice::VoiceConfig,
    model: Option<&crate::model::Model>,
    ws: Option<&std::path::Path>,
) -> Option<tokio::task::JoinHandle<Option<String>>> {
    let model = model?;
    let model = model.clone();
    let cfg = cfg.clone();
    let ws = ws.map(std::path::Path::to_path_buf);
    Some(runtime.spawn(async move {
        let res = crate::voice::transcribe_pcm(pcm, &cfg, Some(&model), ws.as_deref()).await.ok()?;
        let text = crate::voice::filter_hallucination(&res.text).unwrap_or(res.text);
        (!text.trim().is_empty()).then_some(text)
    }))
}

fn spawn_clause_polish(
    model: Option<&crate::model::Model>,
    clause: &str,
    cfg: &crate::voice::VoiceConfig,
    ws: Option<&std::path::Path>,
) -> Option<tokio::task::JoinHandle<Option<String>>> {
    let model = model?;
    if !crate::voice::polish_allowed(cfg, model) {
        return None;
    }
    let client = model
        .configure_client(reqwest::Client::builder().timeout(std::time::Duration::from_secs(30)))
        .build()
        .ok()?;
    let model = model.clone();
    let cfg = cfg.clone();
    let ws = ws.map(std::path::Path::to_path_buf);
    let clause = clause.to_owned();
    let epoch = crate::voice::current_policy_epoch();
    Some(tokio::spawn(async move {
        crate::voice::polish_clause_async_at(&client, &model, &clause, &cfg, ws.as_deref(), epoch).await
    }))
}

#[cfg(test)]
fn voice_config_ready_with(
    cfg: &crate::voice::VoiceConfig,
    native_ready: impl Fn(&str) -> bool,
) -> bool {
    voice_config_ready_resolving(cfg, native_ready, crate::voice::voice_external_route_ready)
}

#[cfg(test)]
mod voice_session_reset {
    use super::{PendingVoiceTick, cancel_voice_streaming, spawn_voice_preview};
    use crate::voice::{SAMPLE_RATE, StreamSession};
    use std::sync::{Arc, atomic::{AtomicBool, Ordering}};

    fn tone(frames: usize) -> Vec<i16> {
        let frame = SAMPLE_RATE as usize / 50;
        (0..frames * frame).map(|i| ((i as f32 * 0.1).sin() * 8000.0) as i16).collect()
    }

    /// Ctrl+C, Esc, barge-in and leaving `/voice live` all leave no committed
    /// clause, cursor, VAD state, partial subtitle or in-flight preview task from
    /// the cancelled capture behind, and the on-flag is cleared so the next
    /// recording opens a fresh session.
    #[tokio::test]
    async fn cancel_resets_stream_session_partial_and_preview_for_the_next_recording() {
        let frame = SAMPLE_RATE as usize / 50;
        let pause = crate::voice::PAUSE_COMMIT_MS as usize / 20 + 10;
        let mut on = false;
        assert!(!on, "idle before the first recording");
        on = true;
        let mut session = StreamSession::default();
        let mut preview: Option<PendingVoiceTick> = None;
        let pcm = [tone(60), vec![0i16; pause * frame]].concat();
        session.tick(&pcm, |_| async { Some("旧录音".to_owned()) }).await.expect("a clause commits");
        assert!(preview.is_none(), "no preview in flight before the first tick");
        assert_eq!(session.committed_count(), 1);
        assert!(session.cursor() > 0);
        let mut partial = format!("{}尾巴", session.committed_text());
        // An in-flight preview tick owns the session (and its committed clause)
        // while it decodes; the guard proves the abort actually dropped it.
        struct Dropped(Arc<AtomicBool>);
        impl Drop for Dropped {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let mut in_flight = std::mem::take(&mut session);
        assert_eq!(in_flight.committed_count(), 1);
        let polish_guard = Arc::new(AtomicBool::new(false));
        let polish_flag = polish_guard.clone();
        let polish_started = Arc::new(AtomicBool::new(false));
        let polish_started_flag = polish_started.clone();
        let polish = tokio::spawn(async move {
            let _guard = Dropped(polish_flag);
            polish_started_flag.store(true, Ordering::SeqCst);
            std::future::pending::<()>().await;
            None
        });
        in_flight.attach_polish(Some(polish));
        let guard = Arc::new(AtomicBool::new(false));
        let task_guard = guard.clone();
        let preview_started = Arc::new(AtomicBool::new(false));
        let preview_started_flag = preview_started.clone();
        preview = Some(spawn_voice_preview(&tokio::runtime::Handle::current(), async move {
            let _guard = Dropped(task_guard);
            preview_started_flag.store(true, Ordering::SeqCst);
            let _session = in_flight;
            std::future::pending::<()>().await;
            (StreamSession::default(), None)
        }));
        while !polish_started.load(Ordering::SeqCst) || !preview_started.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }

        cancel_voice_streaming(&mut on, &mut session, &mut partial, &mut preview);
        assert!(!on, "voice_stream_on is cleared");
        assert!(preview.is_none(), "the pending preview task is aborted, not left to be harvested into the next recording");
        assert!(partial.is_empty(), "the partial subtitle of the cancelled capture is dropped");
        assert_eq!(session.committed_count(), 0, "no clause from the cancelled recording survives");
        assert_eq!(session.cursor(), 0);
        // The aborted task runs its drop path on the runtime before it is reaped.
        for flag in [&guard, &polish_guard] {
            let mut waited = 0;
            while !flag.load(Ordering::SeqCst) && waited < 50 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                waited += 1;
            }
            assert!(flag.load(Ordering::SeqCst), "the aborted preview task released its session-owned polish task");
        }
        let step = session.tick(&pcm, |_| async { Some("新录音".to_owned()) }).await;
        assert_eq!(step.unwrap().committed_now.as_deref(), Some("新录音"), "the next recording starts from scratch");
    }

    /// Enter while streaming must finalize the stream (frozen clauses plus the
    /// in-flight preview), not cancel it; only Esc abandons. The decision must be
    /// made on the session as it is when the key arrives, i.e. before any cancel.
    #[tokio::test]
    async fn enter_finalizes_the_stream_instead_of_cancelling_it() {
        use super::{VoiceStopAction, voice_stop_action};
        assert_eq!(voice_stop_action(1, false), VoiceStopAction::FinalizeStream, "a frozen clause is finalized");
        assert_eq!(voice_stop_action(0, true), VoiceStopAction::FinalizeStream, "an in-flight preview is finalized");
        assert_eq!(voice_stop_action(2, true), VoiceStopAction::FinalizeStream);
        assert_eq!(voice_stop_action(0, false), VoiceStopAction::FinalizePlain, "nothing to keep: one plain decode");
        // Cancelling first would make the finalize branch unreachable: the
        // decision must run while the session is intact, so after a cancel the
        // only outcome is the plain decode.
        let mut on = true;
        let mut session = StreamSession::default();
        let mut partial = String::new();
        let mut preview: Option<PendingVoiceTick> = None;
        let frame = SAMPLE_RATE as usize / 50;
        let pause = crate::voice::PAUSE_COMMIT_MS as usize / 20 + 10;
        let pcm = [tone(60), vec![0i16; pause * frame]].concat();
        session.tick(&pcm, |_| async { Some("旧录音".to_owned()) }).await.expect("a clause commits");
        assert_eq!(voice_stop_action(session.committed_count(), preview.is_some()), VoiceStopAction::FinalizeStream);
        cancel_voice_streaming(&mut on, &mut session, &mut partial, &mut preview);
        assert_eq!(voice_stop_action(session.committed_count(), preview.is_some()), VoiceStopAction::FinalizePlain, "a cancel before the decision loses the stream");
    }

    /// Disabling live mode drops the recorder outside the capture loop; the loop
    /// must then treat the streaming state as orphaned and reset it, so the next
    /// recording never inherits the previous clauses, cursor or partial subtitle.
    #[tokio::test]
    async fn a_stream_without_recorder_is_reset_before_the_next_recording() {
        use super::voice_stream_orphaned;
        assert!(!voice_stream_orphaned(true, false), "idle: nothing to reset");
        assert!(!voice_stream_orphaned(true, true), "a recording in progress keeps its stream");
        assert!(!voice_stream_orphaned(false, false), "no recorder and no stream");
        assert!(voice_stream_orphaned(false, true), "live mode switched off: the stream is orphaned");
        // The reset is the same one the Esc path uses; after it a new recording
        // starts from a clean session and the stale preview task is gone.
        let mut on = true;
        let mut session = StreamSession::default();
        let mut partial = String::new();
        let mut preview: Option<PendingVoiceTick>;
        let frame = SAMPLE_RATE as usize / 50;
        let pause = crate::voice::PAUSE_COMMIT_MS as usize / 20 + 10;
        let pcm = [tone(60), vec![0i16; pause * frame]].concat();
        session.tick(&pcm, |_| async { Some("旧录音".to_owned()) }).await.expect("a clause commits");
        let in_flight = std::mem::take(&mut session);
        preview = Some(spawn_voice_preview(&tokio::runtime::Handle::current(), async move {
            let _session = in_flight;
            std::future::pending::<()>().await;
            (StreamSession::default(), None)
        }));
        tokio::task::yield_now().await;
        partial.push_str("旧录音");
        if voice_stream_orphaned(false, on) {
            cancel_voice_streaming(&mut on, &mut session, &mut partial, &mut preview);
        }
        assert!(!on && preview.is_none() && partial.is_empty(), "the orphaned stream is fully reset");
        assert_eq!(session.committed_count(), 0);
        assert_eq!(session.cursor(), 0);
        let step = session.tick(&pcm, |_| async { Some("新录音".to_owned()) }).await;
        assert_eq!(step.unwrap().committed_now.as_deref(), Some("新录音"), "the next recording starts from scratch");
    }

    #[tokio::test]
    async fn cancelled_finalization_before_first_poll_aborts_captured_preview() {
        use super::spawn_voice_preview;
        struct Dropped(Arc<AtomicBool>);
        impl Drop for Dropped {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let dropped = Arc::new(AtomicBool::new(false));
        let task_dropped = dropped.clone();
        let started = Arc::new(AtomicBool::new(false));
        let task_started = started.clone();
        let (task, guard) = spawn_voice_preview(&tokio::runtime::Handle::current(), async move {
            let _guard = Dropped(task_dropped);
            task_started.store(true, Ordering::SeqCst);
            std::future::pending::<()>().await;
            (StreamSession::default(), None)
        });
        while !started.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
        let pending: Option<PendingVoiceTick> = Some((task, guard));
        let finalization = async move {
            let _captured = pending;
            std::future::pending::<()>().await;
        };
        drop(finalization);
        let mut waited = 0;
        while !dropped.load(Ordering::SeqCst) && waited < 50 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            waited += 1;
        }
        assert!(dropped.load(Ordering::SeqCst), "captured preview detached before finalization poll");
    }

    #[test]
    fn voice_key_path_activates_stops_and_cancels_capture() {
        use super::{
            KeyCode, KeyEvent, KeyEventKind, KeyModifiers, Picker, State, VoiceKeyRoute,
            voice_key_route,
        };
        let alt_v = KeyEvent::new(KeyCode::Char('v'), KeyModifiers::ALT);
        let f8 = KeyEvent::new(KeyCode::F(8), KeyModifiers::NONE);
        let plain_v = KeyEvent::new(KeyCode::Char('v'), KeyModifiers::NONE);
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        let mut release_enter = enter;
        release_enter.kind = KeyEventKind::Release;
        let idle = State::default();
        assert_eq!(voice_key_route(false, false, &idle, &alt_v), Some(VoiceKeyRoute::StartRecording));
        assert_eq!(voice_key_route(false, false, &idle, &f8), Some(VoiceKeyRoute::StartRecording));
        assert_eq!(voice_key_route(false, false, &idle, &plain_v), None);
        let modal = State {
            picker: Some(Picker::sessions(vec![], None, &Default::default())),
            ..State::default()
        };
        assert_eq!(voice_key_route(false, false, &modal, &alt_v), None);
        // While capturing, shortcut repeats never restart or stop the active capture.
        assert_eq!(voice_key_route(true, false, &idle, &alt_v), Some(VoiceKeyRoute::IgnoreShortcut));
        assert_eq!(voice_key_route(true, false, &idle, &f8), Some(VoiceKeyRoute::IgnoreShortcut));
        assert_eq!(voice_key_route(true, false, &idle, &enter), Some(VoiceKeyRoute::FinishRecording));
        assert_eq!(voice_key_route(true, false, &idle, &esc), Some(VoiceKeyRoute::CancelRecording));
        assert_eq!(voice_key_route(true, false, &idle, &release_enter), None);
        // Finalization keeps frozen clauses / an in-flight preview; Esc never stops via this path.
        assert_eq!(voice_key_route(false, true, &idle, &esc), Some(VoiceKeyRoute::CancelTranscription));
        assert_eq!(voice_key_route(false, true, &idle, &enter), None);
        assert_eq!(voice_key_route(false, true, &modal, &esc), None);
    }

    #[test]
    fn voice_cancellation_and_delivery_guards_never_submit_unintended_prompt() {
        use super::{
            State, VoiceStopAction, apply_voice_live_draft, restore_voice_draft_base,
            voice_idle_should_autosend, voice_stop_action,
        };
        let mut state = State::default();
        state.fill_draft("已有草稿".into());
        let mut base = Some(state.draft.clone());
        apply_voice_live_draft(&mut state, base.as_deref(), "临时识别");
        assert_eq!(state.draft, "已有草稿 临时识别");
        restore_voice_draft_base(&mut state, &mut base);
        assert_eq!(state.draft, "已有草稿");
        assert_eq!(state.cursor, state.draft.len());
        assert!(base.is_none());
        assert_eq!(voice_stop_action(0, false), VoiceStopAction::FinalizePlain);
        assert_eq!(voice_stop_action(1, false), VoiceStopAction::FinalizeStream);
        assert_eq!(voice_stop_action(0, true), VoiceStopAction::FinalizeStream);
        let mut cfg = crate::voice::VoiceConfig { autosend: true, ..Default::default() };
        assert!(voice_idle_should_autosend(&cfg, false, false, false, false, "识别完成", false, false, None));
        assert!(!voice_idle_should_autosend(&cfg, false, false, false, false, "", false, false, None));
        assert!(!voice_idle_should_autosend(&cfg, false, false, false, true, "识别完成", false, false, None));
        assert!(!voice_idle_should_autosend(&cfg, false, true, false, false, "识别完成", false, false, None));
        assert!(!voice_idle_should_autosend(&cfg, false, false, true, false, "识别完成", false, false, None));
        assert!(!voice_idle_should_autosend(&cfg, true, false, false, false, "识别完成", true, false, None));
        assert!(!voice_idle_should_autosend(&cfg, false, false, false, false, "好", false, false, Some(100)));
        cfg.autosend = false;
        assert!(!voice_idle_should_autosend(&cfg, false, false, false, false, "识别完成", false, false, None));
    }

    #[tokio::test]
    async fn pause_boundary_commits_at_threshold_and_cancel_discards_the_clause() {
        let frame = SAMPLE_RATE as usize / 50;
        let pause_frames = crate::voice::PAUSE_COMMIT_MS as usize / 20;
        let speech = tone(60);
        let mut session = StreamSession::default();
        let below = [speech.clone(), vec![0i16; (pause_frames - 1) * frame]].concat();
        let step = session
            .tick(&below, |_| async { Some("不该提前提交".to_owned()) })
            .await
            .unwrap();
        assert!(step.committed_now.is_none(), "just below the pause boundary must stay a preview: {step:?}");
        assert_eq!(session.committed_count(), 0);
        let at = [speech, vec![0i16; pause_frames * frame]].concat();
        let step = session
            .tick(&at, |_| async { Some("边界提交".to_owned()) })
            .await
            .unwrap();
        assert_eq!(step.committed_now.as_deref(), Some("边界提交"));
        assert_eq!(session.committed_count(), 1);
        let mut on = true;
        let mut partial = session.committed_text();
        let mut preview = None;
        cancel_voice_streaming(&mut on, &mut session, &mut partial, &mut preview);
        assert!(!on && partial.is_empty());
        assert_eq!(session.committed_count(), 0);
        assert_eq!(session.cursor(), 0);
    }

    #[tokio::test]
    async fn stalled_model_installation_is_aborted_by_cancel_and_drop() {
        use super::VoiceInstall;
        struct Dropped(Arc<AtomicBool>);
        impl Drop for Dropped {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        for drop_path in [false, true] {
            let flag = Arc::new(AtomicBool::new(false));
            let task_flag = flag.clone();
            let started = Arc::new(AtomicBool::new(false));
            let started_flag = started.clone();
            let task = tokio::spawn(async move {
                let _guard = Dropped(task_flag);
                started_flag.store(true, Ordering::SeqCst);
                std::future::pending::<()>().await;
                unreachable!()
            });
            while !started.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
            let mut install = VoiceInstall {
                generation: 0,
                target: Some("sensevoice-small".into()),
                task: Some(task),
            };
            if drop_path {
                drop(install);
            } else {
                install.cancel();
            }
            let mut waited = 0;
            while !flag.load(Ordering::SeqCst) && waited < 50 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                waited += 1;
            }
            assert!(flag.load(Ordering::SeqCst), "stalled download task survived drop_path={drop_path}");
        }
    }

    #[test]
    fn voice_live_draft_streams_rolls_back_and_never_duplicates() {
        use super::{State, apply_live_voice_transcription, apply_voice_live_draft, restore_voice_draft_base};
        // 1. Streaming into an empty input box moves cursor to end.
        let mut state = State::default();
        let mut base = Some(state.draft.clone());
        apply_voice_live_draft(&mut state, base.as_deref(), "你好");
        assert_eq!(state.draft, "你好");
        assert_eq!(state.cursor, "你好".len());
        apply_voice_live_draft(&mut state, base.as_deref(), "你好 世界");
        assert_eq!(state.draft, "你好 世界");
        assert_eq!(state.cursor, "你好 世界".len());

        // 2. Finalization restores base before inserting final text: ZERO duplicate text.
        restore_voice_draft_base(&mut state, &mut base);
        assert!(base.is_none());
        assert_eq!(state.draft, "");
        let res = crate::voice::TranscriptionResult {
            text: "你好，世界。".into(),
            raw_text: "你好 世界".into(),
            detected_language: "zh".into(),
            backend_used: "daemon:sensevoice-small".into(),
            audio_ms: 1200,
            stt_ms: 140,
            polished: true,
            notice: None,
        };
        apply_live_voice_transcription(&mut state, &res, "✓");
        assert_eq!(state.draft, "你好，世界。");

        // 3. Existing draft prefix is preserved with clean spacing and restored on cancel.
        state.fill_draft("请帮我检查".into());
        let mut base = Some(state.draft.clone());
        apply_voice_live_draft(&mut state, base.as_deref(), "Cargo.toml 依赖");
        assert_eq!(state.draft, "请帮我检查 Cargo.toml 依赖");
        assert_eq!(state.cursor, state.draft.len());
        // Cancel rolls back cleanly without polluting the prompt.
        restore_voice_draft_base(&mut state, &mut base);
        assert!(base.is_none());
        assert_eq!(state.draft, "请帮我检查");
        assert_eq!(state.cursor, "请帮我检查".len());

        // 4. Existing draft ending with newline or space does not add a double space.
        state.fill_draft("第一行\n".into());
        let mut base = Some(state.draft.clone());
        apply_voice_live_draft(&mut state, base.as_deref(), "第二行");
        assert_eq!(state.draft, "第一行\n第二行");
        restore_voice_draft_base(&mut state, &mut base);
        apply_live_voice_transcription(&mut state, &res, "✓");
        assert_eq!(state.draft, "第一行\n你好，世界。");
    }
}

#[cfg(test)]
mod voice_finish_keeps_committed_text {
    use super::{PendingVoiceTick, voice_stream_finish};
    use crate::voice::{SAMPLE_RATE, StreamSession, VoiceConfig};

    /// A fallback clause whose own task outran its budget is left running. When
    /// the caller's full-engine retry for the same audio then fails (here: no
    /// engine installed), the task is harvested instead of the clause being
    /// reported as unrecognized: speech the task produced in the meantime is
    /// kept, in its place, and no notice claims it is missing.
    #[tokio::test]
    async fn a_fallback_task_that_lands_after_its_budget_is_harvested_when_the_retry_fails() {
        let mut session = StreamSession::default();
        session.committed = vec![String::new()];
        session.polish = vec![None];
        // The task lands 50 ms in: past a zero polish budget, well inside the retry budget.
        let task = tokio::spawn(async {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            Some("迟到识别出的一句话".to_owned())
        });
        session.attach_fallback_with_audio(0, Some(task), vec![1, 2, 3, 4]);
        // No trailing audio after the cursor; clause 0's retry fails on its 4-sample
        // slice, so the late fallback task is harvested and nothing is missing.
        let cfg = VoiceConfig { polish: false, ..Default::default() };
        let res = voice_stream_finish(session, None, Vec::new(), cfg, None, None).await;
        let res = res.expect("the late fallback text keeps the finish successful");
        assert_eq!(res.text, "迟到识别出的一句话", "the harvested text lands in its clause");
        assert!(res.notice.is_none(), "nothing is reported missing: {:?}.", res.notice);
    }

    /// A fallback task still running when its retry fails too, with no retry
    /// budget left, is parked back on its clause rather than dropped.
    #[tokio::test]
    async fn a_fallback_task_outliving_the_retry_is_parked_not_dropped() {
        let mut session = StreamSession::default();
        session.committed = vec![String::new()];
        session.polish = vec![None];
        let task = tokio::spawn(std::future::pending::<Option<String>>());
        session.attach_fallback_with_audio(0, Some(task), vec![1, 2, 3, 4]);
        let taken = session.take_fallback_task(0).expect("the task is parked on the clause");
        assert!(!taken.is_finished(), "it is still running");
        session.park_fallback_task(0, Some(taken));
        assert!(session.take_fallback_task(0).is_some(), "parking puts it back for a later harvest");
        assert_eq!(session.fallback_audio(0), Some(&[1, 2, 3, 4][..]), "and the audio is still there for a retry");
        if let Some(t) = session.take_fallback_task(0) { t.abort() }
    }

    /// A voiced tail shorter than 250 ms fails conditioning in the full-engine
    /// fallback (`voice::condition_audio` rejects it before any decode). The
    /// clauses already committed by the streaming session are the transcription;
    /// the missing tail is reported as a `notice` apart from the text (never
    /// dropped silently, never submitted as speech) and the raw text keeps only
    /// what was actually recognized. A capture where *nothing* was recognized is
    /// an error, not a diagnostic-only transcript that live mode would submit.
    #[tokio::test]
    async fn short_voiced_tail_failure_keeps_committed_clauses() {
        let frame = SAMPLE_RATE as usize / 50;
        let pause = crate::voice::PAUSE_COMMIT_MS as usize / 20 + 10;
        let tone = |frames: usize| (0..frames * frame).map(|i| ((i as f32 * 0.1).sin() * 8000.0) as i16).collect::<Vec<_>>();
        let mut session = StreamSession::default();
        let pcm = [tone(60), vec![0i16; pause * frame]].concat();
        session.tick(&pcm, |_| async { Some("已提交的第一句".to_owned()) }).await.expect("a clause commits");
        let cursor = session.cursor();
        // 100 ms of voiced audio after the cursor: below the 250 ms conditioning floor.
        let samples = [pcm, tone(5)].concat();
        assert_eq!(session.cursor(), cursor);
        let cfg = VoiceConfig { polish: false, ..Default::default() };
        let pending: Option<PendingVoiceTick> = None;

        let res = voice_stream_finish(session, pending, samples.clone(), cfg.clone(), None, None).await;
        let res = res.expect("the committed clause survives a failing tail fallback");
        assert_eq!(res.text, "已提交的第一句");
        assert_eq!(res.notice.as_deref(), Some("〔有 1 句未能识别〕"), "the diagnostic rides along, outside the text");
        assert_eq!(res.raw_text, "已提交的第一句");
        assert!(!res.polished);

        // Nothing committed at all: the conditioning error is reported, not swallowed.
        let res = voice_stream_finish(StreamSession::default(), None, tone(5), cfg, None, None).await;
        let err = res.expect_err("a capture with no committed clause reports the failure");
        assert!(err.to_string().contains("录音过短"), "{err}");
    }

    /// Every clause of the capture failed to decode and nothing was committed:
    /// the finish is an error, never a successful result whose only content is
    /// the diagnostic — live mode auto-submits `Ok` results as speech.
    #[tokio::test]
    async fn capture_with_only_failed_clauses_is_an_error_not_a_transcript() {
        let frame = SAMPLE_RATE as usize / 50;
        let pause = crate::voice::PAUSE_COMMIT_MS as usize / 20 + 10;
        let tone = |frames: usize| (0..frames * frame).map(|i| ((i as f32 * 0.1).sin() * 8000.0) as i16).collect::<Vec<_>>();
        let pcm = [tone(6), vec![0i16; pause * frame], tone(6)].concat();
        // The warm path refuses every clause: after the bounded retries the first
        // one is frozen as an empty placeholder handed to the fallback.
        let mut session = StreamSession::default();
        let mut step = None;
        for _ in 0..=usize::from(crate::voice::MAX_COMMIT_RETRIES) {
            step = session.tick(&pcm, |_| async { None }).await;
        }
        let step = step.expect("the exhausted clause is decided");
        assert!(step.fallback.is_some(), "the placeholder is handed to the fallback: {step:?}");
        assert_eq!(session.committed_text(), "");
        let cfg = VoiceConfig { polish: false, ..Default::default() };
        // No engine: the fallback retry of the undecoded clause fails too.
        let res = voice_stream_finish(session, None, pcm, cfg, None, None).await;
        let err = res.expect_err("nothing recognized is an error, not a diagnostic-only transcript");
        assert!(err.to_string().contains("未能识别"), "{err}");
    }

    /// F1: the synchronous terminal loop harvests a finished preview tick with no
    /// runtime entered. `tokio::spawn` panics there ("there is no reactor running");
    /// the fallback task must go through the runtime handle the loop owns.
    #[test]
    fn clause_fallback_spawns_from_a_thread_without_an_entered_runtime() {
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
        let handle = rt.handle().clone();
        let cfg = VoiceConfig::default();
        let model = crate::model::Model::new("http://127.0.0.1:1/v1", None, "fixture").unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            assert!(tokio::runtime::Handle::try_current().is_err(), "the terminal loop runs with no runtime entered");
            let spawned = super::spawn_clause_fallback(handle, vec![0i16; 160], &cfg, Some(&model), None);
            tx.send(spawned.is_some()).unwrap();
            // A direct `tokio::spawn` is what used to happen here: it must still panic.
            let direct = std::panic::catch_unwind(|| {
                tokio::spawn(async {});
            });
            direct.is_err()
        });
        let spawned = rx.recv().unwrap();
        assert!(spawned, "a model is configured: the fallback task is spawned");
        assert!(worker.join().unwrap(), "tokio::spawn without an entered runtime still panics (the premise of the fix)");
        rt.shutdown_background();
    }

    /// F1/F4: the fallback spawned from the synchronous loop is attached with its
    /// audio, so a placeholder it never fills is reported for a retry instead of
    /// being silently dropped.
    #[tokio::test]
    async fn sync_loop_fallback_keeps_its_audio_for_the_final_retry() {
        let frame = SAMPLE_RATE as usize / 50;
        let pause = crate::voice::PAUSE_COMMIT_MS as usize / 20 + 10;
        let tone = |frames: usize| (0..frames * frame).map(|i| ((i as f32 * 0.1).sin() * 8000.0) as i16).collect::<Vec<_>>();
        // The warm path refuses a short first clause until its retries are spent:
        // the real freeze path leaves a placeholder with its audio.
        let mut session = StreamSession::default();
        let pcm = [tone(6), vec![0i16; pause * frame], tone(30), vec![0i16; pause * frame]].concat();
        let mut placeholder = None;
        for _ in 0..=usize::from(crate::voice::MAX_COMMIT_RETRIES) {
            let step = session.tick(&pcm, |_| async { None }).await.expect("a commit is proposed");
            if let Some(failed) = step.fallback {
                placeholder = Some(failed);
                break;
            }
        }
        let failed = placeholder.expect("the retries are spent and the clause is frozen");
        let cfg = VoiceConfig::default();
        let model = crate::model::Model::new("http://127.0.0.1:1/v1", None, "fixture").unwrap();
        // No native assets: the full-engine decode fails, the placeholder stays empty.
        let handle = super::spawn_clause_fallback(tokio::runtime::Handle::current(), failed.pcm.clone(), &cfg, Some(&model), None);
        session.attach_fallback_with_audio(failed.index, handle, failed.pcm.clone());
        let (_, undecoded) = session.resolve_with(std::time::Duration::from_secs(1), std::time::Duration::from_secs(2)).await;
        assert_eq!(undecoded, vec![(failed.index, failed.pcm)], "the undecoded clause's audio and index are handed back for a retry");
    }

    /// The live preview subtitle joins the committed text and the uncommitted
    /// partial like two clauses: an English partial never glues onto an English
    /// committed clause (`maximum` + `value` is not `maximumvalue`), while CJK
    /// still touches.
    #[test]
    fn live_preview_joins_committed_and_partial_without_merging_words() {
        let join = |committed: &str, partial: &str| crate::voice::join_clauses(&[committed.to_owned(), partial.to_owned()]);
        assert_eq!(join("maximum", "value is ten"), "maximum value is ten", "English clauses get one space");
        assert_eq!(join("第一句", "尾巴"), "第一句尾巴", "CJK clauses touch");
        assert_eq!(join("", "tail"), "tail", "nothing committed: no leading separator");
    }

    /// A capture whose every clause polishes away (filler only) leaves an empty
    /// final text, so the finish falls back to the whole-buffer decode: that
    /// fallback must fail instead of returning an empty transcript.
    #[tokio::test]
    async fn whole_buffer_fallback_of_filler_only_text_is_an_error() {
        let frame = SAMPLE_RATE as usize / 50;
        let pause = crate::voice::PAUSE_COMMIT_MS as usize / 20 + 10;
        let tone = |frames: usize| (0..frames * frame).map(|i| ((i as f32 * 0.1).sin() * 8000.0) as i16).collect::<Vec<_>>();
        let mut session = StreamSession::default();
        let pcm = [tone(30), vec![0i16; pause * frame]].concat();
        session.tick(&pcm, |_| async { Some("um um".to_owned()) }).await.expect("the clause commits");
        assert_eq!(session.committed_text(), "", "the filler-only clause polishes away");
        let cfg = VoiceConfig { polish: false, ..Default::default() };
        // The final text is empty, so the finish must go through the whole-buffer
        // decode; a sub-250 ms buffer makes that decode fail deterministically at
        // conditioning (no engine involved), and that failure is what the caller
        // must see — never an `Ok` whose text is empty.
        let res = voice_stream_finish(session, None, tone(5), cfg, None, None).await;
        let err = res.expect_err("a filler-only capture is an error, not an empty transcript");
        assert!(err.to_string().contains("录音过短"), "the whole-buffer decode ran and failed: {err}");
    }

    /// F1: finalization used to rebuild the transcript from the unchanged
    /// committed clauses, discarding the async fallback decode and the polish
    /// that had just resolved. Both settled results must survive in the final
    /// text, in the place they were spoken, whether they land through the
    /// first resolve or through a retry.
    #[tokio::test]
    async fn final_transcript_keeps_resolved_fallback_decodes_and_polish() {
        let frame = SAMPLE_RATE as usize / 50;
        let pause = crate::voice::PAUSE_COMMIT_MS as usize / 20 + 10;
        let tone = |frames: usize| (0..frames * frame).map(|i| ((i as f32 * 0.1).sin() * 8000.0) as i16).collect::<Vec<_>>();
        let cfg = VoiceConfig { polish: true, ..Default::default() };
        let mut session = StreamSession::default();
        let pcm = [tone(30), vec![0i16; pause * frame]].concat();
        session.tick(&pcm, |_| async { Some("第一句".to_owned()) }).await.expect("the first clause commits");
        session.attach_polish(Some(tokio::spawn(async { Some("第一句（润色）".to_owned()) })));
        // The second clause's warm decode never lands: after its retries it is
        // frozen as an empty placeholder reported for the full-engine fallback.
        let pcm2 = [pcm, tone(6), vec![0i16; pause * frame]].concat();
        let mut placeholder = None;
        for _ in 0..=usize::from(crate::voice::MAX_COMMIT_RETRIES) {
            let step = session.tick(&pcm2, |_| async { None }).await.expect("a commit is proposed");
            if let Some(failed) = step.fallback {
                placeholder = Some(failed);
                break;
            }
        }
        let failed = placeholder.expect("the retries are spent and the clause is frozen");
        assert_eq!(failed.index, 1, "the placeholder is the second clause");
        // The async fallback decode of that clause resolves (here: immediately).
        session.attach_fallback_with_audio(failed.index, Some(tokio::spawn(async { Some("第二句（回退）".to_owned()) })), failed.pcm.clone());
        assert_eq!(session.committed_text(), "第一句", "the placeholder is still empty before the resolve");

        let res = voice_stream_finish(session, None, vec![], cfg, None, None).await.expect("finalization succeeds");
        assert_eq!(res.text, "第一句（润色）第二句（回退）");
        assert_eq!(res.raw_text, "第一句（润色）第二句（回退）", "raw_text is the final transcript before the hallucination filter");
        assert!(res.polished, "the polish replaced a clause: {res:?}");
    }

    /// F1 (retry path): a fallback task that never lands within the resolve
    /// budget is retried by the caller's final full-engine decode; the retry's
    /// text must land in the final transcript, and a *second* resolve (a late
    /// task landing after the first gave up) must not clobber it.
    #[tokio::test]
    async fn final_transcript_keeps_the_retry_of_an_unresolved_fallback() {
        let frame = SAMPLE_RATE as usize / 50;
        let pause = crate::voice::PAUSE_COMMIT_MS as usize / 20 + 10;
        let tone = |frames: usize| (0..frames * frame).map(|i| ((i as f32 * 0.1).sin() * 8000.0) as i16).collect::<Vec<_>>();
        let mut session = StreamSession::default();
        let pcm = [tone(30), vec![0i16; pause * frame], tone(6), vec![0i16; pause * frame]].concat();
        let mut placeholder = None;
        for _ in 0..=usize::from(crate::voice::MAX_COMMIT_RETRIES) {
            let step = session.tick(&pcm, |_| async { None }).await.expect("a commit is proposed");
            if let Some(failed) = step.fallback {
                placeholder = Some(failed);
                break;
            }
        }
        let failed = placeholder.expect("the retries are spent and the clause is frozen");
        // The task outlives the resolve budget; its text lands only afterwards.
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let late = tokio::spawn(async move {
            let _ = rx.await;
            Some("迟到但有效".to_owned())
        });
        session.attach_fallback_with_audio(failed.index, Some(late), failed.pcm.clone());
        let (text, undecoded) = session.resolve_with(std::time::Duration::from_millis(20), std::time::Duration::from_millis(50)).await;
        assert_eq!(undecoded, vec![(failed.index, failed.pcm.clone())], "the clause is handed back for a retry");
        assert!(text.is_empty(), "nothing decoded yet");
        // The caller's final full-engine retry fills the clause; the superseded
        // task is dropped once the runtime reaps the abort, so its late result
        // can never clobber the retry.
        assert!(session.restore_clause(failed.index, "重试结果"));
        assert_eq!(session.committed_text(), "重试结果");
        tokio::task::yield_now().await;
        let (text, undecoded) = session.resolve_with(std::time::Duration::from_secs(1), std::time::Duration::from_secs(1)).await;
        assert!(undecoded.is_empty(), "nothing is pending any more");
        assert_eq!(text, "重试结果");
        assert_eq!(session.committed_text(), "重试结果");
        assert!(tx.send(()).is_err(), "the superseded task was dropped with its receiver");
    }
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
    // The legacy HTTP STT and whisper-cli engines are gone: a config still
    // naming one (engine or whisper.cpp model path) is never capture-ready, whatever
    // a readiness probe says about the native runtime. A stale HTTP endpoint alone
    // is ignored: the native route never reads it and never falls back to it.
    let legacy_route = !matches!(
        cfg.local_engine.trim().to_ascii_lowercase().as_str(),
        "auto" | "native" | "sherpa-onnx" | ""
    ) || !cfg.local_model_path.trim().is_empty();
    match backend.to_ascii_lowercase().as_str() {
        "local" | "native" if legacy_route => false,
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
    "用法：/voice 打开语音配置（内置 SenseVoice-Small 离线模型，自动安装）· Alt+V / F8 录音（Enter 结束 · Esc 取消）· Alt+L 或 /voice live（免提连续对话）· /voice setup | lang | speak | reflex | subtitles | daemon | autosend | polish | vad | glossary | config | help · /voice <音频路径>"
}

fn voice_config_picker(_cfg: &crate::voice::VoiceConfig, pending: Option<&str>) -> Picker {
    let spec = &crate::voice::NATIVE_MODELS[0];
    let ready = voice_native_ready(spec.id);
    let status = if pending == Some(spec.id) {
        "后台下载中"
    } else if ready {
        "已安装 · 离线可用"
    } else {
        "未安装 · 选中后后台下载"
    };
    let items = vec![Choice {
        key: format!("setup {}", spec.id),
        label: format!("内置 {} [{}]", spec.id, status),
        note: format!("~{} MiB · {}", spec.size_mb, spec.label),
        search: format!("local 本地 setup {} {}", spec.id, spec.label),
    }];
    Picker {
        kind: Pick::Setting("/voice", "语音模型配置"),
        query: String::new(),
        subtitle: "Lyon 只内置一个离线语音模型；无需选择，安装即用".into(),
        items,
    }
}

fn insert_voice_completion_text(state: &mut State, text: &str) {
    if !state.draft.is_empty() && !state.draft.ends_with([' ', '\n']) {
        state.insert_voice_completion(" ");
    }
    state.insert_voice_completion(text);
}

/// Streams recognized partial speech directly into `state.draft` ("边输入边识别")
/// while preserving any pre-existing draft text captured in `base`.
fn apply_voice_live_draft(state: &mut State, base: Option<&str>, partial: &str) {
    let prefix = base.unwrap_or("");
    let live = partial.trim();
    state.draft = if live.is_empty() {
        prefix.to_owned()
    } else if prefix.is_empty() {
        live.to_owned()
    } else if prefix.ends_with([' ', '\n']) {
        format!("{prefix}{live}")
    } else {
        format!("{prefix} {live}")
    };
    state.cursor = state.draft.len();
    state.completed = false;
    state.dismissed = false;
    state.history_at = None;
}

/// Restores `state.draft` back to the pre-recording draft captured in `base`
/// (on cancellation, or right before inserting finalized transcription text so
/// live preview and final transcript can never duplicate).
fn restore_voice_draft_base(state: &mut State, base: &mut Option<String>) {
    if let Some(saved) = base.take() {
        state.draft = saved;
        state.cursor = state.draft.len();
    }
}

/// Device-independent capture boundary used by the production key handler and
/// by fake-backend tests (optionally implemented for `Option<LiveRecorder>`).
trait VoiceCaptureSlot {
    fn has_recording(&self) -> bool;
    fn finish_recording(&mut self) -> std::result::Result<Vec<i16>, String>;
    fn cancel_recording(&mut self);
}

impl VoiceCaptureSlot for Option<crate::voice::LiveRecorder> {
    fn has_recording(&self) -> bool {
        self.is_some()
    }

    fn finish_recording(&mut self) -> std::result::Result<Vec<i16>, String> {
        let recorder = self.take().ok_or_else(|| "没有正在进行的录音".to_owned())?;
        recorder.finish().map_err(|error| error.to_string())
    }

    fn cancel_recording(&mut self) {
        if let Some(recorder) = self.take() {
            recorder.cancel();
        }
    }
}

#[derive(Default)]
struct VoiceTranscriptGate {
    epoch: u64,
}

impl VoiceTranscriptGate {
    fn issue(&mut self) -> u64 {
        self.epoch
    }

    fn cancel(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
    }

    fn accepts(&self, token: u64) -> bool {
        token == self.epoch
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VoiceKeyAction {
    IgnoreShortcut,
    FinishCapture,
    CancelCapture,
    CancelTranscription,
}

#[derive(Debug, PartialEq, Eq)]
enum VoiceKeyOutcome {
    NotHandled,
    Consumed,
    Finished { samples: Vec<i16>, token: u64 },
    FinishFailed(String),
    CancelledRecording,
    CancelledTranscription,
}

fn voice_capture_key_action(
    state: &State,
    key: &KeyEvent,
    recording: bool,
    transcribing: bool,
) -> Option<VoiceKeyAction> {
    if (recording || transcribing) && voice_record_shortcut(key) {
        return Some(VoiceKeyAction::IgnoreShortcut);
    }
    if recording
        && key.kind == KeyEventKind::Press
        && matches!(key.code, KeyCode::Esc | KeyCode::Enter)
        && !voice_key_yields_to_dialog(state, key)
    {
        return Some(if key.code == KeyCode::Esc {
            VoiceKeyAction::CancelCapture
        } else {
            VoiceKeyAction::FinishCapture
        });
    }
    if transcribing
        && key.kind == KeyEventKind::Press
        && key.code == KeyCode::Esc
        && !voice_key_yields_to_dialog(state, key)
        && voice_esc_cancels(state, true, key)
    {
        return Some(VoiceKeyAction::CancelTranscription);
    }
    None
}

fn handle_voice_key_event<S: VoiceCaptureSlot>(
    state: &mut State,
    key: &KeyEvent,
    capture: &mut S,
    stt_pending: bool,
    draft_base: &mut Option<String>,
    gate: &mut VoiceTranscriptGate,
) -> VoiceKeyOutcome {
    match voice_capture_key_action(state, key, capture.has_recording(), stt_pending) {
        Some(VoiceKeyAction::IgnoreShortcut) => VoiceKeyOutcome::Consumed,
        Some(VoiceKeyAction::FinishCapture) => match capture.finish_recording() {
            Ok(samples) => VoiceKeyOutcome::Finished {
                samples,
                token: gate.issue(),
            },
            Err(error) => {
                gate.cancel();
                restore_voice_draft_base(state, draft_base);
                VoiceKeyOutcome::FinishFailed(error.to_string())
            }
        },
        Some(VoiceKeyAction::CancelCapture) => {
            capture.cancel_recording();
            gate.cancel();
            restore_voice_draft_base(state, draft_base);
            VoiceKeyOutcome::CancelledRecording
        }
        Some(VoiceKeyAction::CancelTranscription) => {
            gate.cancel();
            restore_voice_draft_base(state, draft_base);
            VoiceKeyOutcome::CancelledTranscription
        }
        None => VoiceKeyOutcome::NotHandled,
    }
}

/// `incomplete` marks a transcript with clauses that could not be recognized:
/// it is inserted for the user to read and confirm, never sent on its own.
const VOICE_ECHO_GUARD_MS: u64 = 450;
const VOICE_ECHO_MIN_CHARS: usize = 4;

fn is_voice_echo_artifact(text: &str, ms_since_tts_stop: Option<u64>) -> bool {
    let cleaned: String = text
        .chars()
        .filter(|c| {
            !c.is_whitespace()
                && !c.is_ascii_punctuation()
                && !matches!(c, '，' | '。' | '！' | '？' | '、' | '；' | '：')
        })
        .collect();
    if cleaned.is_empty() {
        return true;
    }
    ms_since_tts_stop.is_some_and(|ms| ms < VOICE_ECHO_GUARD_MS)
        && cleaned.chars().count() < VOICE_ECHO_MIN_CHARS
}

fn voice_reflex_allowed_for_capture(
    cfg: &crate::voice::VoiceConfig,
    voice_live: bool,
    incomplete: bool,
    overlapped_tts: bool,
) -> bool {
    !overlapped_tts && voice_reflex_allowed(cfg, voice_live, incomplete)
}

fn voice_live_should_steer(
    voice_live: bool,
    busy: bool,
    incomplete: bool,
    overlapped_tts: bool,
    text: &str,
    ms_since_tts_stop: Option<u64>,
) -> bool {
    voice_live
        && busy
        && !incomplete
        && !overlapped_tts
        && !text.trim().is_empty()
        && !is_voice_echo_artifact(text, ms_since_tts_stop)
}

fn voice_live_can_rearm(
    voice_live: bool,
    has_recorder: bool,
    has_stt: bool,
    has_modal_or_menu: bool,
    tts_speaking: bool,
    ms_since_tts_stop: Option<u64>,
) -> bool {
    voice_live
        && !has_recorder
        && !has_stt
        && !has_modal_or_menu
        && !tts_speaking
        && !ms_since_tts_stop.is_some_and(|ms| ms < VOICE_ECHO_GUARD_MS)
}

fn voice_capture_overlapped_tts(capture_tts_epoch: u64, current_tts_epoch: u64) -> bool {
    capture_tts_epoch != current_tts_epoch
}

#[allow(clippy::too_many_arguments)]
fn voice_idle_should_autosend(
    cfg: &crate::voice::VoiceConfig,
    voice_live: bool,
    busy: bool,
    attached: bool,
    incomplete: bool,
    text: &str,
    tts_speaking: bool,
    overlapped_tts: bool,
    ms_since_tts_stop: Option<u64>,
) -> bool {
    if !voice_completion_autosends(cfg, voice_live, busy, attached, incomplete) {
        return false;
    }
    if voice_live && (tts_speaking || overlapped_tts) {
        return false;
    }
    let echo_ms = if tts_speaking || overlapped_tts {
        Some(0)
    } else {
        ms_since_tts_stop
    };
    !is_voice_echo_artifact(text, echo_ms)
}

#[allow(clippy::too_many_arguments)]
fn voice_completion_autosends(
    cfg: &crate::voice::VoiceConfig,
    voice_live: bool,
    busy: bool,
    attached: bool,
    incomplete: bool,
) -> bool {
    !incomplete && (cfg.autosend || voice_live) && !busy && !attached
}

/// A desktop reflex acts on speech as heard; with clauses missing the transcript
/// is not what was said, so no reflex fires on it whatever the mode.
fn voice_reflex_allowed(cfg: &crate::voice::VoiceConfig, voice_live: bool, incomplete: bool) -> bool {
    !incomplete && (cfg.reflex_enabled || voice_live)
}

fn apply_live_voice_transcription(
    state: &mut State,
    res: &crate::voice::TranscriptionResult,
    badge: &str,
) {
    // Only recognized speech goes into the draft; a diagnostic about failed
    // clauses is shown in the hint and would otherwise be sent as dictation.
    insert_voice_completion_text(state, &res.text);
    let notice = res.notice.as_deref().map(|n| format!(" · {n}")).unwrap_or_default();
    state.ephemeral_hint = Some((
        format!("{badge}{notice} · 按 Enter 发送（/voice autosend on 或 /voice live 可免提直发）"),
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
    let notice = res.notice.as_deref().map(|n| format!(" · {n}")).unwrap_or_default();
    state.ephemeral_hint = Some((
        format!("{badge}{notice} · 已填入输入框（连接模型后按 Enter 发送）"),
        std::time::Instant::now(),
    ));
}

fn voice_esc_cancels(state: &State, pending_voice: bool, key: &KeyEvent) -> bool {
    pending_voice && state.picker.is_none() && key.code == KeyCode::Esc
}

/// Whether `/voice live` must let Enter or Esc through to an open approval,
/// question or update prompt instead of finishing or cancelling the capture.
/// The recorder keeps running like on the Alt+V shortcut: the dialog owns the
/// key, and the user answers it without losing the live session.
fn voice_key_yields_to_dialog(state: &State, key: &KeyEvent) -> bool {
    matches!(key.code, KeyCode::Esc | KeyCode::Enter)
        && (state.approval.is_some() || state.question.is_some() || state.update.prompting())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VoiceKeyRoute {
    IgnoreShortcut,
    CancelRecording,
    FinishRecording,
    CancelTranscription,
    StartRecording,
}

fn voice_key_route(
    has_recorder: bool,
    has_transcription: bool,
    state: &State,
    key: &KeyEvent,
) -> Option<VoiceKeyRoute> {
    if (has_recorder || has_transcription) && voice_record_shortcut(key) {
        return Some(VoiceKeyRoute::IgnoreShortcut);
    }
    let press = key.kind == KeyEventKind::Press;
    if has_recorder
        && press
        && matches!(key.code, KeyCode::Esc | KeyCode::Enter)
        && !voice_key_yields_to_dialog(state, key)
    {
        return Some(if key.code == KeyCode::Esc {
            VoiceKeyRoute::CancelRecording
        } else {
            VoiceKeyRoute::FinishRecording
        });
    }
    if has_transcription
        && press
        && !voice_key_yields_to_dialog(state, key)
        && voice_esc_cancels(state, true, key)
    {
        return Some(VoiceKeyRoute::CancelTranscription);
    }
    if press
        && !has_recorder
        && !has_transcription
        && !state.has_modal_or_menu()
        && voice_record_shortcut(key)
    {
        return Some(VoiceKeyRoute::StartRecording);
    }
    None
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
        line(out, "尚未配置语音模型。内置 SenseVoice-Small 将自动安装（/voice setup；按 Alt+V / F8 使用已就绪配置录音）：")?;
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
        line(out, &format!("后台正在下载内置语音模型 [{id}]，下载完成后自动启用。"))?;
    }
    line(out, "内置离线语音模型（固定一个，无需选择）：")?;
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
                "  {mark} {}  [{} · ~{} MiB] {}",
                spec.id,
                if ready { "已安装" } else { "未安装" },
                spec.size_mb,
                spec.label
            ),
        )?;
    }
    line(out, &format!("  语音源固定为内置本地模型；无需选择。实时字幕 350ms · 停顿自动断句 · 二层精校{}", if cfg.polish { "开" } else { "关" }))?;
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
    let start_recording = |out: &mut Screen<W>,
                           voice_rec: &mut Option<crate::voice::LiveRecorder>,
                           voice_tick: &mut usize,
                           cfg: &crate::voice::VoiceConfig|
     -> Result<()> {
        crate::voice_daemon::prewarm_in_background(runtime, cfg.clone());
        match crate::voice::LiveRecorder::start(cfg) {
            Ok(rec) => {
                *voice_tick = 0;
                line(out, &format!("🎙 开始语音录音（采集：{} · 语音源：{} · 语言：{} · 实时字幕：{} · 模式：{}）——{}按 Enter 结束（Esc 取消）。",
                    rec.backend(),
                    if cfg.source.eq_ignore_ascii_case("external") { format!("外部({})", cfg.external_profile) } else { format!("本地({})", crate::voice::preferred_native_model_id(cfg)) },
                    cfg.lang_badge(),
                    if cfg.streaming_subtitles { "开" } else { "关" },
                    if cfg.autosend && active_model.is_some() { "自动发送" } else { "填入输入框" },
                    if cfg.vad_auto_stop { "说完停顿自动结束，或" } else { "" }
                ))?;
                *voice_rec = Some(rec);
            }
            Err(e) => failure(out, &e.to_string())?,
        }
        Ok(())
    };
    match sub_low.as_str() {
        "" => {
            if voice_rec.is_some() {
                // Already recording: maintain the active recording (Enter finishes, Esc cancels).
            } else if voice_stt.is_some() || !voice_capture_ready(&cfg, active_model.as_ref()) {
                // Pending transcription or model not installed yet: show setup/config without
                // interrupting an active transcription.
                show_voice_config(out, state, &cfg, voice_install.pending(), color)?;
            } else {
                // Built-in SenseVoice-Small is ready: bare `/voice` starts recording directly.
                start_recording(out, voice_rec, voice_tick, &cfg)?;
            }
        }
        "record" => {
            if voice_rec.is_some() {
                // Shortcut repeats while recording only maintain the active recording.
            } else if voice_stt.is_some() {
                line(out, "语音正在识别中，请稍候或按 Esc 取消。")?;
            } else if !voice_capture_ready(&cfg, active_model.as_ref()) {
                if cfg.local_http_url.trim().is_empty() {
                    show_voice_config(out, state, &cfg, voice_install.pending(), color)?;
                } else {
                    line(
                        out,
                        &format!(
                            "语音未就绪：{}。/voice config 查看配置，或 /voice setup 切换到内置离线模型。",
                            voice_config_summary(&cfg)
                        ),
                    )?;
                }
            } else {
                start_recording(out, voice_rec, voice_tick, &cfg)?;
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
        "setup" | "install" | "model" | "models" | "use-local" => {
            // One built-in model: clean legacy voice assets, ensure SenseVoice-Small is installed.
            if let Ok(root) = crate::voice::voice_data_dir_checked() {
                let _ = crate::voice::cleanup_legacy_voice_assets_in(&root);
            }
            let pending_id = voice_install.pending().map(str::to_owned);
            let ready = voice_native_ready(crate::voice::BUILTIN_MODEL_ID);
            if ready {
                if cfg.needs_initial_setup() || !cfg.source.eq_ignore_ascii_case("local") {
                    local_voice_selection(&cfg, crate::voice::BUILTIN_MODEL_ID).save()?;
                }
                crate::voice_daemon::prewarm_in_background(runtime, cfg.clone());
                line(out, &format!(
                    "✓ 内置语音模型 [{}] 已就绪（离线可用 · 350ms 流式字幕 · 停顿自动断句 · 二层精校{}）。按 Alt+V / F8 录音。",
                    crate::voice::BUILTIN_MODEL_ID,
                    if cfg.polish { "开" } else { "关" }
                ))?;
            } else if let Some(id) = pending_id {
                line(out, &format!("正在后台下载内置语音模型 [{id}]（约 {} MiB）…", crate::voice::NATIVE_MODELS[0].size_mb))?;
            } else {
                select_voice_local(out, runtime, voice_install, &crate::voice::NATIVE_MODELS[0])?;
            }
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
                if !cfg.polish {
                    cfg.consent_endpoint.clear();
                    cfg.consent_model.clear();
                }
                crate::voice::revoke_polish_policy();
                cfg.save()?;
                line(out, "已关闭语音翻译（保持说话原语种输出）。")?;
            } else {
                let norm = crate::voice::normalize_language(target);
                if !crate::voice::is_valid_language_code(&norm) || norm == "auto" {
                    failure(out, &format!("无效的目标语言：{target}"))?;
                } else {
                    cfg.translate_to = norm;
                    crate::voice::revoke_polish_policy();
                    cfg.save()?;
                    line(out, &format!("已开启语音翻译目标：{}", cfg.lang_badge()))?;
                    line(out, &crate::voice::privacy_disclosure(&cfg, active_model.as_ref()))?;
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
                "" | "status" => {
                    line(out, &format!("语音二阶段代码术语精校：{}（用法：/voice polish on|off）",
                        if cfg.polish { "开启" } else { "关闭" }
                    ))?;
                    line(out, &crate::voice::privacy_disclosure(&cfg, active_model.as_ref()))?;
                }
                "on" | "1" | "true" => {
                    cfg.polish = true;
                    cfg.save()?;
                    line(out, "已开启语音二阶段代码术语精校（严格保留原语种与原意）。")?;
                    line(out, &crate::voice::privacy_disclosure(&cfg, active_model.as_ref()))?;
                }
                "off" | "0" | "false" => {
                    cfg.polish = false;
                    if cfg.translate_to.trim().is_empty() {
                        cfg.consent_endpoint.clear();
                        cfg.consent_model.clear();
                    }
                    crate::voice::revoke_polish_policy();
                    cfg.save()?;
                    line(out, "已关闭语音二阶段精校（直出 STT 原始转写），并已撤销在途请求。")?;
                }
                _ => line(out, "用法：/voice polish on|off")?,
            }
        }
        "consent" | "privacy" => {
            match rest.trim().to_ascii_lowercase().as_str() {
                "" | "status" => {
                    line(out, &crate::voice::privacy_disclosure(&cfg, active_model.as_ref()))?;
                }
                "on" | "1" | "true" | "confirm" => {
                    if let Some(model) = active_model.as_ref() {
                        line(out, &crate::voice::privacy_disclosure(&cfg, Some(model)))?;
                        cfg.consent_endpoint = crate::voice::endpoint_identity(model);
                        cfg.consent_model = model.name.clone();
                        cfg.save()?;
                        line(out, &format!(
                            "已确认语音文本仅发送至 {}（模型 {}），用于精校/翻译；模型或端点变化后需重新确认。",
                            cfg.consent_endpoint, cfg.consent_model
                        ))?;
                    } else {
                        failure(out, "未配置当前聊天模型，无法确认语音文本外部发送。")?;
                    }
                }
                "off" | "0" | "false" | "revoke" => {
                    cfg.consent_endpoint.clear();
                    cfg.consent_model.clear();
                    crate::voice::revoke_polish_policy();
                    cfg.save()?;
                    line(out, "已撤销语音文本外部发送授权，并取消在途精校/翻译请求。")?;
                }
                _ => line(out, "用法：/voice consent [status|on|off]")?,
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
        "config" => {
            if color {
                show_voice_config(out, state, &cfg, voice_install.pending(), true)?;
            } else {
                line(out, &format!("语音配置：当前 {}", voice_config_summary(&cfg)))?;
                if let Some(id) = voice_install.pending() {
                    line(out, &format!("后台正在下载本地原生语音小模型 [{id}]，完成后自动启用。"))?;
                }
                line(out, &crate::voice::privacy_disclosure(&cfg, active_model.as_ref()))?;
                line(out, &format!("Lyon Voice 2.0 诊断：{}", crate::voice::diagnose()))?;
                line(out, voice_usage())?;
            }
        }
        "status" | "doctor" => {
            line(out, &format!("语音配置：当前 {}", voice_config_summary(&cfg)))?;
            if let Some(id) = voice_install.pending() {
                line(out, &format!("后台正在下载本地原生语音小模型 [{id}]，完成后自动启用。"))?;
            }
            line(out, &crate::voice::privacy_disclosure(&cfg, active_model.as_ref()))?;
            line(out, &format!("Lyon Voice 2.0 诊断：{}", crate::voice::diagnose()))?;
            line(out, voice_usage())?;
        }
        "help" | "?" => {
            line(out, voice_usage())?;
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
                        line(out, &crate::voice::privacy_disclosure(&cfg, active_model.as_ref()))?;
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
    #[cfg(not(windows))]
    let mut input = unix_input::Input::default();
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
    let mut voice_draft_base: Option<String> = None;
    let mut voice_gate = VoiceTranscriptGate::default();
    let mut voice_stt_token: u64 = 0;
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
                voice_gate.cancel();
                restore_voice_draft_base(&mut state, &mut voice_draft_base);
                state.status.clear();
                out.restore()?;
                failure(&mut out, &err)?;
            } else if rec.auto_stopped() {
                let r = voice_rec.take().unwrap();
                let cfg = crate::voice::VoiceConfig::load();
                let ws = std::env::current_dir()?;
                if discovery_runtime.is_none() {
                    discovery_runtime = Some(tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?);
                }
                match r.finish() {
                    Ok(samples) => {
                        state.status = format!("◌ 正在高精度识别语音 [{}]… (Esc 取消)", cfg.lang_badge());
                        voice_stt_token = voice_gate.issue();
                        voice_stt = Some(discovery_runtime.as_ref().unwrap().spawn(async move {
                            crate::voice::transcribe_pcm(samples, &cfg, None, Some(&ws)).await
                        }));
                    }
                    Err(e) => {
                        voice_gate.cancel();
                        restore_voice_draft_base(&mut state, &mut voice_draft_base);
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
        if voice_stt.as_ref().is_some_and(tokio::task::JoinHandle::is_finished)
            && let Some(rt) = &discovery_runtime
        {
            let task = voice_stt.take().unwrap();
            if !voice_gate.accepts(voice_stt_token) {
                state.status.clear();
            } else {
            state.status.clear();
            match rt.block_on(task) {
                Ok(Ok(res)) => {
                    restore_voice_draft_base(&mut state, &mut voice_draft_base);
                    apply_preview_voice_transcription(&mut state, &res);
                }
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
        input.guard(state.approval.is_some() || state.question.is_some() || state.update.prompting());
        let Some(event) = input.next(wait)? else {
            continue;
        };
        if let Event::Resize(cols, rows) = event {
            let (cols, rows) = terminal::size().unwrap_or((cols, rows));
            if grid_changed(&out, cols, rows) { resized(&mut out, &mut state, cols, rows, color)?; }
        }
        let action = match event {
            // Production Enter/Esc/shortcut lifecycle. Keep key-release Enter
            // out of draft submission while a capture is active.
            Event::Key(key)
                if voice_capture_key_action(&state, &key, voice_rec.is_some(), voice_stt.is_some()).is_some()
                    || (voice_rec.is_some()
                        && key.code == KeyCode::Enter
                        && !voice_key_yields_to_dialog(&state, &key)) =>
            {
                let outcome = handle_voice_key_event(
                    &mut state,
                    &key,
                    &mut voice_rec,
                    voice_stt.is_some(),
                    &mut voice_draft_base,
                    &mut voice_gate,
                );
                match outcome {
                    VoiceKeyOutcome::Consumed | VoiceKeyOutcome::NotHandled => {}
                    VoiceKeyOutcome::Finished { samples, token } => {
                        let cfg = crate::voice::VoiceConfig::load();
                        let ws = std::env::current_dir()?;
                        if discovery_runtime.is_none() {
                            discovery_runtime = Some(tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?);
                        }
                        state.status = format!("◌ 正在高精度识别语音 [{}]… (Esc 取消)", cfg.lang_badge());
                        voice_stt_token = token;
                        voice_stt = Some(discovery_runtime.as_ref().unwrap().spawn(async move {
                            crate::voice::transcribe_pcm(samples, &cfg, None, Some(&ws)).await
                        }));
                    }
                    VoiceKeyOutcome::FinishFailed(e) => {
                        state.status.clear();
                        out.restore()?;
                        failure(&mut out, &e)?;
                    }
                    VoiceKeyOutcome::CancelledRecording | VoiceKeyOutcome::CancelledTranscription => {
                        if let Some(task) = voice_stt.take() { task.abort(); }
                        state.status.clear();
                        out.restore()?;
                        line(&mut out, "已取消语音录音/识别。")?;
                    }
                }
                continue;
            }
            Event::Key(key) if (voice_rec.is_some() || voice_stt.is_some())
                && key.kind == KeyEventKind::Press
                && !voice_key_yields_to_dialog(&state, &key)
                && key.code == KeyCode::Char('c')
                && key.modifiers.contains(KeyModifiers::CONTROL) => {
                if let Some(rec) = voice_rec.take() { rec.cancel(); }
                if let Some(task) = voice_stt.take() { task.abort(); }
                voice_gate.cancel();
                restore_voice_draft_base(&mut state, &mut voice_draft_base);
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
            Command::Clear => clear_view(&mut out, &mut state, None)?,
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
mod tests;

#[cfg(test)]
mod subagent_ui;

#[cfg(test)]
mod display_torture;

#[cfg(test)]
mod w4_04_ui_ux_plan;
