use super::*;

pub(super) const MCP_TITLE: &str = "MCP Servers";
pub(super) const MCP_KEYS: &str = "↑/↓ Navigate  enter Actions  esc Exit";
pub(super) const MCP_EMPTY: &str = "No MCP servers configured.";

#[derive(Clone, Debug, PartialEq)]
pub(super) enum McpView {
    Loading,
    List,
    Actions {
        row: usize,
    },
    /// The configuration could not be read; the message stays in the panel
    /// until Esc so a broken file never reads as "nothing configured".
    Failed(String),
}

/// `/mcps` and `/mcp`: a transient list drawn in the menu area like the
/// pickers. Rows arrive typed from `mcp::panel_rows` and are shown as they
/// are; the panel lists tool names and switches servers but never calls a tool.
pub(super) struct McpPanel {
    pub(super) runtime: tokio::runtime::Handle,
    pub(super) path: std::path::PathBuf,
    /// Plan mode reads the configuration without starting servers or writing.
    pub(super) plan: bool,
    pub(super) rows: Vec<crate::mcp::McpRow>,
    pub(super) task: Option<tokio::task::JoinHandle<crate::Result<Vec<crate::mcp::McpRow>>>>,
    pub(super) started: std::time::Instant,
    pub(super) view: McpView,
    pub(super) query: String,
    pub(super) focus: Option<String>,
    pub(super) notice: Option<String>,
}

impl Drop for McpPanel {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

impl McpPanel {
    pub(super) fn open(runtime: tokio::runtime::Handle, path: std::path::PathBuf, plan: bool) -> Self {
        let mut panel = Self {
            runtime,
            path,
            plan,
            rows: Vec::new(),
            task: None,
            started: std::time::Instant::now(),
            view: McpView::Loading,
            query: String::new(),
            focus: None,
            notice: None,
        };
        panel.reload();
        panel
    }

    pub(super) fn reload(&mut self) {
        if let Some(previous) = self.task.take() {
            previous.abort();
        }
        let path = self.path.clone();
        let discover = !self.plan;
        self.task = Some(
            self.runtime
                .spawn(async move { crate::mcp::panel_rows(&path, discover).await }),
        );
        self.started = std::time::Instant::now();
        self.view = McpView::Loading;
    }

    pub(super) fn loading(&self) -> bool {
        self.view == McpView::Loading
    }

    pub(super) fn matches(&self) -> Vec<usize> {
        let query = self.query.to_lowercase();
        self.rows
            .iter()
            .enumerate()
            .filter(|(_, row)| {
                query.is_empty()
                    || row.name.to_lowercase().contains(&query)
                    || row
                        .tools
                        .iter()
                        .any(|tool| tool.to_lowercase().contains(&query))
            })
            .map(|(index, _)| index)
            .collect()
    }

    pub(super) fn brief(row: &crate::mcp::McpRow) -> String {
        if row.tools.is_empty() {
            row.status.clone()
        } else {
            crate::t!("{} 工具", row.tools.len())
        }
    }

    pub(super) fn actions(&self, row: usize) -> (Vec<(String, String)>, Option<usize>) {
        let mut entries: Vec<(String, String)> = self.rows[row]
            .tools
            .iter()
            .map(|tool| (tool.clone(), String::new()))
            .collect();
        let mut switch = None;
        if !self.plan
            && let Some(enabled) = self.rows[row].enabled
        {
            switch = Some(entries.len());
            entries.push((
                crate::i18n::text(if enabled {
                    "禁用服务"
                } else {
                    "启用服务"
                })
                .to_owned(),
                crate::i18n::text("后续轮次生效").to_owned(),
            ));
        }
        entries.push((
            crate::i18n::text("返回").to_owned(),
            crate::i18n::text("返回列表").to_owned(),
        ));
        (entries, switch)
    }

    pub(super) fn entries(&self) -> Vec<(String, String)> {
        match &self.view {
            McpView::Loading | McpView::Failed(_) => Vec::new(),
            McpView::List if self.rows.is_empty() && self.query.is_empty() => {
                vec![(crate::i18n::text(MCP_EMPTY).to_owned(), String::new())]
            }
            McpView::List => self
                .matches()
                .into_iter()
                .map(|index| {
                    let row = &self.rows[index];
                    (row.name.clone(), Self::brief(row))
                })
                .collect(),
            McpView::Actions { row } => self.actions(*row).0,
        }
    }

    pub(super) fn insert(&mut self, text: &str) {
        if self.view != McpView::List {
            return;
        }
        self.query.extend(
            text.chars()
                .filter(|c| !c.is_control())
                .take(64usize.saturating_sub(self.query.chars().count())),
        );
    }

    /// Whether `insert` would change the filter: the selection resets only then.
    fn inserts(&self, text: &str) -> bool {
        self.view == McpView::List
            && text
                .chars()
                .any(|c| !c.is_control() && self.query.chars().count() < 64)
    }

    pub(super) fn hint(
        &self,
        entries: &[(String, String)],
        start: usize,
        end: usize,
        height: u16,
        selected: usize,
    ) -> String {
        let query = if self.query.is_empty() {
            String::new()
        } else {
            format!(" [{}]", self.query)
        };
        let hint = match &self.view {
            McpView::Loading => {
                let elapsed = self.started.elapsed();
                crate::i18n::render(
                    "{MCP_TITLE} · 正在发现 MCP 工具 {} {}s · esc Exit",
                    &[&spinner(elapsed), &elapsed.as_secs()],
                    &[("MCP_TITLE", &MCP_TITLE)],
                )
            }
            McpView::Failed(message) => crate::t!(
                "{MCP_TITLE} · 读取 MCP 配置失败：{message} · esc Exit",
                MCP_TITLE = MCP_TITLE,
                message = message
            ),
            McpView::List if self.rows.is_empty() && self.query.is_empty() && height == 0 => {
                format!("{MCP_EMPTY} · esc Exit")
            }
            McpView::List if self.rows.is_empty() && self.query.is_empty() => {
                format!("{MCP_TITLE} · {MCP_KEYS}")
            }
            McpView::List if entries.is_empty() => crate::t!(
                "{MCP_TITLE}{query} · 无匹配 · esc Exit",
                MCP_TITLE = MCP_TITLE,
                query = query
            ),
            McpView::List if height == 0 => format!("[{}] · {MCP_KEYS}", entries[selected].0),
            McpView::List => format!(
                "{MCP_TITLE}{query} [{start}-{end}/{}] · {MCP_KEYS}",
                entries.len()
            ),
            McpView::Actions { .. } if height == 0 => {
                format!("[{}] · esc Go Back", entries[selected].0)
            }
            McpView::Actions { row } => self.rows.get(*row).map_or_else(
                || MCP_TITLE.to_owned(),
                |row| {
                    format!(
                        "{} · {}  ↑/↓ Navigate  enter Select  esc Go Back",
                        row.name,
                        Self::brief(row)
                    )
                },
            ),
        };
        match &self.notice {
            Some(notice) => format!("{notice} · {hint}"),
            None => hint,
        }
    }

    pub(super) fn key(&mut self, key: KeyEvent, selected: &mut usize) -> Outcome {
        if key.kind == KeyEventKind::Release
            || (key.kind == KeyEventKind::Repeat && key.code == KeyCode::Enter)
        {
            return Outcome::Keep;
        }
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        if control && key.code == KeyCode::Char('c') {
            return Outcome::Cancel;
        }
        if matches!(self.view, McpView::Failed(_)) {
            return if key.code == KeyCode::Esc {
                Outcome::Cancel
            } else {
                Outcome::Keep
            };
        }
        self.notice = None;
        let entries = self.entries();
        let count = entries.len();
        match key.code {
            KeyCode::Esc => match &self.view {
                McpView::Actions { row } => self.back(*row, selected),
                _ => return Outcome::Cancel,
            },
            KeyCode::Enter => match self.view {
                McpView::List => {
                    if let Some(&row) = self.matches().get(*selected) {
                        self.view = McpView::Actions { row };
                        *selected = 0;
                    }
                }
                McpView::Actions { row } => {
                    let (actions, switch) = self.actions(row);
                    if Some(*selected) == switch {
                        self.switch(row, selected);
                    } else if *selected + 1 == actions.len() {
                        self.back(row, selected);
                    }
                }
                McpView::Loading | McpView::Failed(_) => (),
            },
            // An empty filter cannot change; keep the selection.
            KeyCode::Char('u') if control && self.view == McpView::List && !self.query.is_empty() => {
                self.query.clear();
                *selected = 0;
            }
            KeyCode::Backspace if self.view == McpView::List && !self.query.is_empty() => {
                pop_grapheme(&mut self.query);
                *selected = 0;
            }
            KeyCode::Up | KeyCode::Down if count > 0 => {
                *selected = (*selected
                    + if key.code == KeyCode::Up {
                        count - 1
                    } else {
                        1
                    })
                    % count;
            }
            KeyCode::PageUp | KeyCode::PageDown if count > 0 => {
                let size = page_size(terminal::size().map_or(24, |(_, rows)| rows));
                let pages = count.div_ceil(size);
                // A single-page list has nowhere to page to; keep the selection.
                if pages <= 1 {
                    return Outcome::Keep;
                }
                let step = if key.code == KeyCode::PageUp {
                    pages - 1
                } else {
                    1
                };
                *selected = ((*selected / size + step) % pages) * size;
            }
            KeyCode::Char(c)
                if self.view == McpView::List
                    && !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    && !c.is_control() =>
            {
                let inserted = self.inserts(&c.to_string());
                self.insert(&c.to_string());
                if inserted {
                    *selected = 0;
                }
            }
            _ => (),
        }
        Outcome::Keep
    }

    pub(super) fn back(&mut self, row: usize, selected: &mut usize) {
        self.view = McpView::List;
        *selected = self
            .matches()
            .iter()
            .position(|&index| index == row)
            .unwrap_or(0);
    }

    pub(super) fn switch(&mut self, row: usize, selected: &mut usize) {
        let Some(row) = self.rows.get(row) else {
            return;
        };
        let Some(enabled) = row.enabled.map(|enabled| !enabled) else {
            return;
        };
        let name = row.name.clone();
        match crate::mcp::set_enabled(&self.path, &name, enabled) {
            Ok(()) => {
                let verb = crate::i18n::text(if enabled { "启用" } else { "禁用" });
                self.notice = Some(crate::i18n::render(
                    "已{} {name}",
                    &[&verb],
                    &[("name", &name)],
                ));
                self.focus = Some(name);
                *selected = 0;
                self.reload();
            }
            Err(error) => self.notice = Some(crate::t!("修改失败：{error}", error = error)),
        }
    }

    pub(super) fn poll(&mut self, selected: &mut usize) -> bool {
        if !self.loading() || !self.task.as_ref().is_some_and(|task| task.is_finished()) {
            return false;
        }
        let task = self.task.take().unwrap();
        match self.runtime.block_on(task) {
            Ok(Ok(rows)) => {
                self.rows = rows;
                self.view = McpView::List;
                let focus = self.focus.take();
                *selected = self
                    .matches()
                    .iter()
                    .position(|&index| Some(&self.rows[index].name) == focus.as_ref())
                    .unwrap_or(0);
            }
            Ok(Err(error)) => self.view = McpView::Failed(error.to_string()),
            Err(error) => self.view = McpView::Failed(error.to_string()),
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn panel(rows: Vec<crate::mcp::McpRow>) -> (McpPanel, usize) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let handle = runtime.handle().clone();
        drop(runtime);
        (
            McpPanel {
                runtime: handle,
                path: std::path::PathBuf::new(),
                plan: true,
                rows,
                task: None,
                started: std::time::Instant::now(),
                view: McpView::List,
                query: String::new(),
                focus: None,
                notice: None,
            },
            0,
        )
    }

    fn row(name: &str, tool: &str) -> crate::mcp::McpRow {
        crate::mcp::McpRow {
            name: name.to_owned(),
            status: String::new(),
            tools: vec![tool.to_owned()],
            enabled: None,
        }
    }

    fn chars(n: usize, c: char) -> String {
        std::iter::repeat_n(c, n).collect()
    }

    #[test]
    fn tri15_character_past_the_limit_keeps_the_selection() {
        let tool = chars(64, 'a');
        let (mut panel, mut selected) = panel(vec![row("one", &tool), row("two", &tool)]);
        panel.insert(&chars(64, 'a'));
        assert_eq!(panel.matches(), [0, 1]);
        assert!(matches!(panel.key(press(KeyCode::Down), &mut selected), Outcome::Keep));
        assert_eq!(selected, 1);

        for c in ['b', 'a'] {
            assert!(matches!(
                panel.key(press(KeyCode::Char(c)), &mut selected),
                Outcome::Keep
            ));
            assert_eq!(panel.query, tool, "the 65th character is dropped");
            assert_eq!(selected, 1, "an ignored character keeps the selection");
            assert_eq!(panel.matches(), [0, 1]);
        }
    }

    #[test]
    fn tri15_deleting_from_an_empty_filter_keeps_the_selection() {
        let (mut panel, mut selected) = panel(vec![row("one", "x"), row("two", "y")]);
        assert!(matches!(panel.key(press(KeyCode::Down), &mut selected), Outcome::Keep));
        assert_eq!(selected, 1);

        assert!(matches!(panel.key(press(KeyCode::Backspace), &mut selected), Outcome::Keep));
        assert!(panel.query.is_empty());
        assert_eq!(selected, 1, "backspace on an empty filter keeps the selection");
        assert_eq!(panel.matches(), [0, 1]);

        assert!(matches!(
            panel.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL), &mut selected),
            Outcome::Keep
        ));
        assert!(panel.query.is_empty());
        assert_eq!(selected, 1, "ctrl+u on an empty filter keeps the selection");
        assert_eq!(panel.matches(), [0, 1]);
    }

    #[test]
    fn tri15_control_character_keeps_the_selection() {
        let (mut panel, mut selected) = panel(vec![row("one", "x"), row("two", "y")]);
        assert!(matches!(panel.key(press(KeyCode::Down), &mut selected), Outcome::Keep));
        assert!(matches!(panel.key(press(KeyCode::Tab), &mut selected), Outcome::Keep));
        assert!(panel.query.is_empty());
        assert_eq!(selected, 1);
    }

    #[test]
    fn tri15_accepted_character_still_resets_the_selection() {
        let (mut panel, mut selected) = panel(vec![row("one", "x"), row("two", "y")]);
        assert!(matches!(panel.key(press(KeyCode::Down), &mut selected), Outcome::Keep));
        assert!(matches!(panel.key(press(KeyCode::Char('y')), &mut selected), Outcome::Keep));
        assert_eq!(panel.query, "y");
        assert_eq!(selected, 0);
        assert_eq!(panel.matches(), [1]);

        assert!(matches!(panel.key(press(KeyCode::Char('b')), &mut selected), Outcome::Keep));
        assert_eq!(panel.matches(), Vec::<usize>::new(), "an unmatched filter hides every row");
        assert_eq!(selected, 0);

        panel.query = "y".to_owned();
        selected = 1;
        assert!(matches!(
            panel.key(press(KeyCode::Backspace), &mut selected),
            Outcome::Keep
        ));
        assert!(panel.query.is_empty());
        assert_eq!(selected, 0, "backspace still resets the selection");

        selected = 1;
        assert!(matches!(
            panel.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL), &mut selected),
            Outcome::Keep
        ));
        assert_eq!(selected, 1, "clearing an unchanged empty filter keeps the selection");
        assert!(matches!(
            panel.key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::CONTROL), &mut selected),
            Outcome::Keep
        ));
        assert!(panel.query.is_empty() && selected == 1, "ctrl keys never filter");

        let repeat = KeyEvent::new_with_kind(KeyCode::Char('q'), KeyModifiers::NONE, KeyEventKind::Repeat);
        assert!(matches!(panel.key(repeat, &mut selected), Outcome::Keep));
        assert_eq!(panel.query, "q");
    }

    #[test]
    fn tri15_single_page_paging_keeps_the_selection() {
        let (mut panel, mut selected) = panel(vec![row("one", "x"), row("two", "y")]);
        assert!(matches!(panel.key(press(KeyCode::Down), &mut selected), Outcome::Keep));
        assert_eq!(selected, 1);
        for code in [KeyCode::PageDown, KeyCode::PageUp] {
            assert!(matches!(panel.key(press(code), &mut selected), Outcome::Keep));
            assert_eq!(selected, 1, "a single-page list has nowhere to page to");
        }
    }
}

#[cfg(test)]
#[tokio::test]
async fn round46_reload_cancels_superseded_task() {
    let dir = std::env::temp_dir().join(format!("panel46-{}",std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("missing.json");
    let mut panel = McpPanel::open(tokio::runtime::Handle::current(),path.clone(),true);
    assert!(panel.task.take().unwrap().await.unwrap().unwrap().is_empty());
    std::fs::write(&path, "{").unwrap();
    panel.reload();
    assert!(panel.task.take().unwrap().await.unwrap().is_err());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "{");
    std::fs::remove_file(&path).unwrap();
    for _ in 0..3 {
        let task = tokio::spawn(std::future::pending());
        let handle = task.abort_handle();
        panel.task = Some(task);
        panel.reload();
        tokio::task::yield_now().await;
        assert!(handle.is_finished());
        assert!(panel.loading());
        panel.task.take().unwrap().abort();
    }
    let task = tokio::spawn(std::future::pending());
    let handle = task.abort_handle();
    panel.task = Some(task);
    drop(panel);
    tokio::task::yield_now().await;
    assert!(handle.is_finished());
    std::fs::remove_dir(dir).unwrap();
}
