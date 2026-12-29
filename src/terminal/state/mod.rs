use super::*;

mod part2;

impl State {
    pub(crate) fn show_update(&mut self, busy: bool) -> bool {
        if !matches!(self.update, StartupUpdate::Pending(_))
            || busy
            || !self.draft.is_empty()
            || self.history_at.is_some()
            || self.scroll.is_some()
            || self.approval.is_some()
            || self.question.is_some()
            || self.search.is_some()
            || self.picker.is_some()
            || self.connect.is_some()
            || self.mcp.is_some()
            || self.permissions.is_some()
        {
            return false;
        }
        let StartupUpdate::Pending(notice) = std::mem::take(&mut self.update) else { unreachable!() };
        self.update = StartupUpdate::Prompt { notice, selected: 0, page: 0 };
        true
    }

    pub(crate) fn parse<'a>(&self, text: &'a str) -> Option<(Command, &'a str)> { parse(text, self.commands()) }

    /// The one resolver behind every `/` dispatch: the built-in table with its aliases
    /// first, then the catalog's custom commands by name, then its skills by directory
    /// name or by the `name` in their frontmatter. A snapshot offers its five built-ins only.
    pub(crate) fn resolve<'c, 'a>(&'c self, text: &'a str) -> Resolved<'c, 'a> {
        if let Some((command, argument)) = self.parse(text) {
            return Resolved::Builtin(command, argument);
        }
        let (name, argument) = split(text);
        if !self.snapshot
            && let Some(stem) = name.strip_prefix('/')
        {
            if let Some(encoded) = stem.strip_prefix("@skill/")
                && let Some(location) = hex_decode(encoded)
                && let Some(skill) = self.catalog.skills.iter().find(|skill| skill.location == location)
            {
                return Resolved::Skill(skill, argument);
            }
            if let Some(custom) = self.catalog.custom.iter().find(|custom| custom.name == stem) {
                return Resolved::Custom(custom, argument);
            }
            if let Some(skill) = self.catalog.skill(stem) {
                return Resolved::Skill(skill, argument);
            }
        }
        Resolved::Unknown(name)
    }

    /// The soft reply to a name that resolved to nothing.
    pub(crate) fn unknown(&self, name: &str) -> String { unknown(name, self.commands(), &self.catalog) }

    /// Rereads the commands and skills of `root`, so a skill installed while the session
    /// runs answers without `/reload`. Only a submitted line or the opening of the `/`
    /// menu reaches this, never a keystroke; a snapshot stays as it is.
    pub(crate) fn reread(&mut self, root: &Path, tools: Option<&crate::tools::Tools>) {
        if !self.snapshot {
            self.catalog = Catalog::load(root, tools);
        }
    }

    /// Rereads when `text` is a `/name` nothing knows.
    pub(crate) fn reread_if_unknown(&mut self, text: &str, root: &Path, tools: Option<&crate::tools::Tools>) {
        if matches!(self.resolve(text), Resolved::Unknown(_)) {
            self.reread(root, tools);
        }
    }

    /// Rereads when the draft just became a `/` line, which is what opens the `/` menu:
    /// a `/` typed, pasted, recalled from history, or filled in by a picker. Once per
    /// opening, so the menu lists a skill installed since the last reread and no
    /// keystroke reads the disk.
    pub(crate) fn reread_on_slash_open(&mut self, was_slash: bool, root: &Path, tools: Option<&crate::tools::Tools>) {
        if !was_slash && self.draft.starts_with('/') {
            self.reread(root, tools);
        }
    }

    pub(crate) fn commands(&self) -> &'static [(Command, &'static str, &'static str)] {
        if self.snapshot { &COMMANDS[..5] } else { COMMANDS }
    }

    /// The skills the `/` menu may list, each with the one word that reaches it, in
    /// catalog order: project skills first. A snapshot lists none.
    pub(crate) fn skill_entries(&self) -> impl Iterator<Item = (usize, &'_ str)> {
        (0..self.catalog.skills.len()).filter_map(|index| Some((index, self.skill_word(index)?)))
    }

    /// The word `/word` that reaches skill `index`: its frontmatter `name`, the one the
    /// `/skills` picker lists, or else its directory when the name has whitespace in it or
    /// belongs to a built-in command, a custom command, or another skill's directory.
    /// None when neither reaches this skill, which then stays out of the menu rather than
    /// taking over a command. A snapshot offers its five built-ins only.
    pub(crate) fn skill_word(&self, index: usize) -> Option<&str> {
        let skill = self.catalog.skills.get(index)?;
        if self.snapshot { return None; }
        let free = |word: &str| {
            !word.is_empty()
                && !word.chars().any(char::is_whitespace)
                && !self.commands().iter().any(|(_, name, _)| &name[1..] == word)
                && !self.catalog.custom.iter().any(|custom| custom.name == word)
        };
        [skill.name.as_str(), skill.dir.as_str()].into_iter().find(|&word| {
            free(word)
                // The word must resolve back to this exact skill, not a directory owner
                // or another skill that happens to share the name.
                && self.catalog.skill(word).is_some_and(|found| std::ptr::eq(found, skill))
        })
    }

    pub(crate) fn candidates(&self) -> Vec<Entry> {
        if self.search.is_some()
            || self.picker.is_some()
            || self.mcp.is_some()
            || self.permissions.is_some()
            || self.connect.is_some()
            || !self.draft.starts_with('/')
        {
            return Vec::new();
        }
        let query = self.draft[1..].to_lowercase();
        if query.contains(char::is_whitespace) {
            let mut parts = query.splitn(2, char::is_whitespace);
            let head = format!("/{}", parts.next().unwrap_or(""));
            let sub_q = parts.next().unwrap_or("").trim_start();
            if !sub_q.contains(char::is_whitespace)
                && let Some((tbl_idx, (_, subs))) = SUBCOMMANDS
                    .iter()
                    .enumerate()
                    .find(|(_, (cmd, _))| *cmd == head)
            {
                let mut ranks = Ranks::default();
                for (sub_idx, (sub_name, sub_desc)) in subs.iter().enumerate() {
                    if sub_q.is_empty() {
                        ranks.prefix.push(Entry::Subcommand(tbl_idx, sub_idx));
                    } else {
                        ranks.push(sub_q, &sub_name.to_lowercase(), sub_desc, Entry::Subcommand(tbl_idx, sub_idx));
                    }
                }
                let mut found = ranks.exact;
                found.extend(ranks.prefix);
                found.extend(ranks.contains);
                if !ranks.fuzzy.is_empty() {
                    ranks.fuzzy.sort_by_key(|b| std::cmp::Reverse(b.0));
                    found.extend(ranks.fuzzy.into_iter().map(|(_, e)| e));
                }
                found.extend(ranks.description);
                if found.is_empty() && !ranks.typo.is_empty() {
                    ranks.typo.sort_by_key(|b| std::cmp::Reverse(b.0));
                    found.extend(ranks.typo.into_iter().take(4).map(|(_, e)| e));
                }
                if !found.is_empty() {
                    return found;
                }
            }
            if !self.commands().iter().any(|(_, name, _)| name.contains(' ') && name[1..].starts_with(&query)) {
                return Vec::new();
            }
        }
        let commands = self.commands();
        let visible = |i: usize| !commands.iter().any(|(_, name, _)| name[1..] == self.catalog.custom[i].name);
        if query.is_empty() {
            let mut found: Vec<Entry> =
                (0..commands.len()).filter(|&i| primary(commands[i].1)).map(Entry::Builtin).collect();
            if !self.snapshot {
                found.extend((0..self.catalog.custom.len()).filter(|&i| visible(i)).map(Entry::Custom));
                found.extend(self.skill_entries().map(|(index, _)| Entry::Skill(index)));
            }
            return found;
        }
        let mut ranks = Ranks::default();
        for (index, (_, name, description)) in commands.iter().enumerate() {
            ranks.push(&query, &name[1..].to_lowercase(), command_description(name, description), Entry::Builtin(index));
        }
        if !self.snapshot {
            for (index, custom) in self.catalog.custom.iter().enumerate() {
                if !visible(index) { continue; }
                ranks.push(&query, &custom.name.to_lowercase(), &custom.description, Entry::Custom(index));
            }
            for (index, word) in self.skill_entries() {
                let skill = &self.catalog.skills[index];
                ranks.push(&query, &word.to_lowercase(), &skill.description, Entry::Skill(index));
                // The directory stays a way to find a skill listed under another name.
                if word != skill.dir {
                    ranks.push(&query, &skill.dir.to_lowercase(), &skill.description, Entry::Skill(index));
                }
            }
        }
        let include_desc = !query.is_ascii() || query.len() >= 3 || ranks.is_named();
        let mut found = ranks.exact;
        found.extend(ranks.prefix);
        found.extend(ranks.contains);
        if !ranks.fuzzy.is_empty() {
            ranks.fuzzy.sort_by_key(|b| std::cmp::Reverse(b.0));
            found.extend(ranks.fuzzy.into_iter().map(|(_, entry)| entry));
        }
        if include_desc { found.extend(ranks.description); }
        if found.is_empty() && !ranks.typo.is_empty() {
            ranks.typo.sort_by_key(|b| std::cmp::Reverse(b.0));
            found.extend(ranks.typo.into_iter().take(5).map(|(_, entry)| entry));
        }
        // A skill matched by its name and its directory keeps its best place only.
        let mut seen = std::collections::HashSet::new();
        found.retain(|entry| seen.insert(*entry));
        found
    }

    /// The slash name a candidate completes to.
    pub(crate) fn name(&self, entry: Entry) -> String {
        match entry {
            Entry::Builtin(index) => self.commands()[index].1.to_owned(),
            Entry::Custom(index) => format!("/{}", self.catalog.custom[index].name),
            Entry::Skill(index) => format!(
                "/{}",
                self.skill_word(index).unwrap_or_else(|| self.catalog.skills[index].dir.as_str())
            ),
            Entry::Subcommand(t, s) => format!("{} {}", SUBCOMMANDS[t].0, SUBCOMMANDS[t].1[s].0),
        }
    }

    pub(crate) fn menu(&self) -> Option<Menu> {
        if self.connect.is_some() || self.mcp.is_some() || self.permissions.is_some() || self.history_at.is_some() {
            return None;
        }
        if !self.dismissed && !self.candidates().is_empty() { return Some(Menu::Slash); }
        if !self.dismissed
            && let Some((at, query)) = self.mention()
        {
            return Some(Menu::Mention { at, query });
        }
        None
    }

    pub(crate) fn shown(&self) -> Option<Menu> { self.menu().filter(|_| !self.completed) }

    pub(crate) fn count(&mut self, menu: &Option<Menu>) -> usize {
        match menu {
            Some(Menu::Slash) => self.candidates().len(),
            Some(Menu::Mention { query, .. }) => self.mentions(query).len(),
            None => 0,
        }
    }

    pub(crate) fn mention(&self) -> Option<(usize, String)> {
        self.tools.as_ref()?;
        let word = self.draft[..self.cursor].rsplit(char::is_whitespace).next()?;
        let at = self.cursor - word.len() + crate::context::mention_start(word)?;
        if self.draft[at + 1..self.cursor].starts_with('@') { return None; }
        Some((at, self.draft[at + 1..self.cursor].to_owned()))
    }

    pub(crate) fn mentions(&mut self, query: &str) -> Vec<(String, String)> {
        if self.mentions.as_ref().is_none_or(|(cached, _)| cached != query) {
            let entries = self
                .tools
                .as_ref()
                .unwrap()
                .completions(query)
                .into_iter()
                .map(|path| (format!("@{path}"), String::new()))
                .collect();
            self.mentions = Some((query.to_owned(), entries));
        }
        self.mentions.as_ref().map_or_else(Vec::new, |(_, entries)| entries.clone())
    }

    pub(crate) fn entries(&mut self) -> Vec<(String, String)> {
        if let Some(panel) = &self.mcp { return panel.entries(); }
        if let Some(panel) = &self.permissions { return panel.entries(); }
        let picker = self.picker.as_ref().or_else(|| self.connect.as_ref().and_then(Connect::picker));
        if let Some(picker) = picker { return picker.entries(); }
        match self.shown() {
            Some(Menu::Slash) => self
                .candidates()
                .iter()
                .map(|&entry| match entry {
                    Entry::Builtin(index) => {
                        let (command, name, description) = self.commands()[index];
                        let mut text = command_description(name, description).to_owned();
                        if !self.live && !self.snapshot && !matches!(command,
                            Command::Exit | Command::Clear | Command::Help | Command::CopyMode | Command::Connect |
                            Command::Models | Command::Themes | Command::List | Command::Status |
                            Command::Worktrees | Command::Editor | Command::Terminal |
                            Command::Local("/update" | "/density" | "/verbose" | "/language" | "/skills" | "/voice" | "/desktop" | "/plugins" | "/plugin")) {
                            text.insert_str(0, rule_book::local("[需连接] ", "[live] "));
                        }
                        if self.draft == "/" && !self.snapshot
                            && let Some((_, aliases)) = ALIASES.iter().find(|(main, _)| *main == name)
                        {
                            text = format!("({})  {text}", aliases.join(", "));
                        }
                        (name.to_owned(), text)
                    }
                    Entry::Custom(index) => {
                        let custom = &self.catalog.custom[index];
                        (format!("/{}", custom.name), custom.description.clone())
                    }
                    Entry::Skill(index) => {
                        let skill = &self.catalog.skills[index];
                        let word = self.skill_word(index).unwrap_or(skill.dir.as_str());
                        (format!("/{word}"), skill.description.clone())
                    }
                    Entry::Subcommand(t, s) => {
                        let (cmd, subs) = SUBCOMMANDS[t];
                        let (sub, desc) = subs[s];
                        (format!("{cmd} {sub}"), desc.to_owned())
                    }
                })
                .collect(),
            Some(Menu::Mention { query, .. }) => self.mentions(&query),
            None => Vec::new(),
        }
    }

    /// Puts `text` in the draft with the cursor at its end, ready to edit and send.
    pub(crate) fn fill_draft(&mut self, text: String) {
        self.draft = text;
        self.cursor = self.draft.len();
        self.selected = 0;
        self.history_at = None;
    }
}

impl State {
    pub(crate) fn clear_question(&mut self) -> Option<crate::engine::Question> {
        self.question_selected = 0;
        self.question_checked.clear();
        self.question_page = 0;
        self.question_input = None;
        self.question_extras.clear();
        self.question.take()
    }

    pub(crate) fn clear_approval(&mut self) -> Option<crate::engine::Approval> {
        self.approval_page = 0;
        self.approval_selected = 0;
        self.approval_opened_at = None;
        self.approval.take()
    }

    pub(crate) fn open_approval(&mut self, approval: crate::engine::Approval) {
        self.approval_page = 0;
        let interrupted = !self.draft.is_empty()
            || self.picker.is_some()
            || self.permissions.is_some()
            || self.mcp.is_some()
            || self.connect.is_some()
            || self.search.is_some();
        let guarded = interrupted || approval.sandbox_choice.is_required();
        self.approval_selected = if guarded {
            approval_decisions(approval.once_only, approval.rule.as_deref(), approval.sandbox_choice)
                .iter()
                .position(|decision| *decision == crate::engine::Decision::Deny)
                .unwrap_or(0)
        } else {
            0
        };
        self.approval_opened_at = guarded.then(std::time::Instant::now);
        self.approval = Some(approval);
    }

    pub(crate) fn approval_in_grace(&self) -> bool {
        self.approval_opened_at.is_some_and(|at| at.elapsed() < APPROVAL_GRACE)
    }

    pub(crate) fn insert(&mut self, text: &str) {
        if self.question.is_some()
            && let Some(input) = &mut self.question_input
        {
            // A paste lands in the custom answer being typed.
            let clean = sanitize_paste(text, false);
            let room = QUESTION_INPUT_CHARS.saturating_sub(input.chars().count());
            input.extend(clean.chars().take(room));
            return;
        }
        if self.approval.is_some() || self.question.is_some() || self.update.prompting() { return; }
        self.completed = false;
        self.dismissed = false;
        if let Some(connect) = &mut self.connect {
            connect.insert(text, &mut self.selected);
            return;
        }
        if let Some(panel) = &mut self.mcp {
            let clean = sanitize_paste(text, false);
            panel.insert(&clean);
            self.selected = 0;
            return;
        }
        if let Some(panel) = &mut self.permissions {
            if let Some(book) = &mut panel.book { book.insert(text); }
            return;
        }
        if let Some(search) = &mut self.search {
            let clean = sanitize_paste(text, false);
            search.query.extend(clean.chars().take(256usize.saturating_sub(search.query.chars().count())));
            search.index = 0;
            return;
        }
        if let Some(picker) = &mut self.picker {
            if picker.filters_typing() {
                let clean = sanitize_paste(text, false);
                picker.insert(&clean);
                self.selected = 0;
            }
            return;
        }
        self.history_at = None;
        let clean = sanitize_paste(text, true);
        let budget = 65_536usize.saturating_sub(self.draft.len());
        self.paste_overflow = clean.len() > budget;
        if self.paste_overflow { return; }
        self.draft.insert_str(self.cursor, &clean);
        self.cursor += clean.len();
        self.selected = 0;
    }

    /// Appends asynchronous dictation to the draft. An open picker keeps its
    /// selection and query untouched instead of receiving the transcript.
    pub(crate) fn insert_voice_completion(&mut self, text: &str) {
        if self.picker.is_none() {
            self.insert(text);
            return;
        }
        self.completed = false;
        self.dismissed = false;
        self.history_at = None;
        let clean = sanitize_paste(text, true);
        let budget = 65_536usize.saturating_sub(self.draft.len());
        self.paste_overflow = clean.len() > budget;
        if self.paste_overflow { return; }
        self.draft.insert_str(self.cursor, &clean);
        self.cursor += clean.len();
    }

    /// Drops a closed picker. The help panel leaves its tab and highlighted row
    /// for the next `/help`, whether Esc or Ctrl+C closed it.
    pub(crate) fn close_picker(&mut self, picker: Picker) {
        if let Pick::Help { tab, .. } = picker.kind {
            self.help_tab = tab;
            self.help_row = self.selected;
        }
        self.selected = 0;
    }

    pub(crate) fn prompt(&self) -> (Cow<'_, str>, usize) {
        if let Some(panel) = &self.mcp {
            return (Cow::Borrowed(panel.query.as_str()), panel.query.len());
        }
        self.connect.as_ref().map_or((Cow::Borrowed(self.draft.as_str()), self.cursor), Connect::prompt)
    }

    /// The theme to paint with: while the theme picker is open, the highlighted
    /// candidate is previewed transiently; `theme` itself only changes on Enter.
    pub(crate) fn display_theme(&self) -> Theme {
        self.picker
            .as_ref()
            .filter(|picker| matches!(picker.kind, Pick::Setting("/themes", _)))
            .and_then(|picker| picker.chosen(self.selected))
            .and_then(|choice| Theme::parse(&choice.key))
            .unwrap_or(self.theme)
    }

    pub(crate) fn has_modal_or_menu(&self) -> bool {
        self.board.open
            || self.update.prompting()
            || self.approval.is_some()
            || self.question.is_some()
            || self.picker.is_some()
            || self.connect.is_some()
            || self.mcp.is_some()
            || self.permissions.is_some()
            || self.search.is_some()
            || self.shown().is_some()
    }

    pub(crate) fn active_ephemeral_hint(&self) -> Option<&str> {
        let (msg, at) = self.ephemeral_hint.as_ref()?;
        (at.elapsed() <= std::time::Duration::from_millis(2000)).then_some(msg.as_str())
    }

    pub(crate) fn handle_ctrl_c_idle(&mut self) -> Action {
        self.last_esc_at = None;
        if !self.draft.is_empty() {
            self.remember();
            self.draft.clear();
            self.cursor = 0;
            self.selected = 0;
            self.completed = false;
            self.dismissed = false;
            self.last_ctrl_c_at = None;
            self.ephemeral_hint = Some((crate::t!("已清空输入框（已存入输入历史）").to_owned(), std::time::Instant::now()));
            return Action::None;
        }
        let now = std::time::Instant::now();
        if self
            .last_ctrl_c_at
            .is_some_and(|prev| now.saturating_duration_since(prev) <= std::time::Duration::from_millis(1500))
        {
            self.last_ctrl_c_at = None;
            self.ephemeral_hint = None;
            Action::Run(Command::Exit)
        } else {
            self.last_ctrl_c_at = Some(now);
            self.ephemeral_hint = Some((crate::t!("再按一次 Ctrl+C 退出").to_owned(), now));
            Action::None
        }
    }

    pub(crate) fn remember(&mut self) {
        if !self.draft.is_empty() && self.history.last() != Some(&self.draft) {
            self.history.push(self.draft.clone());
            let mut bytes = 0;
            let keep = self.history.iter().rev().take(256).take_while(|entry| {
                bytes += entry.len();
                bytes <= 2 * 1024 * 1024
            }).count().max(1);
            self.history.drain(..self.history.len() - keep);
        }
        self.history_at = None;
        self.cursor = 0;
    }

    /// Records a command chosen from a picker in input history without replacing
    /// or clearing the draft or moving its cursor.
    pub(crate) fn remember_command(&mut self, command: &str) {
        if !command.is_empty() && self.history.last().map(String::as_str) != Some(command) {
            self.history.push(command.to_owned());
            let mut bytes = 0;
            let keep = self.history.iter().rev().take(256).take_while(|entry| {
                bytes += entry.len();
                bytes <= 2 * 1024 * 1024
            }).count().max(1);
            self.history.drain(..self.history.len() - keep);
        }
        self.history_at = None;
    }

    pub(crate) fn complete(&mut self, position: usize) { self.complete_slash(position, true); }

    pub(crate) fn complete_slash(&mut self, position: usize, append_space: bool) {
        match self.menu() {
            Some(Menu::Slash) => {
                if let Some(&entry) = self.candidates().get(position) {
                    let mut draft = self.name(entry);
                    if append_space
                        && let Entry::Builtin(index) = entry
                        && command_takes_arg(self.commands()[index].0)
                    {
                        draft.push(' ');
                    }
                    // A skill takes a task, the way `/skills` fills the line with room for one.
                    if matches!(entry, Entry::Skill(_)) {
                        draft.push(' ');
                    }
                    self.draft = draft;
                    self.completed = true;
                    self.cursor = self.draft.len();
                    self.selected = 0;
                }
            }
            Some(Menu::Mention { at, query }) => {
                let entries = self.entries();
                if let Some((label, _)) = entries.get(position)
                    && let Some(path) = label.strip_prefix('@')
                {
                    let mut end = at + 1 + query.len();
                    if path != query {
                        if let Some(suffix) = path.strip_prefix(&query)
                            && self.draft[end..].starts_with(suffix)
                        {
                            end += suffix.len();
                        }
                        self.draft.replace_range(at + 1..end, path);
                    }
                    self.cursor = at + 1 + path.len();
                    if self.draft[self.cursor..].chars().next().is_none_or(char::is_alphanumeric) {
                        self.draft.insert(self.cursor, ' ');
                        self.cursor += 1;
                    }
                }
                self.selected = 0;
            }
            None => (),
        }
    }

    pub(crate) fn approve(&mut self, key: KeyEvent) -> Action {
        use crate::engine::Decision;
        if key.kind == KeyEventKind::Repeat || key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) {
            return Action::None;
        }
        let approval = self.approval.as_ref().unwrap();
        let sandbox = approval.sandbox_choice;
        let once_only = approval.once_only;
        let rows = approval_decisions(once_only, approval.rule.as_deref(), sandbox);
        let grace = self.approval_in_grace();
        let editing = self.permissions.is_some() || self.picker.is_some()
            || self.connect.is_some() || self.mcp.is_some() || self.search.is_some();
        let decision = match key.code {
            KeyCode::PageDown => {
                self.approval_page = self.approval_page.saturating_add(1);
                return Action::None;
            }
            KeyCode::PageUp => {
                self.approval_page = self.approval_page.saturating_sub(1);
                return Action::None;
            }
            KeyCode::Up | KeyCode::Down => {
                if sandbox == SandboxChoice::None { self.approval_opened_at = None; }
                let step = if key.code == KeyCode::Down { 1 } else { rows.len() - 1 };
                self.approval_selected = (self.approval_selected + step) % rows.len();
                return Action::None;
            }
            KeyCode::Enter => rows[self.approval_selected],
            KeyCode::Char('3' | 'n' | 'N') | KeyCode::Esc => return Action::Approve(Decision::Deny),
            KeyCode::Char('5') => Decision::UnsandboxedOnce,
            KeyCode::Char('6') => Decision::UnsandboxedSession,
            KeyCode::Char('4') => Decision::Always,
            KeyCode::Char('1' | 'y' | 'Y') => Decision::Once,
            KeyCode::Char('2') if !grace => Decision::Session,
            KeyCode::Char('2' | 'a' | 'A') if rows.contains(&Decision::Session) => {
                if !grace || key.code == KeyCode::Char('2') {
                    self.approval_selected = 1;
                    if sandbox == SandboxChoice::None { self.approval_opened_at = None; }
                }
                return Action::None;
            }
            _ => return Action::None,
        };
        if decision == Decision::Deny && sandbox.is_required() {
            return Action::Approve(Decision::Deny);
        }
        if grace || !rows.contains(&decision)
            || (editing && matches!(decision, Decision::Always | Decision::UnsandboxedOnce | Decision::UnsandboxedSession))
        {
            return Action::None;
        }
        Action::Approve(decision)
    }

    /// The rows of the pending question in order: the numbered options (each with its
    /// box in multi mode), the custom answers added so far (multi mode) and the
    /// custom-input row last, as label and note.
    pub(crate) fn question_rows(&self) -> Vec<(String, String)> {
        let Some(question) = &self.question else {
            return Vec::new();
        };
        let mut rows: Vec<(String, String)> = question
            .options
            .iter()
            .enumerate()
            .map(|(index, option)| {
                let checked = self.question_checked.get(index).copied().unwrap_or(false);
                (question_option(question.multi, index + 1, option, checked), String::new())
            })
            .collect();
        if question.multi {
            rows.extend(self.question_extras.iter().map(|(text, checked)| (question_box(*checked, text), String::new())));
        }
        rows.push((
            format!("{}. {}", question.options.len() + 1, crate::i18n::text(QUESTION_CUSTOM)),
            crate::i18n::text(QUESTION_CUSTOM_NOTE).to_owned(),
        ));
        rows
    }

    /// Checks or unchecks row `index` of a multi question: an option, or a custom answer.
    pub(crate) fn question_toggle(&mut self, index: usize) {
        let options = self.question.as_ref().map_or(0, |question| question.options.len());
        if index < options {
            if let Some(checked) = self.question_checked.get_mut(index) { *checked = !*checked; }
        } else if let Some((_, checked)) = self.question_extras.get_mut(index - options) {
            *checked = !*checked;
        }
    }

    /// A custom answer of a multi question: the option it names is checked, or the
    /// text becomes a checked row after the options.
    pub(crate) fn question_add(&mut self, text: &str) {
        let Some(question) = &self.question else {
            return;
        };
        if let Some(index) = question.options.iter().position(|option| option == text) {
            if let Some(checked) = self.question_checked.get_mut(index) { *checked = true; }
        } else if let Some((_, checked)) = self.question_extras.iter_mut().find(|(known, _)| known == text) {
            *checked = true;
        } else { self.question_extras.push((text.to_owned(), true)); }
    }

    /// What Enter submits for a multi question: every checked option in order, then
    /// the checked custom answers; `None` while nothing is checked.
    pub(crate) fn question_answer(&self) -> Option<String> {
        let question = self.question.as_ref()?;
        let mut picked: Vec<&str> = question
            .options
            .iter()
            .zip(&self.question_checked)
            .filter(|(_, checked)| **checked)
            .map(|(option, _)| option.as_str())
            .collect();
        picked.extend(self.question_extras.iter().filter(|(_, checked)| *checked).map(|(text, _)| text.as_str()));
        (!picked.is_empty()).then(|| picked.join(", "))
    }

    /// The text of option `index` of the pending question.
    pub(crate) fn question_option(&self, index: usize) -> Option<String> {
        self.question.as_ref()?.options.get(index).cloned()
    }

    /// The keys of a pending question. In the list, ↑/↓ move over the options, the
    /// custom answers and the custom-input row; Enter picks, a digit picks or toggles
    /// its option, Space toggles (or opens the input on the custom row), Esc cancels
    /// and PgUp/PgDn page a long header. With the input open, characters build the
    /// answer, Enter submits it and Esc discards it. The draft is never touched, and
    /// Ctrl+C keeps its meaning of cancelling the job.
    pub(crate) fn answer(&mut self, key: KeyEvent) -> Action {
        if key.kind == KeyEventKind::Release || key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) {
            return Action::None;
        }
        let multi = self.question.as_ref().is_some_and(|question| question.multi);
        if let Some(input) = &mut self.question_input {
            match key.code {
                KeyCode::Char(c)
                    if !c.is_control() && input.chars().count() < QUESTION_INPUT_CHARS =>
                {
                    input.push(c)
                }
                KeyCode::Backspace => pop_grapheme(input),
                KeyCode::Enter if !input.trim().is_empty() => {
                    let typed = input.trim().to_owned();
                    self.question_input = None;
                    if !multi { return Action::Answer(Some(typed)); }
                    self.question_add(&typed);
                }
                KeyCode::Esc => self.question_input = None,
                _ => (),
            }
            return Action::None;
        }
        if key.kind == KeyEventKind::Repeat { return Action::None; }
        let (options, extras) = self.question.as_ref().map_or((0, 0), |question| {
            (question.options.len(), self.question_extras.len())
        });
        let custom = options + extras;
        match key.code {
            KeyCode::PageDown => { self.question_page = self.question_page.saturating_add(1); }
            KeyCode::PageUp => { self.question_page = self.question_page.saturating_sub(1); }
            KeyCode::Up | KeyCode::Down => {
                self.question_selected =
                    (self.question_selected + if key.code == KeyCode::Down { 1 } else { custom }) % (custom + 1);
            }
            KeyCode::Enter => {
                if self.question_selected == custom {
                    self.question_input = Some(String::new());
                } else if multi {
                    return self.question_answer().map_or(Action::None, |text| Action::Answer(Some(text)));
                } else {
                    return self
                        .question_option(self.question_selected)
                        .map_or(Action::None, |text| Action::Answer(Some(text)));
                }
            }
            KeyCode::Char(digit @ '1'..='9') => {
                let index = usize::from(digit as u8 - b'1');
                if index < options {
                    if multi {
                        self.question_toggle(index);
                    } else {
                        return self.question_option(index).map_or(Action::None, |text| Action::Answer(Some(text)));
                    }
                }
            }
            KeyCode::Char(' ') if multi => {
                if self.question_selected == custom {
                    self.question_input = Some(String::new());
                } else { self.question_toggle(self.question_selected); }
            }
            KeyCode::Esc => return Action::Answer(None),
            _ => (),
        }
        Action::None
    }

    pub(crate) fn key(&mut self, key: KeyEvent) -> Action {
        if key.kind == KeyEventKind::Release || (key.kind == KeyEventKind::Repeat && key.code == KeyCode::Enter) {
            return Action::None;
        }
        if self.approval.is_some() {
            return self.approve(key);
        }
        if self.question.is_some() {
            return self.answer(key);
        }
        if self.update.prompting() {
            return self.update.key(key);
        }
        if (self.board.open
            || (!self.has_modal_or_menu() && (self.draft.is_empty() || self.board.active())))
            && self.board.key(key)
        {
            return Action::None;
        }
        if std::mem::take(&mut self.paste_overflow) && key.code == KeyCode::Enter {
            return Action::None;
        }
        if let Some(wizard) = &mut self.connect {
            return match wizard.key(key, &mut self.selected) {
                Outcome::Keep => Action::None,
                Outcome::Cancel => {
                    self.connect = None;
                    self.selected = 0;
                    Action::None
                }
                Outcome::Save => Action::Connect,
            };
        }
        if let Some(panel) = self.mcp.as_mut() {
            return match panel.key(key, &mut self.selected) {
                Outcome::Keep => Action::None,
                Outcome::Cancel => {
                    self.mcp = None;
                    self.selected = 0;
                    Action::None
                }
                Outcome::Save => Action::None,
            };
        }
        if let Some(panel) = self.permissions.as_mut() {
            return match panel.key(key, &mut self.selected) {
                Outcome::Keep => Action::None,
                Outcome::Cancel => {
                    self.permissions = None;
                    self.selected = 0;
                    Action::None
                }
                Outcome::Save => {
                    let panel = self.permissions.take().unwrap();
                    self.selected = 0;
                    if panel.edit.is_none() || panel.choosing_auto {
                        let next = if panel.global_auto { "off" } else { "on" };
                        return Action::Preview(format!("/permissions global {next}"));
                    }
                    panel.saved.map_or(Action::None, |(permissions, notice)| {
                        Action::Permissions(permissions, notice, panel.edit == Some(Scope::Session))
                    })
                }
            };
        }
        if let Some(mut picker) = self.picker.take() {
            let reading = matches!(picker.kind, Pick::View(_) | Pick::Help { .. });
            let count = if reading { picker.entries().len() } else { picker.matches().len() };
            self.selected = self.selected.min(count.saturating_sub(1));
            let mut keep = true;
            match key.code {
                KeyCode::Esc if picker.kind == Pick::Session && !picker.query.is_empty() => {
                    picker.query.clear();
                    self.selected = 0;
                }
                KeyCode::Esc => keep = false,
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => keep = false,
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) && picker.filters_typing() => {
                    picker.query.clear();
                    self.selected = 0;
                }
                KeyCode::Enter if !reading => {
                    if let Some(choice) = picker.chosen(self.selected).cloned() {
                        if picker.kind == Pick::Skill {
                            let index = self.catalog.skills.iter().position(|skill| skill.name == choice.label);
                            let draft = match index {
                                Some(index) => match self.skill_word(index) {
                                    Some(word) => format!("/{word} "),
                                    None => format!("{} ", skill_ref(&self.catalog.skills[index].location)),
                                },
                                None => format!("/{} ", choice.label),
                            };
                            self.fill_draft(draft);
                            return Action::None;
                        }
                        if picker.kind == Pick::Plugins {
                            if let Some(skill) = choice.key.strip_prefix("skill:") {
                                self.fill_draft(format!("/{skill} "));
                                return Action::None;
                            }
                            if let Some(cmd) = choice.key.strip_prefix("cmd:") {
                                self.fill_draft(format!("/{cmd} "));
                                return Action::None;
                            }
                            let text = choice.key.clone();
                            self.remember_command(&text);
                            self.selected = 0;
                            return Action::Preview(text);
                        }
                        if picker.kind == Pick::Profile {
                            self.pick_effort_after_model = true;
                        }
                        let text = picker.command(&choice.key);
                        self.remember_command(&text);
                        self.selected = 0;
                        return Action::Preview(text);
                    }
                }
                KeyCode::Left | KeyCode::Right | KeyCode::Tab if matches!(picker.kind, Pick::Help { .. }) => {
                    let tab = match picker.kind {
                        Pick::Help { tab, .. } => tab,
                        _ => unreachable!("guarded above"),
                    };
                    picker.show_tab(tab.step(key.code != KeyCode::Left));
                    self.selected = 0;
                }
                KeyCode::Left | KeyCode::Right if count != 0 && matches!(picker.kind, Pick::Setting("/effort", _)) => {
                    self.selected = (self.selected + if key.code == KeyCode::Left { count - 1 } else { 1 }) % count;
                }
                KeyCode::Up | KeyCode::Down if count != 0 => {
                    self.selected = (self.selected + if key.code == KeyCode::Up { count - 1 } else { 1 }) % count;
                }
                KeyCode::PageUp | KeyCode::PageDown | KeyCode::Left | KeyCode::Right
                    if count != 0
                        && (matches!(key.code, KeyCode::PageUp | KeyCode::PageDown) || picker.kind == Pick::Session) =>
                {
                    let size = page_size(terminal::size().map_or(24, |(_, rows)| rows));
                    let pages = count.div_ceil(size);
                    let step = if matches!(key.code, KeyCode::PageUp | KeyCode::Left) { pages - 1 } else { 1 };
                    self.selected = ((self.selected / size + step) % pages) * size;
                }
                KeyCode::Backspace if picker.filters_typing() => {
                    pop_grapheme(&mut picker.query);
                    self.selected = 0;
                }
                KeyCode::Char(c)
                    if !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                        && !c.is_control()
                        && picker.filters_typing() =>
                {
                    picker.insert(&c.to_string());
                    self.selected = 0;
                }
                _ => (),
            }
            if keep {
                self.picker = Some(picker);
            } else { self.close_picker(picker); }
            return Action::None;
        }
        if let Some(s) = &mut self.search {
            match key.code {
                KeyCode::Esc => self.search = None,
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    s.query.clear();
                    s.index = 0;
                }
                KeyCode::Enter => {
                    let found = s.matches().nth(s.index).cloned();
                    self.search = None;
                    if let Some(prompt) = found {
                        self.draft = prompt;
                        self.cursor = self.draft.len();
                        self.selected = 0;
                        self.history_at = None;
                    }
                }
                KeyCode::Up => {
                    let n = s.matches().count();
                    s.index = (s.index + 1).min(n.saturating_sub(1));
                }
                KeyCode::Down => s.index = s.index.saturating_sub(1),
                KeyCode::Backspace => {
                    pop_grapheme(&mut s.query);
                    s.index = 0;
                }
                KeyCode::Char(c) if !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) => {
                    self.insert(&c.to_string())
                }
                _ => (),
            }
            return Action::None;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code != KeyCode::Enter {
            match key.code {
                KeyCode::Char('a') => self.cursor = 0,
                KeyCode::Char('e') => self.cursor = self.draft.len(),
                KeyCode::Char('w') => {
                    let prefix = self.draft[..self.cursor].trim_end();
                    let start = prefix.trim_end_matches(|c: char| !c.is_whitespace()).len();
                    self.draft.drain(start..self.cursor);
                    self.cursor = start;
                    self.history_at = None;
                    self.selected = 0;
                    self.dismissed = false;
                }
                _ => {}
            }
            if key.code == KeyCode::Char('u') {
                self.history_at = None;
                self.draft.drain(..self.cursor);
                self.cursor = 0;
                self.selected = 0;
                self.dismissed = false;
                return Action::None;
            }
            if self.live && key.code == KeyCode::Char('r') { return Action::Run(Command::History); }
            return if key.code == KeyCode::Char('c') { self.handle_ctrl_c_idle() } else { Action::None };
        }
        if key.code != KeyCode::Esc {
            self.last_esc_at = None;
            self.last_ctrl_c_at = None;
            self.ephemeral_hint = None;
        }
        if self.scroll.is_some() && !matches!(key.code, KeyCode::PageUp | KeyCode::PageDown) {
            self.scroll = None;
            if matches!(key.code, KeyCode::End | KeyCode::Esc) { return Action::None; }
        }
        let visible = self.shown();
        if matches!(key.code, KeyCode::Char(_) | KeyCode::Backspace | KeyCode::Delete | KeyCode::Esc | KeyCode::Tab) {
            self.history_at = None;
        }
        let visible_count = self.count(&visible);
        match key.code {
            KeyCode::F(6) if self.live => return Action::Run(Command::Copy),
            KeyCode::BackTab if self.live && visible.is_none() => return Action::CycleMode,
            KeyCode::PageUp | KeyCode::PageDown if visible_count > 0 => {
                let size = page_size(terminal::size().map_or(24, |(_, rows)| rows));
                let pages = visible_count.div_ceil(size);
                let step = if key.code == KeyCode::PageUp { pages - 1 } else { 1 };
                self.selected = ((self.selected / size + step) % pages) * size;
            }
            KeyCode::PageUp | KeyCode::PageDown if self.scrollable => {
                let page = page_rows() as i32;
                return Action::Scroll(if key.code == KeyCode::PageUp { -page } else { page });
            }
            KeyCode::Esc if visible_count > 0 && matches!(visible, Some(Menu::Mention { .. })) => {
                self.dismissed = true;
                self.selected = 0;
                self.last_esc_at = Some(std::time::Instant::now());
            }
            KeyCode::Esc if matches!(visible, Some(Menu::Slash)) => {
                self.dismissed = true;
                self.selected = 0;
                self.last_esc_at = Some(std::time::Instant::now());
            }
            KeyCode::Esc => {
                self.last_ctrl_c_at = None;
                let now = std::time::Instant::now();
                let doubled = self.last_esc_at.is_some_and(|prev| {
                    now.saturating_duration_since(prev) <= std::time::Duration::from_millis(1200)
                });
                if !self.draft.is_empty() {
                    if doubled {
                        self.remember();
                        self.draft.clear();
                        self.cursor = 0;
                        self.selected = 0;
                        self.completed = false;
                        self.dismissed = false;
                        self.last_esc_at = None;
                        self.ephemeral_hint = None;
                    } else {
                        self.dismissed = true;
                        self.last_esc_at = Some(now);
                        self.ephemeral_hint = Some((crate::t!("再按一次 Esc 清空输入（并存入历史）").to_owned(), now));
                    }
                } else if doubled {
                    self.last_esc_at = None;
                    self.ephemeral_hint = None;
                    if self.live { return Action::Run(Command::History); }
                } else {
                    self.last_esc_at = Some(now);
                    self.ephemeral_hint = Some((crate::t!("再按一次 Esc 回溯历史").to_owned(), now));
                }
            }
            KeyCode::Backspace => {
                if let Some((previous, _)) = self.draft[..self.cursor].grapheme_indices(true).next_back() {
                    self.draft.drain(previous..self.cursor);
                    self.cursor = previous;
                }
                self.selected = 0;
                self.completed = false;
                self.menu_navigated = false;
                self.dismissed = false;
            }
            KeyCode::Delete => {
                self.selected = 0;
                self.completed = false;
                self.menu_navigated = false;
                self.dismissed = false;
                if let Some(c) = self.draft[self.cursor..].graphemes(true).next() {
                    self.draft.drain(self.cursor..self.cursor + c.len());
                }
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Home | KeyCode::End => {
                let previous = self.cursor;
                self.cursor = match key.code {
                    KeyCode::Left => self.draft[..self.cursor]
                        .grapheme_indices(true)
                        .next_back()
                        .map_or(0, |(i, _)| i),
                    KeyCode::Right => {
                        self.cursor
                            + self.draft[self.cursor..]
                                .graphemes(true)
                                .next()
                                .map_or(0, str::len)
                    }
                    KeyCode::Home => 0,
                    _ => self.draft.len(),
                };
                self.dismissed = false;
                if previous != self.cursor && matches!(visible, Some(Menu::Mention { .. })) {
                    self.selected = 0;
                }
            }
            KeyCode::Up | KeyCode::Down if visible_count > 0 => {
                self.selected =
                    (self.selected + if key.code == KeyCode::Up { visible_count - 1 } else { 1 }) % visible_count;
                self.menu_navigated = true;
            }
            KeyCode::Tab if visible.is_none() && !self.candidates().is_empty() => {
                self.dismissed = false;
                self.completed = false;
                self.selected = 0;
                self.menu_navigated = false;
            }
            // Shift+Enter edits the draft, even with a highlighted completion.
            KeyCode::Enter if key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.insert("\n");
                self.menu_navigated = false;
                self.dismissed = true;
            }
            // Alt+Enter / Ctrl+Enter queues an independent outer follow-up turn.
            KeyCode::Enter
                if key
                    .modifiers
                    .intersects(KeyModifiers::ALT | KeyModifiers::CONTROL) =>
            {
                self.selected = 0;
                self.completed = false;
                self.menu_navigated = false;
                if self.draft.trim().is_empty() {
                    return Action::None;
                }
                self.remember();
                let text = std::mem::take(&mut self.draft);
                self.cursor = 0;
                return Action::QueueFollowUp(text);
            }
            KeyCode::Tab | KeyCode::Enter if visible_count > 0 => {
                let draft_has_space = self.draft.contains(char::is_whitespace);
                let selected_entry = self.candidates().get(self.selected).copied();
                let needs_arg = matches!(visible, Some(Menu::Slash))
                    && selected_entry.is_some_and(|entry| match entry {
                        Entry::Builtin(index) => command_requires_arg(self.commands()[index].0),
                        Entry::Subcommand(tbl, sub) => SUBCOMMANDS[tbl].1[sub].0.ends_with(' '),
                        _ => false,
                    });
                // If the user already typed a space (e.g. `/permissions mode` or `/permissions mode auto`)
                // and did NOT explicitly navigate the Level-2 dropdown, Enter submits their typed command
                // directly instead of hijacking it to a suggested subcommand (Tab completes suggestions).
                if matches!(visible, Some(Menu::Slash))
                    && key.code == KeyCode::Enter
                    && draft_has_space
                    && !self.menu_navigated
                    && !selected_entry.is_some_and(|e| self.name(e) == self.draft)
                {
                    self.remember();
                    self.selected = 0;
                    self.completed = false;
                    self.menu_navigated = false;
                    return Action::Preview(std::mem::take(&mut self.draft));
                }
                let confirmed =
                    match &visible {
                        Some(Menu::Slash) if key.code == KeyCode::Enter && !needs_arg => selected_entry
                            .and_then(|entry| {
                                // A skill answers to its directory as well as to its name:
                                // either spelling typed in full is submitted as typed.
                                if let Entry::Skill(index) = entry
                                    && matches!(self.resolve(&self.draft), Resolved::Skill(skill, "")
                                        if std::ptr::eq(skill, &self.catalog.skills[index]))
                                {
                                    return Some(Action::Preview(self.draft.clone()));
                                }
                                let name = self.name(entry);
                                // A unique read-only extension panel may appear twice under its
                                // singular/plural aliases. Never auto-run a fuzzy action or skill.
                                let panel_only = name == "/plugins" && !draft_has_space
                                    && self.candidates().iter().all(|candidate| matches!(candidate,
                                        Entry::Builtin(i) if matches!(self.commands()[*i].0,
                                            Command::Local("/plugins" | "/plugin"))));
                                (name == self.draft || panel_only).then_some(match entry {
                                    Entry::Builtin(_) if name.contains(' ') || name == "/verbose" => Action::Preview(name),
                                    Entry::Builtin(index) => Action::Run(self.commands()[index].0),
                                    Entry::Custom(_) | Entry::Skill(_) | Entry::Subcommand(_, _) => Action::Preview(name),
                                })
                            }),
                        Some(Menu::Mention { query, .. }) if key.code == KeyCode::Enter => {
                            let exact = self.mentions(query).get(self.selected).is_some_and(
                                |(label, _)| label.strip_prefix('@') == Some(query.as_str()),
                            );
                            exact.then(|| Action::Preview(self.draft.clone()))
                        }
                        _ => None,
                    };
                if let Some(action) = confirmed {
                    self.remember();
                    self.draft.clear();
                    self.selected = 0;
                    self.completed = false;
                    self.menu_navigated = false;
                    return action;
                }
                self.menu_navigated = false;
                self.complete_slash(self.selected, key.code == KeyCode::Tab || needs_arg);
            }
            KeyCode::Up | KeyCode::Down if self.draft.contains('\n') && self.history_at.is_none() => {
                let start = self.draft[..self.cursor].rfind('\n').map_or(0, |i| i + 1);
                let col = self.draft[start..self.cursor].width();
                let dest = if key.code == KeyCode::Up {
                    start.checked_sub(1).map(|end| self.draft[..end].rfind('\n').map_or(0, |i| i + 1))
                } else {
                    self.draft[self.cursor..].find('\n').map(|i| self.cursor + i + 1)
                };
                if let Some(line) = dest {
                    let text = self.draft[line..].split('\n').next().unwrap_or_default();
                    self.cursor = line + plain_byte_at_visual_col(text, usize::MAX, 0, col);
                }
            }
            KeyCode::Up | KeyCode::Down if !self.history.is_empty() => {
                if key.code == KeyCode::Up {
                    if self.history_at.is_none() { self.saved_draft = self.draft.clone(); }
                    self.history_at = Some(self.history_at.unwrap_or(self.history.len()).saturating_sub(1));
                } else if let Some(i) = self.history_at {
                    self.history_at = (i + 1 < self.history.len()).then_some(i + 1);
                } else { return Action::None; }
                self.draft = self.history_at.map_or_else(|| self.saved_draft.clone(), |i| self.history[i].clone());
                self.cursor = self.draft.len();
                self.completed = false;
            }
            KeyCode::Enter => {
                let was_completed = self.completed;
                self.selected = 0;
                self.completed = false;
                self.menu_navigated = false;
                if let Some((command, argument)) = self.parse(&self.draft)
                    && argument.is_empty()
                {
                    if command_requires_arg(command) {
                        let (name, _) = split(&self.draft);
                        let draft = format!("{name} ");
                        self.fill_draft(draft);
                        return Action::None;
                    }
                    if was_completed {
                        self.remember();
                        self.draft.clear();
                        return Action::Run(command);
                    }
                }
                self.remember();
                return Action::Preview(std::mem::take(&mut self.draft));
            }
            KeyCode::Char('?')
                if self.live
                    && self.draft.is_empty()
                    && !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                return Action::CheatSheet;
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::ALT) && !c.is_control() => {
                if self.draft.len() + c.len_utf8() <= 65_536 {
                    self.draft.insert(self.cursor, c);
                    self.cursor += c.len_utf8();
                }
                self.selected = 0;
                self.completed = false;
                self.menu_navigated = false;
                self.dismissed = false;
            }
            _ => (),
        }
        Action::None
    }
}
