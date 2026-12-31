use super::*;

/// Where a permissions file lives; `Session` applies to the running session alone.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Scope {
    Project,
    Global,
    Session,
}

impl Scope {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Project => "Project",
            Self::Global => "Global",
            Self::Session => "Session",
        }
    }
}

pub(crate) const SCOPES: [Scope; 3] = [Scope::Project, Scope::Global, Scope::Session];

pub(crate) fn mode_label(mode: crate::permissions::Mode) -> &'static str {
    match mode {
        crate::permissions::Mode::Auto => "auto",
        crate::permissions::Mode::Plan => "plan",
    }
}

/// Target rules save independently. Only the advanced editor writes class defaults.
pub(crate) struct PermissionPanel {
    pub(crate) book: Option<rule_book::Book>,
    pub(crate) global_auto: bool,
    pub(crate) choosing_auto: bool,
    pub(crate) workspace: std::path::PathBuf,
    pub(crate) cli: crate::permissions::Change,
    /// The values as the panel opened them, before any edit. A field still at that
    /// value was not chosen here, whatever the files hold by the time of saving.
    pub(crate) opened: crate::permissions::Permissions,
    /// The working values, one draft for every scope: a move made in one is on show
    /// in the others.
    pub(crate) values: crate::permissions::Permissions,
    /// The fields of `values`, in the order [`Self::cycle`] numbers them, that were
    /// last moved while the Global scope was open. Only these are the Global scope's
    /// edits and reach the global file; a field last moved in another scope is that
    /// scope's draft, whatever the Global editor shows for it meanwhile.
    pub(crate) global_edits: [bool; 7],
    /// The scope whose fields are open; `None` while the scopes are listed.
    pub(crate) edit: Option<Scope>,
    pub(crate) notice: Option<String>,
    /// What Enter saved: the permissions in force and their line for the transcript.
    pub(crate) saved: Option<(crate::permissions::Permissions, String)>,
}

impl PermissionPanel {
    pub(crate) fn confirm_full_access(out: &mut Screen<impl Write>) -> Result<bool> {
        Self::confirm_local(out, "Session full-access may disable the sandbox and allow all tools. Type confirm + Enter, Esc to cancel.")
    }

    pub(crate) fn confirm_local(out: &mut Screen<impl Write>, prompt: &str) -> Result<bool> {
        use std::io::IsTerminal;
        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            return Ok(false);
        }
        line(out, prompt)?;
        out.flush()?;
        #[cfg(windows)]
        let mut input = Self::confirmation_input();
        #[cfg(windows)]
        let next = || loop {
            if let Some(event) = input.next(1000)? { return Ok(event); }
        };
        #[cfg(not(windows))]
        let mut input = unix_input::Input::default();
        #[cfg(not(windows))]
        let next = || loop {
            if let Some(event) = input.next(1000)? { return Ok(event); }
        };
        Ok(Self::read_confirmation(next)?)
    }

    /// The guarded input a confirmation reads through. Guarded, keys without their release
    /// are a markerless paste and fold into one `Event::Paste`, which cancels; keys that carry
    /// their release are typed and stay individual, however fast they were typed. Every key
    /// needs its own release, a key that arrives alone included, so a pasted Enter cannot commit.
    #[cfg(any(windows, test))]
    fn confirmation_input() -> windows_input::Input {
        let mut input = windows_input::Input::default();
        input.guard(true);
        input.require_evidence(true);
        input
    }

    fn read_confirmation(mut next: impl FnMut() -> io::Result<Event>) -> io::Result<bool> {
        for expected in "confirm".chars().map(KeyCode::Char).chain([KeyCode::Enter]) {
            loop {
                match next()? {
                    Event::Mouse(_) | Event::Resize(..) | Event::FocusLost | Event::FocusGained => continue,
                    Event::Key(key) if key.kind == KeyEventKind::Release => continue,
                    Event::Key(key) if key.kind == KeyEventKind::Press
                        && key.modifiers.is_empty() && key.code == expected => break,
                    _ => return Ok(false),
                }
            }
        }
        Ok(true)
    }

    pub(crate) fn open(chat: &crate::Chat) -> Self {
        let values = crate::commands::panel_permissions(chat);
        Self {
            global_auto: crate::permissions::global_auto(),
            book: None,
            choosing_auto: false,
            workspace: chat.settings.root.clone(),
            cli: chat.settings.permission_cli,
            opened: values,
            values,
            global_edits: [false; 7],
            edit: None,
            notice: None,
            saved: None,
        }
    }

    pub(crate) fn entries(&self) -> Vec<(String, String)> {
        if self.choosing_auto {
            let (off, on) = match crate::i18n::current() {
                crate::i18n::Lang::ZhCn => (
                    "按规则询问",
                    "无沙箱时自动批准符合条件的命令；deny、ask、计划和网络规则仍生效",
                ),
                crate::i18n::Lang::ZhTw => (
                    "按規則詢問",
                    "無沙箱時自動核准符合條件的命令；deny、ask、計畫和網路規則仍生效",
                ),
                _ => (
                    "Ask according to rules",
                    "Auto-approve eligible commands even when no file sandbox is available",
                ),
            };
            return vec![("OFF".into(), off.into()), ("ON".into(), on.into())];
        }
        if let Some(book) = &self.book {
            return book.rows(self.global_auto);
        }
        match self.edit {
            None => self.scopes(),
            Some(_) => self.fields(),
        }
    }

    /// Step 1: each scope and where its file is, or that it cannot be reached.
    pub(crate) fn scopes(&self) -> Vec<(String, String)> {
        let presence = |path: &Path| {
            let exists = path.exists();
            let path = crate::platform::display_path(path);
            if exists {
                crate::t!("{path} · 已存在", path = path)
            } else {
                crate::t!("{path} · 未创建", path = path)
            }
        };
        let project = crate::permissions::rules::path(Some(&self.workspace)).map_or_else(
            |_| crate::t!("配置目录不可用").to_owned(),
            |path| presence(&path),
        );
        let global = crate::permissions::rules::path(None).map_or_else(
            |_| crate::t!("配置目录不可用").to_owned(),
            |path| presence(&path),
        );
        [
            (
                crate::i18n::text(Scope::Project.name()).to_owned(),
                format!("{} · {}", rule_book::local("项目规则", "Project rules"), project),
            ),
            (crate::i18n::text(Scope::Global.name()).to_owned(), global),
            (
                crate::i18n::text(Scope::Session.name()).to_owned(),
                format!("{} · {}", crate::permissions::MODE_HINT, crate::t!("仅本次会话，不写入文件")),
            ),
            (
                crate::permissions::auto_label(self.global_auto).to_owned(),
                match crate::i18n::current() {
                    crate::i18n::Lang::ZhCn => "所有项目 · 保留可用沙箱及 deny、ask、计划和网络限制",
                    crate::i18n::Lang::ZhTw => "所有專案 · 保留可用沙箱及 deny、ask、計畫和網路限制",
                    _ => "All projects · deny, ask, plan, network rules and available sandboxes apply",
                }.to_owned(),
            ),
        ]
        .into()
    }

    /// Step 2: the fields with the working value in brackets.
    pub(crate) fn fields(&self) -> Vec<(String, String)> {
        let hint = match crate::i18n::current() {
            crate::i18n::Lang::ZhCn => "Enter 选择 ON/OFF · 所有项目 · mode:auto 不等于免询问",
            crate::i18n::Lang::ZhTw => "Enter 選擇 ON/OFF · 所有專案 · mode:auto 不等於免詢問",
            _ => "Enter: ON/OFF for all projects · mode:auto still asks",
        };
        std::iter::once((
            crate::permissions::auto_label(self.global_auto).into(),
            hint.into(),
        ))
        .chain(
            [
                ("mode", mode_label(self.values.mode)),
                ("read", self.values.read.label()),
                ("write", self.values.write.label()),
                ("shell", self.values.shell.label()),
                ("web", self.values.web.label()),
                ("mcp", self.values.mcp.label()),
                ("sandbox", self.values.sandbox.label()),
            ]
            .into_iter()
            .map(|(name, value)| (name.to_owned(), format!("[{value}]"))),
        )
        .collect()
    }

    /// Moves field `index` one step through its cycle; the mode toggles. The move is
    /// recorded against the scope that is open, so the global file takes the fields
    /// moved in Global and no other; see [`Self::global_edits`].
    pub(crate) fn cycle(&mut self, index: usize, forward: bool) {
        let step = |level: crate::permissions::Level| {
            if forward { level.next() } else { level.prev() }
        };
        match index {
            0 => {
                self.values.mode = match self.values.mode {
                    crate::permissions::Mode::Auto => crate::permissions::Mode::Plan,
                    crate::permissions::Mode::Plan => crate::permissions::Mode::Auto,
                }
            }
            1 => self.values.read = step(self.values.read),
            2 => self.values.write = step(self.values.write),
            3 => self.values.shell = step(self.values.shell),
            4 => self.values.web = step(self.values.web),
            5 => self.values.mcp = step(self.values.mcp),
            _ => {
                use crate::sandbox::SandboxPolicy::*;
                self.values.sandbox = match (self.values.sandbox, forward) {
                    (WorkspaceWrite, true) | (Off, false) => ReadOnly,
                    (ReadOnly, true) | (WorkspaceWrite, false) => Off,
                    (Off, true) | (ReadOnly, false) | (DevRestricted, _) => WorkspaceWrite,
                };
            }
        }
        // The arm above folds every later index onto the sandbox, the last field.
        self.global_edits[index.min(6)] = self.edit == Some(Scope::Global);
    }

    pub(crate) fn hint(
        &self,
        entries: &[(String, String)],
        height: u16,
        selected: usize,
        width: usize,
    ) -> String {
        let fit = |full: String, short: String| {
            if full.width() <= width { full } else { short }
        };
        // With no room for the rows the footer names the selected one. A screen too narrow for
        // that shortens the name and keeps the Esc key instead of dropping the whole hint.
        let named = |template: &str| {
            let row = &entries[selected].0;
            let full = crate::i18n::render(template, &[], &[("row", row as &dyn std::fmt::Display)]);
            let keys = full.rsplit_once(" · ").map_or(full.as_str(), |(_, keys)| keys);
            let room = width.saturating_sub(keys.width() + "[] · ".width());
            let short = if room == 0 {
                keys.to_owned()
            } else {
                format!("[{}] · {keys}", lists::clip_ellipsis(row, room))
            };
            (full, short)
        };
        if !self.choosing_auto && let (Some(book), Some(scope)) = (&self.book, self.edit) {
            return book.hint(scope, width);
        }
        if self.choosing_auto && height == 0 {
            return format!("[{}] · ↑↓ ON/OFF · Enter · Esc", entries[selected].0);
        }
        if self.choosing_auto || (self.edit.is_some() && selected == 0 && self.notice.is_none()) {
            let label = crate::permissions::auto_label(self.global_auto);
            return format!("{label} · ↑↓ ON/OFF · Enter · Esc");
        }
        let (full, short) = match self.edit {
            None if height == 0 => named("[{row}] · Esc 关闭"),
            Some(_) if height == 0 => named("[{row}] · Esc 返回"),
            None => (
                crate::t!(
                    "Permission Config Editor · 选择配置作用域 · ↑/↓ 选择 · Enter 编辑 · Esc 关闭"
                )
                .to_owned(),
                crate::t!("Permission Config Editor · ↑/↓ 选择 · Enter 编辑 · Esc 关闭").to_owned(),
            ),
            Some(scope) => {
                let name = crate::i18n::text(scope.name());
                (
                    crate::t!(
                        "Permission Config Editor · {scope} · ↑/↓ 选择 · Space/←/→ 切换 · Enter 保存并应用 · Esc 返回",
                        scope = name
                    ),
                    crate::t!(
                        "{scope} · ↑/↓ 选择 · Space/←/→ 切换 · Enter 保存 · Esc 返回",
                        scope = name
                    ),
                )
            }
        };
        match &self.notice {
            Some(notice) => fit(format!("{notice} · {full}"), format!("{notice} · {short}")),
            None => fit(full, short),
        }
    }

    pub(crate) fn open_rules(&mut self, scope: Scope, selected: &mut usize) {
        if scope != Scope::Session {
            let root = (scope == Scope::Project).then_some(self.workspace.as_path());
            self.book = Some(rule_book::Book::open(root));
        }
        self.edit = Some(scope);
        *selected = 1;
    }

    pub(crate) fn key(&mut self, key: KeyEvent, selected: &mut usize) -> Outcome {
        if key.kind == KeyEventKind::Release
            || (key.kind == KeyEventKind::Repeat && key.code == KeyCode::Enter)
        {
            return Outcome::Keep;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return Outcome::Cancel;
        }
        if !self.choosing_auto && let Some(book) = &mut self.book {
            let root = (self.edit == Some(Scope::Project)).then_some(self.workspace.as_path());
            match book.key(key, selected, root) {
                rule_book::Next::Stay => return Outcome::Keep,
                rule_book::Next::Auto => {
                    self.global_auto = crate::permissions::global_auto();
                    self.choosing_auto = true;
                    *selected = usize::from(self.global_auto);
                }
                rule_book::Next::Advanced => {
                    self.book = None;
                    *selected = 1;
                    if self.edit == Some(Scope::Project) {
                        self.notice = Some(rule_book::local("保存高级设置即信任此工作区", "Saving advanced settings trusts this project").into());
                    }
                }
                rule_book::Next::Back => {
                    self.book = None;
                    *selected = usize::from(self.edit.take() == Some(Scope::Global));
                }
            }
            return Outcome::Keep;
        }
        let count = self.entries().len();
        *selected = (*selected).min(count - 1);
        self.notice = None;
        match key.code {
            KeyCode::Esc if self.choosing_auto => {
                self.choosing_auto = false;
                *selected = 0;
            }
            KeyCode::Esc => {
                if let Some(scope) = self.edit.take() {
                    if scope == Scope::Session { *selected = 2; }
                    else { self.open_rules(scope, selected); }
                } else {
                    return Outcome::Cancel;
                }
            }
            KeyCode::Enter if self.choosing_auto => {
                if (*selected == 1) != self.global_auto {
                    return Outcome::Save;
                }
                self.choosing_auto = false;
                *selected = 0;
            }
            KeyCode::Enter | KeyCode::Char(' ') | KeyCode::Left | KeyCode::Right
                if self.edit.is_some() && *selected == 0 && !self.choosing_auto =>
            {
                self.global_auto = crate::permissions::global_auto();
                self.choosing_auto = true;
                *selected = usize::from(self.global_auto);
            }
            KeyCode::Enter => {
                if let Some(scope) = self.edit {
                    return self.save(scope);
                }
                if *selected == SCOPES.len() {
                    return Outcome::Save;
                }
                self.open_rules(SCOPES[*selected], selected);
            }
            KeyCode::Char(' ') | KeyCode::Left | KeyCode::Right
                if self.edit.is_some()
                    && !self.choosing_auto
                    && !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                self.cycle(*selected - 1, key.code != KeyCode::Left);
            }
            KeyCode::Up | KeyCode::Down => {
                *selected = (*selected
                    + if key.code == KeyCode::Up {
                        count - 1
                    } else {
                        1
                    })
                    % count;
            }
            _ => (),
        }
        Outcome::Keep
    }

    /// Enter in step 2: `Project` and `Global` write their file and fold the permissions
    /// in force over it again, `Session` keeps the values in memory. A file that cannot
    /// be written or read keeps the panel open with the reason.
    pub(crate) fn save(&mut self, scope: Scope) -> Outcome {
        let saved = match scope {
            Scope::Session => self.values.for_panel().map(|values| {
                (
                    values.apply(&self.cli),
                    crate::t!("已应用会话权限（不写入文件）").to_owned(),
                )
            }),
            Scope::Project | Scope::Global => {
                self.path(scope).and_then(|path| self.store(scope, &path))
            }
        };
        match saved {
            Ok(saved) => {
                self.saved = Some(saved);
                Outcome::Save
            }
            Err(error) => {
                self.notice = Some(crate::t!("保存失败：{error}", error = error));
                Outcome::Keep
            }
        }
    }

    pub(crate) fn path(&self, scope: Scope) -> crate::Result<std::path::PathBuf> {
        if scope == Scope::Project {
            Ok(crate::permissions::project_path(&self.workspace))
        } else {
            crate::permissions::global_path()
        }
    }

    /// Writes the values to `path`, then reads the permissions in force again: the
    /// files and the command line, so a `--allow-*` argument still wins. The global
    /// file takes only what the user moved in the Global scope; see
    /// [`Self::global_draft`] and [`global_values`]. Its own content is read first,
    /// so a file that exists but cannot be used stops the save before anything is
    /// written.
    pub(crate) fn store(
        &self,
        scope: Scope,
        path: &Path,
    ) -> crate::Result<(crate::permissions::Permissions, String)> {
        let values = if scope == Scope::Project {
            self.values.for_panel()?
        } else if scope == Scope::Global {
            let own = crate::permissions::Permissions::default()
                .apply(&crate::permissions::read(path)?);
            global_values(self.global_draft(), self.opened, own)
        } else {
            self.values
        };
        crate::permissions::write(path, &values)?;
        let permissions = if scope == Scope::Project {
            crate::permissions::set_trust(&self.workspace, true, &self.cli)?
        } else {
            crate::permissions::load(&self.workspace, &self.cli)?
        };
        let name = crate::i18n::text(scope.name());
        let mut notice = crate::t!("已保存权限配置（{scope}）并应用", scope = name);
        let effective = crate::execution_policy(permissions, crate::Execution::Auto);
        if effective != values {
            notice.push_str(&format!(" · read={} write={} shell={} web={} mcp={} sandbox={}",
                effective.read.label(), effective.write.label(), effective.shell.label(),
                effective.web.label(), effective.mcp.label(), effective.effective_sandbox().label()));
        }
        if !self.cli.is_empty() {
            notice.push_str(crate::t!("；命令行 --allow-* 参数优先于文件"));
        }
        Ok((permissions, notice))
    }

    /// The working values as the Global scope holds them. A field last moved in
    /// another scope is not the Global scope's edit, whatever the Global editor shows
    /// for it: it stands as `opened`, which [`global_values`] keeps out of the file.
    fn global_draft(&self) -> crate::permissions::Permissions {
        fn held<T: Copy>(moved: bool, value: T, opened: T) -> T {
            if moved { value } else { opened }
        }
        let (values, opened, edits) = (self.values, self.opened, self.global_edits);
        crate::permissions::Permissions {
            autosafe: values.autosafe,
            mode: held(edits[0], values.mode, opened.mode),
            read: held(edits[1], values.read, opened.read),
            write: held(edits[2], values.write, opened.write),
            shell: held(edits[3], values.shell, opened.shell),
            web: held(edits[4], values.web, opened.web),
            mcp: held(edits[5], values.mcp, opened.mcp),
            sandbox: held(edits[6], values.sandbox, opened.sandbox),
        }
    }
}

/// The values for the global file. The editor shows the permissions in force, so a
/// field may carry what a project file or a `--allow-*` argument grants; that is not
/// the user's choice for every project. Only a field moved away from `opened`, the
/// values the panel showed before any edit, is written; a field still at its opened
/// value keeps `own`, the global file's own. `values` is the Global scope's draft
/// ([`PermissionPanel::global_draft`]): a field moved in another scope arrives here
/// at `opened` and keeps `own`. The project file is not consulted here: what it holds
/// at save time says nothing about where an edit was made, and it may have changed
/// since the panel opened.
fn global_values(
    values: crate::permissions::Permissions,
    opened: crate::permissions::Permissions,
    own: crate::permissions::Permissions,
) -> crate::permissions::Permissions {
    fn kept<T: Copy + PartialEq>(shown: T, opened: T, own: T) -> T {
        if shown == opened { own } else { shown }
    }
    crate::permissions::Permissions {
        autosafe: kept(values.autosafe, opened.autosafe, own.autosafe),
        mode: kept(values.mode, opened.mode, own.mode),
        sandbox: kept(values.sandbox, opened.sandbox, own.sandbox),
        read: kept(values.read, opened.read, own.read),
        write: kept(values.write, opened.write, own.write),
        shell: kept(values.shell, opened.shell, own.shell),
        web: kept(values.web, opened.web, own.web),
        mcp: kept(values.mcp, opened.mcp, own.mcp),
    }
}

#[cfg(test)]
mod confirmation_tests;

#[cfg(test)]
mod hint_tests {
    use super::*;

    fn panel(edit: Option<Scope>) -> PermissionPanel {
        PermissionPanel {
            book: None,
            global_auto: false,
            choosing_auto: false,
            workspace: std::path::PathBuf::new(),
            cli: Default::default(),
            opened: Default::default(),
            values: Default::default(),
            global_edits: [false; 7],
            edit,
            notice: None,
            saved: None,
        }
    }

    // With no room for the rows the footer names the selected one. On a narrow screen the
    // name now shortens and the Esc key stays, where the whole hint used to be cut to nothing.
    #[test]
    fn fs_p1_013_narrow_short_screen_keeps_the_esc_key_in_the_hint() {
        let entries = [("Project".to_owned(), String::new())];
        let _guard = crate::i18n::scoped(crate::i18n::Lang::ZhCn);
        let scopes = panel(None);
        assert_eq!(scopes.hint(&entries, 0, 0, 20), "[Project] · Esc 关闭");
        assert_eq!(scopes.hint(&entries, 0, 0, 19), "[Proje…] · Esc 关闭");
        assert_eq!(scopes.hint(&entries, 0, 0, 14), "[…] · Esc 关闭");
        for width in 1..=13 {
            assert_eq!(scopes.hint(&entries, 0, 0, width), "Esc 关闭", "width {width}");
        }
        let mut fields = panel(Some(Scope::Project));
        fields.notice = Some("保存失败：拒绝访问".into());
        let hint = fields.hint(&entries, 0, 0, 13);
        assert!(hint.starts_with("保存失败：拒绝访问 · ") && hint.ends_with("Esc 返回"), "{hint}");
        let _guard = crate::i18n::scoped(crate::i18n::Lang::En);
        assert_eq!(scopes.hint(&entries, 0, 0, 21), "[Project] · Esc close");
        assert_eq!(scopes.hint(&entries, 0, 0, 19), "[Proj…] · Esc close");
        assert_eq!(scopes.hint(&entries, 0, 0, 14), "Esc close");
    }
}

#[cfg(test)]
mod global_values_tests {
    use super::*;
    use crate::permissions::{Level, Permissions};
    use crate::sandbox::SandboxPolicy;

    // The advanced editor shows the permissions in force. A grant the project file or the
    // command line carries into it is not the user's choice for every project: a field the
    // user left at the opened value keeps the global file's own, whatever the project file
    // holds by then; only a field moved away from the opened value is written.
    #[test]
    fn r_deep_p0_4_global_save_keeps_project_and_cli_grants_out_of_the_global_file() {
        let own = Permissions { web: Level::Allow, ..Permissions::default() };
        let shown = Permissions {
            sandbox: SandboxPolicy::Off,
            write: Level::Allow,
            shell: Level::Allow,
            web: Level::Allow,
            mcp: Level::Allow,
            ..Permissions::default()
        };
        assert_eq!(
            global_values(shown, shown, own),
            own,
            "sandbox off and the allow levels shown in force were not moved, so none is the user's"
        );
        // A field the user moved is the user's.
        let chosen = Permissions { read: Level::Deny, mcp: Level::Deny, ..shown };
        let saved = global_values(chosen, shown, own);
        assert_eq!((saved.read, saved.mcp), (Level::Deny, Level::Deny));
        assert_eq!(
            (saved.sandbox, saved.shell, saved.write),
            (SandboxPolicy::WorkspaceWrite, Level::Ask, Level::Ask)
        );
        // Every field moved from the opened values is written as it stands.
        assert_eq!(global_values(shown, Permissions::default(), own), shown);
    }
}

#[cfg(test)]
mod r_deep_p0_4_save_tests;
