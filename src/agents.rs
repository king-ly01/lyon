use crate::{
    Effort, Result,
    platform::{self, Dir},
    tools,
};
use clap::ValueEnum;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

const LIMIT: usize = 16 * 1024;
const FILES: usize = 512;
const NAME_LIMIT: usize = 64;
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
}

pub fn global_dir() -> Result<PathBuf> {
    platform::config_root().map(|root| root.join("agents"))
}

/// Every agent below the global directory and the project's `.lyon/agents`, sorted by name.
/// A project agent with the same name replaces the global one. A source that cannot be
/// opened through a `NOFOLLOW` chain contributes nothing.
pub fn load(global: Option<&Path>, project: Option<&Dir>) -> Result<Vec<Agent>> {
    let mut agents = BTreeMap::new();
    for plugin_dir in crate::plugins::installed_agent_dirs(&crate::plugins::plugins_root()) {
        if let Ok(dir) = platform::open_absolute_dir(&plugin_dir) {
            collect(&dir, Origin::Global, &mut agents);
        }
    }
    if let Some(global) = global
        && let Ok(dir) = platform::open_absolute_dir(global)
    {
        collect(&dir, Origin::Global, &mut agents);
    }
    if let Some(project) = project {
        collect(project, Origin::Project, &mut agents);
    }
    Ok(agents.into_values().collect())
}

fn collect(dir: &Dir, origin: Origin, agents: &mut BTreeMap<String, Agent>) {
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
            agents.insert(agent.name.clone(), Agent { origin, ..agent });
        }
    }
}

/// Parses `stem` (the file name without `.md`) and the file text. `None` for an unknown
/// frontmatter key, a line without `key: value`, an effort that does not parse, or a name
/// outside `[A-Za-z][A-Za-z0-9_-]{0,63}`; such a file is skipped rather than failing the listing.
pub fn parse(stem: &str, text: &str) -> Option<Agent> {
    let text = text.replace("\r\n", "\n");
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
    };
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
            "model" => agent.model = (!value.is_empty()).then(|| printable(value)),
            "effort" => agent.effort = Some(Effort::from_str(value, false).ok()?),
            _ => return None,
        }
    }
    valid_name(&agent.name).then_some(agent)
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

fn valid_name(name: &str) -> bool {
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
    use std::os::unix::fs::symlink;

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
    fn parse_skips_files_it_cannot_trust() {
        for (stem, text) in [
            ("reviewer", "---\nname: reviewer\nunknown: 1\n---\nbody"),
            ("reviewer", "---\neffort: extreme\n---\nbody"),
            ("reviewer", "---\neffort: HIGH\n---\nbody"),
            ("reviewer", "---\neffort:\n---\nbody"),
            ("reviewer", "---\nno colon line\n---\nbody"),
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
        std::fs::write(global.join("big.md"), "x".repeat(LIMIT + 1)).unwrap();
        std::fs::write(global.join("bin.md"), b"\xff\xfe\x00").unwrap();
        symlink(global.join("alpha.md"), global.join("link.md")).unwrap();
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
        assert_eq!(names, ["alpha", "both", "gamma", "zeta"]);
        assert_eq!(list[0].origin, Origin::Global);
        assert_eq!(list[0].description, "global alpha");
        assert_eq!(list[0].prompt, "A");
        assert_eq!(list[1].origin, Origin::Project);
        assert_eq!(list[1].description, "project both");
        assert_eq!(list[1].prompt, "P");
        assert_eq!(list[2].origin, Origin::Project);
        assert_eq!(list[2].model.as_deref(), Some("gpt-5"));
        assert_eq!(list[2].effort, Some(Effort::Max));
        assert_eq!(list[3].prompt, "global zeta");
        assert!(load(None, None).unwrap().is_empty());
        assert_eq!(
            load(Some(&global), None).unwrap().len(),
            3,
            "global only, no project directory"
        );
        assert!(load(Some(&dir.0.join("missing")), None).unwrap().is_empty());
        let linked = dir.0.join("linked");
        symlink(&global, &linked).unwrap();
        assert!(
            load(Some(&linked), None).unwrap().is_empty(),
            "a symlinked source contributes nothing"
        );
        assert_eq!(
            describe(&list, Some("both"), 4, 2),
            "自定义 Agent 4 · 当前 both\
             \n  alpha     global alpha  继承 effort  继承模型  全局\
             \n● both      project both  继承 effort  继承模型  项目\
             \n  gamma     effort max  模型 gpt-5  项目\
             \n  zeta      继承 effort  继承模型  全局\
             \n子任务上限 4 · 共享并发上限 2"
        );
        assert_eq!(
            describe(&[], None, 0, 4),
            "未找到自定义 Agent（~/.config/lyon-rust/agents/*.md 或 .lyon/agents/*.md）\n子任务上限 0 · 共享并发上限 4"
        );
        assert!(describe(&list, None, 0, 4).starts_with("自定义 Agent 4 · 当前 无\n  alpha"));
    }
}
