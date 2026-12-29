use super::*;
use serde_json::json;
use std::sync::atomic::{AtomicU64, Ordering};

struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "lyon-prefix-rules-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path.canonicalize().unwrap())
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A command call whose exact rule is whatever [`target`] would store for it.
fn call(name: &str, command: &str) -> Call {
    let args = json!({"command": command}).to_string();
    Call::new(name, &args, target(name, &args))
}

#[allow(clippy::type_complexity)]
fn files(
    global: &[(&str, &[&str])],
    project: Option<(&[(&str, &[&str])], bool)>,
) -> Files {
    Files {
        global: book(global),
        project: project.map(|(rules, trusted)| (book(rules), trusted)),
    }
}

fn book(entries: &[(&str, &[&str])]) -> Rules {
    entries
        .iter()
        .map(|(level, rules)| {
            (
                (*level).to_owned(),
                rules.iter().map(|rule| (*rule).to_owned()).collect(),
            )
        })
        .collect()
}

#[allow(clippy::type_complexity)]
fn level(
    command: &str,
    global: &[(&str, &[&str])],
    project: Option<(&[(&str, &[&str])], bool)>,
) -> Option<Level> {
    call("shell", command).strictest(&files(global, project))
}

#[test]
fn injected_case_folding_governs_restrictions_without_broadening_grants() {
    let rules = files(
        &[
            ("deny", &["read_file(.env)", "edit_file(secrets)"]),
            ("allow", &["read_file(public)", "edit_file(open)"]),
        ],
        None,
    );
    let read = |fold, path: &str| {
        let args = json!({"path": path}).to_string();
        Call::for_tools_folded("read_file", &args, target("read_file", &args), None, fold)
            .strictest(&rules)
    };
    assert_eq!(read(Fold::Sensitive, ".ENV"), None);
    assert_eq!(read(Fold::Insensitive, ".ENV"), Some(Level::Deny));
    assert_eq!(read(Fold::Insensitive, ".env"), Some(Level::Deny));
    let write = |fold, path: &str| {
        let args = json!({"path": path}).to_string();
        Call::for_tools_folded("write_file", &args, target("write_file", &args), None, fold)
            .strictest(&rules)
    };
    assert_eq!(write(Fold::Sensitive, "SECRETS/token"), None);
    assert_eq!(write(Fold::Insensitive, "SECRETS/token"), Some(Level::Deny));
    assert_eq!(write(Fold::Insensitive, "secretsible"), None);
    // An Allow grant is not case-folded by injected comparison semantics.
    assert_eq!(read(Fold::Insensitive, "PUBLIC"), None);
    assert_eq!(read(Fold::Insensitive, "public"), Some(Level::Allow));
    assert_eq!(write(Fold::Insensitive, "OPEN"), None);
    // Absolute paths resolve beneath the workspace root with the same folding.
    let root = Dir::new("fold-abs");
    let tools = Tools::from_absolute(root.0.clone(), true, false).unwrap();
    let args = json!({"path": root.0.join("SECRETS/token")}).to_string();
    let call = Call::for_tools_folded("write_file", &args, None, Some(&tools), Fold::Insensitive);
    assert_eq!(call.strictest(&rules), Some(Level::Deny));
    let call = Call::for_tools_folded("write_file", &args, None, Some(&tools), Fold::Sensitive);
    assert_eq!(call.strictest(&rules), None);
}

#[test]
fn restrictive_prefixes_cover_literal_wrappers_without_expanding_allow() {
    let rules = files(
        &[
            ("deny", &["command_prefix(rm -rf /)", "command_prefix(curl)", "command_prefix(git push)"]),
            ("ask", &["command_prefix(mysql)"]),
            ("allow", &["command_prefix(env)", "command_prefix(python3)"]),
        ],
        None,
    );
    for tool in ["shell", "background_run"] {
        let level = |command: &str| {
            let args = json!({"command": command}).to_string();
            Call::new(tool, &args, target(tool, &args)).strictest(&rules)
        };
        for denied in [
            "/bin/rm -rf /",
            "FOO=1 BAR=2 rm -rf /",
            "env FOO=1 /bin/rm -rf /",
            "env -u HOME rm -rf /",
            "sudo -u root rm -rf /",
            "command -p curl http://x",
            "exec curl http://x",
            "sh -c 'rm -rf /'",
            "bash -lc \"git push origin\"",
            "FOO=1 git push origin; echo done",
            "echo ok | /usr/bin/curl http://x",
        ] {
            assert_eq!(level(denied), Some(Level::Deny), "{tool}: {denied}");
        }
        assert_eq!(level("mysql -u root"), Some(Level::Ask));
        assert_eq!(level("env mysql -u root"), Some(Level::Ask));
        // Near-miss words and arguments do not inherit a restrictive prefix.
        assert_eq!(level("rm -rf /tmp/build"), None);
        assert_eq!(level("curly http://x"), None);
        assert_eq!(level("echo git push origin"), None);
        // An unresolved literal wrapper requires review instead of granting Allow.
        assert_eq!(level("env -S echo hi"), Some(Level::Ask));
        assert_eq!(level("env echo hi"), Some(Level::Allow));
        // Quoting keeps the conservative candidates but still cannot grant.
        assert_eq!(level("env 'FOO=1' echo hi"), None);
        assert_eq!(level("python3 -c 'print(1)'"), Some(Level::Ask));
    }
}

#[test]
fn active_configuration_is_not_an_ordinary_edit() {
    let root = Dir::new("settings");
    let sub = root.0.join("nested");
    std::fs::create_dir(&sub).unwrap();
    let tools = Tools::from_absolute(root.0.clone(), true, false).unwrap().with_dir(&sub).unwrap();
    for path in [".mcp.json", ".lyon/mcp.json", ".lyon/hooks.json", "@nested/.mcp.json",
                 "@nested/.lyon/HOOKS.JSON", ".lyon/mcp.json.", ".lyon/permissions.json"] {
        assert!(protected(&tools, path), "{path}");
    }
    for path in ["docs/mcp.json", "examples/hooks.json", ".lyon/notes.md", ".mcp.json.example"] {
        assert!(!protected(&tools, path), "{path}");
    }
}

#[test]
fn attached_subdirectory_keeps_workspace_restrictions() {
    let root = Dir::new("alias");
    let sub = root.0.join("nested");
    std::fs::create_dir(&sub).unwrap();
    let tools = Tools::from_absolute(root.0.clone(), true, false).unwrap().with_dir(&sub).unwrap();
    let rules = files(&[("deny", &["edit_file(nested/locked)"])], None);
    for path in [PathBuf::from("@nested/locked"), sub.join("locked")] {
        let args = json!({"path":path}).to_string();
        let call = Call::for_tools("write_file", &args, None, Some(&tools));
        assert_eq!(call.strictest(&rules), Some(Level::Deny));
    }
}

#[test]
fn attached_subdirectory_keeps_the_scope_its_rule_was_spelled_in() {
    let root = Dir::new("alias-rebase");
    let sub = root.0.join("nested");
    std::fs::create_dir(&sub).unwrap();
    let tools = Tools::from_absolute(root.0.clone(), true, false).unwrap().with_dir(&sub).unwrap();
    let rules = files(&[("deny", &["edit_file(nested/locked)"])], None);
    let level = |name: &str, path: &str| {
        let args = json!({"path": path}).to_string();
        Call::for_tools(name, &args, target(name, &args), Some(&tools)).strictest(&rules)
    };
    // Attaching `nested` never rebases the rule onto the workspace-root `locked`.
    for name in ["write_file", "edit_file"] {
        assert_eq!(level(name, "locked"), None, "{name}");
        assert_eq!(level(name, root.0.join("locked").to_str().unwrap()), None, "{name}");
        assert_eq!(level(name, "nested/locked"), Some(Level::Deny), "{name}");
        assert_eq!(level(name, "@nested/locked"), Some(Level::Deny), "{name}");
        assert_eq!(level(name, sub.join("locked").to_str().unwrap()), Some(Level::Deny), "{name}");
    }
    // Searching across the workspace root does not widen the rule either.
    let args = json!({"query": "locked"}).to_string();
    let call = Call::for_tools("grep_search", &args, target("grep_search", &args), Some(&tools));
    assert_eq!(call.strictest(&rules), None);
}

#[test]
fn attached_root_rule_does_not_deny_unrelated_workspace_writes() {
    let root = Dir::new("alias-scope");
    let sub = root.0.join("nested");
    std::fs::create_dir(&sub).unwrap();
    let tools = Tools::from_absolute(root.0.clone(), true, false).unwrap().with_dir(&sub).unwrap();
    let rules = files(&[("deny", &["edit_file(nested)"])], None);
    let level = |path: &str| {
        let args = json!({"path": path}).to_string();
        Call::for_tools("write_file", &args, None, Some(&tools)).strictest(&rules)
    };
    assert_eq!(level("docs/other.txt"), None);
    assert_eq!(level("nested/inner.txt"), Some(Level::Deny));
    assert_eq!(level("@nested/inner.txt"), Some(Level::Deny));
}

fn simulated_windows_expand(text: &str) -> Option<String> {
    if text
        .split(['\\', '/'])
        .any(|part| part.eq_ignore_ascii_case("UNRES~1"))
    {
        return None;
    }
    let mut out = text.to_owned();
    for (short, long) in [
        ("PROJE~1", "Project"),
        ("DOCUME~1", "Documents"),
        ("PERMIS~1.JSO", "permission-rules.json"),
        ("HOOKS~1.JSO", "hooks.json"),
        ("RUNNER~1", "runner"),
    ] {
        let needle = short.to_ascii_lowercase();
        loop {
            let lower = out.to_ascii_lowercase();
            let Some(at) = lower.find(&needle) else { break };
            out.replace_range(at..at + short.len(), long);
        }
    }
    Some(out)
}

fn windows_call(name: &str, args: Value, extras: &[(&str, &str)]) -> Call {
    let args = args.to_string();
    Call::for_simulated_windows_folded_with(
        name,
        &args,
        target(name, &args),
        r"C:\Work\Project",
        extras,
        simulated_windows_expand,
    )
}

#[test]
fn windows_path_rules_expand_short_names_and_attached_roots() {
    let rules = files(
        &[(
            "deny",
            &[
                "edit_file(Documents/secret.txt)",
                "edit_file(Documents/newfile.txt)",
                "edit_file(nested/Documents/secret.txt)",
                "edit_file(documents/extra-target.txt)",
                "read_file(docume~1/notes.txt)",
                "edit_file(budget~2024.txt)",
                "write_file(Documents/asks.txt)",
            ],
        ), ("ask", &["write_file(docume~1/secret.txt)"])],
        None,
    );
    let extras = [
        ("nested", r"C:\Work\Project\nested"),
        ("extra", r"C:\Work\Attach"),
    ];
    let check = |name, args: Value| windows_call(name, args, &extras).strictest(&rules);
    // Long rule, short target, ADS spelling and nonexistent leaf below an alias.
    assert_eq!(
        check("write_file", json!({"path": r"C:\Work\PROJE~1\DOCUME~1\secret.txt:stream"})),
        Some(Level::Deny)
    );
    assert_eq!(
        check("write_file", json!({"path": "docume~1\\newfile.txt"})),
        Some(Level::Deny)
    );
    // Reverse: short rule spelling, long target.
    assert_eq!(
        check("read_file", json!({"path": r"C:\Work\Project\Documents\notes.txt"})),
        Some(Level::Deny)
    );
    // Attached workspaces, both inside the main root and outside it.
    assert_eq!(
        check("write_file", json!({"path": "@nested/DOCUME~1/secret.txt"})),
        Some(Level::Deny)
    );
    assert_eq!(
        check("write_file", json!({"path": "@extra/DOCUME~1/extra-target.txt"})),
        Some(Level::Deny)
    );
    // A literal tilde-bearing ordinary name is not an 8.3 alias.
    assert_eq!(
        check("write_file", json!({"path": "budget~2024.txt"})),
        Some(Level::Deny)
    );
    // Multi-target patches inherit the strongest rule on any target.
    assert_eq!(
        check("apply_patch", json!({"patch": "*** Begin Patch\n*** Add File: docume~1\\secret.txt\n+x\n*** Add File: public.txt\n+y\n*** End Patch"})),
        Some(Level::Deny)
    );
    // Deny beats Ask when both spellings resolve to the same file.
    assert_eq!(
        check("write_file", json!({"path": r"C:\Work\Project\Documents\secret.txt"})),
        Some(Level::Deny)
    );
    // The canonical verbatim spelling of an authorized attachment target is the same file.
    for path in [
        r"\\?\C:\Work\Project\Documents\secret.txt",
        r"\\?\C:\Work\Project\NESTED\DOCUME~1\secret.txt",
        r"\\?\C:\Work\Attach\Documents\extra-target.txt",
    ] {
        assert_eq!(check("write_file", json!({"path": path})), Some(Level::Deny), "{path}");
    }
    // Path allow rules never grant access.
    let grant = files(&[("allow", &["edit_file(Documents/secret.txt)"])], None);
    assert_eq!(
        windows_call("write_file", json!({"path": "docume~1\\secret.txt"}), &extras)
            .strictest(&grant),
        None
    );
    // Other drives do not match workspace-relative roots; UNC/device forms fail closed.
    assert_eq!(
        check("write_file", json!({"path": r"D:\Work\Project\Documents\secret.txt"})),
        None
    );
    for suspicious in [
        r"\\server\share\Documents\secret.txt",
        r"\\?\C:\Other\Documents\secret.txt",
        r"\\?\UNC\server\share\Documents\secret.txt",
        r"\\?\Volume{00000000-0000-0000-0000-000000000000}\Documents\secret.txt",
        r"\\.\C:\Work\Project\Documents\secret.txt",
        r"\\.\pipe\lyon",
        r"C:relative\secret.txt",
        "@unknown/Documents/secret.txt",
        r"C:\Work\PROJE~1\UNRES~1\secret.txt",
        "@nested/UNRES~1/secret.txt",
        r"UNRES~1\secret.txt",
    ] {
        assert_eq!(
            check("write_file", json!({"path": suspicious})),
            Some(Level::Ask),
            "{suspicious}"
        );
    }
}

#[test]
fn protected_configuration_expands_short_names() {
    let context = PathContext::new(
        true,
        Fold::Insensitive,
        r"C:\Work\Project",
        vec![("cfg".into(), r"C:\Users\runner\AppData\Roaming\Lyon".into())],
        simulated_windows_expand,
    )
    .unwrap();
    let config = normalize_absolute_text(
        r"C:\Users\runner\AppData\Roaming\Lyon",
        true,
        Fold::Insensitive,
        simulated_windows_expand,
    )
    .unwrap();
    let roots = ConfigRoot::Keys(vec![config.key.clone()]);
    for path in [
        r"@cfg/PERMIS~1.JSO",
        r".lyon/HOOKS~1.JSO",
        r"C:\Users\RUNNER~1\AppData\Roaming\Lyon\permission-rules.json",
    ] {
        let resolved = context.resolve_target(path).unwrap();
        let alias = context.canonical_parent(&resolved);
        assert!(protected_resolved(&resolved, &roots, alias.as_ref()), "{path}");
    }
    // An established configuration directory that cannot be normalized protects every
    // sensitive filename; a platform without one protects none.
    let hooks = context.resolve_target("@cfg/Normal/hooks.json").unwrap();
    let alias = context.canonical_parent(&hooks);
    assert!(protected_resolved(&hooks, &ConfigRoot::Unresolvable, None));
    assert!(!protected_resolved(&hooks, &ConfigRoot::Unavailable, alias.as_ref()));
    assert!(!protected_resolved(&hooks, &roots, alias.as_ref()));
    assert!(context.resolve_target(".lyon/UNRES~1.JSO").is_err());
}

#[cfg(unix)]
#[test]
fn configuration_protection_keeps_canonical_equivalence() {
    let root = Dir::new("canonical-root");
    let real = Dir::new("canonical-config");
    let config_dir = real.0.join("lyon");
    std::fs::create_dir(&config_dir).unwrap();
    std::fs::write(config_dir.join("permission-rules.json"), "{}").unwrap();
    let link = real.0.join("link");
    std::os::unix::fs::symlink(&config_dir, &link).unwrap();
    let context = PathContext::new(
        false,
        Fold::Sensitive,
        root.0.to_str().unwrap(),
        vec![("cfg".into(), config_dir.to_str().unwrap().into())],
        identity_expand,
    )
    .unwrap();
    let config = normalize_absolute_text(
        config_dir.to_str().unwrap(),
        false,
        Fold::Sensitive,
        identity_expand,
    )
    .unwrap();
    let roots = ConfigRoot::Keys(vec![config.key.clone()]);
    let linked = context
        .resolve_target(link.join("permission-rules.json").to_str().unwrap())
        .unwrap();
    assert!(protected_resolved(
        &linked,
        &roots,
        context.canonical_parent(&linked).as_ref()
    ));
    // Without the canonical parent the lexical path names another directory.
    assert!(!protected_resolved(&linked, &roots, None));
}

#[test]
fn overlapping_attachments_keep_every_containing_root_key() {
    let root = Dir::new("overlap-root");
    let parent = Dir::new("overlap-parent");
    let child = parent.0.join("child");
    std::fs::create_dir(&child).unwrap();
    std::fs::write(child.join("locked"), "x").unwrap();
    std::fs::write(child.join("other"), "x").unwrap();
    let parent_alias = parent.0.file_name().unwrap().to_str().unwrap().to_owned();
    let lock = files(&[("deny", &["edit_file(child/locked)"])], None);
    let leaf = files(&[("deny", &["edit_file(locked)"])], None);
    let attach = |order: [&Path; 2]| {
        Tools::from_absolute(root.0.clone(), true, false)
            .unwrap()
            .with_dir(order[0])
            .unwrap()
            .with_dir(order[1])
            .unwrap()
    };
    // Either attachment order leaves both roots describing the same file.
    for tools in [attach([&parent.0, &child]), attach([&child, &parent.0])] {
        for path in [
            format!("@{parent_alias}/child/locked"),
            "@child/locked".to_owned(),
            child.join("locked").to_str().unwrap().to_owned(),
            parent.0.join("child/locked").to_str().unwrap().to_owned(),
        ] {
            for rules in [&lock, &leaf] {
                let args = json!({"path": path}).to_string();
                let call =
                    Call::for_tools("write_file", &args, target("write_file", &args), Some(&tools));
                assert_eq!(call.strictest(rules), Some(Level::Deny), "{path}");
            }
        }
        // Neither spelling widens another file into the rule.
        for path in ["@child/other".to_owned(), format!("@{parent_alias}/child/other")] {
            let args = json!({"path": path}).to_string();
            let call = Call::for_tools("write_file", &args, target("write_file", &args), Some(&tools));
            assert_eq!(call.strictest(&lock), None, "{path}");
        }
    }
}

#[test]
fn path_restrictions_follow_related_tools_but_grants_do_not() {
    let rules = files(&[("deny", &["read_file(private)", "edit_file(lock)"]), ("ask", &["write_file(screenshot.png)"]), ("allow", &["read_file(public)"])], None);
    let check = |name, args: Value| {
        let args = args.to_string();
        Call::new(name, &args, target(name, &args)).strictest(&rules)
    };
    assert_eq!(check("grep_search", json!({"query":"a"})), Some(Level::Deny));
    assert_eq!(check("view_image", json!({"path":"private/name.png"})), Some(Level::Deny));
    assert_eq!(check("read_file", json!({"path":"private2/name"})), None);
    assert_eq!(check("view_image", json!({"path":"public"})), None);
    assert_eq!(check("screenshot", json!({})), Some(Level::Ask));
    assert_eq!(check("apply_patch", json!({"patch":"*** Begin Patch\n*** Add File: screenshot.png\n+x\n*** Delete File: lock\n*** End Patch"})), Some(Level::Deny));
}

#[test]
fn prefix_rules_are_canonical_plain_words_at_every_level() {
    assert_eq!(
        parse("command_prefix(  git   status  )").unwrap(),
        "command_prefix(git status)"
    );
    assert_eq!(
        parse("command_prefix(./tools/build.sh --release)").unwrap(),
        "command_prefix(./tools/build.sh --release)"
    );
    let words: Vec<String> = (1..=WORDS).map(|i| format!("w{i}")).collect();
    assert_eq!(
        parse(&format!("command_prefix({})", words.join(" "))).unwrap(),
        format!("command_prefix({})", words.join(" "))
    );
    let compound = [
        "command_prefix()",
        "command_prefix(   )",
        "command_prefix(git status; rm -rf /)",
        "command_prefix(git status && rm -rf /)",
        "command_prefix(git status || rm -rf /)",
        "command_prefix(git status & rm -rf /)",
        "command_prefix(git status | sh)",
        "command_prefix(git status > out.txt)",
        "command_prefix(git status >> out.txt)",
        "command_prefix(git status < in.txt)",
        "command_prefix(git status $(rm -rf /))",
        "command_prefix(git status `rm -rf /`)",
        "command_prefix(git status\nrm -rf /)",
        "command_prefix(git status\trm -rf /)",
        "command_prefix(git \"status\")",
        "command_prefix(git 'status')",
        "command_prefix(gi\\t status)",
        "command_prefix(echo $HOME)",
        "command_prefix(echo ${HOME})",
        "command_prefix(cd ~)",
        "command_prefix(rm -rf *)",
        "command_prefix(ls ?.txt)",
        "command_prefix(ls [ab].txt)",
        "command_prefix(echo {a,b})",
        "command_prefix(TOKEN=abc run)",
        "command_prefix(run --token=abc)",
        "command_prefix(git status # comment)",
        "command_prefix(git status %PATH%)",
        "command_prefix(git status !x)",
        "command_prefix(git status ^x)",
        "command_prefix(git commit -m 修复)",
        "command_prefix(curl -u me:pw host)",
        "command_prefix(curl -H auth host)",
        "command_prefix(mysql -pSecret)",
        "command_prefix(fetch 'https://x/?a=1')",
        "command_prefix(echo password)",
        &format!("command_prefix({} w17)", words.join(" ")),
    ];
    let dir = Dir::new("reject");
    let root = Some(dir.0.as_path());
    for rule in compound {
        assert!(parse(rule).is_err(), "{rule:?}");
        // The word subset holds for every list: a deny rule names plain words too.
        for level in [Level::Allow, Level::Ask, Level::Deny] {
            assert!(
                change(root, level, None, Some(rule)).is_err(),
                "{rule:?} {}",
                level.label()
            );
        }
    }
    for level in [Level::Allow, Level::Ask, Level::Deny] {
        change(root, level, None, Some("command_prefix( git  status )")).unwrap();
        assert_eq!(
            list(root, level).unwrap(),
            ["command_prefix(git status)"],
            "{}",
            level.label()
        );
    }
    // `target` keeps producing exact rules only, so a stored approval never widens.
    assert_eq!(
        target("shell", &json!({"command": "git status"}).to_string()).as_deref(),
        Some("command(git status)")
    );
    assert_eq!(
        target("shell", &json!({"command": "git  status"}).to_string()).as_deref(),
        Some("command(git  status)")
    );
    assert_eq!(
        target(
            "background_run",
            &json!({"command": "git status"}).to_string()
        )
        .as_deref(),
        Some("background_run(git status)")
    );
}

#[test]
fn a_call_matches_leading_words_of_shell_commands_only() {
    let git = call("shell", "git  status -sb");
    assert_eq!(git.exact.as_deref(), Some("command(git  status -sb)"));
    assert_eq!(
        git.prefixes,
        [
            "command_prefix(git)",
            "command_prefix(git status)",
            "command_prefix(git status -sb)",
        ]
    );
    assert!(git.plain);
    // A word boundary, not a text prefix: `git statusx` and `git stash` are not `git status`.
    assert_eq!(
        call("shell", "git statusx").prefixes,
        ["command_prefix(git)", "command_prefix(git statusx)"]
    );
    // Both tools share the keys; no other tool, and no empty command, has any.
    let background = call("background_run", "git status");
    assert_eq!(background.exact.as_deref(), Some("background_run(git status)"));
    assert_eq!(background.prefixes, git.prefixes[..2].to_vec());
    for (name, args) in [
        ("read_file", json!({"path": "git status"}).to_string()),
        (
            "write_file",
            json!({"path": "git status", "command": "git status"}).to_string(),
        ),
        ("manage_task", json!({"action": "git status"}).to_string()),
        ("shell", "not json".to_owned()),
        ("shell", json!({"command": ""}).to_string()),
    ] {
        let call = Call::new(name, &args, target(name, &args));
        assert!(call.prefixes.is_empty() && !call.plain, "{name} {args}");
    }
    // A sensitive command has no exact rule, yet keeps every prefix key.
    let mysql = call("shell", "mysql -pSecret dump");
    assert_eq!(mysql.exact, None);
    assert_eq!(
        mysql.prefixes,
        [
            "command_prefix(mysql)",
            "command_prefix(mysql -pSecret)",
            "command_prefix(mysql -pSecret dump)",
        ]
    );
    // A compound command is never plain, while its leading words still form keys.
    for command in [
        "git status && rm -rf /",
        "git status || rm -rf /",
        "git status; rm -rf /",
        "git status | sh",
        "git status\nrm -rf /",
        "git status $(rm -rf /)",
        "git status `rm -rf /`",
        "git status > ~/.bashrc",
        "git status 2>&1",
        "git \"status\"",
        "git status $HOME",
        "git status --porcelain=v2",
        "git status *",
        "git status #x",
        "git status %PATH%",
        "git status ~",
        "git status\t-sb",
        "git\u{a0}status",
        "git commit -m 修复",
    ] {
        let call = call("shell", command);
        assert!(!call.plain, "{command:?}");
        assert_eq!(call.prefixes[0], "command_prefix(git)", "{command:?}");
    }
    let assigned = call("shell", "GIT_PAGER=cat git status");
    assert!(!assigned.plain);
    assert!(assigned.prefixes.contains(&"command_prefix(git status)".to_owned()));
    assert!(
        call("shell", "git status && rm -rf /")
            .prefixes
            .contains(&"command_prefix(git status)".to_owned())
    );
    for command in [
        "git status -sb",
        "cargo test --lib -p lyon_rust",
        "python3 -m pytest tests/unit",
        "cd ..",
        "./tools/build.sh --release,debug",
        "curl -sSL https://example.org/install.sh",
    ] {
        assert!(call("shell", command).plain, "{command:?}");
    }
    // At most WORDS keys, taken from the leading words.
    let long: Vec<String> = (1..=WORDS + 4).map(|i| format!("w{i}")).collect();
    let keys = call("shell", &long.join(" ")).prefixes;
    assert_eq!(keys.len(), WORDS);
    assert_eq!(
        keys.last().unwrap(),
        &format!("command_prefix({})", long[..WORDS].join(" "))
    );
}

#[test]
fn the_strictest_matching_rule_wins_and_an_allow_prefix_needs_a_plain_command() {
    // Deny beats ask beats allow, whichever rule kind carries each.
    assert_eq!(
        level(
            "git status",
            &[
                ("allow", &["command(git status)"]),
                ("deny", &["command_prefix(git status)"]),
            ],
            None
        ),
        Some(Level::Deny)
    );
    assert_eq!(
        level(
            "git status",
            &[
                ("allow", &["command_prefix(git)"]),
                ("ask", &["command(git status)"]),
            ],
            None
        ),
        Some(Level::Ask)
    );
    // The stricter rule wins, not the longer prefix.
    let push: [(&str, &[&str]); 2] = [
        ("allow", &["command_prefix(git)"]),
        ("deny", &["command_prefix(git push)"]),
    ];
    assert_eq!(level("git push origin main", &push, None), Some(Level::Deny));
    assert_eq!(level("git status", &push, None), Some(Level::Allow));
    assert_eq!(
        level(
            "git push origin main",
            &[
                ("deny", &["command_prefix(git)"]),
                ("allow", &["command_prefix(git push)"]),
            ],
            None
        ),
        Some(Level::Deny)
    );
    // A word boundary, not a text prefix.
    assert_eq!(
        level(
            "git statusx",
            &[("deny", &["command_prefix(git status)"])],
            None
        ),
        None
    );
    // A compound command drops every allow prefix and keeps every deny and ask.
    for command in [
        "echo ok && git status",
        "echo ok;g'i't status",
        "echo $(git status)",
        "GIT_PAGER=cat git status",
        "git status && rm -rf /",
        "git status | sh",
        "git status; rm -rf /",
        "git status $(rm -rf /)",
        "git status > ~/.bashrc",
        "git status\nrm -rf /",
        "git \"status\"",
    ] {
        let expected = if matches!(
            command,
            "echo $(git status)" | "git status $(rm -rf /)" | "git status > ~/.bashrc"
        ) {
            Some(Level::Ask)
        } else {
            None
        };
        assert_eq!(
            level(command, &[("allow", &["command_prefix(git status)"])], None),
            expected,
            "{command:?}"
        );
        assert_eq!(
            level(command, &[("deny", &["command_prefix(git status)"])], None),
            Some(Level::Deny),
            "{command:?}"
        );
        assert_eq!(
            level(command, &[("ask", &["command_prefix(git status)"])], None),
            Some(Level::Ask),
            "{command:?}"
        );
    }
    // A sensitive command has no exact rule and still meets its deny and ask prefixes.
    assert_eq!(
        level(
            "mysql -pSecret dump",
            &[("ask", &["command_prefix(mysql)"])],
            None
        ),
        Some(Level::Ask)
    );
    assert_eq!(
        level(
            "mysql -pSecret dump",
            &[("allow", &["command(git status)"])],
            None
        ),
        None
    );
    // An exact rule behaves as before: no plain gate on it.
    assert_eq!(
        level(
            "git status && rm -rf /",
            &[("allow", &["command(git status && rm -rf /)"])],
            None
        ),
        Some(Level::Allow)
    );
    // A project tightens without trust and loosens only with it; a global rule holds either way.
    let project: &[(&str, &[&str])] = &[("allow", &["command_prefix(git status)"])];
    let global: &[(&str, &[&str])] = &[("deny", &["command_prefix(git status)"])];
    assert_eq!(level("git status -sb", &[], Some((project, false))), None);
    assert_eq!(
        level("git status -sb", &[], Some((project, true))),
        Some(Level::Allow)
    );
    assert_eq!(
        level("git status -sb", global, Some((project, true))),
        Some(Level::Deny)
    );
    assert_eq!(
        level(
            "git status -sb",
            &[("allow", &["command_prefix(git status)"])],
            Some((global, false))
        ),
        Some(Level::Deny)
    );
    // Background runs share the keys; no other tool matches a prefix.
    let deny_git: &[(&str, &[&str])] = &[("deny", &["command_prefix(git)"])];
    assert_eq!(
        call("background_run", "git status").strictest(&files(deny_git, None)),
        Some(Level::Deny)
    );
    assert_eq!(
        Call::new(
            "write_file",
            r#"{"path":"git status"}"#,
            Some("write_file(git status)".into())
        )
        .strictest(&files(deny_git, None)),
        None
    );
}

#[test]
fn rules_load_utf8_bom() {
    let dir = Dir::new("bom");
    let root = Some(dir.0.as_path());
    let file = path(root).unwrap();
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, "\u{FEFF}{\"deny\":[\"command_prefix(git push)\"]}").unwrap();
    assert_eq!(list(root, Level::Deny).unwrap(), ["command_prefix(git push)"]);
}

#[test]
fn prefix_rules_round_trip_through_the_project_file_and_fail_closed() {
    let dir = Dir::new("round-trip");
    let root = Some(dir.0.as_path());
    std::thread::scope(|scope| {
        for i in 0..8 {
            scope.spawn(move || {
                change(
                    root,
                    Level::Deny,
                    None,
                    Some(&format!("command_prefix(tool{i} run)")),
                )
                .unwrap()
            });
        }
    });
    change(root, Level::Deny, None, Some("command_prefix(git  push)")).unwrap();
    let listed = list(root, Level::Deny).unwrap();
    assert_eq!(listed.len(), 9);
    assert!(listed.contains(&"command_prefix(git push)".to_owned()));
    let file = dir.0.join(".lyon").join(FILE);
    assert!(std::fs::read_to_string(&file)
        .unwrap()
        .contains("\"command_prefix(git push)\""));
    // An edit replaces the stored text; a stale edit is refused.
    change(
        root,
        Level::Deny,
        Some("command_prefix(git push)"),
        Some("command_prefix(git push --force)"),
    )
    .unwrap();
    assert!(change(root, Level::Deny, Some("command_prefix(git push)"), None).is_err());
    change(
        root,
        Level::Deny,
        Some("command_prefix(git push --force)"),
        None,
    )
    .unwrap();
    assert_eq!(list(root, Level::Deny).unwrap().len(), 8);
    // Irregular spacing in a hand-edited file reads back canonical.
    std::fs::write(
        &file,
        json!({"deny": ["command_prefix(git   status)"]}).to_string(),
    )
    .unwrap();
    assert_eq!(
        list(root, Level::Deny).unwrap(),
        ["command_prefix(git status)"]
    );
    // A compound or sensitive prefix fails the whole file closed and is never overwritten.
    for broken in [
        r#"{"deny":["command_prefix(git status; rm -rf /)"]}"#,
        r#"{"allow":["command_prefix(curl -u me:pw host)"]}"#,
        r#"{"ask":["command_prefix(echo password)"]}"#,
    ] {
        std::fs::write(&file, broken).unwrap();
        assert!(list(root, Level::Deny).is_err(), "{broken}");
        assert!(
            change(root, Level::Allow, None, Some("command_prefix(git status)")).is_err(),
            "{broken}"
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), broken);
    }
    assert!(
        change(
            root,
            Level::Deny,
            Some("command_prefix(git status)"),
            Some("command_prefix(git status | sh)")
        )
        .is_err()
    );
}

#[test]
fn prefix_rules_read_both_files_and_trust_like_exact_rules() {
    // Global writes only in a child process with a private configuration root.
    let dir = Dir::new("global");
    let Some(config) = std::env::var_os("LYON_TEST_PREFIX_ROOT") else {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "permissions::rules::tests::prefix_rules_read_both_files_and_trust_like_exact_rules",
            ])
            .env("LYON_TEST_PREFIX_ROOT", &dir.0)
            .env("XDG_CONFIG_HOME", &dir.0)
            .env("APPDATA", &dir.0)
            .status()
            .unwrap();
        assert!(status.success());
        return;
    };
    assert_eq!(
        platform::config_root().unwrap(),
        PathBuf::from(config).join("lyon-rust")
    );
    let root = Some(dir.0.as_path());
    let level = |command: &str| call("shell", command).resolve(root).unwrap();

    // A project allow waits for trust; trust never waives the plain-word gate.
    change(root, Level::Allow, None, Some("command_prefix(git status)")).unwrap();
    assert_eq!(level("git status -sb"), None);
    crate::permissions::set_trust(&dir.0, true, &Default::default()).unwrap();
    assert_eq!(level("git status -sb"), Some(Level::Allow));
    for command in [
        "git status && rm -rf /",
        "git status | sh",
        "git status; rm -rf /",
        "git status\nrm -rf /",
        "git statusx",
        "git stash",
    ] {
        assert_eq!(level(command), None, "{command:?}");
    }
    for command in ["git status $(rm -rf /)", "git status > ~/.bashrc"] {
        assert_eq!(level(command), Some(Level::Ask), "{command:?}");
    }
    // Deny and ask prefixes meet sensitive and compound commands in both tools.
    change(root, Level::Deny, None, Some("command_prefix(git push)")).unwrap();
    change(root, Level::Ask, None, Some("command_prefix(mysql)")).unwrap();
    for name in ["shell", "background_run"] {
        let level = |command: &str| call(name, command).resolve(root).unwrap();
        assert_eq!(
            level("git push --repo=https://x@y origin main"),
            Some(Level::Deny)
        );
        assert_eq!(level("git push origin main; rm -rf /"), Some(Level::Deny));
        assert_eq!(level("mysql -pSecret dump"), Some(Level::Ask));
        assert_eq!(level("git status -sb"), Some(Level::Allow));
    }
    // A global deny outranks a trusted project's allow; an untrusted allow stays inert
    // while its deny still holds.
    change(None, Level::Deny, None, Some("command_prefix(git commit)")).unwrap();
    assert_eq!(level("git commit -m x"), Some(Level::Deny));
    crate::permissions::set_trust(&dir.0, false, &Default::default()).unwrap();
    assert_eq!(level("git status -sb"), None);
    assert_eq!(level("git push origin main"), Some(Level::Deny));
    crate::permissions::set_trust(&dir.0, true, &Default::default()).unwrap();
    // Without the command a prefix reports deny and ask but never allow.
    assert_eq!(resolve(root, "command_prefix(git status)").unwrap(), None);
    assert_eq!(resolve(root, "command_prefix(git push)").unwrap(), Some(Level::Deny));
    assert_eq!(resolve(root, "command_prefix(mysql)").unwrap(), Some(Level::Ask));
    // Workflow nodes see the same levels; an untargetable call keeps its base level.
    let node = |base: Level, tool: &str, args: Value| {
        crate::workflow::access(&dir.0, base, tool, args).unwrap()
    };
    assert_eq!(
        node(Level::Ask, "shell", json!({"command": "git status -sb"})),
        Level::Allow
    );
    assert_eq!(
        node(Level::Ask, "shell", json!({"command": "git status && rm -rf /"})),
        Level::Ask
    );
    assert_eq!(
        node(Level::Ask, "shell", json!({"command": "git push origin main"})),
        Level::Deny
    );
    assert_eq!(
        node(Level::Ask, "shell", json!({"command": "mysql -pSecret dump"})),
        Level::Ask
    );
    assert_eq!(node(Level::Deny, "shell", json!({"command": "git status"})), Level::Deny);
    assert_eq!(node(Level::Allow, "read_file", json!({"path": "src/?x"})), Level::Allow);
    assert_eq!(node(Level::Ask, "read_file", json!({"path": "src/main.rs"})), Level::Ask);
    // Only the exact rule is storable: it is the call's exact key, never a prefix.
    assert_eq!(
        call("shell", "git status -sb").exact.as_deref(),
        Some("command(git status -sb)")
    );
    assert_eq!(call("shell", "mysql -pSecret dump").exact, None);
}

#[test]
fn restrictive_and_ambiguous_commands_survive_early_resolve_paths() {
    let dir = Dir::new("resolve-restrictions");
    let root = Some(dir.0.as_path());
    change(root, Level::Ask, None, Some("command_prefix(mysql)")).unwrap();
    change(root, Level::Deny, None, Some("command_prefix(rm -rf)")).unwrap();

    let mut ask = call("shell", "mysql -u root");
    ask.exact = None;
    ask.prefixes.clear();
    assert_eq!(ask.resolve(root).unwrap(), Some(Level::Ask));

    let mut deny = call("shell", "rm -rf /");
    deny.exact = None;
    deny.prefixes.clear();
    assert_eq!(deny.resolve(root).unwrap(), Some(Level::Deny));

    let ambiguous = Call::new(
        "shell",
        &json!({"command": "$LYON_CMD"}).to_string(),
        None,
    );
    assert_eq!(ambiguous.exact, None);
    assert!(ambiguous.prefixes.is_empty() && ambiguous.restricted.is_empty());
    assert_eq!(ambiguous.resolve(root).unwrap(), Some(Level::Ask));
}
