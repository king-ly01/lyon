use super::*;

/// LYON-PSTACK-144: what a shell child gets for the nested-dispatch marker
/// `LYON_PSTACK_CHILD`: the constant `1` when this process carries a nonempty marker —
/// whatever its own value, which is never copied into a child — and nothing when it is
/// unset or empty, so absent stays absent. A nested dispatcher's guard treats any nonempty
/// value as "already inside a child", and so does this.
pub(crate) fn nested_marker(value: Option<&OsStr>) -> Option<&'static OsStr> {
    value.is_some_and(|value| !value.is_empty()).then_some(OsStr::new("1"))
}

/// Whether `open_file` refused the entry: nothing to visit, and no failure of the search.
#[cfg(windows)]
pub(crate) fn not_visited(error: &(dyn std::error::Error + Send + Sync + 'static)) -> bool {
    platform::refusal(error).is_some()
}

/// Whether the system, not the search's own rules, kept an entry from being read: a
/// permission or sharing refusal on a directory or file. Links, vanished entries and
/// anything but a single-link regular file are policy and never count as this; they are
/// skipped silently, while these are counted and reported with the result.
#[cfg(unix)]
pub(crate) fn inaccessible(error: &Errno) -> bool {
    matches!(*error, Errno::ACCESS | Errno::PERM)
}

#[cfg(windows)]
pub(crate) fn inaccessible(error: &(dyn std::error::Error + Send + Sync + 'static)) -> bool {
    // ERROR_ACCESS_DENIED and ERROR_SHARING_VIOLATION: a protected directory, or a file
    // another process holds open (the profile tree's registry hives, for one).
    matches!(
        error
            .downcast_ref::<std::io::Error>()
            .and_then(std::io::Error::raw_os_error),
        Some(5 | 32)
    )
}

/// Visits every single-link regular file below `dir` in directory order. Links, the
/// [`SKIPPED_NAMES`] and anything irregular are passed over without a word: that is the
/// search's policy. What the system itself refuses to let the walk read, and the entry
/// bound ending the walk early, are recorded in `budget` so the caller can report a
/// partial result; only a failure of neither kind ends the walk with an error.
pub(crate) fn walk(
    dir: &Dir,
    prefix: &str,
    depth: usize,
    budget: &mut Budget,
    visit: &mut dyn FnMut(&mut Budget, &str, &File) -> crate::Result<()>,
) -> crate::Result<()> {
    if depth > DEPTH_LIMIT {
        return Err("search exceeds depth limit".into());
    }
    let names = match dir.entry_names() {
        Err(error) if depth > 0 && error.kind() == io::ErrorKind::PermissionDenied => {
            budget.could_not_read(prefix);
            return Ok(());
        }
        result => result?,
    };
    for name in names {
        if budget.stopped {
            return Ok(());
        }
        let Some(name) = name.to_str() else {
            continue;
        };
        if SKIPPED_NAMES.contains(&name) {
            continue;
        }
        budget.entries += 1;
        if budget.entries > SCAN_LIMIT {
            budget.stopped = true;
            return Ok(());
        }
        let relative = format!("{prefix}{name}");
        #[cfg(unix)]
        match openat(dir.file(), name, dir_flags(), Mode::empty()) {
            Ok(fd) => walk(
                &Dir::from(fd),
                &format!("{relative}/"),
                depth + 1,
                &mut *budget,
                &mut *visit,
            )?,
            Err(error) if error == Errno::NOTDIR => {
                let fd = match openat(dir.file(), name, file_flags(), Mode::empty()) {
                    Ok(fd) => fd,
                    Err(error) if is_link_or_gone(&error) => continue,
                    Err(error) if inaccessible(&error) => {
                        budget.could_not_read(&relative);
                        continue;
                    }
                    Err(error) => return Err(error.into()),
                };
                let file = File::from(fd);
                let metadata = file.metadata()?;
                if metadata.is_file() && metadata.nlink() == 1 {
                    visit(&mut *budget, &relative, &file)?;
                }
            }
            Err(error) if is_link_or_gone(&error) => (),
            Err(error) if inaccessible(&error) => budget.could_not_read(&relative),
            Err(error) => return Err(error.into()),
        }
        #[cfg(windows)]
        match dir.child(name) {
            Ok(nested) => walk(
                &nested,
                &format!("{relative}/"),
                depth + 1,
                &mut *budget,
                &mut *visit,
            )?,
            Err(error) if platform::not_directory(error.as_ref()) => match dir.open_file(name) {
                Ok(Some((file, _))) => visit(&mut *budget, &relative, &file)?,
                Ok(None) => (),
                Err(error) if not_visited(error.as_ref()) => (),
                Err(error) if inaccessible(error.as_ref()) => budget.could_not_read(&relative),
                Err(error) => return Err(error),
            },
            Err(error) if platform::refusal(error.as_ref()).is_some() => (),
            Err(error) if inaccessible(error.as_ref()) => budget.could_not_read(&relative),
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

pub(crate) fn rank(matches: &mut [(i64, String)]) {
    matches.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then(a.1.len().cmp(&b.1.len()))
            .then_with(|| a.1.cmp(&b.1))
    });
}

pub(crate) fn fuzzy(query: &[char], path: &str, sensitive: bool) -> Option<i64> {
    if query.is_empty() {
        return Some(0);
    }
    let path: Vec<char> = path.chars().collect();
    let mut rest = query.iter();
    let mut next = rest.next();
    for c in &path {
        if next.is_some_and(|q| same(*q, *c, sensitive)) {
            next = rest.next();
        }
    }
    if next.is_some() {
        return None;
    }
    const GAP: i64 = 1;
    const BOUNDARY: i64 = 8;
    const ADJACENT: i64 = 6;
    const EXACT: i64 = 2;
    let none = i64::MIN / 4;
    let mut previous = vec![none; path.len()];
    for (i, q) in query.iter().enumerate() {
        let mut current = vec![none; path.len()];
        let mut best_gap_adjusted_prior_match = none;
        for (j, c) in path.iter().enumerate() {
            best_gap_adjusted_prior_match = if j == 0 {
                none
            } else {
                previous[j - 1].max(best_gap_adjusted_prior_match.saturating_sub(GAP))
            };
            if !same(*q, *c, sensitive) {
                continue;
            }
            let mut score = 1;
            if j == 0 || path[j - 1] == '/' {
                score += BOUNDARY;
            }
            if q == c {
                score += EXACT;
            }
            current[j] = score.saturating_add(match (i, j) {
                (0, _) => 0,
                (_, 0) => none,
                _ => best_gap_adjusted_prior_match.max(previous[j - 1].saturating_add(ADJACENT)),
            });
        }
        previous = current;
    }
    previous.into_iter().max()
}

pub(crate) fn same(query: char, path: char, sensitive: bool) -> bool {
    query == path || !sensitive && query.to_lowercase().eq(path.to_lowercase())
}

/// What a search used up and what kept it from seeing the whole tree, so a partial
/// result says so instead of passing for a complete one.
#[derive(Default)]
pub(crate) struct Budget {
    pub(crate) entries: usize,
    pub(crate) bytes: usize,
    /// The entry bound stopped the walk where it was; nothing past that point was seen.
    pub(crate) stopped: bool,
    pub(crate) list_full: bool,
    /// Entries the system, not the search's own rules, would not let the walk read: how
    /// many, and the first few to name as examples.
    pub(crate) unreadable: usize,
    pub(crate) examples: Vec<String>,
}

impl Budget {
    pub(crate) fn could_not_read(&mut self, path: &str) {
        self.unreadable += 1;
        if self.examples.len() < UNREADABLE_EXAMPLES {
            self.examples.push(path.chars().take(GREP_PATH_BYTES).map(|c| if c.is_control() { ' ' } else { c }).collect());
        }
    }

    /// The lines that follow the result of a search that could not see everything, each
    /// ending in a newline; empty when the walk covered the whole tree. `narrow` says how
    /// to search less of it.
    pub(crate) fn notes(&self, narrow: &str) -> String {
        let mut notes = String::new();
        if self.list_full {
            notes.push_str("[listing exceeds output limit; partial results, narrow the pattern]\n");
        }
        if self.stopped {
            notes.push_str(&format!(
                "[search stopped at the {SCAN_LIMIT}-entry limit; this result is partial, {narrow}]\n"
            ));
        }
        if self.unreadable > 0 {
            let examples = if self.examples.is_empty() {
                String::new()
            } else {
                format!(" (for example {})", self.examples.join(", "))
            };
            notes.push_str(&format!(
                "[skipped {} entries the system would not let the search read{examples}; results under them are missing]\n",
                self.unreadable
            ));
        }
        notes
    }
}

/// Whole leading lines within `OUTPUT_LIMIT`; a note replaces whatever did not fit. Never fails.
pub(crate) fn fit_output(mut output: String) -> String {
    const NOTE: &str = "[output truncated to fit the size limit]\n";
    if output.len() <= OUTPUT_LIMIT {
        return output;
    }
    let mut end = OUTPUT_LIMIT - NOTE.len();
    while end > 0 && output.as_bytes()[end - 1] != b'\n' {
        end -= 1;
    }
    output.truncate(end);
    output.push_str(NOTE);
    output
}

pub(crate) enum Pattern {
    Glob(Vec<Vec<char>>),
    Literal { text: String, by_path: bool },
}

impl Pattern {
    pub(crate) fn new(pattern: &str) -> Self {
        if pattern.contains(['*', '?']) {
            Pattern::Glob(
                pattern
                    .split('/')
                    .map(|part| part.chars().collect())
                    .collect(),
            )
        } else {
            Pattern::Literal {
                text: pattern.to_owned(),
                by_path: pattern.contains('/'),
            }
        }
    }

    pub(crate) fn matches(&self, path: &str) -> bool {
        match self {
            Pattern::Glob(parts) if parts.len() == 1 => {
                let name = path.rsplit('/').next().unwrap_or(path);
                component_match(&parts[0], &name.chars().collect::<Vec<_>>())
            }
            Pattern::Glob(parts) => path_match(parts, &path.split('/').collect::<Vec<_>>()),
            Pattern::Literal { text, by_path } => {
                if *by_path {
                    path.contains(text.as_str())
                } else {
                    path.rsplit('/')
                        .next()
                        .unwrap_or(path)
                        .contains(text.as_str())
                }
            }
        }
    }
}

pub(crate) fn component_match(pattern: &[char], text: &[char]) -> bool {
    let (mut p, mut t) = (0, 0);
    let (mut star, mut matched) = (None, 0);
    while t < text.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some(p);
            matched = t;
            p += 1;
        } else if let Some(star) = star {
            p = star + 1;
            matched += 1;
            t = matched;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == '*' {
        p += 1;
    }
    p == pattern.len()
}

pub(crate) fn path_match(pattern: &[Vec<char>], path: &[&str]) -> bool {
    let mut next = vec![false; path.len() + 1];
    next[path.len()] = true;
    let mut current = vec![false; path.len() + 1];
    for part in pattern.iter().rev() {
        let any = part.len() >= 2 && part.iter().all(|&c| c == '*');
        for index in (0..=path.len()).rev() {
            current[index] = if any {
                next[index] || (index < path.len() && current[index + 1])
            } else {
                index < path.len()
                    && component_match(part, &path[index].chars().collect::<Vec<_>>())
                    && next[index + 1]
            };
        }
        std::mem::swap(&mut next, &mut current);
    }
    next[0]
}

pub(crate) fn json_list(names: &mut Vec<String>) -> crate::Result<String> {
    names.sort();
    let mut bytes = 2;
    for name in names.iter() {
        bytes += serde_json::to_string(name)?.len() + 1;
        if bytes > OUTPUT_LIMIT {
            return Err("listing exceeds output limit".into());
        }
    }
    Ok(serde_json::to_string(names)?)
}

pub(crate) fn read_up_to(file: &File, limit: usize) -> io::Result<(Vec<u8>, bool)> {
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    let over = bytes.len() > limit;
    Ok((bytes, over))
}

pub(crate) fn numbered_lines(file: File, start: u64, end: u64, spill: bool) -> crate::Result<String> {
    use std::io::{BufRead, BufReader};
    let mut reader = BufReader::new(file);
    let mut output = Vec::new();
    let mut number = 1;
    let mut at_start = true;
    while number <= end {
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            break;
        }
        let length = chunk
            .iter()
            .position(|&b| b == b'\n')
            .map_or(chunk.len(), |i| i + 1);
        let newline = chunk[length - 1] == b'\n';
        if number >= start {
            if at_start {
                write!(output, "{number}: ")?;
            }
            if chunk[..length].contains(&0) { return Err("binary file is not text".into()); }
            if spill && output.len() + length > SPILL_LIMIT {
                output.extend_from_slice(&chunk[..length]);
                // A buffer boundary can split a code point. Reject malformed bytes
                // in the prefix, truncating only a genuinely unfinished suffix.
                if let Err(error) = std::str::from_utf8(&output) {
                    if error.error_len().is_some() { return Err(error.into()); }
                    output.truncate(error.valid_up_to());
                }
                return Ok(String::from_utf8(output)?);
            }
            if !spill && output.len() + length > FILE_LIMIT {
                return Err("file exceeds output limit".into());
            }
            output.extend_from_slice(&chunk[..length]);
        }
        at_start = newline;
        if newline {
            number += 1;
        }
        reader.consume(length);
    }
    if !at_start && !output.is_empty() {
        output.push(b'\n');
    }
    if !spill && output.len() > FILE_LIMIT {
        return Err("file exceeds output limit".into());
    }
    Ok(String::from_utf8(output)?)
}

/// A file longer than this answers with an outline when read without a range.
pub(crate) const OUTLINE_LINES: usize = 400;

/// Leading lines quoted whole in an outline.
pub(crate) const OUTLINE_HEAD: usize = 60;

/// Declaration and heading lines listed in an outline.
pub(crate) const OUTLINE_SYMBOLS: usize = 200;

/// Bytes scanned for an outline; a bigger file reports a lower bound on its line count.
pub(crate) const OUTLINE_SCAN: usize = 4 * 1024 * 1024;

/// A text file read without a line range. Up to `OUTLINE_LINES` lines come back whole;
/// a longer file answers with an outline — the line count, the first `OUTLINE_HEAD`
/// lines and up to `OUTLINE_SYMBOLS` declaration or heading lines with their numbers —
/// so the model asks for the range it needs instead of spending its budget on the
/// whole file.
pub(crate) fn read_whole(mut file: File) -> crate::Result<String> {
    use std::fmt::Write;
    use std::io::{BufRead, BufReader, Seek};
    let mut reader = BufReader::new(&file);
    let mut head = String::new();
    let mut outline = String::new();
    let mut line = Vec::new();
    let (mut total, mut listed, mut scanned) = (0usize, 0usize, 0usize);
    let complete = loop {
        line.clear();
        let mut limited = std::io::Read::take(&mut reader, (OUTLINE_SCAN + 1 - scanned) as u64);
        let read = limited.read_until(b'\n', &mut line)?;
        if line.contains(&0) { return Err("binary file is not text".into()); }
        if scanned + read > OUTLINE_SCAN && !line.ends_with(b"\n") {
            if total <= OUTLINE_LINES { return Err("file exceeds output limit".into()); }
            break false;
        }
        if read == 0 {
            break true;
        }
        total += 1;
        scanned += read;
        if total <= OUTLINE_HEAD || listed < OUTLINE_SYMBOLS {
            let text = std::str::from_utf8(&line)?.trim_end_matches(['\r', '\n']);
            if total <= OUTLINE_HEAD {
                let _ = writeln!(head, "{total}: {}", clip_line(text, 200));
            }
            if listed < OUTLINE_SYMBOLS && is_symbol_line(text) {
                listed += 1;
                // Indentation is kept: it shows how the declarations nest.
                let _ = writeln!(outline, "{total}: {}", clip_line(text, 120));
            }
        }
        if scanned > OUTLINE_SCAN {
            break false;
        }
    };
    if total <= OUTLINE_LINES {
        file.rewind()?;
        return numbered_lines(file, 1, u64::MAX, false);
    }
    let mut out = format!(
        "File has {at_least}{total} lines (over {OUTLINE_LINES}): showing lines 1-{OUTLINE_HEAD} and {listed} declaration/heading lines. Read the part you need with start_line/end_line, or pass full=true for the whole file.\n",
        at_least = if complete { "" } else { "at least " }
    );
    out.push_str(&head);
    if listed > 0 {
        out.push_str("--- declaration and heading lines ---\n");
        out.push_str(&outline);
    }
    if listed == OUTLINE_SYMBOLS {
        let _ = writeln!(
            out,
            "(only the first {OUTLINE_SYMBOLS} are listed; grep_search with symbol: true finds a specific one)"
        );
    }
    Ok(out)
}

/// `text` cut to `max` bytes on a character boundary, with `…` when something was cut.
pub(crate) fn clip_line(text: &str, max: usize) -> String {
    let end = text.floor_char_boundary(max);
    match end == text.len() {
        true => text.to_owned(),
        false => format!("{}…", &text[..end]),
    }
}

/// `true` for a line worth listing in an outline: a `fn`, `struct`, `impl`, `trait`,
/// `enum`, `class`, `function`, `def`, `export`, `interface`, `type`, `mod` or similar
/// declaration, with or without modifiers such as `pub`, `async` or `static`, an
/// arrow function assignment, or a Markdown heading (`## Title`).
pub(crate) fn is_symbol_line(text: &str) -> bool {
    let text = text.trim();
    if text.is_empty() {
        return false;
    }
    if text.starts_with('#') {
        let hashes = text.len() - text.trim_start_matches('#').len();
        return (1..=6).contains(&hashes) && text[hashes..].starts_with(' ');
    }
    let mut rest = text;
    loop {
        let end = rest
            .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
            .unwrap_or(rest.len());
        let (word, tail) = (&rest[..end], rest[end..].trim_start());
        match word {
            "fn" | "fun" | "func" | "function" | "def" | "class" | "struct" | "impl" | "trait"
            | "interface" | "enum" | "type" | "mod" | "module" | "union" | "namespace" | "record"
            | "macro_rules" => return true,
            "pub" | "async" | "unsafe" | "extern" | "export" | "default" | "static" | "abstract"
            | "const" | "public" | "private" | "protected" | "final" | "override" | "readonly"
            | "declare" | "sealed" | "partial" => {
                // `pub(crate) fn`, `pub(crate) const fn`, `extern "C" fn`
                rest = match tail.chars().next() {
                    Some('(') if word == "pub" => tail.split_once(')').map_or(tail, |(_, after)| after),
                    Some('"') if word == "extern" => {
                        tail[1..].find('"').map_or(tail, |close| &tail[close + 1..])
                    }
                    _ => tail,
                }
                .trim_start();
                if rest.is_empty() {
                    return false;
                }
            }
            _ => return tail.starts_with('=') && tail.contains("=>"),
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Kind {
    Text,
    Flag,
    Line,
    Seconds,
    Timeout,
    Chars,
    Array,
    Edits,
    ZeroBased,
    BudgetMs,
}

impl Kind {
    pub(crate) fn check(self, value: &Value) -> bool {
        match self {
            Kind::Array => value.is_array(),
            Kind::Text => value.is_string(),
            Kind::Flag => value.is_boolean(),
            Kind::Line => value.as_u64().is_some_and(|line| line >= 1),
            Kind::ZeroBased => value.as_u64().is_some(),
            Kind::BudgetMs => value.as_u64().is_some_and(|ms| (1..=300).contains(&ms)),
            // Clipping bounds are `0 <= start <= end <= 6h`, checked per pair in
            // `multimodal::read` so each format can name its own limit.
            Kind::Seconds => value.as_u64().is_some_and(|secs| secs <= MAX_MEDIA_SECONDS),
            Kind::Timeout => value
                .as_u64()
                .is_some_and(|secs| (1..=MAX_SHELL_TIMEOUT).contains(&secs)),
            Kind::Chars => value
                .as_u64()
                .is_some_and(|chars| (WEB_CHARS.0 as u64..=WEB_CHARS.1 as u64).contains(&chars)),
            Kind::Edits => value.as_array().is_some_and(|edits| {
                (1..=256).contains(&edits.len())
                    && edits.iter().all(|edit| {
                        edit.as_object().is_some_and(|edit| {
                            edit.len() == 2
                                && edit.get("target").is_some_and(Value::is_string)
                                && edit.get("replacement").is_some_and(Value::is_string)
                        })
                    })
            }),
        }
    }

    pub(crate) fn expect(self) -> String {
        match self {
            Kind::Array => "an array".into(),
            Kind::Text => "a string".into(),
            Kind::Flag => "a boolean".into(),
            Kind::Line => "a positive integer".into(),
            Kind::ZeroBased => "a non-negative integer".into(),
            Kind::BudgetMs => "an integer from 1 to 300".into(),
            Kind::Seconds => format!("an integer from 0 to {MAX_MEDIA_SECONDS}"),
            Kind::Timeout => format!("an integer from 1 to {MAX_SHELL_TIMEOUT}"),
            Kind::Chars => "an integer from 1000 to 32768".into(),
            Kind::Edits => "a non-empty array of {target, replacement} objects".into(),
        }
    }
}

pub(crate) fn validate(tool: &str, args: &Map<String, Value>) -> crate::Result<()> {
    let (required, optional): (&[&str], &[(&str, Kind)]) = match tool {
        // A `confirmed` flag from the model grants nothing: the risk classifier and
        // the host decide, so the key is ignored rather than rejected.
        "desktop_act" | "desktop_reflex" if args.contains_key("confirmed") => {
            let mut args = args.clone();
            args.remove("confirmed");
            return validate(tool, &args);
        }
        "read_file" => (
            &["path"],
            &[
                ("start_line", Kind::Line),
                ("end_line", Kind::Line),
                ("full", Kind::Flag),
                ("frames", Kind::Line),
                ("sheet_index", Kind::Line),
                ("visible_cells", Kind::Text),
                ("content_layers", Kind::Array),
                ("start_page", Kind::Line),
                ("end_page", Kind::Line),
                ("start_seconds", Kind::Seconds),
                ("end_seconds", Kind::Seconds),
            ],
        ),
        "list_dir" | "view_image" => (&["path"], &[]),
        "find_files" => (&["pattern"], &[("path", Kind::Text)]),
        "grep_search" => (
            &["query"],
            &[
                ("path", Kind::Text),
                ("case_insensitive", Kind::Flag),
                ("regex", Kind::Flag),
                ("symbol", Kind::Flag),
                ("semantic", Kind::Flag),
            ],
        ),
        "office_create" => (
            &["path", "format"],
            &[
                ("title", Kind::Text),
                ("sections", Kind::Array),
                ("sheets", Kind::Array),
                ("slides", Kind::Array),
            ],
        ),
        "write_file" => (&["path", "content"], &[]),
        "edit_file" => (
            &["path"],
            &[
                ("target", Kind::Text),
                ("replacement", Kind::Text),
                ("edits", Kind::Edits),
                ("start_line", Kind::Line),
                ("end_line", Kind::Line),
            ],
        ),
        "shell" => (
            &["command"],
            &[("timeout_secs", Kind::Timeout), ("shell_type", Kind::Text)],
        ),
        "desktop_windows" => (&[], &[]),
        "desktop_observe" => (&[], &[("include_image", Kind::Flag)]),
        "desktop_act" => (&["action"], &[("target", Kind::Text)]),
        "desktop_reflex" => (&["command"], &[]),
        "apply_patch" => (&[], &[("patch", Kind::Text), ("input", Kind::Text)]),
        "load_skill" => (&["name"], &[]),
        "code_definition" | "code_hover" => (
            &["path"],
            &[("line", Kind::ZeroBased), ("character", Kind::ZeroBased)],
        ),
        "code_references" => (
            &["path"],
            &[
                ("line", Kind::ZeroBased),
                ("character", Kind::ZeroBased),
                ("include_declarations", Kind::Flag),
            ],
        ),
        "code_symbols" => (&["path"], &[("query", Kind::Text)]),
        "code_diagnostics" => (&["path"], &[("diagnostics_budget_ms", Kind::BudgetMs)]),
        "repo_map" => (
            &[],
            &[
                ("token_budget", Kind::Line),
                ("focus_paths", Kind::Array),
                ("exclude_globs", Kind::Array),
            ],
        ),
        "ast_edit" => (
            &["path", "op"],
            &[
                ("start_line", Kind::ZeroBased),
                ("start_character", Kind::ZeroBased),
                ("end_line", Kind::ZeroBased),
                ("end_character", Kind::ZeroBased),
                ("new_text", Kind::Text),
                ("new_name", Kind::Text),
                ("node_kind", Kind::Text),
                ("expected_text", Kind::Text),
            ],
        ),
        "web_search" => (&["query"], &[("max_results", Kind::Line)]),
        "web_fetch" => (&["url"], &[("max_chars", Kind::Chars)]),
        "browser" => (
            &["action"],
            &[
                ("url", Kind::Text),
                ("selector", Kind::Text),
                ("text", Kind::Text),
                ("js", Kind::Text),
                ("path", Kind::Text),
            ],
        ),
        _ => return Err("unknown tool".into()),
    };
    for key in args.keys() {
        if !required.contains(&key.as_str())
            && !optional.iter().any(|(name, _)| *name == key.as_str())
        {
            // The name is text the model produced; only a plain identifier is echoed back.
            let plain =
                key.len() <= 32 && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
            let shown = if plain {
                format!(" {key}")
            } else {
                String::new()
            };
            return Err(format!("{tool}: unknown argument{shown}").into());
        }
    }
    for key in required {
        if !args.get(*key).is_some_and(Value::is_string) {
            return Err(format!("{tool}: {key} must be a string").into());
        }
    }
    for (key, kind) in optional {
        if let Some(value) = args.get(*key)
            && !kind.check(value)
        {
            return Err(format!("{tool}: {key} must be {}", kind.expect()).into());
        }
    }
    // `Map` indexing panics on a missing key, so every optional lookup goes through `get`.
    let text = |key: &str| args.get(key).and_then(Value::as_str).unwrap();
    match tool {
        "read_file"
            if args
                .get("start_line")
                .and_then(Value::as_u64)
                .zip(args.get("end_line").and_then(Value::as_u64))
                .is_some_and(|(start, end)| start > end) =>
        {
            return Err("read_file: start_line must not exceed end_line".into());
        }
        "edit_file" => {
            let has = |key: &str| args.contains_key(key);
            let start = args.get("start_line").and_then(Value::as_u64);
            let end = args.get("end_line").and_then(Value::as_u64);
            let range = start.is_some() || end.is_some();
            if has("edits") {
                if range || has("target") || has("replacement") {
                    return Err(if range {
                        "edit_file: start_line/end_line cannot be combined with edits"
                    } else {
                        "edit_file: give either target and replacement, or edits"
                    }
                    .into());
                }
            } else if range {
                // A line range replaces those lines: replacement is required, target only verifies them.
                let Some(start) = start else {
                    return Err(
                        "edit_file: a line range needs start_line (end_line defaults to start_line)"
                            .into(),
                    );
                };
                if start > end.unwrap_or(start) {
                    return Err("edit_file: start_line must not exceed end_line".into());
                }
                if !has("replacement") {
                    return Err("edit_file: a line range needs replacement; target is optional".into());
                }
            } else if !(has("target") && has("replacement")) {
                return Err("edit_file: give either target and replacement, or edits".into());
            }
            let targets = args
                .get("edits")
                .and_then(Value::as_array)
                .map(|edits| {
                    edits
                        .iter()
                        .map(|edit| edit["target"].as_str().unwrap())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_else(|| {
                    args.get("target")
                        .and_then(Value::as_str)
                        .into_iter()
                        .collect()
                });
            if targets.iter().any(|target| target.is_empty()) {
                return Err("edit_file: target must not be empty".into());
            }
        }
        "find_files" if text("pattern").is_empty() => {
            return Err("find_files: pattern must not be empty".into());
        }
        "grep_search" if text("query").is_empty() => {
            return Err("grep_search: query must not be empty".into());
        }
        "web_fetch" if text("url").is_empty() => {
            return Err("web_fetch: url must not be empty".into());
        }
        "browser" => match text("action") {
            "navigate" => {
                if args.get("url").and_then(Value::as_str).is_none_or(str::is_empty) {
                    return Err("browser: navigate requires a non-empty url".into());
                }
            }
            "text" => {}
            "click" => {
                if args
                    .get("selector")
                    .and_then(Value::as_str)
                    .is_none_or(str::is_empty)
                {
                    return Err("browser: click requires a non-empty selector".into());
                }
            }
            "type" => {
                if args
                    .get("selector")
                    .and_then(Value::as_str)
                    .is_none_or(str::is_empty)
                {
                    return Err("browser: type requires a non-empty selector".into());
                }
                if args.get("text").and_then(Value::as_str).is_none() {
                    return Err("browser: type requires text".into());
                }
            }
            "eval" => {
                if args.get("js").and_then(Value::as_str).is_none_or(str::is_empty) {
                    return Err("browser: eval requires non-empty js".into());
                }
            }
            "screenshot" => {
                if args.get("path").and_then(Value::as_str).is_some_and(str::is_empty) {
                    return Err("browser: screenshot path must not be empty".into());
                }
            }
            other => {
                return Err(format!(
                    "browser: unknown action {other:?} (expected navigate, text, click, type, eval, or screenshot)"
                )
                .into());
            }
        },
        _ => (),
    }
    Ok(())
}

pub(crate) async fn bounded_read(
    reader: impl tokio::io::AsyncRead + Unpin,
) -> crate::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader
        .take((OUTPUT_LIMIT + 1) as u64)
        .read_to_end(&mut bytes)
        .await?;
    if bytes.len() > OUTPUT_LIMIT {
        return Err("shell output exceeds limit".into());
    }
    Ok(bytes)
}

// Tokio's Windows pipe reads use blocking threads. Dropping an in-flight read
// still leaves runtime shutdown waiting for the last inherited writer to exit.
#[cfg(windows)]
pub(crate) async fn read_pipe(reader: &mut File, buf: &mut [u8]) -> io::Result<usize> {
    use std::os::windows::io::{AsRawHandle, RawHandle};
    unsafe extern "system" {
        fn PeekNamedPipe(pipe: RawHandle, data: *mut u8, size: u32, read: *mut u32,
            available: *mut u32, left: *mut u32) -> i32;
    }
    loop {
        let mut available = 0;
        let null = std::ptr::null_mut();
        if unsafe { PeekNamedPipe(reader.as_raw_handle(), std::ptr::null_mut(), 0, null, &mut available, null) } == 0 {
            let error = io::Error::last_os_error();
            return if error.kind() == io::ErrorKind::BrokenPipe { Ok(0) } else { Err(error) };
        }
        if available > 0 {
            let count = buf.len().min(available as usize);
            tokio::task::consume_budget().await;
            return std::io::Read::read(reader, &mut buf[..count]);
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

pub(crate) struct PipeCapture {
    pub(crate) text: String,
    pub(crate) bytes: usize,
    pub(crate) lines: usize,
    pub(crate) newline: bool,
}

/// Drains until EOF or the Windows post-exit cutoff so the shell never blocks on a full pipe.
pub(crate) async fn drain_bounded_read(
    limit: usize,
    #[cfg(unix)] mut reader: impl tokio::io::AsyncRead + Unpin,
    #[cfg(unix)] mut frame: Option<&mut shell_pool::Frame<'_>>,
    #[cfg(windows)] mut reader: File,
    #[cfg(windows)] mut exit: tokio::sync::watch::Receiver<()>,
) -> crate::Result<PipeCapture> {
    let head_keep = if limit == OUTPUT_LIMIT { limit / 2 } else { limit - 64 * 1024 };
    let mut lines = 0;
    let mut newline = false;
    let tail_keep = limit - head_keep;

    let mut head = Vec::new();
    let mut tail = VecDeque::new();
    let mut truncated = false;
    let mut total: usize = 0;
    let mut buf = [0u8; 4096];

    // A launched Windows GUI may keep the shell's pipes open for its entire lifetime.
    #[cfg(windows)]
    let mut cutoff = std::pin::pin!(async {
        let _ = exit.changed().await;
        tokio::time::sleep(Duration::from_millis(200)).await;
    });
    loop {
        #[cfg(windows)]
        let n = tokio::select! {
            biased;
            _ = &mut cutoff => break,
            read = read_pipe(&mut reader, &mut buf) => read?,
        };
        #[cfg(unix)]
        let n = match &mut frame {
            Some(frame) => frame.read(&mut reader, &mut buf).await?,
            None => reader.read(&mut buf).await?,
        };
        if n == 0 {
            break;
        }
        total = total.saturating_add(n);
        let chunk = &buf[..n];
        lines += chunk.iter().filter(|&&b| b == b'\n').count();
        newline = chunk.last() == Some(&b'\n');
        if !truncated {
            if head.len() + n <= limit {
                head.extend_from_slice(chunk);
                continue;
            }
            truncated = true;
            if head.len() > head_keep {
                let overflow = head.split_off(head_keep);
                append_tail(&mut tail, &overflow, tail_keep);
            }
            let head_need = head_keep.saturating_sub(head.len());
            let (to_head, to_tail) = chunk.split_at(head_need.min(n));
            head.extend_from_slice(to_head);
            append_tail(&mut tail, to_tail, tail_keep);
        } else if tail_keep != 0 {
            append_tail(&mut tail, chunk, tail_keep);
        }
    }

    let capture = |text| PipeCapture { text, bytes: total, lines: lines + usize::from(total > 0 && !newline), newline };
    if !truncated {
        return Ok(capture(decode_shell_bytes(&head)));
    }
    let omitted = total.saturating_sub(head.len() + tail.len());
    // Only the retention boundaries were cut: the head ends mid-stream and the tail
    // starts there, so a character split by them is trimmed and nothing else is.
    let mut out = decode_cut_shell_bytes(&head, Cut { start: false, end: true });
    out.push_str(&format!(
        "\n... [output truncated: {omitted} bytes omitted; total {total} bytes] ...\n"
    ));
    out.push_str(&decode_cut_shell_bytes(
        tail.make_contiguous(),
        Cut { start: true, end: false },
    ));
    Ok(capture(out))
}

#[cfg(all(test, windows))]
#[tokio::test]
pub(crate) async fn shell_keeps_output_when_a_descendant_holds_the_pipe_open() {
    use std::os::windows::io::OwnedHandle;
    let (reader, mut writer) = std::io::pipe().unwrap();
    let reader = File::from(OwnedHandle::from(reader));
    let (exited, exit) = tokio::sync::watch::channel(());
    std::io::Write::write_all(&mut writer, b"launched").unwrap();
    drop(exited);
    let output = tokio::time::timeout(Duration::from_secs(2), drain_bounded_read(OUTPUT_LIMIT, reader, exit))
        .await
        .expect("still waiting for the descendant to close the pipe")
        .unwrap();
    assert_eq!(output.text, "launched");
}

/// How long a child whose containment failed may take to end before the cleanup error is
/// reported. The child also carries kill-on-drop, so a child outliving this stays killed.
pub(crate) const CONTAINMENT_CLEANUP: Duration = Duration::from_secs(5);

pub(crate) async fn contain_child(
    child: &mut tokio::process::Child,
    attach: impl FnOnce(&tokio::process::Child) -> Option<platform::Group>,
) -> crate::Result<platform::Group> {
    let Some(group) = attach(child) else {
        let mut report = String::from("shell containment initialization failed");
        if let Err(error) = child.start_kill() {
            report.push_str(&format!("; termination failed: {error}"));
        }
        match tokio::time::timeout(CONTAINMENT_CLEANUP, child.wait()).await {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => report.push_str(&format!("; reap failed: {error}")),
            Err(_) => report.push_str("; reap timed out"),
        }
        return Err(report.into());
    };
    Ok(group)
}

pub(crate) const CP_UTF8: u32 = 65001;

pub(crate) const CP_GBK: u32 = 936;

#[cfg(not(windows))]
pub(crate) fn unavailable_code_page(_: u32, _: bool, _: &[u8]) -> Option<String> {
    None
}

/// Which ends of a buffer continue beyond it: a retained head was cut at its end, a
/// retained tail at its start. A complete capture is cut at neither.
#[derive(Clone, Copy, Default)]
pub(crate) struct Cut {
    pub(crate) start: bool,
    pub(crate) end: bool,
}

/// Decode a complete capture: nothing was cut, so nothing is dropped.
pub(crate) fn decode_shell_bytes(bytes: &[u8]) -> String {
    decode_shell_bytes_cut(bytes, false)
}

/// Decode a capture whose tail was cut when it was bounded.
pub(crate) fn decode_shell_bytes_cut(bytes: &[u8], cut_end: bool) -> String {
    decode_cut_shell_bytes(bytes, Cut { start: false, end: cut_end })
}

pub(crate) fn decode_cut_shell_bytes(bytes: &[u8], cut: Cut) -> String {
    #[cfg(windows)]
    {
        decode_windows_shell_output(bytes, active_windows_code_page(), decode_windows_code_page, cut)
    }
    #[cfg(not(windows))]
    {
        decode_shell_bytes_with(bytes, 0, unavailable_code_page, cut)
    }
}

/// UTF-8 text of `bytes`, or `None` when they are not UTF-8. Only a leading continuation
/// sequence (cut start) and a trailing incomplete sequence (cut end) are dropped.
pub(crate) fn utf8_shell_text(bytes: &[u8], cut: Cut) -> Option<String> {
    match std::str::from_utf8(bytes) {
        Ok(text) => Some(text.to_owned()),
        Err(error) if cut.end && error.error_len().is_none() => {
            Some(std::str::from_utf8(&bytes[..error.valid_up_to()]).ok()?.to_owned())
        }
        Err(_) => None,
    }
}

/// Bytes a cut may have split: continuation bytes at a cut start, and the lead byte of a
/// double-byte character at a cut end.
pub(crate) fn without_split_head(bytes: &[u8], cut: Cut) -> &[u8] {
    if !cut.start {
        return bytes;
    }
    let drop = bytes
        .iter()
        .take(3)
        .take_while(|byte| (**byte & 0xC0) == 0x80)
        .count();
    &bytes[drop..]
}

pub(crate) fn without_split_gbk_tail(bytes: &[u8], cut: Cut) -> &[u8] {
    if !cut.end {
        return bytes;
    }
    let mut index = 0;
    while index < bytes.len() {
        let lead = bytes[index];
        if lead < 0x80 {
            index += 1;
        } else if (0x81..=0xFE).contains(&lead) {
            if index + 1 == bytes.len() {
                return &bytes[..index];
            }
            index += 2;
        } else {
            return bytes;
        }
    }
    bytes
}

pub(crate) fn decode_shell_bytes_with<F>(bytes: &[u8], code_page: u32, mut convert: F, cut: Cut) -> String
where
    F: FnMut(u32, bool, &[u8]) -> Option<String>,
{
    let bytes = without_split_head(bytes, cut);
    if let Some(text) = utf8_shell_text(bytes, cut) {
        return text;
    }
    if code_page == CP_UTF8 || code_page == CP_GBK {
        let bytes = without_split_gbk_tail(bytes, cut);
        if let Some(text) = convert(CP_GBK, true, bytes) {
            return text;
        }
        return String::from_utf8_lossy(bytes).into_owned();
    }
    if let Some(text) = convert(code_page, false, bytes) {
        return text;
    }
    String::from_utf8_lossy(bytes).into_owned()
}

#[cfg(windows)]
pub(crate) fn active_windows_code_page() -> u32 {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetOEMCP() -> u32;
    }
    // Console programs such as cmd.exe write in the OEM code page, not the ANSI one.
    unsafe { GetOEMCP() }
}

/// UTF-16LE text of `bytes` when they carry its BOM, or the NUL bytes that ASCII text
/// has in that encoding (`reg query`, `wsl`, PowerShell redirects).
#[cfg(any(windows, test))]
pub(crate) fn utf16le_shell_text(bytes: &[u8]) -> Option<String> {
    let body = bytes.strip_prefix(&[0xFF, 0xFE][..]).unwrap_or(bytes);
    let nul_bytes = body.contains(&0);
    let odd_nul = body.iter().skip(1).step_by(2).all(|byte| *byte == 0);
    if !body.is_empty() && !(nul_bytes && odd_nul) {
        return None;
    }
    let units: Vec<u16> = body.as_chunks::<2>().0.iter().map(|pair| u16::from_le_bytes(*pair)).collect();
    Some(String::from_utf16_lossy(&units))
}

/// Windows shell output: UTF-16LE when the bytes say so, else the whole buffer when it
/// is UTF-8, else line by line, so one OEM line leaves the UTF-8 lines intact and an
/// OEM line is converted with the OEM code page (`GetOEMCP`), lossy when it cannot be.
#[cfg(any(windows, test))]
pub(crate) fn decode_windows_shell_output<F>(bytes: &[u8], code_page: u32, mut convert: F, cut: Cut) -> String
where
    F: FnMut(u32, bool, &[u8]) -> Option<String>,
{
    if let Some(text) = utf16le_shell_text(bytes) {
        return text;
    }
    let bytes = without_split_head(bytes, cut);
    let lines: Vec<&[u8]> = bytes.split_inclusive(|byte| *byte == b'\n').collect();
    let last = lines.len().saturating_sub(1);
    let mut text = String::new();
    for (index, line) in lines.iter().enumerate() {
        let end = cut.end && index == last;
        let line = if matches!(code_page, CP_UTF8 | CP_GBK) { without_split_gbk_tail(line, Cut { start: false, end }) } else { line };
        let decoded = std::str::from_utf8(line)
            .ok()
            .map(|s| s.to_owned())
            .or_else(|| convert(code_page, false, line))
            .unwrap_or_else(|| String::from_utf8_lossy(line).into_owned());
        text.push_str(&decoded);
    }
    text
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const MB_ERR_INVALID_CHARS: u32 = 0x8;

/// `MultiByteToWideChar` validates CP_UTF8 and CP936 only when asked to; a strict
/// conversion must be refused by the API itself, not by inspecting its result.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn conversion_flags(code_page: u32, strict: bool) -> u32 {
    if strict && matches!(code_page, CP_UTF8 | CP_GBK) {
        MB_ERR_INVALID_CHARS
    } else {
        0
    }
}

#[cfg(any(windows, test))]
pub(crate) fn valid_gbk(bytes: &[u8]) -> bool {
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte < 0x80 {
            index += 1;
            continue;
        }
        if !(0x81..=0xFE).contains(&byte) || index + 1 >= bytes.len() {
            return false;
        }
        let trail = bytes[index + 1];
        if !((0x40..=0x7E).contains(&trail) || (0x80..=0xFE).contains(&trail)) {
            return false;
        }
        index += 2;
    }
    true
}

/// The patch text of `apply_patch`: `input` is the alias some models use for `patch`.
pub(crate) fn patch_argument(args: &Value) -> crate::Result<&str> {
    if let (Some(patch), Some(input)) = (args["patch"].as_str(), args["input"].as_str())
        && patch.trim() != input.trim()
        && !patch.trim().is_empty()
        && !input.trim().is_empty()
    {
        return Err("apply_patch: give either patch or input, not both".into());
    }
    [args["patch"].as_str(), args["input"].as_str()]
        .into_iter()
        .flatten()
        .find(|text| !text.trim().is_empty())
        .ok_or_else(|| "apply_patch: patch must be a string".into())
}

/// The directory `find_files` lists under, as the `@alias/`-free prefix of every path it
/// reports. `None` when no `path` was given.
pub(crate) fn find_scope(path: Option<&str>) -> crate::Result<Option<String>> {
    match path.map(str::trim).filter(|path| !path.is_empty()) {
        Some(root) => Ok(Some(format!("{}/", Tools::parts(root)?.join("/")))),
        None => Ok(None),
    }
}

/// One spelling per path: a `\\?\` prefix is dropped, a path under the workspace root
/// becomes root-relative and `@alias\rest` uses the separator of `@alias/rest`.
/// `None` when the path needs no rewrite.
pub(crate) fn normalize_path_argument(root: &Path, path: &str) -> Option<String> {
    let stripped = strip_verbatim(path);
    let mut next = stripped.as_ref().to_owned();
    if let Some(rest) = next.strip_prefix('@') {
        if rest.contains('\\') {
            next = format!("@{}", rest.replace('\\', "/"));
        }
    } else if let Ok(rest) = Path::new(next.as_str()).strip_prefix(root) {
        let relative = rest.to_string_lossy().replace('\\', "/");
        if !relative.is_empty() {
            next = relative;
        }
    }
    (next != path).then_some(next)
}

fn strip_verbatim(path: &str) -> std::borrow::Cow<'_, str> {
    use std::borrow::Cow;
    if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        return Cow::Owned(format!(r"\\{rest}"));
    }
    if let Some(rest) = path.strip_prefix(r"\\?\") {
        return Cow::Owned(rest.to_owned());
    }
    Cow::Borrowed(path)
}

/// Rewrites the `path` argument of a tool call in place, before validation and dispatch.
pub(crate) fn normalize_call_path(root: &Path, args: &mut Value) {
    let Some(path) = args["path"].as_str().and_then(|path| normalize_path_argument(root, path)) else {
        return;
    };
    if let Some(map) = args.as_object_mut() {
        map.insert("path".to_owned(), json!(path));
    }
}

#[cfg(test)]
mod oem_decode_tests {
    use super::*;

    /// Stands in for `MultiByteToWideChar`: the line keeps its `\n`, which every
    /// code page accepts, and only the known sequences convert.
    fn oem(code_page: u32, _: bool, bytes: &[u8]) -> Option<String> {
        let (text, newline) = match bytes.strip_suffix(b"\n") {
            Some(text) => (text, "\n"),
            None => (bytes, ""),
        };
        let text = match (code_page, text) {
            (936, b"\xd6\xd0\xce\xc4") => "中文",
            (936, b"a\xd6\xd0") => "a中",
            (437, b"\x82\xa0") => "é",
            _ => return None,
        };
        Some(format!("{text}{newline}"))
    }

    #[test]
    fn oem_decode() {
        let plain = |bytes: &[u8]| decode_windows_shell_output(bytes, 437, unavailable_code_page, Cut::default());
        assert_eq!(plain(b"\xFF\xFEh\x00i\x00\r\x00\n\x00"), "hi\r\n");
        assert_eq!(plain(b"d\x00i\x00r\x00 \x00\r\x00\n\x00"), "dir \r\n");
        assert_eq!(plain(b"plain utf8 \xe4\xb8\xad\r\n"), "plain utf8 中\r\n");
        assert_eq!(plain(b"ascii\n"), "ascii\n");
        assert_eq!(plain(b"\xff\xfe"), "");
        let mixed = decode_windows_shell_output(b"ok\n\xd6\xd0\xce\xc4\n\xe4\xb8\xad\n", 936, oem, Cut::default());
        assert_eq!(mixed, "ok\n中文\n中\n");
        let oem_line = decode_windows_shell_output(b"dir\n\x82\xa0\n", 437, oem, Cut::default());
        assert_eq!(oem_line, "dir\né\n");
        let cut = decode_windows_shell_output(b"a\xd6\xd0\xce", 936, oem, Cut { start: false, end: true });
        assert_eq!(cut, "a中");
        let broken = decode_windows_shell_output(b"x\xff\n", 437, unavailable_code_page, Cut::default());
        assert_eq!(broken, "x\u{FFFD}\n");
    }
}
