//! The interface language. Everything Lyon prints to the terminal is written in
//! Simplified Chinese; this module lets the same interface surface in one of 12
//! languages without touching a call site. A string that has no row in a table is
//! shown exactly as written, so the default (`ZhCn`) remains byte-identical and a
//! missing translation degrades to the source instead of an error.

use std::{
    collections::HashMap,
    sync::OnceLock,
    fmt::Display,
    io::Read,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU8, Ordering},
};

use crate::Result;

// One declaration keeps the enum discriminants, menu and catalog columns in sync.
macro_rules! languages {
    ($($id:ident, $code:literal, $native:literal, $english:literal;)*) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum Lang { $($id,)* }

        pub const ALL: [Lang; 12] = [$(Lang::$id,)*];

        impl Lang {
            pub const fn code(self) -> &'static str {
                match self { $(Self::$id => $code,)* }
            }
            pub const fn native_name(self) -> &'static str {
                match self { $(Self::$id => $native,)* }
            }
            pub const fn english_name(self) -> &'static str {
                match self { $(Self::$id => $english,)* }
            }
        }
    };
}

languages! {
    ZhCn, "zh-CN", "简体中文", "Simplified Chinese";
    ZhTw, "zh-TW", "繁體中文", "Traditional Chinese";
    En, "en", "English", "English";
    Ja, "ja", "日本語", "Japanese";
    Ko, "ko", "한국어", "Korean";
    Es, "es", "Español", "Spanish";
    Fr, "fr", "Français", "French";
    De, "de", "Deutsch", "German";
    Pt, "pt", "Português", "Portuguese";
    Ru, "ru", "Русский", "Russian";
    Ar, "ar", "العربية", "Arabic";
    Hi, "hi", "हिन्दी", "Hindi";
}

impl Lang {
    /// `"zh-CN · 简体中文 (Simplified Chinese)"`.
    pub fn label(self) -> String {
        format!(
            "{} · {} ({})",
            self.code(),
            self.native_name(),
            self.english_name()
        )
    }

    /// Parses a user-supplied code or native name. Trimmed, case-insensitive,
    /// `-` and `_` alike, so `"ZH_cn"` and `"zh_tw"` resolve; `""`, `"zh"` and
    /// `"pt-BR"` do not.
    pub fn parse(text: &str) -> Option<Lang> {
        let needle = text.trim().replace('_', "-").to_lowercase();
        if needle.is_empty() {
            return None;
        }
        ALL.into_iter().find(|lang| {
            needle == lang.code().to_lowercase() || needle == lang.native_name().to_lowercase()
        })
    }
}

/// The process-wide current language, as an index into [`ALL`]; `0` is `ZhCn`.
static CURRENT: AtomicU8 = AtomicU8::new(0);

std::thread_local! {
    /// A test-only override of the current language for the calling thread.
    static SCOPED: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// The language the interface shows in now.
pub fn current() -> Lang {
    match SCOPED.with(|scoped| scoped.get()) {
        Some(index) => ALL[index],
        None => ALL[CURRENT.load(Ordering::Relaxed) as usize],
    }
}

/// Sets the process-wide language.
pub fn set(lang: Lang) {
    let index = ALL
        .iter()
        .position(|candidate| *candidate == lang)
        .unwrap_or(0);
    CURRENT.store(index as u8, Ordering::Relaxed);
}

fn catalog() -> String {
    let mut tsv = String::new();
    let data = include_bytes!("i18n/catalog.tsv.gz");
    flate2::read::GzDecoder::new(&data[..]).read_to_string(&mut tsv).expect("embedded catalog");
    tsv
}

fn unescape(field: &str) -> String {
    if field.contains('\\') {
        serde_json::from_str(&format!("\"{field}\"")).expect("catalog escape")
    } else {
        field.to_owned()
    }
}

pub fn lookup(lang: Lang, source: &str) -> &str {
    static TABLES: [OnceLock<HashMap<String, String>>; ALL.len()] = [const { OnceLock::new() }; ALL.len()];
    if lang == Lang::ZhCn { return source; }
    let col = lang as usize;
    let rows = TABLES[col].get_or_init(|| {
        catalog().lines().skip(1).filter_map(|line| {
            let mut fields = line.split('\t');
            let key = fields.next()?;
            let val = fields.nth(col - 1)?;
            (!val.is_empty()).then(|| (unescape(key), unescape(val)))
        }).collect()
    });
    rows.get(source).map_or(source, String::as_str)
}

/// [`lookup`] in the current language.
pub fn text(source: &str) -> &str {
    lookup(current(), source)
}

/// Renders the translated form of `source`, filling `{}`/`{0}`… from `positional`
/// and `{name}` from `named`. `{{` and `}}` are literal braces; a missing value or
/// a format spec such as `{:>3}` is left as written.
pub fn render(source: &str, positional: &[&dyn Display], named: &[(&str, &dyn Display)]) -> String {
    fill(text(source), positional, named)
}

/// [`render`] in an explicit language rather than the current one, for a message
/// that must speak the language the user was reading before a `/language` switch.
pub fn render_in(
    lang: Lang,
    source: &str,
    positional: &[&dyn Display],
    named: &[(&str, &dyn Display)],
) -> String {
    fill(lookup(lang, source), positional, named)
}

/// The filling half of [`render`], kept separate so it is testable without a
/// translation table.
fn fill(template: &str, positional: &[&dyn Display], named: &[(&str, &dyn Display)]) -> String {
    let mut out = String::with_capacity(template.len() + 8);
    let mut rest = template;
    let mut positional_next = 0usize;
    while let Some(open) = rest.find('{') {
        push_literal(&mut out, &rest[..open]);
        let after = &rest[open + 1..];
        if let Some(escape) = after.strip_prefix('{') {
            out.push('{');
            rest = escape;
            continue;
        }
        let Some(close) = after.find('}') else {
            out.push_str(&rest[open..]);
            break;
        };
        let spec = &after[..close];
        let consumed = close + 1;
        let replacement: Option<String> = if spec.is_empty() {
            positional
                .get(positional_next)
                .map(|value| value.to_string())
                .inspect(|_| positional_next += 1)
        } else if spec.bytes().all(|byte| byte.is_ascii_digit()) {
            spec.parse::<usize>()
                .ok()
                .and_then(|index| positional.get(index))
                .map(|value| value.to_string())
        } else if spec.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && spec.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            named
                .iter()
                .find(|(name, _)| *name == spec)
                .map(|(_, value)| value.to_string())
        } else {
            None
        };
        match replacement {
            Some(value) => {
                out.push_str(&value);
                rest = &after[consumed..];
            }
            None => {
                out.push_str(&rest[open..open + 1 + consumed]);
                rest = &after[consumed..];
            }
        }
    }
    push_literal(&mut out, rest);
    out
}

/// Appends literal template text, turning `}}` into one `}` without touching
/// anything already substituted into the output.
fn push_literal(out: &mut String, text: &str) {
    let mut rest = text;
    while let Some(close) = rest.find("}}") {
        out.push_str(&rest[..close + 1]);
        rest = &rest[close + 2..];
    }
    out.push_str(rest);
}

/// The file that holds the chosen language: `<config_root>/language`.
pub fn path() -> Result<PathBuf> {
    Ok(crate::platform::config_root()?.join("language"))
}

/// The persisted language. Absent, unreadable, linked, oversized or invalid
/// content all fall back to `ZhCn`, the same way a lost preference must never
/// stop the program.
pub fn load() -> Lang {
    path().map_or(Lang::ZhCn, |path| load_from(&path))
}

/// The language the process starts in: `LYON_LANG` when it names a language
/// (`ja`, `en`, a native name), otherwise the saved preference. The override
/// lasts for this run only, so `/language` still switches and persists as usual.
pub fn startup() -> Lang {
    env_override(std::env::var("LYON_LANG").ok().as_deref(), load())
}

/// The value of `LYON_LANG` wins over `saved` when it parses as a language.
fn env_override(text: Option<&str>, saved: Lang) -> Lang {
    text.and_then(Lang::parse).unwrap_or(saved)
}

/// The language at `path`, falling back to `ZhCn` for any missing or unusable file.
fn load_from(path: &Path) -> Lang {
    read_language(path).unwrap_or(Lang::ZhCn)
}

/// Persists `lang` atomically, private to the user, refusing links and hard
/// links like every other configuration file.
pub fn save(lang: Lang) -> Result<()> {
    save_to(&path()?, lang)
}

fn save_to(path: &Path, lang: Lang) -> Result<()> {
    let mut data = lang.code().as_bytes().to_vec();
    data.push(b'\n');
    crate::platform::atomic_config(path, &data)
}

/// Reads and parses the language file at `path`; `None` for absence or a file
/// whose content is too long to be a language code.
fn read_language(path: &Path) -> Option<Lang> {
    let mut file = crate::platform::open_config(path).ok().flatten()?;
    let mut bytes = [0u8; 65];
    let read = file.read(&mut bytes).ok()?;
    if read >= 65 {
        return None;
    }
    let text = std::str::from_utf8(&bytes[..read]).ok()?;
    Lang::parse(text.strip_prefix('\u{feff}').unwrap_or(text))
}

/// The translation macro. `t!("就绪")` looks the string up; `t!("含 {} 张图片", n)`
/// and `t!("已保存权限配置（{scope}）并应用", scope = "Project")` render it.
#[macro_export]
macro_rules! t {
    ($source:literal) => { $crate::i18n::text($source) };
    ($source:literal, $($name:ident = $value:expr),+ $(,)?) => {
        $crate::i18n::render(
            $source,
            &[],
            &[$((stringify!($name), &$value as &dyn ::std::fmt::Display)),+],
        )
    };
    ($source:literal, $($value:expr),+ $(,)?) => {
        $crate::i18n::render($source, &[$(&$value as &dyn ::std::fmt::Display),+], &[])
    };
}

#[cfg(test)]
pub fn scoped(lang: Lang) -> Scoped {
    let index = ALL.iter().position(|candidate| *candidate == lang).unwrap();
    let previous = SCOPED.with(|cell| cell.replace(Some(index)));
    Scoped(previous)
}

/// Restores the previous language for the calling thread when dropped.
#[cfg(test)]
pub struct Scoped(Option<usize>);

#[cfg(test)]
impl Drop for Scoped {
    fn drop(&mut self) {
        SCOPED.with(|cell| cell.set(self.0));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_unique_and_parse_round_trips() {
        let mut codes: Vec<&str> = ALL.iter().map(|lang| lang.code()).collect();
        codes.sort();
        codes.dedup();
        assert_eq!(codes.len(), ALL.len(), "codes must be unique");
        for lang in ALL {
            assert_eq!(Lang::parse(lang.code()), Some(lang));
            assert_eq!(Lang::parse(lang.native_name()), Some(lang));
        }
        assert_eq!(Lang::parse("ZH_cn"), Some(Lang::ZhCn));
        assert_eq!(Lang::parse("zh_tw"), Some(Lang::ZhTw));
        assert_eq!(Lang::parse(" EN "), Some(Lang::En));
        assert_eq!(Lang::parse("日本語"), Some(Lang::Ja));
        assert_eq!(Lang::parse(""), None);
        assert_eq!(Lang::parse("zh"), None);
        assert_eq!(Lang::parse("pt-BR"), None);
        assert_eq!(Lang::parse("enus"), None);
        assert_eq!(Lang::En.label(), "en · English (English)");
        assert_eq!(Lang::ZhCn.label(), "zh-CN · 简体中文 (Simplified Chinese)");
    }

    #[test]
    fn lookup_falls_back_and_text_follows_the_current_language() {
        assert_eq!(lookup(Lang::ZhCn, "就绪"), "就绪");
        assert_eq!(lookup(Lang::En, "就绪"), "Ready");
        assert_eq!(lookup(Lang::En, "绝不存在的串"), "绝不存在的串");
        // `scoped` overrides only this thread, so no global `set` is needed here.
        let _guard = scoped(Lang::Ja);
        assert_eq!(text("就绪"), lookup(Lang::Ja, "就绪"));
    }

    #[test]
    fn every_table_is_sorted_has_the_shared_key_list_and_matching_placeholders() {
        let data = catalog();
        let mut lines = data.lines();
        assert_eq!(lines.next(), Some("zh-CN\tzh-TW\ten\tja\tko\tes\tfr\tde\tpt\tru\tar\thi"));
        let matrix: Vec<Vec<_>> = lines.map(|l| l.split('\t').map(unescape).collect()).collect();
        assert!(matrix.iter().all(|row| row.len() == ALL.len()));
        let reference: Vec<_> = matrix.iter().map(|r| r[0].as_str()).collect();
        for key in [
            "再按一次 Ctrl+C 退出",
            "再按一次 Esc 清空输入（并存入历史）",
            "并行工具 ({}): {}",
            "正在检查更新…",
            "选择思考强度",
            "插件与扩展检索中心（输入关键词过滤）",
            "用法：/boost [--effort none|minimal|low|medium|high|xhigh|max] <任务>",
            "发现新版本 Lyon v{}（当前 v{}）",
            "包含重要修复",
            "立即更新",
            "本次跳过",
            "忽略此版本",
            "正在下载并校验更新…",
            "下载并校验 SHA-256，原子替换当前程序",
            "下次启动再提醒",
            "直到有更新版本发布",
        ] {
            assert!(
                reference.contains(&key),
                "missing update translation: {key}"
            );
        }
        for (col, language) in ALL.into_iter().enumerate() {
            let lang = language.code();
            let rows: Vec<_> = matrix.iter().map(|r| {
                let key = r[0].as_str();
                let value = lookup(language, key);
                assert_eq!(value.as_bytes(), r[col].as_bytes(), "{lang} {key}");
                (key, value)
            }).collect();
            let keys: Vec<&str> = rows.iter().map(|row| row.0).collect();
            for key in [
                "复制原文：/copy [last|code|thinking|all|N|file [N]]",
                "完整复制排版：/copy-mode [on|off|status]",
                "用法：/copy [last|code|thinking|all|N|file [N]]",
                "用法：/copy-mode [on|off|status]",
                "完整复制排版：开",
                "经典边框",
                "思考过程",
                "没有可复制的完整代码块",
                "没有可复制的思考过程",
                "原文含不安全的控制字符，未复制",
                "回复超过终端复制上限，可用 /copy file 保存完整回复。",
                "系统剪贴板不可用，可用 /copy file 保存完整回复。",
                "复制失败，可用 /copy file 保存完整回复。",
            ] {
                assert!(keys.contains(&key), "{lang} missing {key}");
            }
            assert_eq!(keys, reference, "{lang} keys must match zh_tw");
            for window in rows.windows(2) {
                assert!(window[0].0 < window[1].0, "{lang} not sorted");
            }
            for row in rows {
                assert!(!row.0.is_empty() && !row.1.is_empty(), "{lang} empty row");
                assert_eq!(
                    placeholders(row.0),
                    placeholders(row.1),
                    "{lang} placeholder mismatch for {:?}",
                    row.0
                );
            }
        }
    }

    /// The placeholder tokens of a template in order. `{}` stays distinct from
    /// `{0}` because an anonymous placeholder advances the running positional
    /// index while a numbered one addresses that index without advancing.
    fn placeholders(template: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut rest = template;
        while let Some(open) = rest.find('{') {
            let after = &rest[open + 1..];
            if let Some(stripped) = after.strip_prefix('{') {
                rest = stripped;
                continue;
            }
            let Some(close) = after.find('}') else { break };
            let spec = &after[..close];
            if spec.is_empty() {
                out.push("{}".to_owned());
            } else if spec.bytes().all(|byte| byte.is_ascii_digit())
                || spec.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            {
                out.push(spec.to_owned());
            }
            rest = &after[close + 1..];
        }
        out
    }

    #[test]
    fn placeholders_keep_anonymous_and_numbered_forms_distinct() {
        assert_eq!(placeholders("{} 与 {}"), vec!["{}", "{}"]);
        assert_eq!(placeholders("{0} 与 {1}"), vec!["0", "1"]);
        assert_ne!(placeholders("{} 与 {}"), placeholders("{0} 与 {1}"));
        assert_eq!(placeholders("{name} {}"), vec!["name", "{}"]);
        assert_eq!(placeholders("{{literal}} {}"), vec!["{}"]);
    }

    #[test]
    fn render_fills_positional_named_and_escapes() {
        assert_eq!(fill("含 {} 张图片", &[&2], &[]), "含 2 张图片");
        // `{0}` names the first value without advancing the `{}` counter, like `format!`.
        assert_eq!(fill("{0} 与 {}", &[&5, &7], &[]), "5 与 5");
        assert_eq!(fill("{1} 与 {0}", &[&5, &7], &[]), "7 与 5");
        assert_eq!(fill("{{}}", &[], &[]), "{}");
        assert_eq!(fill("{{foo}}", &[], &[]), "{foo}");
        assert_eq!(fill("a {{ b }} c", &[], &[]), "a { b } c");
        assert_eq!(fill("{{x}} {}", &[&"y"], &[]), "{x} y");
        // Escaped braces in a value are data, not template syntax.
        assert_eq!(fill("{}", &[&"x}}y"], &[]), "x}}y");
        assert_eq!(fill("{x}", &[], &[("x", &"a}}b")]), "a}}b");
        assert_eq!(fill("{x}", &[], &[("x", &"v")]), "v");
        assert_eq!(fill("{:>3}", &[&1], &[]), "{:>3}");
        assert_eq!(fill("{missing}", &[], &[]), "{missing}");
        assert_eq!(fill("{}", &[], &[]), "{}");
        // Named placeholders match `format!` for real templates.
        assert_eq!(
            fill(
                "已保存权限配置（{scope}）并应用",
                &[],
                &[("scope", &"Project")]
            ),
            "已保存权限配置（Project）并应用"
        );
    }

    #[test]
    fn save_and_load_round_trip_and_fall_back_to_chinese() {
        let root = std::env::temp_dir().join(format!("lyon-i18n-save-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("language");
        assert_eq!(load_from(&file), Lang::ZhCn, "a missing file is Chinese");
        save_to(&file, Lang::Fr).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "fr\n");
        assert_eq!(load_from(&file), Lang::Fr);
        save_to(&file, Lang::ZhTw).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "zh-TW\n");
        assert_eq!(load_from(&file), Lang::ZhTw);
        std::fs::write(&file, "xx\n").unwrap();
        assert_eq!(load_from(&file), Lang::ZhCn, "an unknown code is Chinese");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn lyon_lang_overrides_the_saved_language_for_this_run_only() {
        assert_eq!(env_override(Some("ja"), Lang::Fr), Lang::Ja);
        assert_eq!(env_override(Some(" ZH_tw "), Lang::Fr), Lang::ZhTw);
        assert_eq!(env_override(Some("English"), Lang::Fr), Lang::En);
        // Unset, empty and unknown codes keep the saved preference.
        assert_eq!(env_override(None, Lang::Fr), Lang::Fr);
        assert_eq!(env_override(Some(""), Lang::Fr), Lang::Fr);
        assert_eq!(env_override(Some("zh"), Lang::Fr), Lang::Fr);
    }

    #[test]
    fn persistence_round_trips_and_rejects_links_and_oversize() {
        let root = std::env::temp_dir().join(format!("lyon-i18n-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("language");

        // Absent → ZhCn (through read_language on the raw path).
        assert_eq!(read_language(&file), None);

        // Garbage and oversize → None (→ ZhCn).
        crate::platform::atomic_config(&file, b"garbage\n").unwrap();
        assert_eq!(read_language(&file), None);
        crate::platform::atomic_config(&file, &[b'x'; 100]).unwrap();
        assert_eq!(read_language(&file), None);

        // A real code round-trips.
        crate::platform::atomic_config(&file, b"en\n").unwrap();
        assert_eq!(read_language(&file), Some(Lang::En));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn scoped_override_is_thread_local_and_defaults_to_chinese() {
        assert_eq!(current(), Lang::ZhCn);
        let _guard = scoped(Lang::En);
        assert_eq!(current(), Lang::En);
        assert_eq!(text("就绪"), lookup(Lang::En, "就绪"));
    }
}

#[cfg(test)]
#[test]
fn batch45_language_bom() {
    let d = std::env::temp_dir().join(format!("lang45-{}", std::process::id()));
    std::fs::create_dir(&d).unwrap();
    let f = d.join("lang");
    std::fs::write(&f, "\u{feff}en\n").unwrap();
    let lang = read_language(&f);
    std::fs::remove_file(f).unwrap();
    std::fs::remove_dir(d).unwrap();
    assert_eq!(lang, Some(Lang::En));
}
