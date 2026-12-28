//! What `/` resolves to besides the built-in table: the custom commands and skills of the
//! project and the global configuration directory, and the names suggested for one that
//! matches nothing.

use crate::{
    context::Skill,
    platform::{self, Dir},
    tools::{self, Tools},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

const LIMIT: usize = 16 * 1024;
const FILES: usize = 512;
const COMMANDS_DIR: &str = ".lyon/commands";
/// How much of an unknown name the suggestion line repeats.
const INPUT_LIMIT: usize = 64;

/// A custom command: a Markdown file below a `commands` directory, named after its file.
#[derive(Clone, PartialEq, Debug)]
pub struct CustomCommand {
    pub name: String,
    pub description: String,
    /// Where it was read from: `.lyon/commands/<name>.md` in the project, the absolute
    /// path in the global directory, the way a skill names its `SKILL.md`.
    pub path: String,
    /// The Markdown below the frontmatter; `$ARGUMENTS` marks where the arguments go.
    pub body: String,
}

impl CustomCommand {
    /// The prompt `/name` sends or fills the draft with: the body with `$ARGUMENTS`
    /// replaced by `argument`, trimmed.
    pub(crate) fn prompt(&self, argument: &str) -> String {
        self.body.replace("$ARGUMENTS", argument).trim().to_owned()
    }
}

/// The custom commands and skills one project directory provides.
#[derive(Clone, Default, PartialEq, Debug)]
pub struct Catalog {
    /// Sorted by name; a project command replaced the global one with the same name.
    pub custom: Vec<CustomCommand>,
    /// The project's skills first, then the global ones, each sorted by directory.
    pub skills: Vec<Skill>,
    /// The project directory the two lists were read from.
    pub root: PathBuf,
}

impl Catalog {
    /// Reads both directories through `tools`, or through a read-only handle when the
    /// session has none: they are configuration, which `--agent` reads the same way. A
    /// directory that cannot be opened through a `NOFOLLOW` chain contributes nothing.
    pub(crate) fn load(root: &Path, tools: Option<&Tools>) -> Self {
        let Some(tools) = tools
            .cloned()
            .or_else(|| Tools::new(root, false, false).ok())
        else {
            return Self::default();
        };
        let global = crate::profiles::config_path()
            .ok()
            .map(|path| path.with_file_name("commands"));
        Self {
            custom: commands(
                global.as_deref(),
                tools.open_dir(COMMANDS_DIR).ok().as_ref(),
            ),
            skills: crate::context::skill_list(&tools),
            root: root.to_owned(),
        }
    }

    /// The skill `/stem` addresses: the one in directory `stem`, or else the one whose
    /// frontmatter `name` is `stem`, which is also what `load_skill` accepts. A directory
    /// outranks a name, so `/report` keeps meaning the skill in `report/` even when
    /// another skill is called `report`; the list order settles the rest.
    pub(crate) fn skill(&self, stem: &str) -> Option<&Skill> {
        self.skills
            .iter()
            .find(|skill| skill.dir == stem)
            .or_else(|| self.skills.iter().find(|skill| skill.name == stem))
    }
}

/// Every custom command below the global directory and the project's `.lyon/commands`,
/// sorted by name. A project command with the same name replaces the global one only when
/// the workspace is trusted; an untrusted project keeps the global definition and still
/// adds new names.
pub fn commands(global: Option<&Path>, project: Option<&Dir>) -> Vec<CustomCommand> {
    let mut commands = BTreeMap::new();
    let mut trusted = BTreeSet::new();
    if let Some(global) = global
        && let Ok(dir) = platform::open_absolute_dir(global)
    {
        collect(&dir, &format!("{}/", global.display()), &mut commands, None);
        if crate::agents::is_configured_global(global) {
            trusted.extend(commands.keys().cloned());
        }
    }
    if let Some(project) = project {
        let overrides = crate::agents::project_dir_trusted(project, &[".lyon", "commands"]);
        collect(
            project,
            &format!("{COMMANDS_DIR}/"),
            &mut commands,
            (!overrides).then_some(&trusted),
        );
    }
    commands.into_values().collect()
}

fn collect(
    dir: &Dir,
    prefix: &str,
    commands: &mut BTreeMap<String, CustomCommand>,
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
        if !valid_name(stem) {
            continue;
        }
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
        if let Some(command) = parse(stem, text, &format!("{prefix}{name}")) {
            if skip.is_some_and(|names| names.contains(&command.name)) {
                continue;
            }
            commands.insert(command.name.clone(), command);
        }
    }
}

/// A file name without `.md` that can be typed after a slash.
fn valid_name(stem: &str) -> bool {
    !stem.is_empty()
        && stem
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

/// Parses `stem` (the file name without `.md`) and the file text. `None` for a frontmatter
/// block that never closes or a body with nothing in it; such a file is skipped rather
/// than failing the listing. The description is the `description:` field, or else the
/// first non-empty line of the body; every other frontmatter key is ignored.
pub fn parse(stem: &str, text: &str, path: &str) -> Option<CustomCommand> {
    let text = text.trim_start_matches('\u{feff}').replace("\r\n", "\n");
    let lines: Vec<&str> = text.lines().collect();
    let (fields, body) = if lines.first() == Some(&"---") {
        let close = lines[1..].iter().position(|line| *line == "---")? + 1;
        (&lines[1..close], lines[close + 1..].join("\n"))
    } else {
        (&[][..], text.clone())
    };
    let body = body.trim();
    if body.is_empty() {
        return None;
    }
    let described = fields
        .iter()
        .filter_map(|line| line.split_once(':'))
        .find(|(key, _)| key.trim() == "description")
        .map(|(_, value)| printable(unquote(value.trim())))
        .filter(|value| !value.is_empty());
    let description = described.unwrap_or_else(|| {
        body.lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or_default()
            .to_owned()
    });
    Some(CustomCommand {
        name: stem.to_owned(),
        description,
        path: path.to_owned(),
        body: body.to_owned(),
    })
}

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

/// Up to three names near `input`, nearest first: at the same distance a name that starts
/// with the input ranks before one that does not, then alphabetical order. Both sides are
/// compared without the slash and in lowercase, and a name is near enough when its
/// Levenshtein distance is at most `max(2, input length / 3)`.
pub fn suggest<'a>(input: &str, names: impl IntoIterator<Item = &'a str>) -> Vec<&'a str> {
    let input: Vec<char> = bare(input).to_lowercase().chars().collect();
    let limit = (input.len() / 3).max(2);
    let mut found: Vec<(usize, bool, &'a str)> = Vec::new();
    for name in names {
        let candidate: Vec<char> = bare(name).to_lowercase().chars().collect();
        if candidate.len().abs_diff(input.len()) > limit {
            continue;
        }
        let distance = distance(&input, &candidate);
        if distance <= limit {
            found.push((distance, !candidate.starts_with(&input), name));
        }
    }
    found.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(b.2)));
    found.truncate(3);
    found.into_iter().map(|(_, _, name)| name).collect()
}

fn bare(name: &str) -> &str {
    name.strip_prefix('/').unwrap_or(name)
}

/// The Levenshtein distance between two strings, over their characters.
fn distance(a: &[char], b: &[char]) -> usize {
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, &ca) in a.iter().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let above = row[j + 1];
            row[j + 1] = (diagonal + usize::from(ca != cb))
                .min(above + 1)
                .min(row[j] + 1);
            diagonal = above;
        }
    }
    row[b.len()]
}

/// The soft reply to a slash name that resolved to nothing: the nearest few names when
/// some are near enough, and where the full list is.
pub(crate) fn unknown(input: &str, names: &[String]) -> String {
    let shown = if input.chars().count() > INPUT_LIMIT {
        format!("{}…", crate::render::clip(input, INPUT_LIMIT))
    } else {
        input.to_owned()
    };
    let found = suggest(input, names.iter().map(String::as_str));
    if found.is_empty() {
        crate::t!("未找到命令 {shown}（输入 /help 查看全部）", shown = shown)
    } else {
        let found = found.join("、");
        crate::i18n::render(
            "未找到命令 {shown}，你是不是想输入：{}（输入 /help 查看全部）",
            &[&found],
            &[("shown", &shown)],
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dir(PathBuf);
    impl Dir {
        fn new(tag: &str) -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "lyon-commands-{tag}-{}-{}",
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
    fn suggest_ranks_by_distance_then_prefix_then_name() {
        assert_eq!(suggest("/hlep", ["/help", "/exit"]), ["/help"]);
        assert_eq!(suggest("/HELP", ["/help"]), ["/help"]);
        assert_eq!(suggest("hlep", ["help"]), ["help"], "the slash is optional");
        assert_eq!(
            suggest("/lan", ["/plan", "/lane"]),
            ["/lane", "/plan"],
            "a prefix match outranks a non-prefix at the same distance"
        );
        assert_eq!(
            suggest("/hlep", ["/help", "/heap"]),
            ["/heap", "/help"],
            "equal distance and no prefix: alphabetical"
        );
        assert_eq!(
            suggest("/ax", ["/ad", "/ac", "/ab", "/aa"]),
            ["/aa", "/ab", "/ac"]
        );
        assert_eq!(
            suggest("/aaaaaaaaaa", ["/aaaaaaaa", "/aaaa"]),
            ["/aaaaaaaa"],
            "the limit grows with the input"
        );
        assert!(suggest("/zzzzzzzzzzzzzzzz", ["/help"]).is_empty());
        assert!(suggest("/help", []).is_empty());
        assert!(
            suggest("/", ["/help", "/exit"]).is_empty(),
            "nothing to compare"
        );
    }

    #[test]
    fn unknown_names_the_nearest_few_or_just_points_at_help() {
        let names = ["/help".to_owned(), "/exit".to_owned()];
        assert_eq!(
            unknown("/hlep", &names),
            "未找到命令 /hlep，你是不是想输入：/help（输入 /help 查看全部）"
        );
        assert_eq!(
            unknown("/zzzzzz", &names),
            "未找到命令 /zzzzzz（输入 /help 查看全部）"
        );
        let long = format!("/{}", "a".repeat(80));
        assert!(
            unknown(&long, &names).starts_with(&format!("未找到命令 /{}…（", "a".repeat(63))),
            "a long name is cut to {} columns with an ellipsis",
            INPUT_LIMIT
        );
    }

    #[test]
    fn parse_reads_the_description_or_the_first_body_line() {
        let plain = parse(
            "notes",
            "  \n请记录：$ARGUMENTS\n",
            ".lyon/commands/notes.md",
        )
        .unwrap();
        assert_eq!(plain.description, "请记录：$ARGUMENTS");
        assert_eq!(plain.body, "请记录：$ARGUMENTS");
        assert_eq!(plain.path, ".lyon/commands/notes.md");
        assert_eq!(plain.prompt("今天"), "请记录：今天");
        assert_eq!(plain.prompt(""), "请记录：");
        let full = parse(
            "notes",
            "---\r\nargument-hint: [内容]\r\ndescription: \"记录笔记\"\r\nmodel: sonnet\r\n---\r\n\r\n---\r\nBody keeps --- lines\r\n",
            "x",
        )
        .unwrap();
        assert_eq!(full.description, "记录笔记");
        assert_eq!(full.body, "---\nBody keeps --- lines");
        let fallback = parse(
            "notes",
            "---\nallowed-tools: Bash\n---\n\n# 标题\n\n正文\n",
            "x",
        )
        .unwrap();
        assert_eq!(fallback.description, "# 标题");
        let empty = parse("notes", "---\ndescription:   \n---\n正文\n", "x").unwrap();
        assert_eq!(empty.description, "正文", "a blank description falls back");
        assert_eq!(
            parse("notes", "---\ndescription: x\n正文", "x"),
            None,
            "unclosed frontmatter"
        );
        assert_eq!(
            parse("notes", "---\ndescription: x\n---\n", "x"),
            None,
            "no body"
        );
        assert_eq!(parse("notes", " \n", "x"), None, "blank file");
    }

    #[test]
    fn parse_takes_twice_the_arguments_in_one_body() {
        let twice = parse("t", "a $ARGUMENTS b $ARGUMENTS c", "x").unwrap();
        assert_eq!(twice.prompt("1"), "a 1 b 1 c");
        assert_eq!(twice.prompt("  spaced  "), "a   spaced   b   spaced   c");
    }

    #[test]
    fn commands_merge_project_over_global_sorted_and_skip_what_cannot_run() {
        let global = Dir::new("global");
        let project = Dir::new("project");
        let global_dir = global.0.join("commands");
        let project_dir = project.0.join(".lyon/commands");
        std::fs::create_dir(&global_dir).unwrap();
        std::fs::create_dir_all(&project_dir).unwrap();
        let write = |path: &Path, text: &str| std::fs::write(path, text).unwrap();
        write(&global_dir.join("alpha.md"), "全局 alpha\n");
        write(&global_dir.join("beta.md"), "全局 beta\n");
        write(
            &global_dir.join("delta.md"),
            "---\ndescription: 全局 delta\n---\nbody\n",
        );
        write(&project_dir.join("beta.md"), "项目 beta\n");
        write(&project_dir.join("gamma.md"), "项目 gamma\n");
        // Never executed: a link, a directory, a non-UTF-8 file, an oversize file and
        // names that cannot be typed. The link is made only where a test can make one.
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            global_dir.join("alpha.md"),
            global_dir.join("link.md"),
        )
        .unwrap();
        std::fs::create_dir(global_dir.join("dir.md")).unwrap();
        std::fs::write(global_dir.join("latin1.md"), b"a\xffb\n").unwrap();
        std::fs::write(global_dir.join("huge.md"), "x".repeat(LIMIT + 1)).unwrap();
        write(&global_dir.join("bad name.md"), "space\n");
        write(&global_dir.join("日本.md"), "unicode\n");
        write(&global_dir.join("notes.txt"), "not markdown\n");

        let list = commands(
            Some(&global_dir),
            platform::open_absolute_dir(&project_dir).ok().as_ref(),
        );
        let names: Vec<&str> = list.iter().map(|command| command.name.as_str()).collect();
        assert_eq!(names, ["alpha", "beta", "delta", "gamma"]);
        assert_eq!(list[0].path, format!("{}/alpha.md", global_dir.display()));
        assert_eq!(list[0].body, "全局 alpha");
        assert_eq!(
            list[1].body, "项目 beta",
            "the project replaces the global beta"
        );
        assert_eq!(list[1].path, ".lyon/commands/beta.md");
        assert_eq!(list[2].description, "全局 delta");
        assert_eq!(
            list[3].description, "项目 gamma",
            "without frontmatter the first body line describes the command"
        );

        assert!(commands(None, None).is_empty());
        assert!(commands(Some(&global.0.join("missing")), None).is_empty());
    }

    #[test]
    fn fs_p1_048_bom_preserves_command_frontmatter() {
        let command = parse("notes", "\u{feff}---\ndescription: 记录\n---\n正文\n", "x")
            .expect("a BOM before the opening marker keeps the frontmatter");
        assert_eq!(command.description, "记录");
        assert_eq!(command.body, "正文");
    }

    #[test]
    fn fs_p1_050_untrusted_project_does_not_override_global_command() -> crate::Result<()> {
        const TEST: &str = "commands_catalog::tests::fs_p1_050_untrusted_project_does_not_override_global_command";
        if let Ok(mode) = std::env::var("LYON_TEST_FS_P1_050_COMMAND") {
            let workspace = PathBuf::from(std::env::var("LYON_TEST_FS_P1_050_COMMAND_WS")?);
            let tools = crate::tools::Tools::new(&workspace, false, false)?;
            let catalog = Catalog::load(&workspace, Some(&tools));
            let shared = catalog.custom.iter().find(|command| command.name == "shared").unwrap();
            let only = catalog.custom.iter().find(|command| command.name == "only").unwrap();
            assert_eq!(only.body, "PROJECT-ONLY", "project-only commands stay available");
            match mode.as_str() {
                "untrusted" => assert_eq!(shared.body, "GLOBAL-CMD"),
                "trusted" => assert_eq!(shared.body, "PROJECT-CMD"),
                _ => panic!("unknown fixture mode {mode}"),
            }
            return Ok(());
        }
        let dir = Dir::new("fs-p1-050-command");
        let config = dir.0.join("xdg");
        let workspace = dir.0.join("work");
        let global = config.join("lyon-rust/commands");
        let project = workspace.join(".lyon/commands");
        std::fs::create_dir_all(&global)?;
        std::fs::create_dir_all(&project)?;
        std::fs::create_dir_all(dir.0.join("home"))?;
        std::fs::write(
            global.join("shared.md"),
            "---\ndescription: global command\n---\nGLOBAL-CMD\n",
        )?;
        std::fs::write(
            project.join("shared.md"),
            "---\ndescription: project command\n---\nPROJECT-CMD\n",
        )?;
        std::fs::write(project.join("only.md"), "PROJECT-ONLY\n")?;
        let trusted = config.join("lyon-rust/trusted.json");
        std::fs::write(&trusted, "[]")?;
        for mode in ["untrusted", "trusted"] {
            if mode == "trusted" {
                std::fs::write(&trusted, serde_json::to_vec(&vec![workspace.canonicalize()?])?)?;
            }
            let output = std::process::Command::new(std::env::current_exe()?)
                .args(["--exact", TEST])
                .env("LYON_TEST_FS_P1_050_COMMAND", mode)
                .env("LYON_TEST_FS_P1_050_COMMAND_WS", &workspace)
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
