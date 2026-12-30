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

#[cfg(test)]
#[path = "terminal/tests/mouse_capture_tests.rs"]
mod mouse_capture_tests;
#[cfg(test)]
#[path = "terminal/tests/voice_session_reset.rs"]
mod voice_session_reset;
#[cfg(test)]
#[path = "terminal/tests/voice_finish_keeps_committed_text.rs"]
mod voice_finish_keeps_committed_text;
mod state;
mod render;
pub(crate) use render::*;
mod session;
pub(crate) use session::*;
mod misc;
pub(crate) use misc::*;
mod live;
use live::*;
mod preview;
use preview::*;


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
    (Command::Local("/voice"), "/voice", if cfg!(target_os = "macos") { "语音配置与录音（Option+V / F8 按已就绪配置录音，Option+L 连续对话；Option 被键盘布局占用时按字形 √ / ¬，LYON_DARWIN_GLYPH_SHORTCUTS=off 关闭字形匹配）：/voice [live|model|lang|speak|reflex|daemon|音频路径]" } else { "语音配置与录音（Alt+V / F8 按已就绪配置录音，Alt+L 连续对话）：/voice [live|model|lang|speak|reflex|daemon|音频路径]" }),
    (Command::Local("/desktop"), "/desktop", "Lyonfall 原生桌面反射与屏幕感知：/desktop [windows|observe|reflex <指令>|note <内容>]"),
    (Command::Local("/live"), "/live", "启动 Lyon Live 面板（4 层 fail-closed 校验通过才执行）：/live [--mode auto_act|copilot_guide] [--hide-mode minimize|withdraw|none] [--sidecar 路径] [--pubkey HEX] [-- 面板参数]"),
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
pub(crate) struct TaskStep {
    pub(crate) text: String,
    pub(crate) status: String,
}

#[derive(Default)]
pub(crate) struct State {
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
pub(crate) enum Menu {
    Slash,
    Mention { at: usize, query: String },
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) enum Theme {
    #[default]
    Default,
    Ocean,
    Mono,
    Edge,
    Sigil,
}


#[derive(Default)]
struct Search {
    query: String,
    index: usize,
    prompts: Vec<String>,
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


pub(crate) enum Action {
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
    (if cfg!(target_os = "macos") { "Option+V / F8" } else { "Alt+V / F8" }, "按已就绪的语音配置开始录音（Enter 结束 · Esc 取消；未就绪时提示配置）"),
    (if cfg!(target_os = "macos") { "Option+L" } else { "Alt+L" }, "开启/关闭免提连续实时语音对话（/voice live）"),
    ("Ctrl+R", "搜索历史输入"),
    ("F6", "复制最近回复（/copy N 复制倒数第 N 条）"),
    ("Tab", "补全命令或 @ 文件引用"),
    ("PgUp/PgDn", "菜单翻页 · 空闲时回看输出"),
    ("Ctrl+C", "取消当前任务；空闲时退出"),
    ("@", "引用工作目录内的文件"),
    ("/", "打开命令菜单；/help 关键词 筛选"),
];


/// Programs that take the clipboard text on stdin, tried in order by `/copy`.
#[cfg(all(unix, not(target_os = "macos")))]
const CLIPBOARD_PROGRAMS: &[&[&str]] =
    &[&["wl-copy"], &["xclip", "-selection", "clipboard"], &["xsel", "--clipboard", "--input"]];
#[cfg(target_os = "macos")]
const CLIPBOARD_PROGRAMS: &[&[&str]] = &[&["pbcopy"]];


/// How long `/copy` waits for a clipboard program to accept the text.
const CLIPBOARD_WAIT: std::time::Duration = std::time::Duration::from_secs(2);



const SKILL_REF_PREFIX: &str = "/@skill/";




/// What a line resolves to: a built-in command, a custom command from the catalog, a
/// skill addressed by its directory name, or nothing.
pub(crate) enum Resolved<'c, 'a> {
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
        ("live", if cfg!(target_os = "macos") { "开启/关闭免提连续实时语音对话（Option+L；LYON_DARWIN_GLYPH_SHORTCUTS=off 关闭字形匹配）" } else { "开启/关闭免提连续实时语音对话（Alt+L）" }),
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
pub(crate) enum Entry {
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











const APPROVAL_GRACE: std::time::Duration = std::time::Duration::from_millis(400);


#[derive(Debug, PartialEq)]
pub(crate) enum Job {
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





#[derive(Debug, PartialEq)]
pub(crate) enum Notice {
    Line(String),
    Status(String),
    /// The engine's completion notice: released through the gate at once, so the
    /// last pending fact never outlives the turn.
    Finished,
    Ignore,
}



pub(crate) struct Running {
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

pub(crate) struct BackgroundRun {
    // None holds only unstarted jobs until their session returns to the foreground.
    running: Option<Running>,
    queue: std::collections::VecDeque<Job>,
    pending_approval: Option<crate::engine::Approval>,
    pending_question: Option<crate::engine::Question>,
    notified_wait: bool,
}



























/// Queues `text` as a user turn; a full queue keeps it in the draft instead.
pub(crate) enum SessionPeer {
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





#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SteerOutcome {
    Accepted,
    Closed,
    Failed,
}


















/// What a clipboard program did with the text.
#[derive(Debug, PartialEq)]
pub(crate) enum Clip {
    Exited(bool),
    Missing,
    Stuck,
    Serving,
}






















#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ScheduleScope {
    session_id: Option<String>,
    workspace_root: std::path::PathBuf,
}


pub(crate) struct BoundSchedule {
    inner: crate::commands::Schedule,
    scopes: std::collections::HashMap<u64, ScheduleScope>,
    pending: Vec<(u64, String, ScheduleScope)>,
}


const LOADING_REDRAW_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);
const LOADING_POLL_MS: u64 = 80;

#[derive(Default)]
struct LoadingThrottle {
    last: Option<std::time::Instant>,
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
pub(crate) struct TextAnchor {
    line_abs: usize,
    byte: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Selection {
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

pub(crate) struct Screen<W> {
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






static MOUSE_CAPTURE_ACTIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);












// Use one grid for erasure, the scroll region and the replay, even during a drag.
static FRAME_BUDGET: std::sync::OnceLock<std::sync::Mutex<lyon_tui::FrameBudgetTracker>> =
    std::sync::OnceLock::new();




const INLINE_RESIZE_QUIET: std::time::Duration = std::time::Duration::from_millis(320);

















type ChoiceView = (ListView, Vec<(String, String)>);



/// A list prompt laid out for one width: the highlighted row, the header page on
/// screen, the hint (with its paging suffix once the header has more than one page)
/// and the status row. The page only picks the visible part of a long header; the
/// keys answer at once whatever page is shown.
pub(crate) struct ListView {
    actions: Vec<(String, String)>,
    selected: usize,
    page: String,
    hint: String,
    status: String,
    pinned_status: bool,
}



















/// A transcript line as the review viewport paints it: the unwrapped prose
/// gutter is hidden in compact history, so selection anchors stay in raw
/// `plain_line` bytes and subtract `gutter` to reach the displayed text.
pub(crate) struct ScrollLine<'a> {
    plain: Cow<'a, str>,
    gutter: usize,
}





















type VoiceInstallResult = Result<(std::path::PathBuf, std::path::PathBuf, std::path::PathBuf)>;

/// A background native-model install. A newer selection or cancellation bumps the
/// generation and aborts the old task, so an old completion can never save its model.
#[derive(Default)]
pub(crate) struct VoiceInstall {
    generation: u64,
    target: Option<String>,
    task: Option<tokio::task::JoinHandle<(u64, String, VoiceInstallResult)>>,
}



pub(crate) struct AbortOnDrop(Option<tokio::task::AbortHandle>);









/// How a stopped recorder's audio is finalized. The stream is kept when it holds
/// anything a plain decode would lose: a frozen clause or a preview still in
/// flight; otherwise the whole recording goes through the full engine once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VoiceStopAction {
    FinalizeStream,
    FinalizePlain,
}


/// Final text of a streaming session: the tail past the committed cursor is
/// decoded once, then Layer 2 polish is awaited within budget. Falls back to
/// the full-buffer transcription when streaming produced nothing usable.
type PendingVoiceTick = (
    tokio::task::JoinHandle<(crate::voice::StreamSession, Option<crate::voice::StreamStep>)>,
    AbortOnDrop,
);


/// Upper bound on one full-engine decode during finalization. The streaming
/// session and the retries are already bounded; without this a decoder that
/// never exits would hold the final result (and the whole-buffer fallback after
/// it) open indefinitely, and the child would outlive a cancelled caller.
const FINAL_DECODE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);


















/// Device-independent capture boundary used by the production key handler and
/// by fake-backend tests (optionally implemented for `Option<LiveRecorder>`).
pub(crate) trait VoiceCaptureSlot {
    fn has_recording(&self) -> bool;
    fn finish_recording(&mut self) -> std::result::Result<Vec<i16>, String>;
    fn cancel_recording(&mut self);
}


#[derive(Default)]
pub(crate) struct VoiceTranscriptGate {
    epoch: u64,
}


#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VoiceKeyAction {
    IgnoreShortcut,
    FinishCapture,
    CancelCapture,
    CancelTranscription,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum VoiceKeyOutcome {
    NotHandled,
    Consumed,
    Finished { samples: Vec<i16>, token: u64 },
    FinishFailed(String),
    CancelledRecording,
    CancelledTranscription,
}



/// `incomplete` marks a transcript with clauses that could not be recognized:
/// it is inserted for the user to read and confirm, never sent on its own.
const VOICE_ECHO_GUARD_MS: u64 = 450;
const VOICE_ECHO_MIN_CHARS: usize = 4;













#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VoiceKeyRoute {
    IgnoreShortcut,
    CancelRecording,
    FinishRecording,
    CancelTranscription,
    StartRecording,
}






#[cfg(test)]
mod tests;

#[cfg(test)]
mod subagent_ui;

#[cfg(test)]
mod display_torture;

#[cfg(test)]
mod w4_04_ui_ux_plan;
