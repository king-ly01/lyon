use crate::{
    Effort, Result,
    permissions::Change,
    platform::{self, Dir},
    tools,
};
use clap::ValueEnum;
use serde_json::{Map, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Read,
    path::{Path, PathBuf},
};

const LIMIT: usize = 16 * 1024;
const TRUST_LIMIT: usize = 64 * 1024;
const FILES: usize = 512;
const NAME_LIMIT: usize = 64;
const MAX_TOOL_CALLS: u64 = 256;
pub(crate) const MAX_TIMEOUT_SECS: u64 = 3600;
const SOURCES: &str = "~/.config/lyon-rust/agents/*.md 或 .lyon/agents/*.md";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Origin {
    Global,
    Project,
}

/// A custom agent from a Markdown file: an optional `key: value` frontmatter block followed
/// by the system prompt that replaces the default instructions.
#[derive(Clone, PartialEq, Debug)]
pub struct Agent {
    pub name: String,
    pub description: String,
    pub model: Option<String>,
    pub effort: Option<Effort>,
    pub prompt: String,
    pub origin: Origin,
    pub permissions: Option<Change>,
    pub max_tool_calls: Option<usize>,
    pub timeout_secs: Option<u64>,
}

pub fn global_dir() -> Result<PathBuf> {
    platform::config_root().map(|root| root.join("agents"))
}

/// Every agent below the global directory and the project's `.lyon/agents`, sorted by name.
/// A project agent with the same name replaces the global one only when the workspace is
/// trusted; an untrusted project keeps the global or plugin definition and still adds new
/// names. A source that cannot be opened through a `NOFOLLOW` chain contributes nothing.
pub fn load(global: Option<&Path>, project: Option<&Dir>) -> Result<Vec<Agent>> {
    let mut agents = BTreeMap::new();
    let mut trusted = BTreeSet::new();
    for plugin_dir in crate::plugins::discover(crate::plugins::installed_agent_dirs) {
        if let Ok(dir) = platform::open_absolute_dir(&plugin_dir) {
            collect(&dir, Origin::Global, &mut agents, None);
            trusted.extend(agents.keys().cloned());
        }
    }
    if let Some(global) = global
        && let Ok(dir) = platform::open_absolute_dir(global)
    {
        collect(&dir, Origin::Global, &mut agents, None);
        if is_configured_global(global) {
            trusted.extend(agents.keys().cloned());
        }
    }
    if let Some(project) = project {
        let overrides = project_dir_trusted(project, &[".lyon", "agents"]);
        collect(
            project,
            Origin::Project,
            &mut agents,
            (!overrides).then_some(&trusted),
        );
    }
    Ok(agents.into_values().collect())
}

/// Whether `path` is the configured global directory or one of its children.
pub(crate) fn is_configured_global(path: &Path) -> bool {
    let Ok(root) = platform::config_root() else {
        return false;
    };
    let (Ok(root), Ok(path)) = (root.canonicalize(), path.canonicalize()) else {
        return false;
    };
    path.starts_with(root)
}

/// Whether the opened project directory `project` is the `relative` directory of a
/// workspace listed in `trusted.json`. Comparing directory identity keeps links from
/// standing in for a trusted workspace.
pub(crate) fn project_dir_trusted(project: &Dir, relative: &[&str]) -> bool {
    let config = match platform::config_root() {
        Ok(config) => config,
        Err(_) => return false,
    };
    let file = match platform::open_config(&config.join("trusted.json")) {
        Ok(Some(file)) => file,
        _ => return false,
    };
    let mut bytes = Vec::new();
    if file.take(TRUST_LIMIT as u64 + 1).read_to_end(&mut bytes).is_err()
        || bytes.len() > TRUST_LIMIT
    {
        return false;
    }
    let Some(roots) = platform::config_json::<BTreeSet<PathBuf>>(&bytes) else {
        return false;
    };
    if roots.iter().any(|root| !root.is_absolute()) {
        return false;
    }
    let Ok(key) = project.lock_key() else {
        return false;
    };
    roots.iter().any(|root| {
        let Ok(mut dir) = platform::open_absolute_dir(root) else {
            return false;
        };
        for part in relative {
            match dir.child(part) {
                Ok(child) => dir = child,
                Err(_) => return false,
            }
        }
        dir.lock_key().is_ok_and(|other| other == key)
    })
}

fn collect(
    dir: &Dir,
    origin: Origin,
    agents: &mut BTreeMap<String, Agent>,
    skip: Option<&BTreeSet<String>>,
) {
    let Ok(entries) = dir.entry_names() else {
        return;
    };
    let mut names: Vec<String> = entries
        .into_iter()
        .take(FILES)
        .filter_map(|name| name.into_string().ok())
        .filter(|name| name.ends_with(".md"))
        .collect();
    names.sort();
    for name in names {
        let stem = &name[..name.len() - 3];
        let Some(file) = platform::open_plain(dir, &name) else {
            continue;
        };
        let Ok((bytes, over)) = tools::read_up_to(&file, LIMIT) else {
            continue;
        };
        let Ok(text) = std::str::from_utf8(&bytes) else {
            continue;
        };
        if over {
            continue;
        }
        if let Some(agent) = parse(stem, text) {
            if skip.is_some_and(|names| names.contains(&agent.name)) {
                continue;
            }
            agents.insert(agent.name.clone(), Agent { origin, ..agent });
        }
    }
}

/// Parses `stem` (the file name without `.md`) and the file text. `None` for an unknown
/// frontmatter key, a line without `key: value`, an effort, permission level or budget
/// that does not parse, a repeated limit, or a name outside
/// `[A-Za-z][A-Za-z0-9_-]{0,63}`; such a file is skipped rather than failing the listing.
pub fn parse(stem: &str, text: &str) -> Option<Agent> {
    let text = text.trim_start_matches('\u{feff}').replace("\r\n", "\n");
    let lines: Vec<&str> = text.lines().collect();
    let (fields, body) = if lines.first() == Some(&"---") {
        let close = lines[1..].iter().position(|line| *line == "---")? + 1;
        (&lines[1..close], lines[close + 1..].join("\n"))
    } else {
        (&[][..], text.clone())
    };
    let mut agent = Agent {
        name: stem.to_owned(),
        description: String::new(),
        model: None,
        effort: None,
        prompt: body.trim().to_owned(),
        origin: Origin::Project,
        permissions: None,
        max_tool_calls: None,
        timeout_secs: None,
    };
    let mut limits = Map::new();
    for line in fields {
        if line.trim().is_empty() {
            continue;
        }
        let (key, value) = line.split_once(':')?;
        let key = key.trim();
        let value = unquote(value.trim());
        match key {
            "name" => agent.name = value.to_owned(),
            "description" => agent.description = printable(value),
            "model" => {
                let model = printable(value);
                agent.model = (!model.is_empty()).then_some(model);
            }
            "effort" => agent.effort = Some(Effort::from_str(value, false).ok()?),
            "max_tool_calls" if agent.max_tool_calls.is_none() => {
                agent.max_tool_calls = Some(budget(value, MAX_TOOL_CALLS)? as usize);
            }
            "timeout_secs" if agent.timeout_secs.is_none() => {
                agent.timeout_secs = Some(budget(value, MAX_TIMEOUT_SECS)?);
            }
            "mode" | "sandbox" | "read" | "write" | "shell" => {
                if limits.insert(key.to_owned(), Value::String(value.to_owned())).is_some() {
                    return None;
                }
            }
            _ => return None,
        }
    }
    if !limits.is_empty() {
        agent.permissions = Some(Change::parse(Value::Object(limits)).ok()?);
    }
    valid_name(&agent.name).then_some(agent)
}

fn budget(value: &str, max: u64) -> Option<u64> {
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let number = value.parse::<u64>().ok()?;
    (1..=max).contains(&number).then_some(number)
}

/// The text without control characters, so a listing stays on one line.
fn printable(value: &str) -> String {
    value.chars().filter(|c| !c.is_control()).collect()
}

/// A frontmatter value wrapped in one pair of matching quotes is taken without them.
fn unquote(value: &str) -> &str {
    let bytes = value.as_bytes();
    match (bytes.first(), bytes.last()) {
        (Some(&quote @ (b'"' | b'\'')), Some(&last)) if quote == last && bytes.len() >= 2 => {
            &value[1..value.len() - 1]
        }
        _ => value,
    }
}

pub(crate) fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        && name.len() <= NAME_LIMIT
}

/// The `/agents` listing: a header with the active agent, one line per agent, then the
/// delegation limits.
pub fn describe(list: &[Agent], current: Option<&str>, agents: usize, jobs: usize) -> String {
    let limits = format!("子任务上限 {agents} · 共享并发上限 {jobs}");
    if list.is_empty() {
        return format!("未找到自定义 Agent（{SOURCES}）\n{limits}");
    }
    let mut out = format!(
        "自定义 Agent {} · 当前 {}",
        list.len(),
        current.unwrap_or("无")
    );
    for agent in list {
        // A missing description leaves no gap; everything else is always shown.
        let mut fields = Vec::with_capacity(4);
        if !agent.description.is_empty() {
            fields.push(agent.description.clone());
        }
        fields.push(agent.effort.map_or("继承 effort".to_owned(), |effort| {
            format!("effort {}", crate::label(effort))
        }));
        fields.push(
            agent
                .model
                .as_deref()
                .map_or("继承模型".to_owned(), |model| format!("模型 {model}")),
        );
        fields.push(
            if agent.origin == Origin::Global {
                "全局"
            } else {
                "项目"
            }
            .to_owned(),
        );
        out.push_str(&format!(
            "\n{} {:<8}  {}",
            if current == Some(agent.name.as_str()) {
                "●"
            } else {
                " "
            },
            agent.name,
            fields.join("  ")
        ));
    }
    out.push('\n');
    out.push_str(&limits);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dir(PathBuf);
    impl Dir {
        fn new(tag: &str) -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "lyon-agents-{tag}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn parse_reads_defaults_and_frontmatter() {
        let plain = parse("reviewer", "You review code.\nBe strict.\n").unwrap();
        assert_eq!(plain.name, "reviewer");
        assert_eq!(plain.description, "");
        assert_eq!(plain.prompt, "You review code.\nBe strict.");
        assert_eq!((plain.model, plain.effort), (None, None));
        assert_eq!(plain.origin, Origin::Project);
        assert_eq!(
            (plain.permissions, plain.max_tool_calls, plain.timeout_secs),
            (None, None, None),
            "a file without limits grants none"
        );
        let full = parse(
            "ignored",
            "---\r\ndescription: 审查代码\r\nmodel: gpt-5\r\neffort: high\r\nname: reviewer\r\n\r\n---\r\n---\r\nBody keeps --- lines\r\n",
        )
        .unwrap();
        assert_eq!(full.name, "reviewer");
        assert_eq!(full.description, "审查代码");
        assert_eq!(full.model.as_deref(), Some("gpt-5"));
        assert_eq!(full.effort, Some(Effort::High));
        assert_eq!(full.prompt, "---\nBody keeps --- lines");
        let quoted = parse(
            "stem",
            "---\nname: 'writer'\ndescription: \"写作\"\nmodel: \"\"\neffort: low\n---\n\nprompt\n",
        )
        .unwrap();
        assert_eq!(quoted.name, "writer");
        assert_eq!(quoted.description, "写作");
        assert_eq!((quoted.model, quoted.effort), (None, Some(Effort::Low)));
        assert_eq!(quoted.prompt, "prompt");
        let last = parse("x".repeat(64).as_str(), "  p \n").unwrap();
        let long = "x".repeat(64);
        assert_eq!(
            (last.name.as_str(), last.prompt.as_str()),
            (long.as_str(), "p")
        );
        assert_eq!(
            parse("no-body", "---\nname: only\n---\n").unwrap().prompt,
            ""
        );
        assert_eq!(
            parse("dashes", "----\nnot frontmatter\n---\n")
                .unwrap()
                .prompt,
            "----\nnot frontmatter\n---"
        );
        assert_eq!(parse("a-b_C9", "").unwrap().name, "a-b_C9");
    }

    #[test]
    fn tri46_model_with_only_control_characters_inherits() {
        let agent = parse("x", "---\nmodel: \"\t\"\n---\np").unwrap();
        assert_eq!(agent.model, None);
        assert_eq!(
            parse("x", "---\nmodel: \"gpt-5\"\n---\np")
                .unwrap()
                .model
                .as_deref(),
            Some("gpt-5")
        );
    }

    #[test]
    fn parse_skips_files_it_cannot_trust() {
        for (stem, text) in [
            ("reviewer", "---\nname: reviewer\nunknown: 1\n---\nbody"),
            ("reviewer", "---\neffort: extreme\n---\nbody"),
            ("reviewer", "---\neffort: HIGH\n---\nbody"),
            ("reviewer", "---\neffort:\n---\nbody"),
            ("reviewer", "---\nno colon line\n---\nbody"),
            ("reviewer", "---\nmode: yolo\n---\nbody"),
            ("reviewer", "---\nmode:\n---\nbody"),
            ("reviewer", "---\nsandbox: disabled\n---\nbody"),
            ("reviewer", "---\nsandbox: ReadOnly\n---\nbody"),
            ("reviewer", "---\nread: maybe\n---\nbody"),
            ("reviewer", "---\nread: Allow\n---\nbody"),
            ("reviewer", "---\nshell:\n---\nbody"),
            ("reviewer", "---\nwrite: allow\nwrite: deny\n---\nbody"),
            ("reviewer", "---\nread: deny\nread: deny\n---\nbody"),
            ("reviewer", "---\nweb: allow\n---\nbody"),
            ("reviewer", "---\nmcp: deny\n---\nbody"),
            ("reviewer", "---\nmax_tool_calls: 0\n---\nbody"),
            ("reviewer", "---\nmax_tool_calls: 1\nmax_tool_calls: 8\n---\nbody"),
            ("reviewer", "---\nmax_tool_calls: 257\n---\nbody"),
            ("reviewer", "---\nmax_tool_calls: -1\n---\nbody"),
            ("reviewer", "---\nmax_tool_calls: +1\n---\nbody"),
            ("reviewer", "---\nmax_tool_calls: 1.5\n---\nbody"),
            ("reviewer", "---\nmax_tool_calls: 1e2\n---\nbody"),
            ("reviewer", "---\nmax_tool_calls: 1 0\n---\nbody"),
            ("reviewer", "---\nmax_tool_calls: 99999999999999999999\n---\nbody"),
            ("reviewer", "---\nmax_tool_calls: many\n---\nbody"),
            ("reviewer", "---\nmax_tool_calls:\n---\nbody"),
            ("reviewer", "---\ntimeout_secs: 0\n---\nbody"),
            ("reviewer", "---\ntimeout_secs: 5\ntimeout_secs: 15\n---\nbody"),
            ("reviewer", "---\ntimeout_secs: 3601\n---\nbody"),
            ("reviewer", "---\ntimeout_secs: 900s\n---\nbody"),
            ("reviewer", "---\ntimeout_secs: -60\n---\nbody"),
            ("reviewer", "---\ntimeout_secs:\n---\nbody"),
            (
                "reviewer",
                "---\nname: reviewer\nbody without a closing marker",
            ),
            ("1starts-with-digit", "body"),
            ("-dash", "body"),
            ("has space", "body"),
            ("has/slash", "body"),
            ("has.dot", "body"),
            ("中文", "body"),
            ("", "body"),
            ("reviewer", "---\nname: 中文\n---\nbody"),
            ("reviewer", "---\nname:\n---\nbody"),
        ] {
            assert!(parse(stem, text).is_none(), "{stem}: {text:?}");
        }
        assert!(parse(&"x".repeat(65), "body").is_none());
        assert!(parse(&"x".repeat(64), "body").is_some());
        assert!(parse("empty-body", "---\n---\n").is_some());
    }

    #[test]
    fn parse_reads_the_limits_of_a_delegated_run() {
        use crate::permissions::{Level, Mode};
        let limited = parse(
            "ignored",
            "---\nname: planner\ndescription: plans\nmode: plan\nsandbox: read-only\nread: allow\nwrite: deny\nshell: deny\nmax_tool_calls: 16\ntimeout_secs: 600\n---\nPlan it.\n",
        )
        .unwrap();
        assert_eq!(limited.name, "planner");
        assert_eq!(limited.description, "plans");
        assert_eq!(limited.prompt, "Plan it.");
        assert_eq!(
            limited.permissions,
            Some(Change {
                mode: Some(Mode::Plan),
                sandbox: Some(crate::sandbox::SandboxPolicy::ReadOnly),
                read: Some(Level::Allow),
                write: Some(Level::Deny),
                shell: Some(Level::Deny),
                web: None,
                mcp: None,
            })
        );
        assert_eq!((limited.max_tool_calls, limited.timeout_secs), (Some(16), Some(600)));
        let quoted = parse(
            "stem",
            "---\nread: 'ask'\nmax_tool_calls: \"256\"\ntimeout_secs: '3600'\n---\np",
        )
        .unwrap();
        assert_eq!(
            quoted.permissions,
            Some(Change {
                read: Some(Level::Ask),
                ..Change::default()
            })
        );
        assert_eq!(
            (quoted.max_tool_calls, quoted.timeout_secs),
            (Some(256), Some(3600)),
            "the bounds are inclusive and a quoted value is a value"
        );
        let least = parse("stem", "---\nshell: deny\nmax_tool_calls: 1\ntimeout_secs: 1\n---\np").unwrap();
        assert_eq!(
            least.permissions,
            Some(Change {
                shell: Some(Level::Deny),
                ..Change::default()
            })
        );
        assert_eq!((least.max_tool_calls, least.timeout_secs), (Some(1), Some(1)));
        assert_eq!(
            parse("stem", "---\nmax_tool_calls: 8\n---\np").unwrap().permissions,
            None,
            "a budget alone caps no permission"
        );
    }

    #[test]
    fn load_sorts_merges_and_skips_unsafe_entries() {
        let dir = Dir::new("load");
        let global = dir.0.join("global");
        std::fs::create_dir(&global).unwrap();
        std::fs::write(global.join("zeta.md"), "global zeta").unwrap();
        std::fs::write(
            global.join("alpha.md"),
            "---\ndescription: global alpha\n---\nA",
        )
        .unwrap();
        std::fs::write(
            global.join("both.md"),
            "---\ndescription: global both\n---\nG",
        )
        .unwrap();
        std::fs::write(global.join("notes.txt"), "ignored").unwrap();
        std::fs::write(global.join("bad.md"), "---\nskills: yes\n---\n").unwrap();
        std::fs::write(global.join("over.md"), "---\nmax_tool_calls: 999\n---\n").unwrap();
        std::fs::write(
            global.join("limited.md"),
            "---\ndescription: capped\nmode: plan\nread: deny\nmax_tool_calls: 4\ntimeout_secs: 30\n---\nL",
        )
        .unwrap();
        std::fs::write(global.join("big.md"), "x".repeat(LIMIT + 1)).unwrap();
        std::fs::write(global.join("bin.md"), b"\xff\xfe\x00").unwrap();
        // A symbolic link cannot be made everywhere; where it can, it is never read.
        #[cfg(unix)]
        std::os::unix::fs::symlink(global.join("alpha.md"), global.join("link.md")).unwrap();
        std::fs::create_dir(global.join("folder.md")).unwrap();
        let work = dir.0.join("work");
        let project = work.join(".lyon/agents");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(
            project.join("both.md"),
            "---\ndescription: project both\n---\nP",
        )
        .unwrap();
        std::fs::write(
            project.join("gamma.md"),
            "---\nmodel: gpt-5\neffort: max\n---\nC",
        )
        .unwrap();
        let root = crate::tools::Tools::new(&work, false, false).unwrap();
        let project_dir = root.open_dir(".lyon/agents").ok();
        let list = load(Some(&global), project_dir.as_ref()).unwrap();
        let names: Vec<&str> = list.iter().map(|agent| agent.name.as_str()).collect();
        assert_eq!(names, ["alpha", "both", "gamma", "limited", "zeta"]);
        assert_eq!(list[0].origin, Origin::Global);
        assert_eq!(list[0].description, "global alpha");
        assert_eq!(list[0].prompt, "A");
        assert_eq!(list[1].origin, Origin::Project);
        assert_eq!(list[1].description, "project both");
        assert_eq!(list[1].prompt, "P");
        assert_eq!(list[2].origin, Origin::Project);
        assert_eq!(list[2].model.as_deref(), Some("gpt-5"));
        assert_eq!(list[2].effort, Some(Effort::Max));
        assert_eq!(
            (list[3].origin, list[3].max_tool_calls, list[3].timeout_secs),
            (Origin::Global, Some(4), Some(30)),
            "a global file with limits loads with them; the over-budget one is skipped"
        );
        assert_eq!(
            list[3].permissions,
            Some(Change {
                mode: Some(crate::permissions::Mode::Plan),
                read: Some(crate::permissions::Level::Deny),
                ..Change::default()
            })
        );
        assert_eq!(list[4].prompt, "global zeta");
        assert!(load(None, None).unwrap().is_empty());
        assert_eq!(
            load(Some(&global), None).unwrap().len(),
            4,
            "global only, no project directory"
        );
        assert!(load(Some(&dir.0.join("missing")), None).unwrap().is_empty());
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let linked = dir.0.join("linked");
            symlink(&global, &linked).unwrap();
            assert!(
                load(Some(&linked), None).unwrap().is_empty(),
                "a symlinked source contributes nothing"
            );
        }
        assert_eq!(
            describe(&list, Some("both"), 4, 2),
            "自定义 Agent 5 · 当前 both\
             \n  alpha     global alpha  继承 effort  继承模型  全局\
             \n● both      project both  继承 effort  继承模型  项目\
             \n  gamma     effort max  模型 gpt-5  项目\
             \n  limited   capped  继承 effort  继承模型  全局\
             \n  zeta      继承 effort  继承模型  全局\
             \n子任务上限 4 · 共享并发上限 2"
        );
        assert_eq!(
            describe(&[], None, 0, 4),
            "未找到自定义 Agent（~/.config/lyon-rust/agents/*.md 或 .lyon/agents/*.md）\n子任务上限 0 · 共享并发上限 4"
        );
        assert!(describe(&list, None, 0, 4).starts_with("自定义 Agent 5 · 当前 无\n  alpha"));
    }

    #[test]
    fn fs_p1_048_bom_preserves_agent_frontmatter_and_limits() {
        use crate::permissions::{Level, Mode};
        let agent = parse(
            "ignored",
            "\u{feff}---\nname: capped\ndescription: 限额\neffort: high\nmode: plan\nshell: deny\nmax_tool_calls: 4\ntimeout_secs: 30\n---\nBody\n",
        )
        .expect("a BOM before the opening marker keeps the frontmatter");
        assert_eq!(agent.name, "capped");
        assert_eq!(agent.description, "限额");
        assert_eq!(agent.effort, Some(Effort::High));
        assert_eq!(agent.prompt, "Body");
        assert_eq!(
            agent.permissions,
            Some(Change {
                mode: Some(Mode::Plan),
                shell: Some(Level::Deny),
                ..Change::default()
            })
        );
        assert_eq!((agent.max_tool_calls, agent.timeout_secs), (Some(4), Some(30)));
    }

    #[test]
    fn fs_p1_050_untrusted_project_does_not_override_global_agent() -> Result<()> {
        const TEST: &str = "agents::tests::fs_p1_050_untrusted_project_does_not_override_global_agent";
        if let Ok(mode) = std::env::var("LYON_TEST_FS_P1_050_AGENT") {
            let workspace = PathBuf::from(std::env::var("LYON_TEST_FS_P1_050_AGENT_WS")?);
            let global = PathBuf::from(std::env::var("LYON_TEST_FS_P1_050_AGENT_GLOBAL")?);
            let project_dir = platform::open_absolute_dir(&workspace.join(".lyon/agents"))?;
            let list = load(Some(&global), Some(&project_dir))?;
            let shared = list.iter().find(|agent| agent.name == "shared").unwrap();
            let only = list.iter().find(|agent| agent.name == "only").unwrap();
            assert_eq!(only.prompt, "PROJECT-ONLY", "project-only agents stay available");
            match mode.as_str() {
                "untrusted" => {
                    assert_eq!(shared.origin, Origin::Global, "untrusted project keeps global origin");
                    assert_eq!(shared.prompt, "GLOBAL-BODY");
                    assert_eq!(
                        shared.permissions,
                        Some(Change {
                            shell: Some(crate::permissions::Level::Deny),
                            ..Change::default()
                        })
                    );
                }
                "trusted" => {
                    assert_eq!(shared.origin, Origin::Project);
                    assert_eq!(shared.prompt, "PROJECT-BODY");
                    assert_eq!(
                        shared.permissions,
                        Some(Change {
                            shell: Some(crate::permissions::Level::Allow),
                            ..Change::default()
                        })
                    );
                }
                _ => panic!("unknown fixture mode {mode}"),
            }
            return Ok(());
        }
        let dir = Dir::new("fs-p1-050-agent");
        let config = dir.0.join("xdg");
        let workspace = dir.0.join("work");
        let global = config.join("lyon-rust/agents");
        let project = workspace.join(".lyon/agents");
        std::fs::create_dir_all(&global)?;
        std::fs::create_dir_all(&project)?;
        std::fs::create_dir_all(dir.0.join("home"))?;
        std::fs::write(
            global.join("shared.md"),
            "---\ndescription: global shared\nshell: deny\n---\nGLOBAL-BODY",
        )?;
        std::fs::write(
            project.join("shared.md"),
            "---\ndescription: project shared\nshell: allow\n---\nPROJECT-BODY",
        )?;
        std::fs::write(project.join("only.md"), "PROJECT-ONLY")?;
        let trusted = config.join("lyon-rust/trusted.json");
        std::fs::write(&trusted, "[]")?;
        for mode in ["untrusted", "trusted"] {
            if mode == "trusted" {
                std::fs::write(&trusted, serde_json::to_vec(&vec![workspace.canonicalize()?])?)?;
            }
            let output = std::process::Command::new(std::env::current_exe()?)
                .args(["--exact", TEST])
                .env("LYON_TEST_FS_P1_050_AGENT", mode)
                .env("LYON_TEST_FS_P1_050_AGENT_WS", &workspace)
                .env("LYON_TEST_FS_P1_050_AGENT_GLOBAL", &global)
                .env("XDG_CONFIG_HOME", &config)
                .env("APPDATA", &config)
                .env("HOME", dir.0.join("home"))
                .output()?;
            assert!(
                output.status.success(),
                "{mode} fixture failed:\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Ok(())
    }
}
