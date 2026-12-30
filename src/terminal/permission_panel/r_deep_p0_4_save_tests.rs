    use super::*;
    use crate::permissions::{self, Change, Level, Mode, Permissions};
    use crate::sandbox::SandboxPolicy;
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Mutex, MutexGuard};

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    struct Isolated {
        _guard: MutexGuard<'static, ()>,
        old_xdg: Option<OsString>,
        root: PathBuf,
        config: PathBuf,
        workspace: PathBuf,
    }

    impl Isolated {
        fn new(tag: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
            let root = std::env::temp_dir().join(format!(
                "lyon-rdeep-p04-{tag}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&root);
            let config = root.join("config");
            let workspace = root.join("workspace");
            std::fs::create_dir_all(&config).unwrap();
            std::fs::create_dir_all(&workspace).unwrap();
            let root = root.canonicalize().unwrap();
            let config = config.canonicalize().unwrap();
            let workspace = workspace.canonicalize().unwrap();
            let old_xdg = std::env::var_os("XDG_CONFIG_HOME");
            unsafe {
                std::env::set_var("XDG_CONFIG_HOME", &config);
            }
            Self {
                _guard: guard,
                old_xdg,
                root,
                config,
                workspace,
            }
        }

        fn global(&self) -> PathBuf {
            self.config.join("lyon-rust").join(permissions::FILE)
        }
    }

    impl Drop for Isolated {
        fn drop(&mut self) {
            match &self.old_xdg {
                Some(value) => unsafe {
                    std::env::set_var("XDG_CONFIG_HOME", value);
                },
                None => unsafe {
                    std::env::remove_var("XDG_CONFIG_HOME");
                },
            }
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn write_file(path: &Path, bytes: impl AsRef<[u8]>) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, bytes).unwrap();
    }

    /// A Global panel that opened on `opened` and now shows `values`; the fields the
    /// two differ in are the moves made in the Global scope, the edit history the
    /// save relies on.
    fn make_panel(
        workspace: &Path,
        cli: Change,
        opened: Permissions,
        values: Permissions,
    ) -> PermissionPanel {
        PermissionPanel {
            book: None,
            global_auto: false,
            choosing_auto: false,
            workspace: workspace.to_path_buf(),
            cli,
            opened,
            values,
            global_edits: [
                values.mode != opened.mode,
                values.read != opened.read,
                values.write != opened.write,
                values.shell != opened.shell,
                values.web != opened.web,
                values.mcp != opened.mcp,
                values.sandbox != opened.sandbox,
            ],
            edit: Some(Scope::Global),
            notice: None,
            saved: None,
        }
    }

    fn saved_permissions(path: &Path) -> Permissions {
        Permissions::default().apply(&permissions::read(path).unwrap())
    }

    #[test]
    fn r_deep_p0_4_global_save_never_persists_project_or_cli_grants() {
        if crate::run_env_fixture_in_child() { return; }
        let iso = Isolated::new("grants");
        let workspace = iso.workspace.clone();
        let global = iso.global();
        write_file(&global, b"{\"web\":\"allow\"}\n");
        write_file(
            &permissions::project_path(&workspace),
            b"{\"sandbox\":\"off\",\"write\":\"allow\"}\n",
        );
        permissions::set_trust(&workspace, true, &Change::default()).unwrap();
        let cli = Change {
            mode: Some(Mode::Plan),
            shell: Some(Level::Allow),
            mcp: Some(Level::Allow),
            ..Change::default()
        };
        let shown = permissions::load(&workspace, &cli).unwrap();
        assert_eq!(
            (
                shown.mode,
                shown.sandbox,
                shown.write,
                shown.shell,
                shown.mcp,
                shown.web
            ),
            (
                Mode::Plan,
                SandboxPolicy::Off,
                Level::Allow,
                Level::Allow,
                Level::Allow,
                Level::Allow
            )
        );
        let mut panel = make_panel(&workspace, cli, shown, shown);
        assert!(
            matches!(panel.save(Scope::Global), Outcome::Save),
            "notice: {:?}",
            panel.notice
        );
        let expected = Permissions {
            web: Level::Allow,
            ..Permissions::default()
        };
        assert_eq!(
            saved_permissions(&global),
            expected,
            "global file must keep its own field and not take project sandbox/write or CLI plan/shell/mcp grants"
        );
    }

    #[test]
    fn r_deep_p0_4_global_save_keeps_deliberate_user_edits() {
        if crate::run_env_fixture_in_child() { return; }
        let iso = Isolated::new("edits");
        let workspace = iso.workspace.clone();
        let global = iso.global();
        write_file(&global, b"{\"web\":\"allow\"}\n");
        write_file(
            &permissions::project_path(&workspace),
            b"{\"sandbox\":\"off\",\"write\":\"allow\"}\n",
        );
        permissions::set_trust(&workspace, true, &Change::default()).unwrap();
        let cli = Change {
            shell: Some(Level::Allow),
            mcp: Some(Level::Allow),
            ..Change::default()
        };
        let shown = permissions::load(&workspace, &cli).unwrap();
        assert_eq!(
            (shown.sandbox, shown.write, shown.shell, shown.mcp, shown.web),
            (
                SandboxPolicy::Off,
                Level::Allow,
                Level::Allow,
                Level::Allow,
                Level::Allow
            )
        );
        let mut values = shown;
        values.read = Level::Deny;
        values.web = Level::Deny;
        values.mcp = Level::Deny;
        // The panel opened on `shown`; read, web and mcp were moved, nothing else.
        let mut panel = make_panel(&workspace, cli, shown, values);
        assert!(
            matches!(panel.save(Scope::Global), Outcome::Save),
            "notice: {:?}",
            panel.notice
        );
        let expected = Permissions {
            read: Level::Deny,
            web: Level::Deny,
            mcp: Level::Deny,
            ..Permissions::default()
        };
        assert_eq!(
            saved_permissions(&global),
            expected,
            "user edits must save while lower-layer grants stay out"
        );
    }

    #[test]
    fn r_deep_p0_4_corrupted_global_file_is_never_overwritten() {
        if crate::run_env_fixture_in_child() { return; }
        let iso = Isolated::new("corrupt");
        let global = iso.global();
        let corrupt = b"{\"sandbox\": \"off\", not-json\n".to_vec();
        write_file(&global, &corrupt);
        let workspace = iso.workspace.clone();
        let values = Permissions {
            write: Level::Allow,
            shell: Level::Allow,
            ..Permissions::default()
        };
        let mut panel = make_panel(&workspace, Change::default(), values, values);
        let outcome = panel.save(Scope::Global);
        assert!(
            matches!(outcome, Outcome::Keep),
            "a corrupted existing global file must stop the save; notice: {:?}",
            panel.notice
        );
        assert!(panel.notice.is_some(), "the panel must show the read error");
        assert!(panel.saved.is_none(), "nothing may be reported saved");
        assert_eq!(
            std::fs::read(&global).unwrap(),
            corrupt,
            "corrupted global bytes must remain untouched"
        );
    }

    #[test]
    fn r_deep_p0_4_global_save_does_not_persist_a_project_grant_that_changed_after_opening() {
        if crate::run_env_fixture_in_child() { return; }
        let iso = Isolated::new("changed");
        let workspace = iso.workspace.clone();
        let global = iso.global();
        let project = permissions::project_path(&workspace);
        write_file(&project, b"{\"write\":\"allow\",\"sandbox\":\"off\"}\n");
        permissions::set_trust(&workspace, true, &Change::default()).unwrap();
        let cli = Change::default();
        let shown = permissions::load(&workspace, &cli).unwrap();
        assert_eq!(
            (shown.write, shown.sandbox),
            (Level::Allow, SandboxPolicy::Off)
        );
        let mut panel = make_panel(&workspace, cli, shown, shown);
        write_file(&project, b"{\"write\":\"deny\",\"sandbox\":\"read-only\"}\n");
        assert!(
            matches!(panel.save(Scope::Global), Outcome::Save),
            "notice: {:?}",
            panel.notice
        );
        assert_eq!(
            saved_permissions(&global),
            Permissions::default(),
            "a project grant present at open but replaced at save must not be written to global"
        );
    }

    #[test]
    fn r_deep_p0_4_normal_project_save_is_unchanged() {
        if crate::run_env_fixture_in_child() { return; }
        let iso = Isolated::new("project");
        let workspace = iso.workspace.clone();
        let global = iso.global();
        let values = Permissions {
            write: Level::Allow,
            shell: Level::Deny,
            ..Permissions::default()
        };
        let mut panel = make_panel(&workspace, Change::default(), values, values);
        assert!(
            matches!(panel.save(Scope::Project), Outcome::Save),
            "notice: {:?}",
            panel.notice
        );
        let project = permissions::project_path(&workspace);
        assert!(project.exists(), "project save writes .lyon/permissions.json");
        assert_eq!(
            saved_permissions(&project),
            values,
            "project file keeps the chosen values"
        );
        let (effective, _) = panel.saved.as_ref().expect("saved result");
        assert_eq!(
            *effective, values,
            "project save applies the chosen permissions"
        );
        assert!(
            permissions::trusted(&workspace).unwrap(),
            "project save trusts the workspace"
        );
        assert!(
            !global.exists(),
            "project save does not create a global permissions file"
        );
    }

    fn press(panel: &mut PermissionPanel, selected: &mut usize, code: KeyCode) -> Outcome {
        panel.key(KeyEvent::new(code, KeyModifiers::NONE), selected)
    }

    /// From the scopes, opens `scope` and steps into its advanced fields.
    fn advanced(panel: &mut PermissionPanel, selected: &mut usize, scope: usize) {
        *selected = scope;
        press(panel, selected, KeyCode::Enter);
        for code in [KeyCode::Up, KeyCode::Up, KeyCode::Enter] {
            assert!(matches!(press(panel, selected, code), Outcome::Keep));
        }
        assert!(
            panel.book.is_none() && panel.edit.is_some(),
            "the advanced fields are open"
        );
        assert_eq!(*selected, 1);
    }

    /// Out of the advanced fields and the rule book, back to the scopes, saving nothing.
    fn back(panel: &mut PermissionPanel, selected: &mut usize) {
        press(panel, selected, KeyCode::Esc);
        press(panel, selected, KeyCode::Esc);
        assert!(
            panel.edit.is_none() && panel.book.is_none(),
            "back at the scopes"
        );
    }

    fn shell_row(panel: &PermissionPanel) -> String {
        panel.entries()[4].1.clone()
    }

    // The working values travel between scopes, so the Global editor shows a draft
    // moved in Project. That is not a Global edit: saving Global as it stands leaves
    // the global file's own, and nothing in the project file decides that. A move made
    // in Global is the Global scope's, across a revisit and over a Project draft of
    // the same field; moving the field again in Project hands it back.
    #[test]
    fn r_deep_p0_4_global_save_takes_only_the_moves_made_in_the_global_scope() {
        if crate::run_env_fixture_in_child() { return; }
        const PROJECT: usize = 0;
        const GLOBAL: usize = 1;
        let iso = Isolated::new("scopes");
        let workspace = iso.workspace.clone();
        let global = iso.global();
        let cli = Change::default();
        let own = Permissions {
            shell: Level::Deny,
            ..Permissions::default()
        };
        // Every part opens where the panel opens: the global deny on show.
        let open = || {
            write_file(&global, b"{\"shell\":\"deny\"}\n");
            let shown = permissions::load(&workspace, &cli).unwrap();
            assert_eq!(shown.shell, Level::Deny);
            let panel = PermissionPanel {
                edit: None,
                ..make_panel(&workspace, cli, shown, shown)
            };
            (panel, PROJECT)
        };
        write_file(
            &permissions::project_path(&workspace),
            b"{\"shell\":\"allow\"}\n",
        );
        permissions::set_trust(&workspace, true, &cli).unwrap();

        // Project → Advanced moves shell to allow; back without saving. Global →
        // Advanced shows the draft and saves it untouched: the deny stays.
        let (mut panel, mut selected) = open();
        advanced(&mut panel, &mut selected, PROJECT);
        assert_eq!(panel.edit, Some(Scope::Project));
        assert_eq!(shell_row(&panel), "[deny]", "the global deny floors the trusted allow");
        selected = 4;
        press(&mut panel, &mut selected, KeyCode::Char(' '));
        assert_eq!(shell_row(&panel), "[allow]");
        back(&mut panel, &mut selected);
        advanced(&mut panel, &mut selected, GLOBAL);
        assert_eq!(panel.edit, Some(Scope::Global));
        assert_eq!(shell_row(&panel), "[allow]", "the Project draft is on show in Global");
        assert!(
            matches!(press(&mut panel, &mut selected, KeyCode::Enter), Outcome::Save),
            "notice: {:?}",
            panel.notice
        );
        assert_eq!(
            saved_permissions(&global),
            own,
            "a Project draft must not lift the global deny"
        );

        // A move made in Global is the Global scope's, and stays so across a revisit.
        let (mut panel, mut selected) = open();
        advanced(&mut panel, &mut selected, GLOBAL);
        selected = 4;
        press(&mut panel, &mut selected, KeyCode::Char(' '));
        press(&mut panel, &mut selected, KeyCode::Char(' '));
        assert_eq!(shell_row(&panel), "[ask]");
        back(&mut panel, &mut selected);
        advanced(&mut panel, &mut selected, GLOBAL);
        assert_eq!(shell_row(&panel), "[ask]", "the Global draft survives the revisit");
        assert!(
            matches!(press(&mut panel, &mut selected, KeyCode::Enter), Outcome::Save),
            "notice: {:?}",
            panel.notice
        );
        assert_eq!(
            saved_permissions(&global),
            Permissions {
                shell: Level::Ask,
                ..Permissions::default()
            },
            "a Global edit is stored after a revisit"
        );

        // Over a Project draft of the same field, a move made in Global is stored too.
        let (mut panel, mut selected) = open();
        advanced(&mut panel, &mut selected, PROJECT);
        selected = 4;
        press(&mut panel, &mut selected, KeyCode::Char(' '));
        back(&mut panel, &mut selected);
        advanced(&mut panel, &mut selected, GLOBAL);
        assert_eq!(shell_row(&panel), "[allow]");
        selected = 4;
        press(&mut panel, &mut selected, KeyCode::Char(' '));
        assert_eq!(shell_row(&panel), "[ask]", "allow moves to ask first");
        press(&mut panel, &mut selected, KeyCode::Char(' '));
        assert_eq!(shell_row(&panel), "[deny]", "then to deny, not back to allow");
        press(&mut panel, &mut selected, KeyCode::Char(' '));
        assert_eq!(shell_row(&panel), "[allow]", "the third press closes the cycle on allow");
        assert!(
            matches!(press(&mut panel, &mut selected, KeyCode::Enter), Outcome::Save),
            "notice: {:?}",
            panel.notice
        );
        assert_eq!(
            saved_permissions(&global),
            Permissions {
                shell: Level::Allow,
                ..Permissions::default()
            },
            "an intentional Global edit is stored"
        );

        // A field moved again in Project is Project's: Global keeps its own.
        let (mut panel, mut selected) = open();
        advanced(&mut panel, &mut selected, GLOBAL);
        selected = 4;
        press(&mut panel, &mut selected, KeyCode::Char(' '));
        back(&mut panel, &mut selected);
        advanced(&mut panel, &mut selected, PROJECT);
        assert_eq!(shell_row(&panel), "[allow]");
        selected = 4;
        press(&mut panel, &mut selected, KeyCode::Char(' '));
        assert_eq!(shell_row(&panel), "[ask]");
        back(&mut panel, &mut selected);
        advanced(&mut panel, &mut selected, GLOBAL);
        assert_eq!(shell_row(&panel), "[ask]");
        assert!(
            matches!(press(&mut panel, &mut selected, KeyCode::Enter), Outcome::Save),
            "notice: {:?}",
            panel.notice
        );
        assert_eq!(
            saved_permissions(&global),
            own,
            "a draft moved in Project is not a Global edit"
        );
    }
