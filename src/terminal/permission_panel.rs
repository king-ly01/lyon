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
    /// The values as the panel opened them, before any edit. A field still at that
    /// value was not chosen here, whatever the files hold by the time of saving.
    pub(super) opened: crate::permissions::Permissions,
    /// The working values, one draft for every scope: a move made in one is on show
    /// in the others.
    pub(super) values: crate::permissions::Permissions,
    /// The fields of `values`, in the order [`Self::cycle`] numbers them, that were
    /// last moved while the Global scope was open. Only these are the Global scope's
    /// edits and reach the global file; a field last moved in another scope is that
    /// scope's draft, whatever the Global editor shows for it meanwhile.
    pub(super) global_edits: [bool; 7],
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

    pub(super) fn open(chat: &crate::Chat) -> Self {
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

    /// Moves field `index` one step through its cycle; the mode toggles. The move is
    /// recorded against the scope that is open, so the global file takes the fields
    /// moved in Global and no other; see [`Self::global_edits`].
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
        // The arm above folds every later index onto the sandbox, the last field.
        self.global_edits[index.min(6)] = self.edit == Some(Scope::Global);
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
    /// files and the command line, so a `--allow-*` argument still wins. The global
    /// file takes only what the user moved in the Global scope; see
    /// [`Self::global_draft`] and [`global_values`]. Its own content is read first,
    /// so a file that exists but cannot be used stops the save before anything is
    /// written.
    pub(super) fn store(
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
mod confirmation_tests {
    use super::*;
    use std::cell::Cell;

    fn key(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn release(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new_with_kind(code, KeyModifiers::NONE, KeyEventKind::Release))
    }

    fn mouse() -> Event {
        Event::Mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Moved,
            column: 1,
            row: 2,
            modifiers: KeyModifiers::NONE,
        })
    }

    fn confirm_with(middle: Vec<Event>) -> bool {
        let mut events = [key(KeyCode::Char('c'))].into_iter().chain(middle)
            .chain("nfirm".chars().map(|c| key(KeyCode::Char(c))))
            .chain([key(KeyCode::Enter)]);
        PermissionPanel::read_confirmation(|| Ok(events.next().unwrap())).unwrap()
    }

    #[test]
    fn terminal_recovery_confirmation() {
        for invalid in [Event::Paste("o".into()), key(KeyCode::Esc), key(KeyCode::Char('x')),
            Event::Key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL)),
            Event::Key(KeyEvent::new_with_kind(KeyCode::Char('o'), KeyModifiers::NONE, KeyEventKind::Repeat))] {
            assert!(!confirm_with(vec![invalid.clone(), key(KeyCode::Char('o'))]));
            assert!(!confirm_with(vec![invalid]));
        }
        assert!(confirm_with(vec![Event::Resize(80, 24), Event::FocusLost, Event::FocusGained,
            Event::Mouse(crossterm::event::MouseEvent { kind: MouseEventKind::Moved, column: 1, row: 2, modifiers: KeyModifiers::NONE }),
            key(KeyCode::Char('o'))]));
    }

    // `confirmation_input` hands the reader the guarded adapter's events: a typed key arrives
    // as a press and its release; a markerless paste arrives folded. The two together decide.
    #[test]
    fn win_p0_3_windows_input_and_reader_confirm_typing_and_cancel_pastes() {
        // Typed at normal speed and in fast rolls inside the old 50 ms fold window.
        for (step, hold) in [(45, 80), (30, 60), (70, 100)] {
            assert!(
                confirmation_from_windows_input(typed_events("confirm\r", step, hold)),
                "typed step {step} hold {hold}"
            );
        }
        // Typed one key at a time, each with its release.
        let mut slow = Vec::new();
        let mut at = 0;
        for c in "confirm\r".chars() {
            let code = if c == '\r' { KeyCode::Enter } else { KeyCode::Char(c) };
            slow.push((at, key(code)));
            slow.push((at + 40, release(code)));
            at += 150;
        }
        assert!(confirmation_from_windows_input(slow), "slow typed");
        // A markerless paste is key presses without releases: one burst, a 20 or 40 ms
        // trickle, or two chunks separated by more than the old fold window. Each folds and
        // cancels, with or without the final Enter.
        for step in [0, 20, 40] {
            assert!(
                !confirmation_from_windows_input(press_events("confirm\r", step)),
                "paste step {step}"
            );
        }
        let chunks: Vec<(u64, Event)> = press_events("con", 5).into_iter()
            .chain(press_events("firm\r", 5).into_iter().map(|(at, event)| (at + 120, event)))
            .collect();
        assert!(!confirmation_from_windows_input(chunks), "paste chunks");
        assert!(!confirmation_from_windows_input(press_events("confirm", 0)), "paste word only");
    }

    // Every key of the confirmation needs its own release: one release does not promote the
    // unpaired keys of a paste, a mixed run is rejected, and the Enter needs one on its own.
    #[test]
    fn win_p0_3_every_confirmation_key_needs_its_own_release() {
        for step in [0, 20, 40] {
            let mut events = press_events("confirm\r", step);
            events.push((step / 2, release(KeyCode::Char('c'))));
            events.sort_by_key(|(at, _)| *at);
            assert!(!confirmation_from_windows_input(events), "one release step {step}");
        }
        // Typed letters with their releases, then a pasted Enter with none.
        let mut events = typed_events("confirm", 45, 80);
        events.push((320, key(KeyCode::Enter)));
        assert!(!confirmation_from_windows_input(events), "pasted Enter after typed word");
        // One typed letter without its release among the answered ones.
        let mut events = typed_events("confirm\r", 45, 80);
        events.retain(|(_, event)| {
            !matches!(event, Event::Key(key) if key.code == KeyCode::Char('f') && key.kind == KeyEventKind::Release)
        });
        assert!(!confirmation_from_windows_input(events), "missing letter release");
        // The confirmation's Enter on its own needs its release too.
        let mut events = typed_events("confirm", 70, 80);
        events.push((800, key(KeyCode::Enter)));
        assert!(!confirmation_from_windows_input(events.clone()), "lone unreleased Enter");
        events.push((840, release(KeyCode::Enter)));
        events.sort_by_key(|(at, _)| *at);
        assert!(confirmation_from_windows_input(events), "released Enter");
    }

    // A resize, a focus change or a mouse move between a press and its release does not
    // decide the confirmation early: the adapter keeps waiting for the release.
    #[test]
    fn win_p0_3_ignored_events_keep_the_confirmation_waiting() {
        let slow = typed_events("confirm", 70, 80);
        // Genuine Enter down, ignored events, then the Enter release.
        let mut events = slow.clone();
        events.extend([
            (800, key(KeyCode::Enter)),
            (850, Event::Resize(80, 24)),
            (900, Event::FocusLost),
            (950, mouse()),
            (1000, release(KeyCode::Enter)),
        ]);
        events.sort_by_key(|(at, _)| *at);
        assert!(confirmation_from_windows_input(events), "ignored events before the Enter release");
        for (at, event) in [
            (850, Event::Resize(80, 24)),
            (900, Event::FocusLost),
            (950, mouse()),
        ] {
            let mut events = slow.clone();
            events.extend([(800, key(KeyCode::Enter)), (at, event), (1000, release(KeyCode::Enter))]);
            events.sort_by_key(|(at, _)| *at);
            assert!(confirmation_from_windows_input(events), "ignored event at {at}");
        }
        // The same without the release: the ignored events pass and the Enter still cancels.
        let mut events = slow;
        events.extend([
            (800, key(KeyCode::Enter)),
            (850, Event::Resize(80, 24)),
            (900, mouse()),
        ]);
        events.sort_by_key(|(at, _)| *at);
        assert!(!confirmation_from_windows_input(events), "unpaired Enter with ignored events");
        // An ignored event inside a fast typed word, before any release has answered a key.
        let mut events = typed_events("confirm\r", 45, 80);
        events.push((60, mouse()));
        events.sort_by_key(|(at, _)| *at);
        assert!(confirmation_from_windows_input(events), "ignored event inside the word");
    }

    // The sensitive confirmation waits a bounded time for a held Enter's release. A quarter
    // of a second in quiet, or auto-repeat while it stays down, still confirms; a press with
    // no release never does.
    #[test]
    fn win_p0_3_sensitive_wait_covers_a_held_enter() {
        let slow = typed_events("confirm", 70, 80);
        let mut events = slow.clone();
        events.extend([(800, key(KeyCode::Enter)), (1050, release(KeyCode::Enter))]);
        events.sort_by_key(|(at, _)| *at);
        assert!(confirmation_from_windows_input(events), "Enter held 250 ms in quiet");
        // Held Enter with auto-repeat, released later.
        let mut events = slow.clone();
        events.push((800, key(KeyCode::Enter)));
        for at in (1100..=1400).step_by(32) {
            events.push((at, key(KeyCode::Enter)));
        }
        events.push((1410, release(KeyCode::Enter)));
        events.sort_by_key(|(at, _)| *at);
        assert!(confirmation_from_windows_input(events), "held Enter with repeats");
        // Repeats that end without a release never confirm.
        let mut events = slow.clone();
        events.push((800, key(KeyCode::Enter)));
        for at in (1100..=1300).step_by(32) {
            events.push((at, key(KeyCode::Enter)));
        }
        events.sort_by_key(|(at, _)| *at);
        assert!(!confirmation_from_windows_input(events), "held Enter with no release");
        // A single Enter down, no release: not accepted on the down.
        let mut events = slow;
        events.push((800, key(KeyCode::Enter)));
        assert!(!confirmation_from_windows_input(events), "Enter down only");
        // A fast typed word with the Enter held 250 ms before its release.
        let mut events = typed_events("confirm", 45, 80);
        events.extend([(320, key(KeyCode::Enter)), (570, release(KeyCode::Enter))]);
        events.sort_by_key(|(at, _)| *at);
        assert!(confirmation_from_windows_input(events), "fast word with held Enter");
    }

    // Two immediate downs of the Enter are two presses, so one release cannot confirm.
    // Delayed auto-repeat of a held Enter is the same press and still confirms.
    #[test]
    fn win_p0_3_two_immediate_enter_downs_cancel() {
        let slow = typed_events("confirm", 70, 80);
        for gap in [0, 3, 20] {
            let mut events = slow.clone();
            events.extend([
                (800, key(KeyCode::Enter)),
                (800 + gap, key(KeyCode::Enter)),
                (860 + gap, release(KeyCode::Enter)),
            ]);
            events.sort_by_key(|(at, _)| *at);
            assert!(!confirmation_from_windows_input(events), "two downs {gap} ms apart");
        }
        // Delayed auto-repeat of a held Enter still confirms on its release.
        let mut events = slow;
        events.push((800, key(KeyCode::Enter)));
        for at in (1100..=1300).step_by(33) {
            events.push((at, key(KeyCode::Enter)));
        }
        events.push((1330, release(KeyCode::Enter)));
        events.sort_by_key(|(at, _)| *at);
        assert!(confirmation_from_windows_input(events), "delayed repeats");
    }

    // A held 'm' that auto-repeats 300 ms after its down, with Enter pressed 5 ms after the
    // repeat and both released: a legitimate confirmation.
    #[test]
    fn win_p0_3_held_repeat_and_enter_close_together_confirm() {
        let mut events = typed_events("confirm", 45, 80);
        events.retain(|(_, event)| {
            !matches!(event, Event::Key(key) if key.code == KeyCode::Char('m') && key.kind == KeyEventKind::Release)
        });
        events.extend([
            (570, key(KeyCode::Char('m'))),
            (575, key(KeyCode::Enter)),
            (640, release(KeyCode::Char('m'))),
            (650, release(KeyCode::Enter)),
        ]);
        events.sort_by_key(|(at, _)| *at);
        assert!(confirmation_from_windows_input(events), "held m repeat then Enter 5 ms later");
    }

    // The other guarded callers read the same adapter without the confirmation's per-key
    // evidence: typed answers stay keys and folded pastes are dropped or inserted as text.
    #[test]
    fn win_p0_3_other_guarded_callers_keep_typed_answers_and_drop_pastes() {
        let (mut approval, _decision) = approval_state();
        let actions = guarded_actions(&mut approval, typed_events("1", 45, 80));
        assert!(matches!(actions.as_slice(), [Action::Approve(crate::engine::Decision::Once)]));
        let (mut approval, _decision) = approval_state();
        let pasted = guarded_actions(&mut approval, press_events("1\r", 20));
        assert!(pasted.is_empty() && approval.approval.is_some(), "a pasted answer is dropped");

        let (mut choice, _answer) = choice_question();
        let actions = guarded_actions(&mut choice, typed_events("2", 45, 80));
        assert!(matches!(actions.as_slice(), [Action::Answer(Some(text))] if text == "b"));
        let (mut choice, _answer) = choice_question();
        assert!(guarded_actions(&mut choice, press_events("2\r", 20)).is_empty());
        assert!(choice.question.is_some(), "a pasted option is dropped");

        let (mut custom, _answer) = choice_question();
        custom.question_input = Some(String::new());
        assert!(guarded_actions(&mut custom, typed_events("ab", 45, 80)).is_empty());
        assert_eq!(custom.question_input.as_deref(), Some("ab"), "typed answer");
        assert!(guarded_actions(&mut custom, press_events("xy", 0)).is_empty());
        assert_eq!(custom.question_input.as_deref(), Some("abxy"), "pasted answer");

        let mut update = update_prompt();
        let actions = guarded_actions(&mut update, typed_events("1", 45, 80));
        assert!(matches!(actions.as_slice(), [Action::InstallUpdate]));
        let mut update = update_prompt();
        assert!(guarded_actions(&mut update, press_events("1\r", 20)).is_empty());
        assert!(update.update.prompting(), "a pasted choice is dropped");
    }

    fn approval_state() -> (State, tokio::sync::oneshot::Receiver<(crate::engine::Decision, &'static str)>) {
        let (reply, decision) = tokio::sync::oneshot::channel();
        let state = State {
            approval: Some(crate::engine::Approval {
                rule: None,
                once_only: false,
                sandbox_choice: SandboxChoice::None,
                name: "write_file".into(),
                summary: "Write src/sample.rs".into(),
                reply: crate::engine::ApprovalReply::new(reply),
            }),
            ..State::default()
        };
        (state, decision)
    }

    fn choice_question() -> (State, tokio::sync::oneshot::Receiver<Option<String>>) {
        let (reply, answer) = tokio::sync::oneshot::channel();
        let state = State {
            question: Some(crate::engine::Question {
                question: "which one?".into(),
                options: vec!["a".into(), "b".into()],
                multi: false,
                reply,
            }),
            question_checked: vec![false; 2],
            ..State::default()
        };
        (state, answer)
    }

    fn update_prompt() -> State {
        State {
            update: StartupUpdate::Prompt {
                notice: crate::update::UpdateNotice {
                    latest_version: "1.2.3".into(),
                    recommended: false,
                    notes: String::new(),
                },
                selected: 2,
                page: 0,
            },
            ..State::default()
        }
    }

    // Routes adapter output the way the live loops do: keys to `State::key`, folded runs to
    // `State::insert`. Keeps the actions that do something.
    fn guarded_actions(state: &mut State, events: Vec<(u64, Event)>) -> Vec<Action> {
        let mut actions = Vec::new();
        for event in drive_windows_input(main_loop_input(), events) {
            match event {
                Event::Key(key) => {
                    let action = state.key(key);
                    if !matches!(action, Action::None) {
                        actions.push(action);
                    }
                }
                Event::Paste(text) => state.insert(&text),
                _ => (),
            }
        }
        actions
    }

    fn typed_events(text: &str, step: u64, hold: u64) -> Vec<(u64, Event)> {
        let mut events = Vec::new();
        let mut at = 0;
        for c in text.chars() {
            let code = if c == '\r' { KeyCode::Enter } else { KeyCode::Char(c) };
            events.push((at, key(code)));
            events.push((at + hold, release(code)));
            at += step;
        }
        events.sort_by_key(|(at, _)| *at);
        events
    }

    fn press_events(text: &str, step: u64) -> Vec<(u64, Event)> {
        text.chars().enumerate().map(|(n, c)| {
            let code = if c == '\r' { KeyCode::Enter } else { KeyCode::Char(c) };
            (n as u64 * step, key(code))
        }).collect()
    }

    // Guarded like the live loops, without the confirmation's per-key evidence.
    fn main_loop_input() -> windows_input::Input {
        let mut input = windows_input::Input::default();
        input.guard(true);
        input
    }

    // Drives the adapter the confirmation reads through, then hands its events to the reader.
    fn confirmation_from_windows_input(events: Vec<(u64, Event)>) -> bool {
        let mut out = drive_windows_input(PermissionPanel::confirmation_input(), events).into_iter();
        PermissionPanel::read_confirmation(|| {
            Ok(out.next().expect("input ended before the reader decided"))
        }).unwrap()
    }

    fn drive_windows_input(mut input: windows_input::Input, events: Vec<(u64, Event)>) -> Vec<Event> {
        let start = std::time::Instant::now();
        let clock = Cell::new(0u64);
        let mut events = events.into_iter().peekable();
        let mut out = Vec::new();
        loop {
            let event = input.read(100_000, || start + std::time::Duration::from_millis(clock.get()), |wait| {
                let end = clock.get() + wait;
                if let Some((at, event)) = events.next_if(|(at, _)| *at <= end) {
                    clock.set(at.max(clock.get()));
                    Ok(Some(event))
                } else {
                    clock.set(end);
                    Ok(None)
                }
            }).unwrap();
            match event {
                Some(event) => out.push(event),
                None => return out,
            }
        }
    }

    // The reader itself: pressed and released keys confirm, while a run the adapter folded
    // into one paste cancels, alone or after part of the word.
    #[test]
    fn win_p0_3_pasted_answer_cancels_while_pressed_and_released_keys_confirm() {
        let mut typed = "confirm".chars().flat_map(|c| [key(KeyCode::Char(c)), release(KeyCode::Char(c))])
            .chain([key(KeyCode::Enter), release(KeyCode::Enter)]);
        assert!(PermissionPanel::read_confirmation(|| Ok(typed.next().unwrap())).unwrap());
        for paste in ["confirm\r", "confirm", "firm\r", "\r"] {
            let mut pasted = std::iter::once(Event::Paste(paste.into()));
            assert!(
                !PermissionPanel::read_confirmation(|| Ok(pasted.next().unwrap())).unwrap(),
                "{paste:?}"
            );
        }
        assert!(!confirm_with(vec![Event::Paste("onfirm\r".into())]));
    }

    // [WIN-P0-3] The old unconditional 50 ms fold is gone, but the edges it used to get wrong
    // stay pinned: presses 49, 50 and 51 ms apart each keep their own release and confirm, a
    // release that lands before the next press or inside its gap both count, and a fast roll
    // inside 8 ms (one batch) is pre-typing and never confirms, whatever its releases.
    #[test]
    fn win_p0_3_presses_around_the_old_fold_window_keep_their_releases() {
        for step in [49, 50, 51] {
            for hold in [20, step - 1, step + 10] {
                assert!(
                    confirmation_from_windows_input(typed_events("confirm\r", step, hold)),
                    "step {step} hold {hold}"
                );
            }
        }
        for step in [8, 9, 12, 16] {
            assert!(
                confirmation_from_windows_input(typed_events("confirm\r", step, 3)),
                "batch boundary step {step}"
            );
        }
    }

    // [WIN-P0-3] Presses less than 8 ms apart were queued before the prompt (the adapter
    // stamps keys when it reads them), so a whole word read that way is not a typed
    // confirmation whatever its releases say: it folds, and the prompt cancels.
    #[test]
    fn win_p0_3_presses_inside_the_batch_gap_never_confirm() {
        for step in [0, 1, 4, 7] {
            assert!(
                !confirmation_from_windows_input(typed_events("confirm\r", step, 1)),
                "presses {step} ms apart with their releases are a batch, not typing"
            );
        }
        // Keys read in one batch without their releases are a paste whatever their spacing,
        // and one key of a typed word kept held turns the whole run into a paste.
        for step in [0, 1, 4, 7, 8, 20, 60] {
            assert!(
                !confirmation_from_windows_input(press_events("confirm\r", step)),
                "presses {step} ms apart without releases are a paste"
            );
        }
        let mut mixed = vec![(0, key(KeyCode::Char('c'))), (0, key(KeyCode::Char('o')))];
        mixed.extend(typed_events("nfirm\r", 60, 20).into_iter().map(|(at, e)| (at + 100, e)));
        mixed.extend([(5, release(KeyCode::Char('c')))]);
        mixed.sort_by_key(|(at, _)| *at);
        assert!(!confirmation_from_windows_input(mixed), "a batched pair with one key held is a paste");

        // The same batched pair, both released, followed by the typed rest still cancels: a
        // batch delivered together is pre-typing, not evidence of a keyboard.
        let mut batched = vec![(0, key(KeyCode::Char('c'))), (0, key(KeyCode::Char('o')))];
        batched.extend(typed_events("nfirm\r", 60, 20).into_iter().map(|(at, e)| (at + 100, e)));
        batched.extend([(5, release(KeyCode::Char('c'))), (5, release(KeyCode::Char('o')))]);
        batched.sort_by_key(|(at, _)| *at);
        assert!(!confirmation_from_windows_input(batched), "a released batched pair is still a batch");
        // Keys 8 ms apart or more, each with its release, confirm.
        for step in [8, 20, 60] {
            assert!(
                confirmation_from_windows_input(typed_events("confirm\r", step, 1)),
                "presses {step} ms apart with their releases are typing"
            );
        }
    }

    // A confirmation interrupted by an Esc, a resize or a mouse move is over; the next prompt
    // starts clean, so a typed answer after the interruption confirms on its own evidence and a
    // paste after it still cancels.
    #[test]
    fn win_p0_3_interrupted_confirmation_then_a_fresh_one() {
        let mut interrupted = typed_events("confi", 60, 20);
        interrupted.push((350, key(KeyCode::Esc)));
        assert!(!confirmation_from_windows_input(interrupted), "Esc cancels the pending prompt");

        // A fresh confirmation after the interruption: the first attempt's keys are not reused.
        let mut again = typed_events("confirm\r", 60, 20);
        for (at, _) in again.iter_mut() {
            *at += 1_000;
        }
        assert!(confirmation_from_windows_input(again), "a fresh prompt confirms typing");

        let mut pasted_later = press_events("confirm\r", 20);
        for (at, _) in pasted_later.iter_mut() {
            *at += 1_000;
        }
        assert!(!confirmation_from_windows_input(pasted_later), "a fresh prompt still cancels a paste");

        // Evidence mixed with a paste in either order: the typed part is real, the paste is not,
        // and the combination can never stand in for a whole typed confirmation.
        let mut typed_then_paste = typed_events("con", 60, 20);
        typed_then_paste.push((250, Event::Paste("firm\r".into())));
        assert!(!confirmation_from_windows_input(typed_then_paste), "typed then pasted tail");
        let mut paste_then_typed = vec![(0, Event::Paste("con".into()))];
        paste_then_typed.extend(typed_events("firm\r", 60, 20).into_iter().map(|(at, e)| (at + 100, e)));
        assert!(!confirmation_from_windows_input(paste_then_typed), "pasted head then typed");

        // The reader itself ends on Esc and on an ended input; neither authorizes.
        let mut cut = typed_events("confirm\r", 60, 20).into_iter().map(|(_, e)| e);
        let _ = cut.next();
        assert!(!PermissionPanel::read_confirmation(|| Ok(cut.next().unwrap())).unwrap());
    }

    // A held key's release after the 600 ms sensitive wait is too late: the run has folded
    // already. Inside it, a release up to the wait still confirms.
    #[test]
    fn win_p0_3_sensitive_wait_boundary() {
        let slow = typed_events("confirm", 60, 20);
        // Enter held for 599 ms then released confirms; held past 600 ms without a release does not.
        let enter_at = 60 * 7;
        let mut held_ok = slow.clone();
        held_ok.push((enter_at, key(KeyCode::Enter)));
        held_ok.push((enter_at + 599, release(KeyCode::Enter)));
        held_ok.sort_by_key(|(at, _)| *at);
        assert!(confirmation_from_windows_input(held_ok), "release inside the sensitive wait");

        let mut held_long = slow;
        held_long.push((enter_at, key(KeyCode::Enter)));
        held_long.sort_by_key(|(at, _)| *at);
        assert!(!confirmation_from_windows_input(held_long), "Enter never released folds");
    }

    fn panel(global_auto: bool) -> PermissionPanel {
        PermissionPanel {
            book: None,
            global_auto,
            choosing_auto: false,
            workspace: std::path::PathBuf::new(),
            cli: Default::default(),
            opened: Default::default(),
            values: Default::default(),
            global_edits: [false; 7],
            edit: Some(Scope::Session),
            notice: None,
            saved: None,
        }
    }

    #[test]
    fn round46_scope_paths_render_without_writes() {
        let root = std::env::temp_dir().join(format!("scope46-{}", std::process::id()));
        let mut panel = panel(false);
        for path in [root.clone(), root.join("不存在"), root.join("a".repeat(5000))] {
            panel.workspace = path.clone();
            let scopes = panel.scopes();
            assert_eq!(scopes.len(), 4);
            assert!(scopes[0].1.contains(".lyon"));
            assert!(!path.exists());
        }
    }

    /// Zero menu height: the footer is the only place the pending ON/OFF choice shows.
    fn assert_zero_height_hint(global_auto: bool) {
        let mut panel = panel(global_auto);
        panel.choosing_auto = true;
        let mut selected = usize::from(global_auto);
        let entries = panel.entries();
        assert_eq!(entries.iter().map(|row| row.0.as_str()).collect::<Vec<_>>(), ["OFF", "ON"]);
        let label = crate::permissions::auto_label(global_auto);
        assert_eq!(panel.hint(&entries, 0, selected, 80), format!("[{}] · ↑↓ ON/OFF · Enter · Esc", entries[selected].0));
        assert!(panel.hint(&entries, 1, selected, 200).starts_with(label), "roomy menus keep the label");
        let other = usize::from(!global_auto);
        panel.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), &mut selected);
        assert_eq!(selected, other);
        assert_eq!(panel.hint(&entries, 0, selected, 80), format!("[{}] · ↑↓ ON/OFF · Enter · Esc", entries[other].0));
        panel.key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &mut selected);
        assert_eq!(selected, usize::from(global_auto));
        assert_eq!(panel.hint(&entries, 0, selected, 80), format!("[{}] · ↑↓ ON/OFF · Enter · Esc", entries[selected].0));
    }

    #[test]
    fn tri14_zero_height_hint_shows_pending_on_when_global_auto_off() {
        assert_zero_height_hint(false);
    }

    #[test]
    fn tri14_zero_height_hint_shows_pending_off_when_global_auto_on() {
        assert_zero_height_hint(true);
    }
}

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
mod r_deep_p0_4_save_tests {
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
}
