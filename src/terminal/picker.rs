use super::*;

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Choice {
    pub(super) key: String,
    pub(super) label: String,
    pub(super) note: String,
    pub(super) search: String,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Pick {
    Session,
    Profile,
    Skill,
    Plugins,
    Language,
    Setting(&'static str, &'static str),
    View(&'static str),
    /// The tabbed `/help` panel: the open tab and the text of every tab, so
    /// Left/Right/Tab rebuild the rows without a second modal.
    Help {
        tab: HelpTab,
        tabs: [Vec<String>; 3],
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) enum HelpTab {
    #[default]
    General,
    Commands,
    Shortcuts,
}

impl HelpTab {
    const ALL: [Self; 3] = [Self::General, Self::Commands, Self::Shortcuts];

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::General => "general",
            Self::Commands => "commands",
            Self::Shortcuts => "shortcuts",
        }
    }

    pub(super) fn index(self) -> usize {
        Self::ALL.iter().position(|tab| *tab == self).unwrap_or(0)
    }

    /// The next tab in display order; `forward` is Right/Tab, otherwise Left.
    pub(super) fn step(self, forward: bool) -> Self {
        let length = Self::ALL.len();
        let offset = if forward { 1 } else { length - 1 };
        Self::ALL[(self.index() + offset) % length]
    }

    /// The tab bar with the open tab in brackets: `[general] commands shortcuts`.
    pub(super) fn strip(self) -> String {
        Self::ALL
            .iter()
            .map(|tab| {
                if *tab == self {
                    format!("[{}]", tab.name())
                } else {
                    tab.name().to_owned()
                }
            })
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// What `/pin` puts before a session's title in the picker and the listing.
pub(super) const PIN: &str = "\u{1f4cc} ";

#[derive(Debug, PartialEq)]
pub(super) struct Picker {
    pub(super) kind: Pick,
    pub(super) query: String,
    pub(super) subtitle: String,
    pub(super) items: Vec<Choice>,
}

impl Picker {
    pub(super) fn text(lines: impl IntoIterator<Item = String>) -> Vec<Choice> {
        lines
            .into_iter()
            .map(|line| Choice {
                key: String::new(),
                label: line,
                note: String::new(),
                ..Default::default()
            })
            .collect()
    }

    pub(super) fn setting(command: &'static str, title: &'static str, values: &[&str], current: &str) -> Self {
        Self {
            kind: Pick::Setting(command, title),
            query: String::new(),
            subtitle: String::new(),
            items: values
                .iter()
                .map(|&value| Choice {
                    key: value.into(),
                    label: value.into(),
                    note: if value == current {
                        crate::t!("当前").to_owned()
                    } else {
                        String::new()
                    },
                    ..Default::default()
                })
                .collect(),
        }
    }

    pub(super) fn view(title: &'static str, text: String) -> Self {
        Self {
            kind: Pick::View(title),
            query: String::new(),
            subtitle: String::new(),
            items: Self::text(text.lines().map(str::to_owned)),
        }
    }

    /// `/help`: the general, commands and shortcuts pages, opened on `tab`.
    pub(super) fn help(
        tab: HelpTab,
        general: Vec<String>,
        commands: Vec<String>,
        shortcuts: Vec<String>,
    ) -> Self {
        let mut picker = Self {
            kind: Pick::Help {
                tab,
                tabs: [general, commands, shortcuts],
            },
            query: String::new(),
            subtitle: String::new(),
            items: Vec::new(),
        };
        picker.show_tab(tab);
        picker
    }

    /// Shows one help tab from its first row.
    pub(super) fn show_tab(&mut self, tab: HelpTab) {
        if let Pick::Help { tab: at, tabs, .. } = &mut self.kind {
            *at = tab;
            self.items = Self::text(tabs[tab.index()].iter().cloned());
        }
    }

    /// The sessions in the store's order: a pinned one carries a pin before its title,
    /// the current one says so after it.
    #[cfg(test)]
    pub(super) fn sessions(
        list: Vec<(String, String)>,
        current: Option<&str>,
        pinned: &std::collections::BTreeSet<String>,
    ) -> Self {
        Self::sessions_with_running(list, current, pinned, &std::collections::HashSet::new())
    }

    #[cfg(test)]
    pub(super) fn sessions_with_running(
        list: Vec<(String, String)>,
        current: Option<&str>,
        pinned: &std::collections::BTreeSet<String>,
        running_ids: &std::collections::HashSet<String>,
    ) -> Self {
        let items = list
            .into_iter()
            .map(|(id, title)| {
                let title = safe(&title).replace(['\n', '\t'], " ");
                let mut label = String::new();
                if pinned.contains(&id) {
                    label.push_str(PIN);
                }
                label.push_str(&title);
                if running_ids.contains(&id) {
                    label.push_str(" · ● ");
                    label.push_str(crate::t!("运行中"));
                }
                if Some(id.as_str()) == current {
                    label.push_str(crate::t!(" · 当前"));
                }
                let note: String = id.chars().take(8).collect();
                Choice {
                    search: title,
                    key: id,
                    label,
                    note,
                }
            })
            .collect();
        Self {
            kind: Pick::Session,
            query: String::new(),
            subtitle: String::new(),
            items,
        }
    }

    pub(super) fn sessions_with_counts(
        list: Vec<(String, String, usize)>,
        current: Option<&str>,
        pinned: &std::collections::BTreeSet<String>,
        running_ids: &std::collections::HashSet<String>,
    ) -> Self {
        let items = list
            .into_iter()
            .map(|(id, title, msg_count)| {
                let title = safe(&title).replace(['\n', '\t'], " ");
                let mut label = String::new();
                if pinned.contains(&id) {
                    label.push_str(PIN);
                }
                label.push_str(&title);
                if running_ids.contains(&id) {
                    label.push_str(" · ● ");
                    label.push_str(crate::t!("运行中"));
                }
                if Some(id.as_str()) == current {
                    label.push_str(crate::t!(" · 当前"));
                }
                let short: String = id.chars().take(8).collect();
                let count_label = if msg_count == 0 {
                    crate::t!("空会话").to_owned()
                } else {
                    crate::t!("{count} 条消息", count = msg_count)
                };
                Choice {
                    key: id,
                    label,
                    note: format!("{count_label} · {short}"),
                    search: title,
                }
            })
            .collect();
        Self {
            kind: Pick::Session,
            query: String::new(),
            subtitle: String::new(),
            items,
        }
    }

    #[cfg(test)]
    pub(super) fn profiles(choices: Vec<(String, String)>, current: Option<&str>) -> Self {
        let items = choices
            .into_iter()
            .map(|(name, detail)| {
                let display_label = name
                    .split_once('/')
                    .map(|(_, model_id)| model_id.to_owned())
                    .unwrap_or_else(|| name.clone());
                let note = if Some(name.as_str()) == current {
                    crate::t!("[当前] {detail}", detail = detail)
                        .trim_end()
                        .to_owned()
                } else {
                    detail
                };
                Choice {
                    note,
                    label: display_label,
                    key: name,
                    search: String::new(),
                }
            })
            .collect();
        Self {
            kind: Pick::Profile,
            query: String::new(),
            subtitle: String::new(),
            items,
        }
    }

    pub(super) fn plugins_hub(items: Vec<Choice>) -> Self {
        Self {
            kind: Pick::Plugins,
            items,
            query: String::new(),
            subtitle: String::new(),
        }
    }

    pub(super) fn voice_source(current_source: &str) -> Self {
        Self {
            kind: Pick::Setting("/voice choose", "选择语音模型来源"),
            query: String::new(),
            subtitle: if crate::i18n::current() == crate::i18n::Lang::ZhCn {
                "外部模型统一在 /connect 中接入，接入后这里可直接查看并选用".into()
            } else {
                crate::t!("+ 前往 /connect 接入新的外部供应商/模型").into()
            },
            items: vec![
                Choice {
                    key: "local".into(),
                    label: crate::t!("本地原生小模型").into(),
                    note: format!(
                        "{} {} · SenseVoice-Small (156 MiB) / Whisper 99+",
                        if current_source.eq_ignore_ascii_case("local") { crate::t!("[当前]") } else { "" },
                        crate::t!("离线免费 · 零 API Key")
                    ),
                    ..Default::default()
                },
                Choice {
                    key: "external".into(),
                    label: crate::t!("外部云端语音模型（来自 /connect）").into(),
                    note: format!(
                        "{} {}",
                        if current_source.eq_ignore_ascii_case("external") { crate::t!("[当前]") } else { "" },
                        crate::t!("+ 前往 /connect 接入新的外部供应商/模型")
                    ),
                    ..Default::default()
                },
            ],
        }
    }

    pub(super) fn voice_local_models(current: &str) -> Self {
        Self {
            kind: Pick::Setting("/voice use-local", "选择本地原生语音小模型"),
            query: String::new(),
            subtitle: if crate::i18n::current() == crate::i18n::Lang::ZhCn {
                "选中未安装模型将自动从 Gitee / GitHub 镜像下载到共享目录，一次安装永久离线可用".into()
            } else {
                format!("{} · Gitee / GitHub · {}", crate::t!("将自动下载"), crate::t!("离线免费 · 零 API Key"))
            },
            items: crate::voice::NATIVE_MODELS
                .iter()
                .map(|spec| {
                    let installed = crate::voice::native_model_dir(spec.id).is_some()
                        && crate::voice::sherpa_bin_path().is_some();
                    let cur = if spec.id.eq_ignore_ascii_case(current) { crate::t!("[当前]") } else { "" };
                    let label = if crate::i18n::current() == crate::i18n::Lang::ZhCn {
                        spec.label
                    } else {
                        spec.label.split('（').next().unwrap_or(spec.label)
                    };
                    let st = if installed { crate::t!("已安装") } else { crate::t!("将自动下载") };
                    Choice {
                        key: spec.id.into(),
                        label: spec.id.into(),
                        note: format!("{cur} [{st} · ~{} MiB] {}", spec.size_mb, label),
                        ..Default::default()
                    }
                })
                .collect(),
        }
    }

    pub(super) fn voice_external_models(current_key: &str) -> Self {
        let mut choices = crate::profiles::picker_choices().unwrap_or_default();
        // Put voice/audio/whisper/transcribe/sensevoice/gemini/gpt-4o candidates first!
        choices.sort_by_key(|c| {
            let low = c.model.to_ascii_lowercase();
            let is_voice = low.contains("whisper")
                || low.contains("transcrib")
                || low.contains("sensevoice")
                || low.contains("audio")
                || low.contains("speech")
                || low.contains("paraformer")
                || low.contains("gemini")
                || low.contains("gpt-4o");
            (!is_voice, !c.ready)
        });
        let mut items: Vec<Choice> = choices
            .into_iter()
            .map(|c| {
                let cur = if c.key == current_key { crate::t!("[当前]") } else { "" };
                let avail = if c.ready { "✓" } else { "✗" };
                Choice {
                    key: c.key.clone(),
                    label: c.model,
                    note: format!("{cur} {} · {} · {avail}", c.profile, c.host),
                    search: c.key,
                }
            })
            .collect();
        items.push(Choice {
            key: "__connect__".into(),
            label: crate::t!("+ 前往 /connect 接入新的外部供应商/模型").into(),
            note: if crate::i18n::current() == crate::i18n::Lang::ZhCn {
                "所有外部模型统一在 /connect 接入，接完后回到 /voice model 即可选用".into()
            } else {
                "/connect → /voice model".into()
            },
            ..Default::default()
        });
        Self {
            kind: Pick::Setting("/voice use-external", "选择外部语音模型（来自 /connect）"),
            query: String::new(),
            subtitle: if crate::i18n::current() == crate::i18n::Lang::ZhCn {
                "仅展示 /connect 已接入的模型；外部不可用时自动回落本地原生小模型".into()
            } else {
                format!("/connect · {}", crate::t!("不可用时回落本地模型"))
            },
            items,
        }
    }

    pub(super) fn voice_languages(current: &str) -> Self {
        let cur = crate::voice::normalize_language(current);
        Self {
            kind: Pick::Setting("/voice lang", "语音识别语言"),
            query: String::new(),
            subtitle: if crate::i18n::current() == crate::i18n::Lang::ZhCn {
                "默认 auto 支持多国语言自动识别与中英混说；也可锁定指定语种".into()
            } else {
                format!("auto · {}", crate::t!("自动检测"))
            },
            items: crate::voice::VOICE_LANGUAGES
                .iter()
                .map(|&(code, desc)| {
                    let desc = if crate::i18n::current() == crate::i18n::Lang::ZhCn {
                        desc
                    } else {
                        match code {
                            "auto" => crate::t!("自动检测"),
                            "zh" => "简体中文",
                            "zh-TW" => "繁體中文",
                            _ => desc.split(" (").next().unwrap_or(desc),
                        }
                    };
                    Choice {
                        key: code.into(),
                        label: code.into(),
                        note: if code.eq_ignore_ascii_case(&cur) {
                            crate::t!("[当前] {detail}", detail = desc)
                        } else {
                            desc.into()
                        },
                        ..Default::default()
                    }
                })
                .collect(),
        }
    }

    pub(super) fn skills(list: Vec<crate::context::Skill>, query: String) -> Self {
        let items = list
            .into_iter()
            .map(|skill| {
                let badge = skill.source_badge();
                Choice {
                    key: skill.name.clone(),
                    label: skill.name,
                    note: format!(
                        "[{}] {}",
                        badge,
                        safe(&skill.description).replace(['\n', '\t'], " ")
                    ),
                    ..Default::default()
                }
            })
            .collect();
        Self {
            kind: Pick::Skill,
            query,
            subtitle: String::new(),
            items,
        }
    }

    pub(super) fn models(list: &[String]) -> Self {
        Self {
            kind: Pick::Profile,
            query: String::new(),
            subtitle: String::new(),
            items: list
                .iter()
                .map(|id| Choice {
                    key: id.clone(),
                    label: id.clone(),
                    note: String::new(),
                    ..Default::default()
                })
                .collect(),
        }
    }

    pub(super) fn providers() -> Self {
        Self {
            kind: Pick::Profile,
            query: String::new(),
            subtitle: String::new(),
            items: crate::profiles::PROVIDERS
                .iter()
                .map(|provider| {
                    let note = match provider.id {
                        "azure" | "azure-responses" => {
                            "https://<resource>.openai.azure.com".to_owned()
                        }
                        "bedrock" => crate::t!("输入 AWS 区域").to_owned(),
                        _ if provider.base_url.is_empty() => crate::t!("自定义地址").to_owned(),
                        _ => provider.base_url.to_owned(),
                    };
                    Choice {
                        key: provider.id.to_owned(),
                        label: crate::i18n::text(provider.label).to_owned(),
                        note,
                        ..Default::default()
                    }
                })
                .collect(),
        }
    }

    /// The 12 interface languages in menu order; the current one is noted.
    pub(super) fn languages(current: crate::i18n::Lang) -> Self {
        Self {
            kind: Pick::Language,
            query: String::new(),
            subtitle: String::new(),
            items: crate::i18n::ALL
                .iter()
                .map(|&lang| Choice {
                    key: lang.code().to_owned(),
                    label: lang.label(),
                    note: if lang == current {
                        crate::t!("当前").to_owned()
                    } else {
                        String::new()
                    },
                    ..Default::default()
                })
                .collect(),
        }
    }

    pub(super) fn matches(&self) -> Vec<usize> {
        let query = self.query.to_lowercase();
        if self.kind == Pick::Session
            && let Some(title) = query.strip_prefix("title:")
        {
            return self
                .items
                .iter()
                .enumerate()
                .filter_map(|(index, item)| {
                    item.search
                        .to_lowercase()
                        .contains(title.trim())
                        .then_some(index)
                })
                .collect();
        }
        if query.is_empty() {
            return (0..self.items.len()).collect();
        }
        let mut exact = Vec::new();
        let mut prefix = Vec::new();
        let mut label_contains = Vec::new();
        let mut other = Vec::new();
        for (index, choice) in self.items.iter().enumerate() {
            let label = choice.label.to_lowercase();
            if label == query {
                exact.push(index);
            } else if label.starts_with(&query) {
                prefix.push(index);
            } else if label.contains(&query) {
                label_contains.push(index);
            } else if choice.key.to_lowercase().contains(&query)
                || choice.note.to_lowercase().contains(&query)
                || choice.search.to_lowercase().contains(&query)
            {
                other.push(index);
            }
        }
        if self.kind == Pick::Profile {
            exact.sort_by_key(|&idx| self.items[idx].label != self.query);
        }
        exact.extend(prefix);
        exact.extend(label_contains);
        exact.extend(other);
        exact
    }

    pub(super) fn chosen(&self, selected: usize) -> Option<&Choice> {
        self.matches()
            .get(selected)
            .map(|&index| &self.items[index])
    }

    pub(super) fn entries(&self) -> Vec<(String, String)> {
        let matches = self.matches();
        if matches!(self.kind, Pick::View(_) | Pick::Help { .. }) {
            let width = usize::from(terminal::size().map_or(80, |(cols, _)| cols));
            return matches
                .into_iter()
                .flat_map(|index| {
                    let text = safe(&self.items[index].label).replace('\t', "    ");
                    if text.is_empty() {
                        vec![text]
                    } else {
                        cells(&text, width.saturating_sub(3).max(2))
                    }
                })
                .map(|label| (label, String::new()))
                .collect();
        }
        matches
            .into_iter()
            .map(|index| {
                let choice = &self.items[index];
                (choice.label.clone(), choice.note.clone())
            })
            .collect()
    }

    /// Whether typing edits the filter. The help panel takes no typing, as in
    /// agy: characters, Backspace and Ctrl+U leave its rows and cursor alone.
    pub(super) fn filters_typing(&self) -> bool {
        !matches!(self.kind, Pick::Help { .. })
    }

    pub(super) fn insert(&mut self, text: &str) {
        self.query.extend(
            text.chars()
                .filter(|c| !c.is_control())
                .take(64usize.saturating_sub(self.query.chars().count())),
        );
    }

    pub(super) fn command(&self, key: &str) -> String {
        match self.kind {
            Pick::Session => format!("/resume {key}"),
            Pick::Profile => format!("/models {key}"),
            Pick::Skill => format!("/skills {key}"),
            Pick::Plugins => key.to_owned(),
            Pick::Language => format!("/language {key}"),
            Pick::Setting(command, _) => format!("{command} {key}"),
            Pick::View(_) | Pick::Help { .. } => unreachable!(),
        }
    }

    pub(super) fn hint(
        &self,
        rows: &[(String, String)],
        start: usize,
        end: usize,
        height: u16,
        selected: usize,
    ) -> String {
        if let Pick::Help { tab, .. } = self.kind {
            let width =
                usize::from(terminal::size().map_or(80, |(cols, _)| cols)).saturating_sub(1);
            let row = if height == 0 {
                rows.get(selected).map(|row| row.0.as_str())
            } else {
                None
            };
            return help_hint(tab, row, width);
        }
        let query = if self.query.is_empty() {
            String::new()
        } else {
            format!(" [{}]", self.query)
        };
        let title: String = match self.kind {
            Pick::Session => crate::t!("恢复会话").to_owned(),
            Pick::Profile => {
                if self.subtitle.is_empty() {
                    crate::t!("选择模型").to_owned()
                } else {
                    format!("{} · {}", crate::t!("选择模型"), self.subtitle)
                }
            }
            Pick::Skill => crate::t!("选择技能").to_owned(),
            Pick::Plugins => crate::t!("插件与扩展检索中心（输入关键词过滤）").to_owned(),
            Pick::Language => crate::t!("Language · 选择界面语言").to_owned(),
            Pick::Setting(_, title) | Pick::View(title) => crate::i18n::text(title).to_owned(),
            Pick::Help { .. } => unreachable!("handled above"),
        };
        let cancel = if self.kind == Pick::Session && !self.query.is_empty() {
            crate::t!("清搜索")
        } else {
            crate::t!("取消")
        };
        if rows.is_empty() {
            return crate::t!(
                "{title}{query} · 无匹配 · Esc {cancel}",
                title = title,
                query = query,
                cancel = cancel
            );
        }
        if height == 0 {
            return format!("[{}] · Esc {cancel}", rows[selected].0);
        }
        let confirm = match self.kind {
            Pick::Session => crate::t!("恢复"),
            Pick::Profile => crate::t!("切换"),
            Pick::Skill => crate::t!("填入"),
            Pick::Plugins => crate::t!("打开"),
            Pick::Language => crate::t!("切换"),
            Pick::Setting("/effort", _) => crate::t!("确认"),
            Pick::Setting(_, _) => crate::t!("应用"),
            Pick::Help { .. } => unreachable!("handled above"),
            Pick::View(_) => {
                let total = rows.len();
                return crate::i18n::render(
                    "{title}{query} [{start}-{end}/{}] ↑↓ 滚动 · Esc 返回",
                    &[&total],
                    &[
                        ("title", &title),
                        ("query", &query),
                        ("start", &start),
                        ("end", &end),
                    ],
                );
            }
        };
        let total = rows.len();
        crate::i18n::render(
            "{title}{query} [{start}-{end}/{}] ↑↓ 选择 · Enter {confirm} · Esc {cancel}",
            &[&total],
            &[
                ("title", &title),
                ("query", &query),
                ("start", &start),
                ("end", &end),
                ("confirm", &confirm),
                ("cancel", &cancel),
            ],
        )
    }
}

#[cfg(test)]
mod tri13_tests {
    use super::*;

    fn ids(picker: &mut Picker, query: &str) -> Vec<String> {
        picker.query = query.to_owned();
        picker
            .matches()
            .into_iter()
            .map(|index| picker.items[index].key.clone())
            .collect()
    }

    /// `title:` only matches the raw title: the running, current and pin
    /// markers live in the label and must not be searchable as a title.
    #[test]
    fn tri13_title_search_ignores_status_markers() {
        let running = std::collections::HashSet::from(["a1".to_owned()]);
        let pinned = std::collections::BTreeSet::from(["a1".to_owned(), "b2".to_owned()]);
        let mut picker = Picker::sessions_with_counts(
            vec![
                ("a1".to_owned(), "修复登录".to_owned(), 3),
                ("b2".to_owned(), "写文档".to_owned(), 0),
                ("c3".to_owned(), "另一会话".to_owned(), 1),
                ("d4".to_owned(), "登录失败排查".to_owned(), 2),
            ],
            Some("a1"),
            &pinned,
            &running,
        );
        assert!(picker.items[0].label.contains("运行中"), "fixture carries the marker");
        assert!(picker.items[0].label.contains(PIN.trim()), "fixture carries the pin");
        assert!(ids(&mut picker, "title:运行中").is_empty(), "running marker is not a title");
        assert!(ids(&mut picker, "title:当前").is_empty(), "current marker is not a title");
        assert!(ids(&mut picker, "title:●").is_empty());
        assert!(ids(&mut picker, "title:📌").is_empty(), "pin is not a title");
        assert_eq!(ids(&mut picker, "title:修复登录"), ["a1"], "real title still matches");
        assert_eq!(ids(&mut picker, "title:写文档"), ["b2"]);
        assert_eq!(ids(&mut picker, "title:另一"), ["c3"]);
        assert_eq!(ids(&mut picker, "TITLE:修复"), ["a1"], "query case is ignored");
        assert_eq!(ids(&mut picker, "运行中"), ["a1"], "plain search keeps matching the marker");
        assert_eq!(ids(&mut picker, "当前"), ["a1"]);
        assert!(ids(&mut picker, "title:a1").is_empty(), "ids are not titles");

        assert_eq!(
            ids(&mut picker, "title:会话"),
            ["c3"],
            "the count note is not a title"
        );
        assert_eq!(
            ids(&mut picker, "title:登录"),
            ["a1", "d4"],
            "matches keep list order, not label rank"
        );
        assert_eq!(
            picker.chosen(0).map(|choice| choice.key.clone()),
            Some("a1".to_owned()),
            "selection maps through the filtered list"
        );
        assert_eq!(
            picker.chosen(1).map(|choice| choice.label.clone()),
            Some("登录失败排查".to_owned()),
            "a non-zero index skips the unmatched rows between the matches"
        );
        assert_eq!(picker.entries()[1].0, "登录失败排查", "rows follow the same mapping");
        assert!(picker.chosen(2).is_none(), "out-of-range selection is none");
        picker.query = "title:写文档".to_owned();
        assert_eq!(
            picker.chosen(0).map(|choice| choice.label.clone()),
            Some(format!("{PIN}写文档")),
            "the matched row keeps its pin marker"
        );
        picker.query = "title:不存在".to_owned();
        assert!(picker.chosen(0).is_none(), "nothing to choose with no matches");
        assert!(picker.entries().is_empty(), "no rows with no matches");
    }
}

#[cfg(test)]
#[test]
fn localized_pickers_preserve_raw_titles_and_keys() {
    for lang in crate::i18n::ALL {
        let _guard = crate::i18n::scoped(lang);
        let running = crate::t!("运行中");
        let mut p = Picker::sessions_with_counts(
            vec![("id".into(), "raw".into(), 7), ("other".into(), running.into(), 0)],
            Some("id"), &Default::default(), &["id".into()].into(),
        );
        assert!(p.items[0].label.contains(running));
        assert!(p.items[0].note.contains('7'));
        p.query = format!("title:{running}");
        assert_eq!(p.matches(), vec![1]);
        let local = Picker::voice_local_models("whisper-base");
        let voice = Picker::voice_source("external");
        let external = Picker::voice_external_models("");
        let langs = Picker::voice_languages("auto");
        assert_eq!(voice.items[1].key, "external");
        assert!(voice.items[1].note.contains(crate::t!("[当前]")));
        assert!(local.items[1].note.contains(crate::t!("[当前]")));
        assert_eq!(external.items.last().unwrap().key, "__connect__");
        assert_eq!(langs.items[0].key, "auto");
        if !matches!(lang, crate::i18n::Lang::ZhCn | crate::i18n::Lang::ZhTw) {
            for menu in [local, voice, external, langs] {
                let Pick::Setting(_, title) = menu.kind else { panic!() };
                assert_ne!(crate::i18n::text(title), title);
                assert!(!menu.subtitle.contains("自动"));
            }
        }
    }
}
