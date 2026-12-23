use super::*;

/// Where a permissions file lives; `Session` applies to the running session alone.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Scope {
    Project,
    Global,
    Session,
}

impl Scope {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Project => "Project",
            Self::Global => "Global",
            Self::Session => "Session",
        }
    }
}

pub(super) const SCOPES: [Scope; 3] = [Scope::Project, Scope::Global, Scope::Session];

pub(super) fn mode_label(mode: crate::permissions::Mode) -> &'static str {
    match mode {
        crate::permissions::Mode::Auto => "auto",
        crate::permissions::Mode::Plan => "plan",
    }
}

/// Target rules save independently. Only the advanced editor writes class defaults.
pub(super) struct PermissionPanel {
    pub(super) book: Option<rule_book::Book>,
    pub(super) global_auto: bool,
    pub(super) choosing_auto: bool,
    pub(super) workspace: std::path::PathBuf,
    pub(super) cli: crate::permissions::Change,
    pub(super) values: crate::permissions::Permissions,
    /// The scope whose fields are open; `None` while the scopes are listed.
    pub(super) edit: Option<Scope>,
    pub(super) notice: Option<String>,
    /// What Enter saved: the permissions in force and their line for the transcript.
    pub(super) saved: Option<(crate::permissions::Permissions, String)>,
}

impl PermissionPanel {
    pub(super) fn confirm_full_access(out: &mut Screen<impl Write>) -> Result<bool> {
        Self::confirm_local(out, "Session full-access may disable the sandbox and allow all tools. Type confirm + Enter, Esc to cancel.")
    }

    pub(super) fn confirm_local(out: &mut Screen<impl Write>, prompt: &str) -> Result<bool> {
        use std::io::IsTerminal;
        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            return Ok(false);
        }
        line(out, prompt)?;
        out.flush()?;
        #[cfg(windows)]
        let mut input = windows_input::Input::default();
        #[cfg(windows)]
        input.guard(true);
        for expected in "confirm".chars().map(KeyCode::Char).chain([KeyCode::Enter]) {
            loop {
                #[cfg(windows)]
                let Some(event) = input.next(1000)? else { continue };
                #[cfg(not(windows))]
                let event = event::read()?;
                match event {
                    Event::Key(key) if key.kind == KeyEventKind::Release => continue,
                    Event::Key(key) if key.kind == KeyEventKind::Press
                        && key.modifiers.is_empty() && key.code == expected => break,
                    _ => return Ok(false),
                }
            }
        }
        Ok(true)
    }

    pub(super) fn open(chat: &crate::Chat) -> Self {
        Self {
            global_auto: crate::permissions::global_auto(),
            book: None,
            choosing_auto: false,
            workspace: chat.settings.root.clone(),
            cli: chat.settings.permission_cli,
            values: crate::commands::panel_permissions(chat),
            edit: None,
            notice: None,
            saved: None,
        }
    }

    pub(super) fn entries(&self) -> Vec<(String, String)> {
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
    pub(super) fn scopes(&self) -> Vec<(String, String)> {
        let presence = |path: &Path| {
            let exists = path.exists();
            let path = crate::platform::display_path(path);
            if exists {
                crate::t!("{path} · 已存在", path = path)
            } else {
                crate::t!("{path} · 未创建", path = path)
            }
        };
        let project = crate::permissions::rules::path(Some(&self.workspace)).unwrap();
        let global = crate::permissions::rules::path(None).map_or_else(
            |_| crate::t!("配置目录不可用").to_owned(),
            |path| presence(&path),
        );
        [
            (
                crate::i18n::text(Scope::Project.name()).to_owned(),
                format!("{} · {}", rule_book::local("项目规则", "Project rules"), presence(&project)),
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
    pub(super) fn fields(&self) -> Vec<(String, String)> {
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

    /// Moves field `index` one step through its cycle; the mode toggles.
    pub(super) fn cycle(&mut self, index: usize, forward: bool) {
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
                    (Off, true) | (ReadOnly, false) => WorkspaceWrite,
                };
            }
        }
    }

    pub(super) fn hint(
        &self,
        entries: &[(String, String)],
        height: u16,
        selected: usize,
        width: usize,
    ) -> String {
        let fit = |full: String, short: String| {
            if full.width() <= width { full } else { short }
        };
        if !self.choosing_auto && let (Some(book), Some(scope)) = (&self.book, self.edit) {
            return book.hint(scope, width);
        }
        if self.choosing_auto || (self.edit.is_some() && selected == 0 && self.notice.is_none()) {
            let label = crate::permissions::auto_label(self.global_auto);
            return format!("{label} · ↑↓ ON/OFF · Enter · Esc");
        }
        let (full, short) = match self.edit {
            None if height == 0 => (
                crate::t!("[{row}] · Esc 关闭", row = entries[selected].0),
                String::new(),
            ),
            Some(_) if height == 0 => (
                crate::t!("[{row}] · Esc 返回", row = entries[selected].0),
                String::new(),
            ),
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

    pub(super) fn open_rules(&mut self, scope: Scope, selected: &mut usize) {
        if scope != Scope::Session {
            let root = (scope == Scope::Project).then_some(self.workspace.as_path());
            self.book = Some(rule_book::Book::open(root));
        }
        self.edit = Some(scope);
        *selected = 1;
    }

    pub(super) fn key(&mut self, key: KeyEvent, selected: &mut usize) -> Outcome {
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
    pub(super) fn save(&mut self, scope: Scope) -> Outcome {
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

    pub(super) fn path(&self, scope: Scope) -> crate::Result<std::path::PathBuf> {
        if scope == Scope::Project {
            Ok(crate::permissions::project_path(&self.workspace))
        } else {
            crate::permissions::global_path()
        }
    }

    /// Writes the values to `path`, then reads the permissions in force again: the
    /// files and the command line, so a `--allow-*` argument still wins.
    pub(super) fn store(
        &self,
        scope: Scope,
        path: &Path,
    ) -> crate::Result<(crate::permissions::Permissions, String)> {
        let values = if scope == Scope::Project {
            self.values.for_panel()?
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
}
