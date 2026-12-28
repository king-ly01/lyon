use super::{
    KeyCode, KeyEvent, KeyModifiers, Path, Result, Scope, UnicodeWidthStr, clip, clip_tail,
    connect::Field, safe,
};
use crate::permissions::{Level, rules};

const TABS: [Level; 3] = [Level::Allow, Level::Deny, Level::Ask];

pub(super) fn local(zh: &'static str, en: &'static str) -> &'static str {
    match crate::i18n::current() {
        crate::i18n::Lang::ZhCn | crate::i18n::Lang::ZhTw => zh,
        _ => en,
    }
}

enum Form {
    Edit { old: Option<String>, input: Field },
    Delete(String),
}

pub(super) enum Next {
    Stay,
    Back,
    Auto,
    Advanced,
}

pub(super) struct Book {
    tab: usize,
    items: Vec<String>,
    form: Option<Form>,
    cursor: usize,
    message: Option<String>,
}

impl Book {
    pub(super) fn open(root: Option<&Path>) -> Self {
        let mut book = Self {
            tab: 0,
            items: vec![],
            form: None,
            cursor: 1,
            message: None,
        };
        book.reload(root);
        book
    }

    fn reload(&mut self, root: Option<&Path>) {
        self.items = rules::list(root, TABS[self.tab]).unwrap_or_else(|e| {
            self.message = Some(e.to_string());
            vec![]
        });
    }

    pub(super) fn rows(&self, auto: bool) -> Vec<(String, String)> {
        match &self.form {
            Some(Form::Edit { input, .. }) => {
                return vec![
                    (
                        local("输入规则", "Rule").into(),
                        format!(
                            "{}▏{}",
                            safe(&input.text[..input.cursor]),
                            safe(&input.text[input.cursor..])
                        ),
                    ),
                    ("action(target)".into(), "command(git status) · command_prefix(git status)".into()),
                ];
            }
            Some(Form::Delete(rule)) => {
                return vec![(local("确认删除？", "Delete?").into(), safe(rule))];
            }
            None => (),
        }
        let tabs = TABS
            .iter()
            .enumerate()
            .map(|(i, level)| {
                if i == self.tab {
                    format!("[{}list: {}]", level.label(), self.items.len())
                } else {
                    format!("{}list", level.label())
                }
            })
            .collect::<Vec<_>>()
            .join("  ");
        let mut rows = vec![
            (
                crate::permissions::auto_label(auto).into(),
                "Enter · ON/OFF".into(),
            ),
            (tabs, "←/→".into()),
        ];
        rows.extend(self.items.iter().map(|item| (safe(item), String::new())));
        rows.push((
            local("+ 添加规则", "+ Add rule").into(),
            "a · action(target)".into(),
        ));
        rows.push((
            local("高级设置", "Advanced").into(),
            "mode · read · write · shell · web · mcp · sandbox".into(),
        ));
        rows
    }

    pub(super) fn hint(&self, scope: Scope, width: usize) -> String {
        if let Some(msg) = &self.message {
            return safe(msg);
        }
        if let Some(Form::Edit { input, .. }) = &self.form {
            let prefix = format!("{} · {} · Enter ↵  ", scope.name(), TABS[self.tab].label());
            let room = width.saturating_sub(prefix.width() + 1);
            let before = safe(&input.text[..input.cursor]);
            let after = safe(&input.text[input.cursor..]);
            let left = clip_tail(&before, room.saturating_sub(after.width().min(room / 2)));
            return format!(
                "{prefix}{left}▏{}",
                clip(&after, room.saturating_sub(left.width()))
            );
        }
        let keys = if self.form.is_some() {
            local("Enter 删除 · Esc 取消", "Enter delete · Esc cancel")
        } else {
            local(
                "←→ 切换 · a 添加 · e 编辑 · d 删除 · Esc 返回",
                "←→ tabs · a add · e edit · d delete · Esc back",
            )
        };
        format!("{} · {} · {keys}", scope.name(), TABS[self.tab].label())
    }

    pub(super) fn insert(&mut self, text: &str) {
        if let Some(Form::Edit { input, .. }) = &mut self.form {
            if text.chars().any(char::is_control) || input.text.len() + text.len() > 8192 {
                self.message = Some(local("仅支持单行规则", "Single-line rules only").into());
            } else {
                input.text.insert_str(input.cursor, text);
                input.cursor += text.len();
                input.align_cursor();
                self.message = None;
            }
        }
    }

    fn save(&mut self, root: Option<&Path>) -> Result<()> {
        let (old, new) = match &self.form {
            Some(Form::Edit { old, input }) => (old.as_deref(), Some(input.text.as_str())),
            Some(Form::Delete(rule)) => (Some(rule.as_str()), None),
            None => return Ok(()),
        };
        let saved = new.map(rules::parse).transpose()?;
        rules::change(root, TABS[self.tab], old, saved.as_deref())?;
        self.message = Some(
            if root.is_some_and(|p| !crate::permissions::trusted(p).unwrap_or(false))
                && self.tab == 0
                && saved.is_some()
            {
                local(
                    "项目未信任 · 允许规则需 /trust allow 才生效",
                    "Untrusted project · allow rules require /trust allow",
                )
            } else {
                local("已保存 · 下次调用生效", "Saved · applies to next call")
            }
            .into(),
        );
        self.reload(root);
        if let Some(saved) = saved
            && let Ok(i) = self.items.binary_search(&saved)
        {
            self.cursor = i + 2;
        }
        Ok(())
    }

    pub(super) fn key(&mut self, key: KeyEvent, selected: &mut usize, root: Option<&Path>) -> Next {
        use KeyCode::*;
        self.message = None;
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && key.code == Char('u')
            && let Some(Form::Edit { input, .. }) = &mut self.form
        {
            input.delete_before_cursor();
            return Next::Stay;
        }
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return Next::Stay;
        }
        if self.form.is_some() {
            match key.code {
                Esc => (),
                Enter => {
                    if let Err(e) = self.save(root) {
                        self.message = Some(e.to_string());
                        return Next::Stay;
                    }
                }
                Backspace | Delete | Left | Right | Home | End => {
                    if let Some(Form::Edit { input, .. }) = &mut self.form {
                        match key.code {
                            Backspace => input.backspace(),
                            Delete => input.delete(),
                            Left => input.left(),
                            Right => input.right(),
                            Home => input.cursor = 0,
                            End => input.cursor = input.text.len(),
                            _ => unreachable!(),
                        }
                    }
                    return Next::Stay;
                }
                Char(c) => {
                    self.insert(&c.to_string());
                    return Next::Stay;
                }
                _ => return Next::Stay,
            }
            self.form = None;
            *selected = self.cursor.min(self.items.len() + 3);
            return Next::Stay;
        }
        let n = self.items.len();
        let item = selected.checked_sub(2).and_then(|i| self.items.get(i));
        match key.code {
            Esc => return Next::Back,
            Left | Right | Tab => {
                self.tab = (self.tab + if key.code == Left { 2 } else { 1 }) % 3;
                self.reload(root);
                *selected = 1;
            }
            Up => *selected = (*selected + n + 3) % (n + 4),
            Down => *selected = (*selected + 1) % (n + 4),
            PageDown => *selected = (*selected + 6).min(n + 3),
            PageUp => *selected = selected.saturating_sub(6),
            Enter if *selected == 0 => return Next::Auto,
            Enter if *selected == n + 3 => return Next::Advanced,
            Enter if *selected == 1 && n > 0 => *selected = 2,
            Char('a') | Enter if item.is_none() || key.code == Char('a') => {
                self.form = Some(Form::Edit {
                    old: None,
                    input: Field::default(),
                })
            }
            Enter | Char('e') => {
                if let Some(rule) = item {
                    self.form = Some(Form::Edit {
                        old: Some(rule.clone()),
                        input: Field::new(rule),
                    });
                }
            }
            Char('d') | Delete | Backspace => {
                if let Some(rule) = item {
                    self.form = Some(Form::Delete(rule.clone()));
                }
            }
            _ => (),
        }
        if self.form.is_some() {
            self.cursor = *selected;
            *selected = 0;
        }
        Next::Stay
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits_preserve_the_original_until_a_valid_confirmation() {
        use KeyCode::*;
        let root = super::super::tests::permissions_root("book");
        let dir = Some(root.as_path());
        let mut book = Book::open(dir);
        let mut row = 1;
        let press = |book: &mut Book, row: &mut usize, code| {
            book.key(KeyEvent::new(code, KeyModifiers::NONE), row, dir);
        };
        press(&mut book, &mut row, Right);
        press(&mut book, &mut row, Char('a'));
        book.insert("command(echo 甲)");
        press(&mut book, &mut row, Enter);
        assert_eq!(row, 2);
        for code in [
            Char('e'),
            Left,
            Backspace,
            Char('乙'),
            End,
            Backspace,
            Enter,
        ] {
            press(&mut book, &mut row, code);
        }
        assert!(book.message.is_some());
        assert_eq!(rules::list(dir, Level::Deny).unwrap(), ["command(echo 甲)"]);
        book.insert(")");
        for code in [Enter, Char('d'), Esc] {
            press(&mut book, &mut row, code);
        }
        assert_eq!(rules::list(dir, Level::Deny).unwrap(), ["command(echo 乙)"]);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cancelling_add_restores_the_advanced_row() {
        use KeyCode::*;
        let mut book = Book {
            tab: 0,
            items: vec!["command(echo)".into()],
            form: None,
            cursor: 4,
            message: None,
        };
        let mut row = 4;
        let press = |book: &mut Book, row: &mut usize, code| {
            book.key(KeyEvent::new(code, KeyModifiers::NONE), row, None);
        };
        press(&mut book, &mut row, Char('a'));
        assert_eq!(row, 0);
        press(&mut book, &mut row, Esc);
        assert!(book.form.is_none());
        assert_eq!(row, 4);
    }

    #[test]
    fn prefix_rules_enter_through_the_editor_as_plain_words_only() {
        use KeyCode::*;
        let root = super::super::tests::permissions_root("book-prefix");
        let dir = Some(root.as_path());
        let mut book = Book::open(dir);
        let mut row = 1;
        let press = |book: &mut Book, row: &mut usize, code, modifiers| {
            book.key(KeyEvent::new(code, modifiers), row, dir);
        };
        // The editor names both forms of a shell rule.
        press(&mut book, &mut row, Char('a'), KeyModifiers::NONE);
        assert!(book.rows(false).contains(&(
            "action(target)".into(),
            "command(git status) · command_prefix(git status)".into()
        )));
        // A compound prefix is refused with the reason and nothing is saved.
        book.insert("command_prefix(git status; rm -rf /)");
        press(&mut book, &mut row, Enter, KeyModifiers::NONE);
        assert!(
            book.message
                .as_deref()
                .is_some_and(|m| m.contains("command_prefix(words)")),
            "{:?}",
            book.message
        );
        assert!(rules::list(dir, Level::Allow).unwrap().is_empty());
        // A plain prefix is saved in canonical form; the project is untrusted, so the
        // allow list says so.
        press(&mut book, &mut row, Char('u'), KeyModifiers::CONTROL);
        book.insert("command_prefix(  git   status )");
        press(&mut book, &mut row, Enter, KeyModifiers::NONE);
        assert_eq!(
            rules::list(dir, Level::Allow).unwrap(),
            ["command_prefix(git status)"]
        );
        assert!(
            book.message.as_deref().is_some_and(|m| m.contains("/trust allow")),
            "{:?}",
            book.message
        );
        assert_eq!(row, 2);
        // The deny list takes one without the trust remark.
        press(&mut book, &mut row, Right, KeyModifiers::NONE);
        press(&mut book, &mut row, Char('a'), KeyModifiers::NONE);
        book.insert("command_prefix(git push)");
        press(&mut book, &mut row, Enter, KeyModifiers::NONE);
        assert_eq!(
            rules::list(dir, Level::Deny).unwrap(),
            ["command_prefix(git push)"]
        );
        assert_eq!(row, 2);
        std::fs::remove_dir_all(root).unwrap();
    }

    fn edit_book(text: &str) -> Book {
        Book {
            tab: 0,
            items: vec![],
            form: Some(Form::Edit {
                old: None,
                input: Field::new(text),
            }),
            cursor: 0,
            message: None,
        }
    }

    fn field_text(book: &Book) -> &str {
        match &book.form {
            Some(Form::Edit { input, .. }) => input.text.as_str(),
            _ => panic!("expected edit form"),
        }
    }

    #[test]
    fn lyon_rule_grapheme_25_zwj_insert_realigns_before_delete() {
        use KeyCode::*;
        let mut row = 0;
        let mut book = edit_book("👩⚕️");
        book.key(KeyEvent::new(Left, KeyModifiers::NONE), &mut row, None);
        let Some(Form::Edit { input, .. }) = &book.form else { panic!("expected edit form") };
        assert_eq!(input.cursor, "👩".len(), "cursor sits between the two graphemes");

        book.key(KeyEvent::new(Char('\u{200d}'), KeyModifiers::NONE), &mut row, None);
        let Some(Form::Edit { input, .. }) = &book.form else { panic!("expected edit form") };
        assert_eq!(input.text, "👩\u{200d}⚕️");
        assert_eq!(
            input.cursor,
            input.text.len(),
            "inserting ZWJ joins the cluster and realigns the cursor past it"
        );

        book.key(KeyEvent::new(Delete, KeyModifiers::NONE), &mut row, None);
        assert_eq!(field_text(&book), "👩\u{200d}⚕️");
        book.key(KeyEvent::new(Backspace, KeyModifiers::NONE), &mut row, None);
        let Some(Form::Edit { input, .. }) = &book.form else { panic!("expected edit form") };
        assert_eq!((input.text.as_str(), input.cursor), ("", 0));
    }

    #[test]
    fn lyon_rule_grapheme_25_preserves_byte_limit_and_control_policy() {
        use KeyCode::*;
        let mut row = 0;
        let mut book = edit_book("");
        book.insert(&"a".repeat(8189));
        assert_eq!(field_text(&book).len(), 8189);
        assert!(book.message.is_none());
        book.insert("👩");
        assert_eq!(field_text(&book).len(), 8189, "multi-byte rule input over the limit is rejected whole");
        assert!(book.message.is_some());
        book.insert("ab");
        assert_eq!(field_text(&book).len(), 8191);
        assert!(book.message.is_none());
        book.insert("z");
        assert_eq!(field_text(&book).len(), 8192);
        assert!(book.message.is_none());
        book.insert("q");
        assert_eq!(field_text(&book).len(), 8192);
        assert!(book.message.is_some());

        let mut book = edit_book("👩");
        book.key(KeyEvent::new(Char('\n'), KeyModifiers::NONE), &mut row, None);
        assert_eq!(field_text(&book), "👩");
        assert!(book.message.is_some());
        book.insert("a\u{7f}b");
        assert_eq!(field_text(&book), "👩");
        assert!(book.message.is_some());
        book.insert("\u{301}");
        assert_eq!(field_text(&book), "👩\u{301}");
        assert!(book.message.is_none());
    }
}
