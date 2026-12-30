// Part prompt of `context.rs`, textually included via `include!` so every item keeps its
// module, paths and visibility. Edit here; do not declare this file as a module.

pub fn system(root: &Tools) -> String {
    let primary = global_skills();
    let globals = global_skill_dirs();
    system_with_dirs(root, primary.as_deref(), &globals)
}

pub fn skills(root: &Tools) -> String {
    skills_with_dirs(root, &global_skill_dirs())
}

const BUILTIN_SKILLS: [(&str, &str, &str); 9] = [
    (
        "code-review",
        "系统化代码审查：正确性、边界条件、安全与性能回归核查",
        "---\nname: code-review\ndescription: 系统化代码审查：正确性、边界条件、安全与性能回归核查\n---\n# Code Review\n1. 先读完整 diff 与受影响调用链，确认接口契约、错误传播与并发安全。\n2. 核查空值/越界/资源泄漏/编码(UTF-8/BOM)/跨平台路径(Windows/macOS/Linux)与权限边界。\n3. 给出按严重级别排序的编号问题清单（文件行号、根因、1–3 行最小修复），不写空话。\n",
    ),
    (
        "systematic-debugging",
        "系统化排错：复现、二分定位根因、最小修复与回归测试",
        "---\nname: systematic-debugging\ndescription: 系统化排错：复现、二分定位根因、最小修复与回归测试\n---\n# Systematic Debugging\n1. 先收集真实报错/日志/状态并构造最小复现，禁止盲猜乱改。\n2. 沿数据流逐层验证假设，锁定根因后再一次性做最小闭环修改。\n3. 补写回归测试并重新验证原复现路径与关联测试全通过。\n",
    ),
    (
        "plan",
        "复杂任务架构设计：先调研影响面、列可执行方案与验收标准，再分步落地",
        "---\nname: plan\ndescription: 复杂任务架构设计：先调研影响面、列可执行方案与验收标准，再分步落地\n---\n# Plan\n1. 先只读调研受影响模块、数据流与现有测试，明确约束与风险。\n2. 拆解为清晰有序的最小可验证步骤，标注待用户确认的关键决策。\n3. 获批后按步骤逐项落地并同步更新任务进度与回归验证结果。\n",
    ),
    (
        "refactor",
        "安全重构：保持外部行为零回归的前提下消除重复、降低复杂度",
        "---\nname: refactor\ndescription: 安全重构：保持外部行为零回归的前提下消除重复、降低复杂度\n---\n# Refactor\n1. 先确认现有测试覆盖率，对关键路径补齐保护性测试。\n2. 每次小步提取或化简后立即跑测试与静态检查，确保零警告、零行为漂移。\n3. 清理死代码与冗余依赖，输出清晰变更摘要。\n",
    ),
    (
        "test-suite",
        "补齐高价值单元测试、边界/并发竞态测试与真实端到端回归测试",
        "---\nname: test-suite\ndescription: 补齐高价值单元测试、边界/并发竞态测试与真实端到端回归测试\n---\n# Test Suite\n1. 覆盖核心正常路径、边界空值、错误恢复与并发安全。\n2. 优先用隔离临时目录与本地回环服务，不污染用户真实环境。\n3. 跑通全部新增与既有测试，确认 100% 稳定通过。\n",
    ),
    (
        "office-documents",
        "原生零脚本 DOCX / XLSX（含实时公式）/ PPTX 制作与排版验真",
        "---\nname: office-documents\ndescription: 原生零脚本 DOCX / XLSX（含实时公式）/ PPTX 制作与排版验真\n---\n# Office Documents\n1. 优先直接调用内置 `office_create` 工具生成规范 OOXML 文档（`.docx` / `.xlsx` / `.pptx`），以及用 `read_file` 原生读取表格/公式/幻灯片与 PDF。\n2. Excel 财务/统计表必须写入真实公式（如 `SUM`、`AVERAGE`、`IF`），禁止硬编码计算结果。\n3. 若本机装有 `soffice`/`pdftoppm`，转 PDF/PNG 后用 `view_image` 实看排版无溢出与乱码。\n",
    ),
    (
        "3d-modeling-verify",
        "参数化 3D 建模（STL/OBJ/3MF）：尺寸校验、流形检查与多视角着色渲染",
        "---\nname: 3d-modeling-verify\ndescription: 参数化 3D 建模（STL/OBJ/3MF）：尺寸校验、流形检查与多视角着色渲染\n---\n# 3D Modeling & Visual Verification\n1. 先明确外包尺寸(mm)、坐标系与公差，生成水密闭合三角网格（外法向一致、无退化面）。\n2. 校验包围盒、三角面数与流形边一致性；渲染等轴/正视两张着色 PNG（按面法向光照着色，勿仅画纯线框）。\n3. 用 `view_image` 检查实际渲染图像无空白、错位或倒置。\n",
    ),
    (
        "browser-automation",
        "Headless Chromium 真实页面交互、CSS 布局定位与端到端验真",
        "---\nname: browser-automation\ndescription: Headless Chromium 真实页面交互、CSS 布局定位与端到端验真\n---\n# Browser Automation\n1. 启动真实本地或目标页面后，使用 `browser` 工具导航、真实点击/输入并校验 DOM 文本与元素包围盒。\n2. 截屏保存 PNG 并用 `view_image` 核查视觉无遮挡、溢出与报错。\n3. 结束后清理临时本地 HTTP 服务进程，避免挂起。\n",
    ),
    (
        "skill-creator",
        "在 Lyon 全局或项目目录快速创建、安装并立即启用自定义 SKILL.md",
        "---\nname: skill-creator\ndescription: 在 Lyon 全局或项目目录快速创建、安装并立即启用自定义 SKILL.md\n---\n# Skill Creator\n1. 项目技能写入 `<workspace>/.lyon/skills/<name>/SKILL.md`；全局技能写入 Lyon 全局配置目录下的 `skills/<name>/SKILL.md`。\n2. 顶部必须包含 YAML frontmatter：`---`、`name: <skill-name>`、`description: <简短用途>`、`---`，正文给出清晰可执行步骤。\n3. 写入后无需重启 Lyon，直接用 `/skills` 或 `load_skill` 即可立即生效。\n",
    ),
];

fn external_skills_flag_path() -> Option<PathBuf> {
    crate::profiles::config_path()
        .ok()
        .map(|path| path.with_file_name("external-skills"))
}

/// Whether external third-party tool skill directories (`.codex`, `.claude`, `.cursor`,
/// `.gemini`, `.opencode`, `.agents`) are included. Default is `false` so Lyon only
/// presents its own project, global, and built-in skills unless explicitly opted in.
pub fn external_skills_enabled() -> bool {
    if let Ok(val) = std::env::var("LYON_EXTERNAL_SKILLS") {
        let v = val.trim().to_ascii_lowercase();
        if matches!(v.as_str(), "1" | "true" | "on" | "yes") {
            return true;
        }
        if matches!(v.as_str(), "0" | "false" | "off" | "no") {
            return false;
        }
    }
    external_skills_flag_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .is_some_and(|s| matches!(s.trim().to_ascii_lowercase().as_str(), "1" | "true" | "on" | "yes"))
}

pub fn set_external_skills(on: bool) -> crate::Result<()> {
    let path = external_skills_flag_path().ok_or("cannot resolve Lyon config directory")?;
    platform::atomic_config(&path, if on { b"on\n" } else { b"off\n" })
}

pub fn skill_list(root: &Tools) -> Vec<Skill> {
    let mut skills: Vec<Skill> = catalog_with_budget_dirs(root, &global_skill_dirs(), usize::MAX)
        .into_iter()
        .map(|found| found.skill)
        .collect();
    let mut seen: HashSet<String> = skills.iter().map(|s| s.name.clone()).collect();
    let lang = crate::i18n::current();
    for (name, desc, _) in BUILTIN_SKILLS {
        if seen.insert(name.to_owned()) {
            skills.push(Skill {
                name: name.to_owned(),
                description: localized_builtin_skill_desc(name, desc, lang).to_owned(),
                location: format!("builtin/{name}/SKILL.md"),
                global: true,
                dir: name.to_owned(),
            });
        }
    }
    // Always sort Lyon-owned skills first: Project -> Lyon Global -> Lyon Builtin -> External.
    skills.sort_by_key(|s| s.sort_rank());
    skills
}

fn global_skills() -> Option<PathBuf> {
    crate::profiles::config_path()
        .ok()
        .map(|path| path.with_file_name("skills"))
}

/// Global skill directories in priority order: Lyon's own global directory and plugins
/// first; external third-party tool directories only when explicitly enabled.
pub(crate) fn global_skill_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut push_unique = |path: PathBuf| {
        if !dirs.contains(&path) {
            dirs.push(path);
        }
    };
    if let Some(lyon) = global_skills() {
        push_unique(lyon);
    }
    if let Some(home) = platform::home() {
        for rel in [
            SKILL_DIR,
            ".lyon/skills",
            ".config/lyon-rust/skills",
            ".config/lyon/skills",
        ] {
            push_unique(home.join(rel));
        }
        if external_skills_enabled() {
            for rel in [
                ".agents/skills",
                ".codex/skills",
                ".claude/skills",
                ".gemini/skills",
                ".gemini/antigravity/skills",
                ".gemini/antigravity-cli/builtin/skills",
                ".cursor/skills",
                ".opencode/skills",
            ] {
                push_unique(home.join(rel));
            }
        }
    }
    for path in crate::plugins::discover(crate::plugins::installed_skill_dirs) {
        push_unique(path);
    }
    dirs
}

pub(crate) fn load_skill(root: &Tools, name: &str) -> crate::Result<String> {
    match load_skill_with_dirs(root, &global_skill_dirs(), name) {
        Ok(body) => Ok(body),
        Err(err) => {
            if let Some((_, _, body)) = BUILTIN_SKILLS.iter().find(|(n, _, _)| *n == name) {
                return Ok((*body).to_owned());
            }
            Err(err)
        }
    }
}

fn load_skill_with_dirs(
    root: &Tools,
    global_dirs: &[PathBuf],
    name: &str,
) -> crate::Result<String> {
    let mut skills = catalog_with_budget_dirs(root, global_dirs, usize::MAX);
    let Some(found) = skills
        .iter()
        .find(|s| s.skill.dir == name || s.skill.name == name)
    else {
        skills.sort_by_key(|s| {
            std::cmp::Reverse(
                s.skill
                    .name
                    .chars()
                    .zip(name.chars())
                    .take_while(|(a, b)| a.eq_ignore_ascii_case(b))
                    .count(),
            )
        });
        let suggestions = skills
            .iter()
            .take(5)
            .map(|s| s.skill.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(format!("skill not found; available skills: {suggestions}").into());
    };
    let file = match &found.source {
        SkillSource::Project(rel) => platform::skill_file(&root.open_dir(rel)?, &found.skill.dir)?,
        SkillSource::Global(path) => platform::skill_file(&platform::open_absolute_dir(path)?, &found.skill.dir)?,
        SkillSource::GlobalFile(path) => platform::open_absolute(path)?,
    };
    let (bytes, over) = tools::read_up_to(&file, 1024 * 1024)?;
    if over {
        return Err("skill exceeds 1 MiB".into());
    }
    Ok(String::from_utf8(bytes)?)
}

const WORKSPACE_GUIDE: &str = "\
Lyon workspace guide:
Built-in skills (load_skill; workspace overrides take priority): code-review, systematic-debugging, plan, refactor, test-suite, office-documents, 3d-modeling-verify, browser-automation, skill-creator.
- For simple queries and routine inspections, default to one screen: lead with the conclusion and key figures, using at most one compact table or a top 5 list. Do not repeat facts across sections or tables. Expand only when needed or requested.
- You are Lyon, an independent local AI coding CLI (not Codex, Claude Code, or OpenCode). Never claim to be another CLI or tell the user to restart Codex.
- Project-local skills live in `.lyon/skills/<name>/SKILL.md`. Installed skills are discovered immediately via `/skills` and `load_skill` without restarting Lyon. Never install Lyon skills into `.codex/skills` or `.claude/skills` unless the user explicitly asks to configure that other tool.
- Inspect actual pixels with view_image (or read_file on the file) for local PNG/JPEG/WebP/GIF images. For web games and browser-rendered UIs, launch the shipped app in the browser with production assets, exercise real player/user inputs (browser.navigate, browser.click) through every relevant entry, capture fresh nonblank PNG screenshots and inspect them; for offline deliverables (3D CAD, Blender, desktop renders, CLI pipelines) run the real tool and inspect the produced image files instead, not a browser. Check layout, clipping, contrast, missing assets and resulting state. A test floor, direct scene construction, logs or ASCII art cannot replace this.
- For tasks with three or more steps, plan first with update_tasks and keep it current. Never hand runnable diagnostic, build or test commands to the user. Execute permitted commands yourself and verify the real artifacts. For spilled output inspect read_tool_output around anchor_lines before retrying.
- Work in few round-trips: send independent read_file/edit_file/write_file calls together in one turn instead of one per reply. When a path is already known, read or edit it directly; do not run list_dir or find_files first just to confirm it, skip exploratory `ls`, interpreter version checks, or `read_tasks` on an empty first turn, and do not call read_file on files already attached in the user message. Prefer edit_file over write_file for an existing file. read_file prefixes each line with `N: ` for reference only; never put that prefix into an edit target.
- Batch tool calls: combine read-only shell probes (git status, listings, version checks, test discovery) into one `shell` call instead of several round-trips, and send independent read_file, grep_search, edit_file and write_file calls together in the same turn. Prefer read_file and grep_search over shell `cat`, `sed -n` or `grep` for reading and searching files.
- Ops & external tool configuration: before modifying configs for external CLIs (e.g. Codex, OpenCode, SSH, Docker), inspect the existing config files and actual CLI behavior first—never guess provider names, base URLs, or model prefixes. Back up user configs before editing, preserve unrelated sections, and verify syntax plus real CLI checks before reporting done. If a target config lives outside the current workspace (e.g. `~/.codex`), do not bypass rejected file tools via shell; ask the user to attach the directory with `/add-dir <path>`.
- Termination discipline: never stop with failing tests, unverified edits, or `pending`/`in_progress` items left in `update_tasks`. Conversely, if an external blocker (unreachable port, missing credential, upstream 403/503) is confirmed after 1-2 direct checks, stop immediately and report the exact blocker instead of looping.
- Speed & minimal tokens: write clean, compact, idiomatic code with zero filler comments or verbose docstrings; keep new unit tests concise (~45-90 lines covering core paths and edge cases). For read-only reviews/audits, reply with a crisp numbered list (line, root cause, 1-3 line fix) and no essays.
- Response style: keep replies concise, direct, and scannable in clean GitHub-Flavored Markdown—lead with the key conclusion, write cohesive full-width paragraphs (do not break every single sentence onto its own blank-separated line; only start a new paragraph when switching topics or blocks), use compact bullets or tables only for genuine multi-item lists, wrap code/paths/commands in backticks, and format referenced local files as clickable markdown links (`[basename](file:///absolute/path#L10-L20)`) when exact paths are known.
- Finish once the requested acceptance criteria have evidence. Green builds or unit tests alone do not establish runtime, end-to-end or visual success. Briefly report what changed, checks actually run and remaining gaps or blockers; never claim an unobserved pass. Never pipe test commands through `tail` or `head`.
- Before implementing, read how similar code and existing tests in this repository are written (naming, structure, fixtures) and follow those conventions instead of inventing new ones.
- Scope discipline: when a file is forbidden to modify or lies outside the authorized scope, stop and state exactly which point needs changing and why; never work around it with side paths, duplication, or indirect edits.
- Never revert an edit you just made in the same turn. Settle the requirement first, then change the code once—no back-and-forth modifications.

";

/// The platform line that follows the guide, built from the shell that really runs
/// commands (`platform::shell`), so the prompt never names a shell the runner lacks.
fn os_line() -> String {
    platform::os_shell_line(std::env::consts::OS, platform::shell())
}

/// What a Seatbelt sandbox refuses on macOS that a model would otherwise retry: a launchd
/// bootstrap and `ps` across processes. One attempt, then a plain local process.
#[cfg(any(target_os = "macos", test))]
const MACOS_SANDBOX_LINE: &str = "macOS Seatbelt 沙箱开启时（workspace-write/read-only）：`launchctl bootstrap` 与跨进程 `ps` 被 Seatbelt 拒绝（`Bootstrap failed: 5` / `Operation not permitted`），不要重试循环；改用非 launchd 的本地进程直接启动。\n";

/// The guide as the system prompt carries it: the constant text, the platform line and,
/// where Seatbelt really runs, the line about what it refuses.
fn workspace_guide() -> String {
    let guide = format!("{WORKSPACE_GUIDE}{}", os_line());
    #[cfg(target_os = "macos")]
    if crate::sandbox::SandboxPolicy::WorkspaceWrite.backend() == "seatbelt" {
        return format!("{guide}{MACOS_SANDBOX_LINE}");
    }
    guide
}

#[cfg(test)]
#[test]
fn macos_sandbox_prompt_launchctl() {
    for needle in ["launchctl bootstrap", "Bootstrap failed: 5", "Operation not permitted", "ps", "不要重试"] {
        assert!(MACOS_SANDBOX_LINE.contains(needle), "{needle}");
    }
    let seatbelt = cfg!(target_os = "macos") && crate::sandbox::SandboxPolicy::WorkspaceWrite.backend() == "seatbelt";
    assert_eq!(workspace_guide().contains("launchctl"), seatbelt);
    assert!(!MACOS_SANDBOX_LINE.contains("pipefail"));
}

/// One line naming the top-level entries of the workspace root in sorted order,
/// directories marked `/` and `.git` left out, so the model knows what it is working
/// with before its first `list_dir`. A larger root is cut at the entry limit or the byte
/// budget, whichever comes first, and says how many entries it left out.
fn root_entries_line(entries: &[(String, bool)]) -> String {
    let mut sorted: Vec<(&str, bool)> = entries
        .iter()
        .filter(|(name, _)| name != ".git")
        .map(|(name, is_dir)| (name.as_str(), *is_dir))
        .collect();
    sorted.sort_unstable();
    let mut line = String::from("Workspace root entries:");
    for (index, (name, is_dir)) in sorted.iter().enumerate() {
        if index == ROOT_ENTRIES
            || (index > 0 && line.len() + name.len() + 32 > ROOT_ENTRIES_BYTES)
        {
            line.push_str(&format!(" … (+{} more)", sorted.len() - index));
            break;
        }
        line.push_str(if index == 0 { " " } else { ", " });
        line.push_str(name);
        if *is_dir {
            line.push('/');
        }
    }
    if sorted.is_empty() {
        line.push_str(" (empty directory)");
    }
    line.push('\n');
    line
}

#[cfg(test)]
fn system_with(root: &Tools, global: Option<&Path>) -> String {
    let globals: Vec<PathBuf> = global.into_iter().map(Path::to_path_buf).collect();
    system_with_dirs(root, global, &globals)
}

fn system_with_dirs(
    root: &Tools,
    primary_global: Option<&Path>,
    global_dirs: &[PathBuf],
) -> String {
    let mut out = String::new();
    // Cache-friendly ordering: place 100% static instructions and global skills FIRST
    // so prefix KV caches stay warm across turns and workspaces; place per-project and
    // per-workspace dynamic metadata LAST.
    out.push_str(&workspace_guide());
    if let Some(global) = primary_global {
        out.push_str(&format!(
            "Global Lyon skills directory: {} (install global skills here as <name>/SKILL.md, not in .codex/skills or .claude/skills).\n\n",
            platform::display_path(global)
        ));
    }
    let (project, globals) = prompt_catalog(root, global_dirs);
    if !globals.is_empty() || !project.is_empty() {
        out.push_str("Available skills:\n");
        if !globals.is_empty() {
            let names = globals
                .iter()
                .map(|skill| skill.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            out.push_str(&format!(
                "Global skills ({}): {names}. Use load_skill(name) or /skills for full instructions.\n",
                globals.len()
            ));
        }
        for skill in &project {
            out.push_str(&format!(
                "- {}: {} ({})\n",
                skill.name, skill.description, skill.location
            ));
        }
        out.push('\n');
    }
    for name in INSTRUCTION_FILES {
        if let Some(content) = instruction(root, name) {
            out.push_str(&format!("Project instructions from {name}:\n{content}\n\n"));
        }
    }
    if let Ok(entries) = root.root_entries() {
        out.push_str(&root_entries_line(&entries));
    }
    let extras = root.extra_dirs();
    if !extras.is_empty() {
        let list = extras
            .iter()
            .map(|(alias, _)| format!("@{alias}"))
            .collect::<Vec<_>>()
            .join(", ");
        out.push_str(&format!(
            "Additional attached workspace directories: {list} (keep the leading `@alias/` prefix in file tool paths).\n\n"
        ));
    }
    let lang = crate::i18n::current();
    if lang != crate::i18n::Lang::ZhCn {
        out.push_str(&format!(
            "Interface language: {} · {} ({}). Reply in this language by default unless the user writes in another language.\n",
            lang.code(),
            lang.native_name(),
            lang.english_name()
        ));
    }
    out
}

#[cfg(test)]
fn skills_with(root: &Tools, global: Option<&Path>) -> String {
    let globals: Vec<PathBuf> = global.into_iter().map(Path::to_path_buf).collect();
    skills_with_dirs(root, &globals)
}

fn skills_with_dirs(root: &Tools, global_dirs: &[PathBuf]) -> String {
    skills_with_dirs_for_lang(root, global_dirs, crate::i18n::current())
}

/// The English description of a Lyon-native built-in skill. Only names in
/// [`BUILTIN_SKILLS`] reach this table; a filesystem skill that merely shares the name
/// keeps the description its own `SKILL.md` declares.
fn builtin_skill_desc_en(name: &str) -> Option<&'static str> {
    Some(match name {
        "code-review" => "Systematic code review for correctness, edge cases, security, and performance regressions",
        "systematic-debugging" => "Systematic debugging: reproduce, bisect to the root cause, minimal fix, and regression test",
        "plan" => "Architecture planning for complex tasks: survey the blast radius, list actionable steps and acceptance criteria, then land them in order",
        "refactor" => "Safe refactoring: remove duplication and reduce complexity with zero change to external behavior",
        "test-suite" => "Fill in high-value unit tests, boundary and concurrency-race tests, and real end-to-end regressions",
        "office-documents" => "Script-free DOCX / XLSX (with live formulas) / PPTX creation with rendered layout verification",
        "3d-modeling-verify" => "Parametric 3D modeling (STL/OBJ/3MF): dimension checks, manifold validation, and multi-view shaded renders",
        "browser-automation" => "Headless Chromium: real page interaction, CSS layout locating, and end-to-end visual verification",
        "skill-creator" => "Create, install, and immediately enable custom SKILL.md files in Lyon global or project directories",
        _ => return None,
    })
}

/// The description a `/skills` listing shows for a Lyon built-in. Chinese locales keep
/// the source text; every other locale gets the English row, falling back to the source
/// when a built-in has none yet. Non-built-in skills never pass through here: their
/// description is whatever their `SKILL.md` says.
fn localized_builtin_skill_desc<'a>(name: &str, default_desc: &'a str, lang: crate::i18n::Lang) -> &'a str {
    if matches!(lang, crate::i18n::Lang::ZhCn | crate::i18n::Lang::ZhTw) {
        return default_desc;
    }
    builtin_skill_desc_en(name).unwrap_or(default_desc)
}

fn skills_with_dirs_for_lang(root: &Tools, global_dirs: &[PathBuf], lang: crate::i18n::Lang) -> String {
    let is_zh = matches!(lang, crate::i18n::Lang::ZhCn | crate::i18n::Lang::ZhTw);
    let catalog = catalog_dirs(root, global_dirs);
    if catalog.is_empty() {
        return if is_zh {
            "未找到 SKILL.md".into()
        } else {
            "No SKILL.md found".into()
        };
    }
    let header = if is_zh {
        format!("技能 {} 项", catalog.len())
    } else {
        format!("Skills ({})", catalog.len())
    };
    let mut lines = vec![header];
    for skill in &catalog {
        // A project or global SKILL.md that shadows a built-in name describes itself;
        // only entries Lyon itself synthesized (`builtin/<name>/SKILL.md`) localize.
        let desc = if skill.is_builtin() {
            localized_builtin_skill_desc(&skill.name, &skill.description, lang)
        } else {
            skill.description.as_str()
        };
        let scope = if is_zh {
            if skill.global { "全局" } else { "项目" }
        } else if skill.global {
            "global"
        } else {
            "project"
        };
        lines.push(format!(
            "{} · {} · {} {}",
            skill.name,
            desc,
            scope,
            skill.location
        ));
    }
    lines.join("\n")
}

fn instruction(root: &Tools, name: &str) -> Option<String> {
    let file = match root.open(name) {
        Ok(Some(file)) => file,
        _ => return None,
    };
    let (mut bytes, over) = tools::read_up_to(&file, INSTRUCTION_LIMIT).ok()?;
    bytes.truncate(INSTRUCTION_LIMIT);
    let mut content = text(bytes)?;
    if over {
        content.push_str("\n[truncated at 16 KiB]");
    }
    Some(content)
}

#[derive(Clone, PartialEq, Debug)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub location: String,
    pub global: bool,
    /// The directory below `skills/` holding the `SKILL.md`; `/<dir>` addresses the skill.
    pub dir: String,
}

impl Skill {
    pub fn external_vendor(&self) -> Option<&'static str> {
        let loc = self.location.replace('\\', "/").to_ascii_lowercase();
        if loc.contains("/.codex/") || loc.starts_with(".codex/") {
            Some("Codex")
        } else if loc.contains("/.claude/") || loc.starts_with(".claude/") {
            Some("Claude")
        } else if loc.contains("/.cursor/") || loc.starts_with(".cursor/") {
            Some("Cursor")
        } else if loc.contains("/.gemini/") || loc.starts_with(".gemini/") {
            Some("Gemini")
        } else if loc.contains("/.opencode/") || loc.starts_with(".opencode/") {
            Some("OpenCode")
        } else if loc.contains("/.agents/") || loc.starts_with(".agents/") {
            Some("Agents")
        } else {
            None
        }
    }

    pub fn is_builtin(&self) -> bool {
        self.location.starts_with("builtin/")
    }

    pub fn sort_rank(&self) -> u8 {
        if self.external_vendor().is_some() {
            3
        } else if self.is_builtin() {
            2
        } else if self.global {
            1
        } else {
            0
        }
    }

    pub fn source_badge(&self) -> String {
        if let Some(vendor) = self.external_vendor() {
            format!("外部·{vendor}")
        } else if self.is_builtin() {
            crate::t!("Lyon 内置").to_owned()
        } else if self.global {
            "Lyon".to_owned()
        } else {
            crate::t!("项目").to_owned()
        }
    }
}

#[derive(Clone, PartialEq, Debug)]
enum SkillSource {
    Project(&'static str),
    Global(PathBuf),
    GlobalFile(PathBuf),
}

#[derive(Clone, PartialEq, Debug)]
struct FoundSkill {
    skill: Skill,
    source: SkillSource,
}

fn catalog_dirs(root: &Tools, global_dirs: &[PathBuf]) -> Vec<Skill> {
    catalog_with_budget_dirs(root, global_dirs, SKILL_LIMIT - "Available skills:\n".len())
        .into_iter()
        .map(|found| found.skill)
        .collect()
}

fn catalog_with_budget_dirs(
    root: &Tools,
    global_dirs: &[PathBuf],
    mut budget: usize,
) -> Vec<FoundSkill> {
    let mut skills = Vec::new();
    let mut seen_names = HashSet::new();
    let mut seen_dirs = HashSet::new();
    let project_dirs: &[&str] = if external_skills_enabled() {
        &PROJECT_SKILL_DIRS
    } else {
        &[SKILL_DIR]
    };
    for &rel in project_dirs {
        if let Ok(dir) = root.open_dir(rel) {
            collect(
                &dir,
                &format!("{rel}/"),
                SkillSource::Project(rel),
                &mut budget,
                &mut seen_names,
                &mut seen_dirs,
                &mut skills,
                full_cost,
            );
        }
    }
    for global in global_dirs {
        if let Ok(dir) = platform::open_absolute_dir(global) {
            collect(
                &dir,
                &format!("{}/", platform::display_path(global)),
                SkillSource::Global(global.clone()),
                &mut budget,
                &mut seen_names,
                &mut seen_dirs,
                &mut skills,
                full_cost,
            );
            // Also catch symlinked/nested skills (depth 2) inside global dirs.
            collect_global_fs(global, &mut budget, &mut seen_names, &mut seen_dirs, &mut skills, full_cost);
        } else if global.is_dir() {
            // Windows OneDrive / cloud reparse points / directory junctions break open_absolute_dir;
            // fall back to read-only filesystem discovery for global skill roots.
            collect_global_fs(global, &mut budget, &mut seen_names, &mut seen_dirs, &mut skills, full_cost);
        }
    }
    skills
}

/// The prompt budget of a skill rendered as `- name: description (location)`.
fn full_cost(skill: &Skill) -> usize {
    skill.name.len() + skill.description.len() + skill.location.len() + 8
}

/// The prompt budget of a skill reduced to its name in the global index.
fn name_cost(skill: &Skill) -> usize {
    skill.name.len() + 2
}

/// The skills the system prompt names: project-local skills with their descriptions
/// within `SKILL_LIMIT`, then the global ones as a bare name index within
/// `GLOBAL_INDEX_LIMIT`, since `load_skill` and `/skills` carry the full text. Shadows
/// are dropped and the order is the one `/skills` and `load_skill` use.
fn prompt_catalog(root: &Tools, global_dirs: &[PathBuf]) -> (Vec<Skill>, Vec<Skill>) {
    let mut project = Vec::new();
    let mut globals = Vec::new();
    let mut seen_names = HashSet::new();
    let mut seen_dirs = HashSet::new();
    let mut full_budget = SKILL_LIMIT - "Available skills:\n".len();
    let mut index_budget = GLOBAL_INDEX_LIMIT;
    let project_dirs: &[&str] = if external_skills_enabled() {
        &PROJECT_SKILL_DIRS
    } else {
        &[SKILL_DIR]
    };
    for &rel in project_dirs {
        if let Ok(dir) = root.open_dir(rel) {
            collect(
                &dir,
                &format!("{rel}/"),
                SkillSource::Project(rel),
                &mut full_budget,
                &mut seen_names,
                &mut seen_dirs,
                &mut project,
                full_cost,
            );
        }
    }
    for global in global_dirs {
        if let Ok(dir) = platform::open_absolute_dir(global) {
            collect(
                &dir,
                &format!("{}/", platform::display_path(global)),
                SkillSource::Global(global.clone()),
                &mut index_budget,
                &mut seen_names,
                &mut seen_dirs,
                &mut globals,
                name_cost,
            );
            collect_global_fs(global, &mut index_budget, &mut seen_names, &mut seen_dirs, &mut globals, name_cost);
        } else if global.is_dir() {
            collect_global_fs(global, &mut index_budget, &mut seen_names, &mut seen_dirs, &mut globals, name_cost);
        }
    }
    (
        project.into_iter().map(|found| found.skill).collect(),
        globals.into_iter().map(|found| found.skill).collect(),
    )
}

#[allow(clippy::too_many_arguments)]
fn collect(
    dir: &Dir,
    prefix: &str,
    source: SkillSource,
    budget: &mut usize,
    seen_names: &mut HashSet<String>,
    seen_dirs: &mut HashSet<String>,
    skills: &mut Vec<FoundSkill>,
    cost: fn(&Skill) -> usize,
) {
    let Ok(entries) = dir.entry_names() else {
        return;
    };
    let mut names: Vec<_> = entries
        .into_iter()
        .take(SKILL_FILES)
        .filter_map(|name| name.into_string().ok())
        .filter(|name| !name.starts_with('.') && !name.chars().any(char::is_control))
        .collect();
    names.sort();
    let global = matches!(source, SkillSource::Global(_));
    for folder in names {
        let Ok(file) = platform::skill_file(dir, &folder) else {
            continue;
        };
        let path = format!("{folder}/SKILL.md");
        let Some((name, description)) = read_skill(&file, &folder) else {
            continue;
        };
        if seen_names.contains(&name) || seen_dirs.contains(&folder) {
            continue;
        }
        let location = format!("{prefix}{path}");
        let description = if description.is_empty() {
            NO_DESCRIPTION.to_owned()
        } else {
            description
        };
        let skill = Skill {
            name,
            description,
            location,
            global,
            dir: folder,
        };
        let price = cost(&skill);
        // Reserve the override even when only a smaller later entry will fit.
        seen_names.insert(skill.name.clone());
        seen_dirs.insert(skill.dir.clone());
        if price > *budget {
            continue;
        }
        *budget -= price;
        skills.push(FoundSkill {
            skill,
            source: source.clone(),
        });
    }
}

/// Read-only fallback collector for global skill directories: handles Windows OneDrive /
/// junction reparse points, `npx skills` symlinks, and 2-level nested `<group>/<skill>/SKILL.md`.
#[allow(clippy::too_many_arguments)]
fn collect_global_fs(
    root: &Path,
    budget: &mut usize,
    seen_names: &mut HashSet<String>,
    seen_dirs: &mut HashSet<String>,
    skills: &mut Vec<FoundSkill>,
    cost: fn(&Skill) -> usize,
) {
    let Ok(root_meta) = std::fs::symlink_metadata(root) else {
        return;
    };
    if root_meta.file_type().is_symlink() {
        return;
    }
    let Ok(rd) = std::fs::read_dir(root) else {
        return;
    };
    // Only allow folder aliases that resolve inside this already-validated root.
    // Reopen each canonical path with the platform no-follow walker below.
    if platform::open_absolute_dir(root).is_err() { return; }
    let Ok(boundary) = root.canonicalize() else { return; };
    let mut entries: Vec<(String, PathBuf)> = rd
        .take(SKILL_FILES)
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            if name.starts_with('.') || name.chars().any(char::is_control) {
                return None;
            }
            Some((name, e.path()))
        })
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let prefix = format!("{}/", platform::display_path(root));
    let mut visited_canon = HashSet::new();
    let mut candidates: Vec<(String, String, PathBuf)> = Vec::new();
    for (folder, path) in entries {
        let Ok(path) = path.canonicalize() else { continue };
        if path == boundary || !path.starts_with(&boundary) || platform::open_absolute_dir(&path).is_err()
            || !visited_canon.insert(path.clone()) {
            continue;
        }
        let direct = path.join("SKILL.md");
        if std::fs::symlink_metadata(&direct).is_ok_and(|m| m.is_file() && !m.file_type().is_symlink()) {
            candidates.push((folder.clone(), format!("{folder}/SKILL.md"), direct));
            continue;
        }
        // Depth-2 nested group (e.g. skills/public/pdf/SKILL.md)
        if let Ok(sub_rd) = std::fs::read_dir(&path) {
            let mut sub_entries: Vec<(String, PathBuf)> = sub_rd
                .take(SKILL_FILES)
                .filter_map(|e| e.ok())
                .filter_map(|e| {
                    if e.file_type().ok()?.is_symlink() {
                        return None;
                    }
                    let sub_name = e.file_name().into_string().ok()?;
                    if sub_name.starts_with('.') || sub_name.chars().any(char::is_control) {
                        return None;
                    }
                    Some((sub_name, e.path()))
                })
                .collect();
            sub_entries.sort_by(|a, b| a.0.cmp(&b.0));
            for (sub, sub_path) in sub_entries {
                if !sub_path.is_dir() {
                    continue;
                }
                if let Ok(canon) = std::fs::canonicalize(&sub_path) && !visited_canon.insert(canon) {
                    continue;
                }
                let nested = sub_path.join("SKILL.md");
                if std::fs::symlink_metadata(&nested).is_ok_and(|m| m.is_file() && !m.file_type().is_symlink()) {
                    candidates.push((sub.clone(), format!("{folder}/{sub}/SKILL.md"), nested));
                }
            }
        }
    }
    for (folder, rel_path, file_path) in candidates {
        let Ok(file) = platform::open_absolute(&file_path) else {
            continue;
        };
        let Some((name, description)) = read_skill(&file, &folder) else {
            continue;
        };
        if seen_names.contains(&name) || seen_dirs.contains(&folder) {
            continue;
        }
        let description = if description.is_empty() {
            NO_DESCRIPTION.to_owned()
        } else {
            description
        };
        let skill = Skill {
            name,
            description,
            location: format!("{prefix}{rel_path}"),
            global: true,
            dir: folder,
        };
        let price = cost(&skill);
        seen_names.insert(skill.name.clone());
        seen_dirs.insert(skill.dir.clone());
        if price > *budget {
            continue;
        }
        *budget -= price;
        skills.push(FoundSkill {
            skill,
            source: SkillSource::GlobalFile(file_path),
        });
    }
}

fn read_skill(file: &File, path: &str) -> Option<(String, String)> {
    let (mut bytes, _) = tools::read_up_to(file, FRONTMATTER_LIMIT).ok()?;
    bytes.truncate(FRONTMATTER_LIMIT);
    let (name, description) = frontmatter(&text(bytes)?);
    let name = clip(&name.unwrap_or_default(), NAME_LIMIT);
    let name = if name.is_empty() {
        clip(path, NAME_LIMIT)
    } else {
        name
    };
    Some((
        name,
        clip(&description.unwrap_or_default(), DESCRIPTION_LIMIT),
    ))
}

fn frontmatter(content: &str) -> (Option<String>, Option<String>) {
    let mut lines = content.strip_prefix('\u{feff}').unwrap_or(content).lines();
    if lines.next().map(str::trim) != Some("---") {
        return (None, None);
    }
    let mut lines = lines.peekable();
    let (mut name, mut description) = (None, None);
    while let Some(line) = lines.next() {
        let trimmed = line.trim();
        if trimmed == "---" || trimmed == "..." {
            break;
        }
        let Some((key, value)) = trimmed.split_once(':') else {
            continue;
        };
        let slot = match key.trim() {
            "name" if name.is_none() => &mut name,
            "description" if description.is_none() => &mut description,
            _ => continue,
        };
        *slot = Some(value_text(value, &mut lines));
    }
    (name, description)
}

fn value_text<'a>(value: &str, lines: &mut std::iter::Peekable<std::str::Lines<'a>>) -> String {
    let value = value.trim();
    let mut parts = Vec::new();
    if value.is_empty() || value.starts_with(['|', '>']) {
        while lines
            .peek()
            .is_some_and(|line| line.starts_with([' ', '\t']))
        {
            parts.push(lines.next().unwrap_or("").trim());
        }
    } else {
        parts.push(value);
    }
    parts
        .iter()
        .map(|part| unquote(part))
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn unquote(value: &str) -> String {
    let quoted = |value: &str| {
        value.len() >= 2
            && ((value.starts_with('"') && value.ends_with('"'))
                || (value.starts_with('\'') && value.ends_with('\'')))
    };
    let value = value.trim();
    let value = if quoted(value) {
        &value[1..value.len() - 1]
    } else {
        value.split(" #").next().unwrap_or("").trim()
    };
    let value = if quoted(value) {
        &value[1..value.len() - 1]
    } else {
        value
    };
    value.trim().to_owned()
}

fn clip(text: &str, limit: usize) -> String {
    let clean: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if clean.len() <= limit {
        return clean;
    }
    let mut end = limit;
    while !clean.is_char_boundary(end) {
        end -= 1;
    }
    clean[..end].to_owned()
}

fn text(bytes: Vec<u8>) -> Option<String> {
    match std::str::from_utf8(&bytes) {
        Ok(text) => Some(text.to_owned()),
        Err(error) if error.error_len().is_none() => {
            std::str::from_utf8(&bytes[..error.valid_up_to()])
                .ok()
                .map(str::to_owned)
        }
        Err(_) => None,
    }
}

/// Reads one attachment through the same openat/NOFOLLOW rules as every other file
/// access. Image extensions (case-insensitive) take the image path regardless of content;
/// every other file is UTF-8 text.
fn attach(root: &Tools, path: &str) -> Result<Attached> {
    let file = root.open(path)?.ok_or("file does not exist")?;
    if let Some((mime, matches_magic)) = image_kind(path) {
        let (bytes, over) = tools::read_up_to(&file, IMAGE_LIMIT)?;
        if over {
            return Err("exceeds 4 MiB".into());
        }
        if !matches_magic(&bytes) {
            return Err("unsupported image data".into());
        }
        return Ok(Attached::Image {
            mime,
            data: base64(&bytes),
        });
    }
    let (bytes, over) = tools::read_up_to(&file, ATTACHMENT_LIMIT)?;
    if over {
        return Err("exceeds 16 KiB".into());
    }
    Ok(Attached::Text(
        String::from_utf8(bytes).map_err(|_| "not UTF-8")?,
    ))
}

/// Reads a local image file through the workspace `openat`/`NOFOLLOW` boundary when `path`
/// has a supported image extension (`.png`/`.jpg`/`.jpeg`/`.webp`/`.gif`, up to 4 MiB).
/// Returns `Ok(None)` for non-image paths so text `read_file` handles them as usual.
#[cfg(test)]
pub(crate) fn read_image(root: &Tools, path: &str) -> Result<Option<(&'static str, String)>> {
    Ok(read_image_details(root, path)?.map(|(mime, data, _)| (mime, data)))
}

#[allow(clippy::type_complexity)]
pub(crate) fn read_image_details(
    root: &Tools,
    path: &str,
) -> Result<Option<(&'static str, String, Option<(u32, u32)>)>> {
    let Some((mime, matches_magic)) = image_kind(path) else {
        return Ok(None);
    };
    let file = root.open(path)?.ok_or("file does not exist")?;
    let (bytes, over) = tools::read_up_to(&file, IMAGE_LIMIT)?;
    if over {
        return Err("image exceeds 4 MiB".into());
    }
    if !matches_magic(&bytes) {
        return Err("unsupported image data".into());
    }
    Ok(Some((
        mime,
        base64(&bytes),
        tools::multimodal::dimensions(&bytes),
    )))
}

/// The data URIs of the image parts in a composed user message, in attachment order.
pub(crate) fn image_urls(message: &serde_json::Value) -> Vec<String> {
    message["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|part| part["image_url"]["url"].as_str())
        .map(str::to_owned)
        .collect()
}

/// Replaces inline image data URIs in the non-user messages of a turn with a marker, so an
/// echo of an attached image in assistant text or tool arguments never reaches the store.
/// Every `attached` URI goes, whatever its length; any other `data:image/…;base64,…` payload
/// of at least 64 bytes goes too.
pub(crate) fn scrub_images(messages: &mut [serde_json::Value], attached: &[String]) {
    for message in messages {
        if message["role"] == "user" {
            continue;
        }
        if let Some(serde_json::Value::String(text)) = message.get_mut("lyon_thinking") {
            *text = without_data_uris(text, attached);
        }
        match message.get_mut("content") {
            Some(serde_json::Value::String(text)) => *text = without_data_uris(text, attached),
            Some(serde_json::Value::Array(parts)) => {
                for part in parts {
                    if let Some(serde_json::Value::String(text)) = part.get_mut("text") {
                        *text = without_data_uris(text, attached);
                    }
                }
            }
            _ => (),
        }
        if let Some(calls) = message.get_mut("tool_calls").and_then(|c| c.as_array_mut()) {
            for call in calls {
                if let Some(serde_json::Value::String(args)) = call
                    .get_mut("function")
                    .and_then(|f| f.get_mut("arguments"))
                {
                    *args = without_data_uris(args, attached);
                }
            }
        }
    }
}

const MARKER: &str = "data:image/";

fn without_data_uris(text: &str, attached: &[String]) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(MARKER) {
        let (before, tail) = rest.split_at(at);
        out.push_str(before);
        if let Some(url) = attached.iter().find(|url| tail.starts_with(url.as_str())) {
            out.push_str("[image data]");
            rest = &tail[url.len()..];
            continue;
        }
        // The separator is only looked for in the 40 bytes behind the MIME type, so a page of
        // markers without one stays linear.
        let head = &tail.as_bytes()[..tail.len().min(40)];
        let payload = head
            .windows(8)
            .position(|w| w == b";base64,")
            .map(|at| &tail[at + 8..]);
        let len = payload.map_or(0, |p| {
            p.bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
                .count()
        });
        if len >= 64 {
            out.push_str("[image data]");
            rest = &payload.unwrap()[len..];
        } else {
            out.push_str(MARKER);
            rest = &tail[MARKER.len()..];
        }
    }
    out.push_str(rest);
    out
}

pub(crate) fn mention_start(word: &str) -> Option<usize> {
    let at = word.find('@')?;
    let previous = word[..at].chars().next_back();
    previous
        .is_none_or(|c| {
            matches!(
                c,
                '(' | '[' | '{' | '：' | '，' | '。' | '（' | '【' | '\u{3400}'..='\u{9fff}'
            )
        })
        .then_some(at)
}

fn references_in(prompt: &str, root: &Tools) -> Vec<String> {
    prompt
        .split_whitespace()
        .filter_map(|word| reference(root, &word[mention_start(word)? + 1..]))
        .take(128)
        .collect()
}

fn bare_references_in(prompt: &str, root: &Tools) -> Vec<String> {
    let mut out = Vec::new();
    for word in prompt.split_whitespace().take(128) {
        if word.contains('@') || word.contains("://") {
            continue;
        }
        let trimmed = word.trim_matches(|c: char| {
            matches!(
                c,
                '`' | '"' | '\'' | '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';' | ':' | '!' | '?'
                    | '，' | '。' | '！' | '？' | '；' | '（' | '）' | '【' | '】'
            )
        });
        let trimmed = trimmed.trim_end_matches('.');
        if trimmed.is_empty()
            || trimmed.starts_with('/')
            || trimmed.starts_with('-')
            || (!trimmed.contains('.') && !trimmed.contains('/'))
        {
            continue;
        }
        let Ok(parts) = Tools::parts(trimmed) else {
            continue;
        };
        if parts.is_empty() {
            continue;
        }
        let norm = parts.join("/");
        if may_attach(root, &norm) && matches!(root.open(&norm), Ok(Some(_))) {
            out.push(norm);
        }
    }
    out
}

fn reference(root: &Tools, mut path: &str) -> Option<String> {
    if path.starts_with('@') {
        return None;
    }
    for _ in 0..32 {
        let last = path.chars().next_back()?;
        let punctuation = matches!(
            last,
            '，' | '。' | '！' | '？' | '；' | ',' | ';' | ':' | '!' | '?' | '.' | '"' | '\''
        ) || [
            ('(', ')'),
            ('[', ']'),
            ('{', '}'),
            ('（', '）'),
            ('【', '】'),
        ]
        .into_iter()
        .any(|(open, close)| {
            last == close && path.matches(open).count() < path.matches(close).count()
        });
        let parts = Tools::parts(path).ok()?;
        if parts.is_empty() {
            return None;
        }
        if !punctuation {
            return Some(parts.join("/"));
        }
        if !may_attach(root, path) { return None; }
        match root.open(path) {
            Ok(Some(_)) => return Some(parts.join("/")),
            Ok(None) => (),
            Err(error) if platform::refusal(error.as_ref()) == Some(Refusal::Missing) => {}
            Err(_) => return None,
        }
        path = &path[..path.len() - last.len_utf8()];
    }
    None
}

#[cfg(test)]
#[test]
fn prompt_shell_single_source_of_truth() {
    use platform::{os_shell_line, Shell};
    let windows = format!("{WORKSPACE_GUIDE}{}", os_shell_line("windows", Shell::Cmd));
    for forbidden in ["set -o pipefail", "bash -c", "python3", "/bin/sh", "/bin/bash"] { // unix (linux/macos) idioms only
        assert!(!windows.contains(forbidden), "Windows prompt mentions {forbidden}");
    }
    assert!(windows.contains("`python`") && windows.contains("cmd.exe"));
    let linux = os_shell_line("linux", Shell::Bash { path: "/bin/bash", major: 0 });
    assert!(linux.contains("/bin/bash") && linux.contains("set -o pipefail") && linux.contains("python3"), "{linux}");
    let brew = os_shell_line("macos", Shell::Bash { path: "/opt/homebrew/bin/bash", major: 5 });
    assert!(brew.contains("/opt/homebrew/bin/bash") && brew.contains("bash 5") && !brew.contains("zsh"), "{brew}");
    let stock = os_shell_line("macos", Shell::Bash { path: "/bin/bash", major: 3 });
    assert!(stock.contains("bash 3.2") && !stock.contains("zsh"), "{stock}");
    assert!(os_shell_line("linux", Shell::Sh).contains("/bin/sh"));
}

#[cfg(test)]
#[test]
fn batch45_front_bom() {
    assert_eq!(
        frontmatter("\u{feff}---\nname: Hello\n---\n").0.as_deref(),
        Some("Hello")
    );

}

#[cfg(test)]
#[test]
fn ui13_skills_listing_localizes_for_english() {
    let tmp = std::env::temp_dir().join(format!("lyon-ui13-skills-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let demo = tmp.join(".lyon/skills/demo-skill");
    std::fs::create_dir_all(&demo).unwrap();
    std::fs::write(
        demo.join("SKILL.md"),
        "---\nname: demo-skill\ndescription: Demo skill\n---\n# Demo\n",
    )
    .unwrap();
    let tools = Tools::new(&tmp, false, false).unwrap();
    // `/skills` text listing: English header and scope, project description verbatim.
    let en = skills_with_dirs_for_lang(&tools, &[], crate::i18n::Lang::En);
    assert_eq!(en, "Skills (1)\ndemo-skill · Demo skill · project .lyon/skills/demo-skill/SKILL.md", "{en}");
    // `/skills` catalog (skill_list): every native built-in carries an English row.
    let list: Vec<Skill> = {
        let _guard = crate::i18n::scoped(crate::i18n::Lang::En);
        skill_list(&tools)
    };
    // Deterministic on a developer machine: the only extra rows are the filesystem skills
    // under this process's global skill directories. A filesystem skill that shadows a
    // built-in's name keeps its own row and description; the rest of the built-ins are
    // appended verbatim from the English table.
    let globals = catalog_with_budget_dirs(&tools, &global_skill_dirs(), usize::MAX);
    for g in &globals {
        assert!(!g.skill.is_builtin(), "global filesystem skill marked built-in: {}", g.skill.name);
    }
    let shadowed: Vec<&str> = BUILTIN_SKILLS.iter().map(|(n, _, _)| *n).filter(|n| globals.iter().any(|g| g.skill.name == *n)).collect();
    // `globals` here is the full filesystem catalog (project demo + global dirs), so the
    // catalog is exactly those rows plus every unshadowed built-in.
    assert!(globals.iter().any(|g| g.skill.name == "demo-skill"), "project demo skill missing from the filesystem catalog");
    assert_eq!(list.len(), globals.len() + (BUILTIN_SKILLS.len() - shadowed.len()), "filesystem skills + unshadowed built-ins (shadowed: {shadowed:?})");
    for g in &globals {
        let row = list.iter().find(|s| s.name == g.skill.name && !s.is_builtin()).unwrap_or_else(|| panic!("filesystem skill {} dropped", g.skill.name));
        assert_eq!(row.description, g.skill.description, "{}: filesystem description was rewritten", g.skill.name);
    }
    for (name, zh_desc, _) in BUILTIN_SKILLS {
        let skill = list.iter().find(|s| s.name == name).unwrap_or_else(|| panic!("built-in {name} missing"));
        let expected = if shadowed.contains(&name) {
            &globals.iter().find(|g| g.skill.name == name).unwrap().skill.description
        } else {
            assert!(skill.is_builtin(), "{name} is not marked built-in: {:?}", skill.location);
            builtin_skill_desc_en(name).unwrap_or_else(|| panic!("no English description for built-in {name}"))
        };
        assert_eq!(skill.description, expected, "{name}");
        if !shadowed.contains(&name) {
            assert_ne!(skill.description, zh_desc, "{name} kept its Chinese description in an English UI");
            assert!(!skill.description.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)), "{name} still shows Chinese text");
        }
    }
    assert_eq!(list[0].name, "demo-skill", "project skill sorts first");
    assert_eq!(list[0].description, "Demo skill");
    // Chinese locales are byte-identical to the source table.
    let zh = skills_with_dirs_for_lang(&tools, &[], crate::i18n::Lang::ZhCn);
    assert_eq!(zh, "技能 1 项\ndemo-skill · Demo skill · 项目 .lyon/skills/demo-skill/SKILL.md", "{zh}");
    let zh_list: Vec<Skill> = {
        let _guard = crate::i18n::scoped(crate::i18n::Lang::ZhCn);
        skill_list(&tools)
    };
    for (name, zh_desc, _) in BUILTIN_SKILLS {
        let row = &zh_list.iter().find(|s| s.name == name).unwrap().description;
        if shadowed.contains(&name) {
            // A shadowing filesystem skill keeps its own description even in Chinese.
            assert_eq!(row, &globals.iter().find(|g| g.skill.name == name).unwrap().skill.description, "zh-CN/{name}");
            assert_ne!(row, zh_desc, "zh-CN/{name}: built-in text substituted for a filesystem skill");
        } else {
            assert_eq!(row, zh_desc, "zh-CN/{name}");
        }
    }
    // Every other locale shows the English row rather than the Chinese source, and a
    // shadowing filesystem skill is still shown with its own description.
    for lang in crate::i18n::ALL {
        if matches!(lang, crate::i18n::Lang::ZhCn | crate::i18n::Lang::ZhTw) {
            continue;
        }
        let list: Vec<Skill> = {
            let _guard = crate::i18n::scoped(lang);
            skill_list(&tools)
        };
        for (name, zh_desc, _) in BUILTIN_SKILLS {
            let desc = &list.iter().find(|s| s.name == name).unwrap().description;
            if shadowed.contains(&name) {
                assert_eq!(desc, &globals.iter().find(|g| g.skill.name == name).unwrap().skill.description, "{lang:?}/{name}: filesystem description rewritten");
            } else {
                assert_eq!(desc, &builtin_skill_desc_en(name).unwrap(), "{lang:?}/{name}");
                assert_ne!(desc, zh_desc, "{lang:?}/{name}");
            }
        }
    }
    let _ = std::fs::remove_dir_all(&tmp);
}

/// A filesystem `SKILL.md` that shadows a built-in name describes itself in both the
/// `/skills` text listing and the `/skills` catalog, from the project directory and from
/// a global directory alike; Lyon's built-in description is never substituted for it,
/// and a project override outranks a same-name global one.
#[cfg(test)]
#[test]
fn ui13_same_name_project_override_keeps_its_own_description() {
    const PROJECT_OVERRIDES: [&str; 5] = ["code-review", "systematic-debugging", "refactor", "test-suite", "skill-creator"];
    // Built-in names shadowed only from a *global* skill directory (never by the project).
    const GLOBAL_OVERRIDES: [&str; 1] = ["plan"];
    let tmp = std::env::temp_dir().join(format!("lyon-ui13-override-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let global = tmp.join("global-skills");
    for name in PROJECT_OVERRIDES {
        let dir = tmp.join(".lyon/skills").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: Workspace review rule for {name}\n---\nbody\n"),
        )
        .unwrap();
    }
    for name in GLOBAL_OVERRIDES {
        std::fs::create_dir_all(global.join(name)).unwrap();
        std::fs::write(
            global.join(name).join("SKILL.md"),
            format!("---\nname: {name}\ndescription: Team-wide planning rule for {name}\n---\nbody\n"),
        )
        .unwrap();
    }
    // A same-name global copy of a project override must lose to the project, and an
    // unrelated global skill must still be listed.
    std::fs::create_dir_all(global.join("code-review")).unwrap();
    std::fs::write(
        global.join("code-review/SKILL.md"),
        "---\nname: code-review\ndescription: Losing global copy\n---\nbody\n",
    )
    .unwrap();
    std::fs::create_dir_all(global.join("office-review")).unwrap();
    std::fs::write(
        global.join("office-review/SKILL.md"),
        "---\nname: office-review\ndescription: Office review checklist\n---\nbody\n",
    )
    .unwrap();
    let tools = Tools::new(&tmp, false, false).unwrap();
    let global_dir = std::fs::canonicalize(&global).unwrap();
    let global_dirs = vec![global_dir.clone()];
    let global_prefix = format!("{}/", crate::platform::display_path(&global_dir));
    for lang in [crate::i18n::Lang::En, crate::i18n::Lang::ZhCn] {
        let is_zh = matches!(lang, crate::i18n::Lang::ZhCn | crate::i18n::Lang::ZhTw);
        let (scope, gscope, header) = if is_zh { ("项目", "全局", "技能 7 项") } else { ("project", "global", "Skills (7)") };
        // Project-only view: the five project overrides keep their own descriptions.
        let list: Vec<Skill> = {
            let _guard = crate::i18n::scoped(lang);
            skill_list(&tools)
        };
        for name in PROJECT_OVERRIDES {
            let skill = list.iter().find(|s| s.name == name).unwrap_or_else(|| panic!("{lang:?}/{name} missing"));
            assert!(!skill.is_builtin(), "{lang:?}/{name} override misreported as built-in: {:?}", skill.location);
            assert_eq!(skill.description, format!("Workspace review rule for {name}"), "{lang:?}/{name}");
            assert_eq!(skill.location, format!(".lyon/skills/{name}/SKILL.md"));
            if let Some(builtin) = builtin_skill_desc_en(name) {
                assert_ne!(skill.description, builtin, "{lang:?}/{name} shows the built-in description");
            }
        }
        let text = skills_with_dirs_for_lang(&tools, &[], lang);
        for name in PROJECT_OVERRIDES {
            assert!(
                text.contains(&format!("{name} · Workspace review rule for {name} · {scope} .lyon/skills/{name}/SKILL.md")),
                "{lang:?}: override {name} lost its own description:\n{text}"
            );
        }
        assert!(text.starts_with(if is_zh { "技能 5 项" } else { "Skills (5)" }), "{lang:?}: {text}");
        // With the global directory: `plan` is shadowed globally, keeps its own description,
        // is flagged global and is never localized to the built-in row.
        let text = skills_with_dirs_for_lang(&tools, &global_dirs, lang);
        assert!(
            text.contains(&format!("plan · Team-wide planning rule for plan · {gscope} {global_prefix}plan/SKILL.md")),
            "{lang:?}: global override lost its own description:\n{text}"
        );
        assert!(
            text.contains(&format!("code-review · Workspace review rule for code-review · {scope} .lyon/skills/code-review/SKILL.md")),
            "{lang:?}: project override must outrank the same-name global copy:\n{text}"
        );
        assert!(!text.contains("Losing global copy"), "{lang:?}: losing global copy leaked into the listing:\n{text}");
        assert!(
            text.contains(&format!("office-review · Office review checklist · {gscope} {global_prefix}office-review/SKILL.md")),
            "{lang:?}: unrelated global skill missing from the listing:\n{text}"
        );
        assert!(text.starts_with(header), "{lang:?}: {text}");
    }
    // The catalog agrees: both override kinds are filesystem skills, never built-ins, and
    // carry their source so `/skills` can label project vs global.
    let catalog = catalog_with_budget_dirs(&tools, &global_dirs, usize::MAX);
    for (name, global, desc) in [
        ("plan", true, "Team-wide planning rule for plan"),
        ("code-review", false, "Workspace review rule for code-review"),
        ("skill-creator", false, "Workspace review rule for skill-creator"),
    ] {
        let found = catalog.iter().find(|f| f.skill.name == name).unwrap_or_else(|| panic!("{name} missing"));
        assert_eq!(found.skill.description, desc, "{name}: {:?}", found.skill);
        assert!(!found.skill.is_builtin(), "{name} misreported as built-in: {:?}", found.skill.location);
        assert_eq!(found.skill.global, global, "{name}: {:?}", found.skill);
        assert_eq!(
            matches!(found.source, SkillSource::Global(_)),
            global,
            "{name}: {:?}",
            found.source
        );
    }
    // A shadowed built-in also wins over the embedded body in load_skill.
    assert!(
        load_skill(&tools, "code-review").unwrap().contains("Workspace review rule for code-review"),
        "load_skill preferred the built-in over the project override"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}
