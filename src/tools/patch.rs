use super::{Tools, WRITE_LIMIT, read_up_to};
use crate::{
    Result,
    platform::{self, Dir, Refusal, Staged},
};
use std::{
    borrow::Cow,
    collections::{BTreeMap, HashSet},
    ffi::OsStr,
    fs::Permissions,
};

struct Change<'a> {
    path: &'a str,
    before: Option<(Vec<u8>, Permissions)>,
    after: Option<String>,
    /// A hunk of this file only fit after whitespace normalization.
    tolerant: bool,
}

fn snapshot(dir: &Dir, name: &str) -> Result<Option<(Vec<u8>, Permissions)>> {
    let Some((file, mode)) = dir.open_file(name)? else {
        return Ok(None);
    };
    #[cfg(windows)]
    if mode.readonly() {
        return Err("cannot patch a read-only file".into());
    }
    let (bytes, over) = read_up_to(&file, WRITE_LIMIT)?;
    if over {
        return Err("file exceeds edit limit".into());
    }
    Ok(Some((bytes, mode)))
}

fn split_ops<'a>(ops: &[(char, &'a str)]) -> (Vec<&'a str>, Vec<&'a str>) {
    let mut old = Vec::new();
    let mut new = Vec::new();
    for &(prefix, text) in ops {
        match prefix {
            ' ' => {
                old.push(text);
                new.push(text);
            }
            '-' => old.push(text),
            _ => new.push(text),
        }
    }
    (old, new)
}

/// Remove a copied file BOM from the first old line of a hunk when it starts there.
/// Leading additions come before that old line, so skip them.
fn strip_first_old_bom<'a>(ops: &mut [(char, &'a str)]) -> bool {
    for (prefix, text) in ops {
        if !matches!(*prefix, ' ' | '-') {
            continue;
        }
        return match text.strip_prefix('\u{feff}') {
            Some(stripped) => {
                *text = stripped;
                true
            }
            None => false,
        };
    }
    false
}

/// Remove a copied file BOM from the first added line when the hunk writes line 1.
/// A context line is existing file content, so its literal U+FEFF is never stripped.
fn strip_first_new_bom<'a>(ops: &mut [(char, &'a str)]) {
    for (prefix, text) in ops {
        match *prefix {
            '-' => continue,
            '+' => {
                if let Some(stripped) = text.strip_prefix('\u{feff}') {
                    *text = stripped;
                }
                return;
            }
            _ => return,
        }
    }
}

/// Unique exact match first, else unique whitespace-tolerant match.
/// `Err(Some(start))` is an ambiguous exact match; `Err(None)` is no match.
fn locate_hunk(rest: &[&str], old: &[&str]) -> std::result::Result<(usize, bool), Option<usize>> {
    let mut exact = rest
        .windows(old.len())
        .enumerate()
        .filter(|(_, window)| *window == old);
    let found = exact.next();
    if let Some((start, _)) = found
        && exact.next().is_none()
    {
        return Ok((start, false));
    }
    if let Some(start) = tolerant_window(rest, old) {
        return Ok((start, true));
    }
    Err(found.map(|(start, _)| start))
}

fn hunk_failure(
    rest: &[&str],
    old: &[&str],
    before: usize,
    found: Option<usize>,
    source: &str,
) -> String {
    let line_endings = if source.contains("\r\n") {
        "; the file uses CRLF line endings"
    } else {
        ""
    };
    match found {
        Some(_) => format!(
            "ambiguous hunk context: matches {}; add context lines until it is unique",
            matched_lines(rest, old, before)
        ),
        None => match closest_passages(rest, before + 1, old) {
            Some(passages) => {
                format!("hunk context not found; closest passages:\n{passages}{line_endings}")
            }
            None => format!("hunk context not found{line_endings}"),
        },
    }
}

const BOM_AMBIGUITY: &str = "ambiguous hunk context: the target line could carry the copied file BOM or be a literal U+FEFF line; add context lines until it is unique";

// Match each hunk against the untouched tail, never against an earlier replacement.
// The flag tells whether a hunk only fit after whitespace normalization.
fn update(source: &str, mut lines: &[&str]) -> Result<(String, bool)> {
    if lines.is_empty() {
        return Err("missing @@ hunk".into());
    }
    // A leading BOM is file metadata, not part of line 1: hunks match the body and
    // the same BOM returns at the front of the result.
    let (bom, source) = match source.strip_prefix('\u{feff}') {
        Some(rest) => ("\u{feff}", rest),
        None => ("", source),
    };
    let newline = if source.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let original = source.lines().collect::<Vec<_>>();
    let mut rest = original.as_slice();
    let mut result: Vec<Cow<'_, str>> = Vec::new();
    let mut tolerant = false;
    while let Some((&header, body)) = lines.split_first() {
        if header != "@@" && !header.starts_with("@@ ") {
            return Err("expected @@ hunk".into());
        }
        let end = body
            .iter()
            .position(|s| s.starts_with("@@"))
            .unwrap_or(body.len());
        let hunk;
        (hunk, lines) = body.split_at(end);
        // (prefix, text) per hunk line: ' ' is context, '-' removed, '+' added.
        let mut ops: Vec<(char, &str)> = Vec::new();
        for line in hunk {
            let Some(prefix @ (' ' | '-' | '+')) = line.chars().next() else {
                return Err("expected space, - or + in hunk".into());
            };
            ops.push((prefix, &line[prefix.len_utf8()..]));
        }
        let (mut old, mut new) = split_ops(&ops);
        if old == new {
            return Err("empty or unchanged hunk".into());
        }
        let before = original.len() - rest.len();
        let (start, rebased): (usize, Option<Vec<Cow<'_, str>>>) = if old.is_empty() {
            if !rest.is_empty() {
                return Err("insertion requires context".into());
            }
            // Only a marker written at the start of both original and output files
            // is the copied file BOM; an append keeps its literal U+FEFF.
            if !bom.is_empty() && before == 0 && result.is_empty() {
                strip_first_new_bom(&mut ops);
                new = split_ops(&ops).1;
            }
            (0, None)
        } else {
            let raw_result = locate_hunk(rest, &old);
            // A copied marker on line 1 is only a candidate at absolute original and
            // output byte zero, checked before uniqueness anywhere later in the tail.
            let normalized_candidate = match bom.is_empty() {
                true => None,
                false if before == 0 && result.is_empty() => {
                    let mut normalized_ops = ops.clone();
                    if !strip_first_old_bom(&mut normalized_ops) {
                        None
                    } else {
                        let (normalized_old, normalized_new) = split_ops(&normalized_ops);
                        let relaxed = if !normalized_old.is_empty()
                            && rest.starts_with(&normalized_old)
                        {
                            Some(false)
                        } else if tolerant_window_at_start(rest, &normalized_old) {
                            Some(true)
                        } else {
                            None
                        };
                        relaxed.map(|relaxed| {
                            (0, relaxed, normalized_ops, normalized_old, normalized_new)
                        })
                    }
                }
                _ => None,
            };
            let (start, relaxed) = match raw_result {
                Ok(found) => {
                    if normalized_candidate.is_some() {
                        return Err(BOM_AMBIGUITY.into());
                    }
                    found
                }
                Err(Some(found)) => {
                    return Err(hunk_failure(rest, &old, before, Some(found), source).into());
                }
                Err(None) => match normalized_candidate {
                    Some((start, relaxed, normalized_ops, normalized_old, normalized_new)) => {
                        if tolerant_window_any(rest, &old) {
                            return Err(BOM_AMBIGUITY.into());
                        }
                        ops = normalized_ops;
                        old = normalized_old;
                        new = normalized_new;
                        (start, relaxed)
                    }
                    None => {
                        return Err(hunk_failure(rest, &old, before, None, source).into());
                    }
                },
            };
            // Normalize only the copied marker at the very start of both files.
            let at_file_start = before == 0 && start == 0 && result.is_empty();
            if at_file_start
                && !bom.is_empty()
                && !old.first().is_some_and(|line| line.starts_with('\u{feff}'))
            {
                strip_first_new_bom(&mut ops);
                new = split_ops(&ops).1;
            }
            if relaxed {
                // Context lines keep the file's own whitespace; added lines take its indentation.
                let (file_indent, old_indent) = (indent(rest[start]), indent(old[0]));
                // The match holds one file line per context or removed line: a removed line
                // gives up its place, and the context after it keeps its own line of the file.
                let mut index = 0;
                let rebased = ops
                    .iter()
                    .filter_map(|(prefix, text)| match *prefix {
                        ' ' => {
                            let line = rest[start + index];
                            index += 1;
                            Some(Cow::Borrowed(line))
                        }
                        '-' => {
                            index += 1;
                            None
                        }
                        _ => Some(re_indent(text, old_indent, file_indent)),
                    })
                    .collect();
                tolerant = true;
                (start, Some(rebased))
            } else {
                (start, None)
            }
        };
        result.extend(rest[..start].iter().copied().map(Cow::Borrowed));
        match rebased {
            Some(rebased) => result.extend(rebased),
            None => result.extend(new.into_iter().map(Cow::Borrowed)),
        }
        rest = &rest[start + old.len()..];
    }
    result.extend(rest.iter().copied().map(Cow::Borrowed));
    let mut text = result.join(newline);
    // An empty last line only exists as terminated, even without a final newline in the file.
    if !result.is_empty()
        && (source.is_empty()
            || source.ends_with('\n')
            || result.last().is_some_and(|line| line.is_empty()))
    {
        text.push_str(newline);
    }
    if !bom.is_empty() {
        text.insert_str(0, bom);
    }
    Ok((text, tolerant))
}

/// The lines a hunk's context matches, for the ambiguity error.
fn matched_lines(rest: &[&str], old: &[&str], before: usize) -> String {
    let mut text = String::new();
    for (listed, start) in rest
        .windows(old.len())
        .enumerate()
        .filter(|(_, window)| *window == old)
        .map(|(index, _)| index)
        .enumerate()
    {
        if listed == 8 {
            text.push_str(", ...");
            break;
        }
        if listed > 0 {
            text.push_str(", ");
        }
        let first = before + start + 1;
        if old.len() == 1 {
            text.push_str(&format!("line {first}"));
        } else {
            text.push_str(&format!("lines {first}-{}", first + old.len() - 1));
        }
    }
    text
}

// Matching helpers shared by `apply_patch` and `edit_file`: whitespace-normalized
// comparison, the tolerant match, and the closest passages quoted when a match fails.

/// Longest candidates section, in bytes, in a failed-match error.
const PASSAGE_BUDGET: usize = 1800;
/// Window similarity (0..=1000) below which a place is not worth quoting.
const PASSAGE_FLOOR: u32 = 350;
/// Target lines compared per window; longer targets are sampled evenly.
const PASSAGE_PROBES: usize = 16;
/// Context lines quoted before and after a candidate.
const PASSAGE_CONTEXT: usize = 3;

/// `text` with every whitespace run reduced to one space, plus a flag per output byte
/// telling whether that space replaced a run containing a line break.
fn fold(text: &str) -> (String, Vec<bool>) {
    let mut folded = String::with_capacity(text.len());
    let mut breaks = Vec::with_capacity(text.len());
    let mut run: Option<usize> = None;
    for c in text.chars() {
        if c.is_whitespace() {
            match run {
                Some(index) if c == '\n' => breaks[index] = true,
                Some(_) => (),
                None => {
                    run = Some(folded.len());
                    folded.push(' ');
                    breaks.push(c == '\n');
                }
            }
            continue;
        }
        run = None;
        folded.push(c);
        breaks.extend(std::iter::repeat_n(false, c.len_utf8()));
    }
    (folded, breaks)
}

/// [`fold`] of `content` with the `content` byte behind each byte of the result.
fn fold_with_offsets(content: &str) -> (String, Vec<u32>, Vec<bool>) {
    let mut folded = String::with_capacity(content.len());
    let mut offsets = Vec::with_capacity(content.len());
    let mut breaks = Vec::with_capacity(content.len());
    let mut run: Option<usize> = None;
    for (offset, c) in content.char_indices() {
        if c.is_whitespace() {
            match run {
                Some(index) if c == '\n' => breaks[index] = true,
                Some(_) => (),
                None => {
                    run = Some(folded.len());
                    folded.push(' ');
                    offsets.push(offset as u32);
                    breaks.push(c == '\n');
                }
            }
            continue;
        }
        run = None;
        folded.push(c);
        offsets.extend((0..c.len_utf8()).map(|i| (offset + i) as u32));
        breaks.extend(std::iter::repeat_n(false, c.len_utf8()));
    }
    (folded, offsets, breaks)
}

/// Non-space characters of `text`, each run of whitespace reduced to one space.
fn normalized(text: &str) -> impl Iterator<Item = char> + '_ {
    let mut pending = false;
    text.chars().filter_map(move |c| {
        if c.is_whitespace() {
            if pending {
                None
            } else {
                pending = true;
                Some(' ')
            }
        } else {
            pending = false;
            Some(c)
        }
    })
}

/// `true` when `a` and `b` differ only in the amount of whitespace between and around
/// their non-space characters.
pub(super) fn whitespace_eq(a: &str, b: &str) -> bool {
    normalized(a.trim()).eq(normalized(b.trim()))
}

/// Leading whitespace of `line`.
fn indent(line: &str) -> &str {
    &line[..line.len() - line.trim_start().len()]
}

/// `text` moved from the indentation `from` to the indentation `to`.
fn re_indent<'a>(text: &'a str, from: &str, to: &str) -> Cow<'a, str> {
    match text.strip_prefix(from) {
        Some(rest) if from != to && !text.trim().is_empty() => Cow::Owned(format!("{to}{rest}")),
        _ => Cow::Borrowed(text),
    }
}

/// `text` cut to `max` bytes on a character boundary.
fn clip(text: &str, max: usize) -> &str {
    &text[..text.floor_char_boundary(max)]
}

/// The one block of `needle.len()` consecutive lines in `haystack` that equals `needle`
/// line for line once whitespace is normalized; `None` when there is none or several.
pub(super) fn tolerant_window(haystack: &[&str], needle: &[&str]) -> Option<usize> {
    if needle.is_empty() {
        return None;
    }
    let mut found = None;
    for (index, window) in haystack.windows(needle.len()).enumerate() {
        if window
            .iter()
            .zip(needle)
            .all(|(line, wanted)| whitespace_eq(line, wanted))
            && found.replace(index).is_some()
        {
            return None;
        }
    }
    found
}

/// `true` when at least one window in `haystack` equals `needle` after whitespace
/// normalization, even if several do.
fn tolerant_window_any(haystack: &[&str], needle: &[&str]) -> bool {
    !needle.is_empty()
        && haystack.windows(needle.len()).any(|window| {
            window
                .iter()
                .zip(needle)
                .all(|(line, wanted)| whitespace_eq(line, wanted))
        })
}

/// `true` when `needle` matches the first `needle.len()` lines after whitespace
/// normalization, ignoring duplicates later in the file.
fn tolerant_window_at_start(haystack: &[&str], needle: &[&str]) -> bool {
    !needle.is_empty()
        && haystack.len() >= needle.len()
        && haystack[..needle.len()]
            .iter()
            .zip(needle)
            .all(|(line, wanted)| whitespace_eq(line, wanted))
}

/// The span of `content` that equals `target` once every run of whitespace is collapsed
/// to one space, when that span is the only one, with `replacement` re-indented to the
/// indentation the file uses. Whitespace-only differences (indentation, inner spacing,
/// CRLF against LF, blank lines inside the target) are thereby forgiven; anything else
/// still fails.
pub(super) fn whitespace_tolerant_match(
    content: &str,
    target: &str,
    replacement: &str,
) -> Option<(usize, usize, String)> {
    tolerant_match(content, target, replacement, true)
}

/// `true` when `target` has any whitespace-tolerant match in `content`, unique or
/// not; a literal match still exists when several lines match.
pub(super) fn whitespace_tolerant_match_exists(content: &str, target: &str) -> bool {
    tolerant_match(content, target, "", false).is_some()
}

/// The 1-based lines every whitespace-tolerant match of `target` starts on, in file
/// order and at most `limit` of them; empty when there is none. A file that spells
/// the target with other spacing twice is ambiguous, not missing it.
pub(super) fn tolerant_match_lines(content: &str, target: &str, limit: usize) -> Vec<usize> {
    let (needle, needle_breaks) = fold(target.trim());
    if needle.is_empty() {
        return Vec::new();
    }
    let (haystack, offsets, haystack_breaks) = fold_with_offsets(content);
    haystack
        .match_indices(&needle)
        .filter(|(found, _)| {
            haystack_breaks[*found..*found + needle.len()]
                .iter()
                .zip(&needle_breaks)
                .all(|(h, n)| h == n)
        })
        .map(|(found, _)| content[..offsets[found] as usize].matches('\n').count() + 1)
        .take(limit)
        .collect()
}

/// Whitespace-tolerant match of a copied first line at byte zero; later duplicates
/// do not make it ambiguous because the copied marker identifies line 1.
pub(super) fn whitespace_tolerant_match_first_line(
    content: &str,
    target: &str,
    replacement: &str,
) -> Option<(usize, usize, String)> {
    let found = tolerant_match(content, target, replacement, false)?;
    (found.0 == 0).then_some(found)
}

fn tolerant_match(
    content: &str,
    target: &str,
    replacement: &str,
    unique: bool,
) -> Option<(usize, usize, String)> {
    let (needle, needle_breaks) = fold(target.trim());
    if needle.is_empty() {
        return None;
    }
    // Normalized copy of the file; `offsets[i]` is the byte of `content` behind its byte i.
    let (haystack, offsets, haystack_breaks) = fold_with_offsets(content);
    // A space that stands for a line break on one side must on the other too: a
    // single-line target never spans two lines, a multi-line one never collapses.
    let mut hits = haystack.match_indices(&needle).filter(|(found, _)| {
        haystack_breaks[*found..*found + needle.len()]
            .iter()
            .zip(&needle_breaks)
            .all(|(h, n)| h == n)
    });
    let (found, _) = hits.next()?;
    if unique && hits.next().is_some() {
        return None;
    }
    let mut start = offsets[found] as usize;
    let mut end = offsets[found + needle.len() - 1] as usize + 1;
    // Indentation the target carries is the file's to keep: it joins the replaced range
    // when the match starts a line, and the replacement is re-indented to match it.
    let line_start = content[..start].rfind('\n').map_or(0, |i| i + 1);
    let mut file_indent = "";
    if target.starts_with(char::is_whitespace) {
        let run = &content[line_start..start];
        if run.chars().all(char::is_whitespace) {
            start = line_start;
            file_indent = run;
        }
    }
    // A target ending in a newline takes the line terminator with it, as an exact match would.
    if target.ends_with('\n')
        && let Some(newline) = content[end..]
            .char_indices()
            .take_while(|(_, c)| c.is_whitespace())
            .find_map(|(i, c)| (c == '\n').then_some(i))
    {
        end += newline + 1;
    }
    let target_indent = indent(target);
    let mut adjusted = String::with_capacity(replacement.len());
    // Only a replacement written in the target's own indentation is shifted; one that
    // already uses another indentation is taken as is.
    let shift = indent(replacement) == target_indent && file_indent != target_indent;
    for line in replacement.split_inclusive('\n') {
        let (text, newline) = match line.strip_suffix('\n') {
            Some(text) => (text, "\n"),
            None => (line, ""),
        };
        if shift {
            adjusted.push_str(&re_indent(text, target_indent, file_indent));
        } else {
            adjusted.push_str(text);
        }
        adjusted.push_str(newline);
    }
    if content.contains("\r\n") {
        adjusted = adjusted.replace("\r\n", "\n").replace("\n", "\r\n");
    }
    Some((start, end, adjusted))
}

/// 0..=1000: how closely `line` resembles `probe`, both trimmed.
fn line_similarity(probe: &str, line: &str) -> u32 {
    if probe == line {
        return 1000;
    }
    let longest = probe.len().max(line.len()).max(1);
    let prefix = probe
        .bytes()
        .zip(line.bytes())
        .take_while(|(a, b)| a == b)
        .count();
    let suffix = probe
        .bytes()
        .rev()
        .zip(line.bytes().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let mut score = (1000 * (prefix + suffix) as u64 / longest as u64).min(1000) as u32;
    if score < 900 && probe.len() >= 12 && line.len() >= 12 && (prefix >= 3 || suffix >= 3) {
        // One text is part of the other, as with a target that covers half a line.
        if line.contains(probe) {
            score = score.max(900);
        } else if probe.contains(line) {
            score = score.max(800);
        }
    }
    score
}

fn window_similarity(window: &[&str], probes: &[(usize, &str)]) -> u32 {
    let total: u64 = probes
        .iter()
        .map(|&(j, probe)| u64::from(line_similarity(probe, window[j])))
        .sum();
    (total / probes.len() as u64) as u32
}

/// What sets `target` apart from the `passage` the file holds, in a few words.
fn differences(target: &[&str], passage: &[&str], first_number: usize) -> String {
    let describe = |ws: &str| match (ws.is_empty(), ws.contains('\t')) {
        (true, _) => "no indentation".to_owned(),
        (_, true) => format!("{} tab(s)", ws.chars().filter(|c| *c == '\t').count()),
        (_, false) => format!("{} space(s)", ws.len()),
    };
    let count = |text: &str, c: char| text.chars().filter(|x| *x == c).count();
    let mut notes: Vec<String> = Vec::new();
    for (index, (wanted, actual)) in target.iter().zip(passage).enumerate() {
        let number = first_number + index;
        // One note per kind of difference is enough.
        let fresh = |kind: &str| !notes.iter().any(|note| note.starts_with(kind));
        if whitespace_eq(wanted, actual) {
            if indent(wanted) != indent(actual) && fresh("indentation") {
                notes.push(format!(
                    "indentation: line {number} starts with {} in the file, {} in the target",
                    describe(indent(actual)),
                    describe(indent(wanted))
                ));
            } else if wanted.trim() != actual.trim() && fresh("whitespace") {
                notes.push(format!("whitespace inside line {number} differs"));
            }
            continue;
        }
        let unbalanced: Vec<String> = "()[]{}"
            .chars()
            .filter(|&c| count(wanted, c) != count(actual, c))
            .map(|c| format!("`{c}` {} vs {}", count(actual, c), count(wanted, c)))
            .collect();
        if !unbalanced.is_empty() && fresh("brackets") {
            notes.push(format!(
                "brackets: line {number} has {} (file vs target)",
                unbalanced.join(", ")
            ));
        } else if unbalanced.is_empty() && fresh("line ") {
            notes.push(format!(
                "line {number} is {:?} in the file, {:?} in the target",
                clip(actual.trim(), 60),
                clip(wanted.trim(), 60)
            ));
        }
        if notes.len() == 4 {
            break;
        }
    }
    match notes.is_empty() {
        true => "whitespace only".to_owned(),
        false => notes.join("; "),
    }
}

/// The one or two places in `lines` (numbered from `first_number`) that look most like
/// `target`, found by comparing each window of `target.len()` lines line by line. Each
/// is quoted with three lines of context, the best one with what differs, and the whole
/// stays within `PASSAGE_BUDGET` bytes.
pub(super) fn closest_passages(
    lines: &[&str],
    first_number: usize,
    target: &[&str],
) -> Option<String> {
    if target.is_empty() || lines.len() < target.len() {
        return None;
    }
    let probes: Vec<(usize, &str)> = target
        .iter()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
        .map(|(j, line)| (j, line.trim()))
        .collect();
    // A target of blank lines has nothing to compare.
    if probes.is_empty() {
        return None;
    }
    let step = (probes.len() / PASSAGE_PROBES).max(1);
    let probes: Vec<(usize, &str)> = probes.into_iter().step_by(step).collect();
    let probes = &probes[..probes.len().min(PASSAGE_PROBES)];
    let trimmed: Vec<&str> = lines.iter().map(|line| clip(line.trim(), 240)).collect();
    let mut scored: Vec<(u32, usize)> = trimmed
        .windows(target.len())
        .enumerate()
        .map(|(start, window)| (window_similarity(window, probes), start))
        .filter(|(score, _)| *score >= PASSAGE_FLOOR)
        .collect();
    if scored.is_empty() {
        return None;
    }
    scored.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    let mut chosen: Vec<(u32, usize)> = Vec::new();
    for &(score, start) in &scored {
        let overlaps = |other: usize| start < other + target.len() && other < start + target.len();
        if chosen.iter().any(|&(_, other)| overlaps(other)) {
            continue;
        }
        chosen.push((score, start));
        if chosen.len() == 2 {
            break;
        }
    }
    let mut out = String::new();
    let mut cut = false;
    for (rank, &(score, start)) in chosen.iter().enumerate() {
        let end = (start + target.len()).min(lines.len());
        if rank == 0 {
            let first = first_number + start;
            let last = first_number + end - 1;
            let preview = crate::store::redact_output(lines[start]);
            out.push_str(&format!("hint: closest match near lines {first}-{last}; re-read lines {}-{} before retrying; preview: {}\n",
                first.saturating_sub(7).max(1), (last + 7).min(first_number + lines.len() - 1),
                &preview[..preview.floor_char_boundary(preview.len().min(120))]));
        }
        let heading = format!(
            "candidate {}: lines {}-{}, line similarity {:.2}\n",
            rank + 1,
            first_number + start,
            first_number + end - 1,
            f64::from(score) / 1000.0
        );
        let note = (rank == 0).then(|| {
            format!(
                "differs: {}\n",
                differences(target, &lines[start..end], first_number + start)
            )
        });
        let quoted = (start.saturating_sub(PASSAGE_CONTEXT)
            ..(end + PASSAGE_CONTEXT).min(lines.len()))
            .map(|index| {
                let line = lines[index].trim_end();
                let shown = clip(line, 160);
                let ellipsis = if shown.len() < line.len() { "…" } else { "" };
                format!("{}: {shown}{ellipsis}\n", first_number + index)
            });
        for part in std::iter::once(heading).chain(note).chain(quoted) {
            if out.len() + part.len() > PASSAGE_BUDGET {
                cut = true;
                break;
            }
            out.push_str(&part);
        }
        if cut {
            break;
        }
    }
    if cut {
        out.push_str("…\n");
    }
    (!out.is_empty()).then_some(out)
}

impl Tools {
    pub(crate) fn patch_targets(patch: &str) -> impl Iterator<Item = &str> {
        patch.lines().filter_map(|line| {
            let ("*** Add File" | "*** Update File" | "*** Delete File", path) = line.split_once(": ")? else { return None };
            Some(path)
        })
    }

    /// The workspace spelling of a file header written with Windows separators, when
    /// that is all it is: `src\main.rs` names `src/main.rs`. A drive letter, UNC host,
    /// alternate data stream, parent step or empty segment keeps the path as written,
    /// so the validation in [`Self::plan_patch`] refuses it rather than naming another file.
    fn patch_path(path: &str) -> Option<&str> {
        let plain_components = path
            .split(['/', '\\'])
            .all(|s| !matches!(s, "" | "." | ".."));
        (path.contains('\\')
            && plain_components
            && !path.contains(':')
            && !path.starts_with(['/', '\\']))
        .then_some(path)
    }

    fn plan_patch<'a>(&self, patch: &'a str) -> Result<Vec<Change<'a>>> {
        if patch.len() > WRITE_LIMIT || patch.contains('\0') {
            return Err("invalid or oversized patch".into());
        }
        let lines = patch.lines().collect::<Vec<_>>();
        let ["*** Begin Patch", body @ .., "*** End Patch"] = lines.as_slice() else {
            return Err("expected *** Begin Patch and *** End Patch".into());
        };
        let mut body = body;
        let mut changes = Vec::new();
        let mut seen = HashSet::new();
        let mut total = 0;
        while let Some((&header, tail)) = body.split_first() {
            let (kind, path) = header.split_once(": ").ok_or("invalid file header")?;
            if let Some(rewritten) = Self::patch_path(path) {
                return Err(format!(
                    "patch path uses backslashes; write \"{}\" with forward slashes",
                    rewritten.replace('\\', "/")
                )
                .into());
            }
            if path.starts_with('@')
                || path.contains(['\\', ':'])
                || path.split('/').any(|s| matches!(s, "" | "." | ".."))
                || !seen.insert(path)
            {
                return Err(format!("invalid or duplicate patch path: {path}").into());
            }
            let end = tail
                .iter()
                .position(|s| s.starts_with("*** "))
                .unwrap_or(tail.len());
            let lines;
            (lines, body) = tail.split_at(end);
            let before = match self.parent(path, false, false) {
                Ok((dir, name)) => snapshot(&dir, &name)?,
                Err(e) if platform::refusal(e.as_ref()) == Some(Refusal::Missing) => None,
                Err(e) => return Err(e),
            };
            let mut tolerant = false;
            let after = match (kind, &before) {
                ("*** Add File", None) => {
                    let mut text = String::new();
                    for line in lines {
                        text.push_str(line.strip_prefix('+').ok_or("expected + in Add File")?);
                        text.push('\n');
                    }
                    Some(text)
                }
                ("*** Update File", Some((bytes, _))) => {
                    let (text, relaxed) = update(std::str::from_utf8(bytes)?, lines)
                        .map_err(|e| format!("{path}: {e}"))?;
                    tolerant = relaxed;
                    Some(text)
                }
                ("*** Delete File", Some(_)) if lines.is_empty() => None,
                _ => {
                    return Err(
                        format!("invalid operation or unexpected file state: {header}").into(),
                    );
                }
            };
            total +=
                before.as_ref().map_or(0, |(b, _)| b.len()) + after.as_ref().map_or(0, String::len);
            if total > 16 * WRITE_LIMIT
                || after.as_ref().is_some_and(|text| text.len() > WRITE_LIMIT)
            {
                return Err("patch exceeds write limit".into());
            }
            changes.push(Change {
                path,
                before,
                after,
                tolerant,
            });
        }
        if changes.is_empty() {
            return Err("empty patch".into());
        }
        for change in &changes {
            if change
                .path
                .match_indices('/')
                .any(|(i, _)| seen.contains(&change.path[..i]))
            {
                return Err("patch path is also a directory".into());
            }
        }
        Ok(changes)
    }

    #[cfg(test)]
    pub(super) fn apply_patch(&self, patch: &str) -> Result<String> {
        self.apply_patch_recording(patch).map(|(msg, _)| msg)
    }

    pub(super) fn apply_patch_recording(&self, patch: &str) -> Result<(String, Vec<super::FileChange>)> {
        let changes = self.plan_patch(patch)?;
        let mut created = Vec::new();
        let result = self.install(&changes, &mut created);
        if let Err(error) = result {
            let mut message = error.to_string();
            for (dir, name) in created.into_iter().rev() {
                if let Err(e) = dir.rmdir(name) {
                    message.push_str(&format!("; rollback directory {name}: {e}"));
                }
            }
            return Err(message.into());
        }
        let relaxed: Vec<&str> = changes
            .iter()
            .filter(|change| change.tolerant)
            .map(|change| change.path)
            .collect();
        let mut recorded = Vec::with_capacity(changes.len());
        for change in changes {
            let path = self.normalize_path(change.path)?;
            recorded.push(super::FileChange {
                path,
                before: change.before.map(|(bytes, _)| bytes),
                after: change.after.map(String::into_bytes),
            });
        }
        let mut message = format!("Patch applied to {} file(s).", recorded.len());
        if !relaxed.is_empty() {
            message.push_str(&format!(
                " 已按空白容错匹配 (hunk context matched after whitespace normalization): {}.",
                relaxed.join(", ")
            ));
        }
        Ok((message, recorded))
    }

    fn install<'a>(&self, changes: &[Change<'a>], created: &mut Vec<(Dir, &'a str)>) -> Result<()> {
        self.install_with(changes, created, |_| Ok(()))
    }

    fn install_with<'a>(
        &self,
        changes: &[Change<'a>],
        created: &mut Vec<(Dir, &'a str)>,
        mut preflight: impl FnMut(usize) -> Result<()>,
    ) -> Result<()> {
        let mut targets = Vec::new();
        let mut dirs = BTreeMap::new();
        for change in changes {
            let (mut dir, mut parts, _) = self.locate(change.path, false)?;
            let name = parts.pop().ok_or("missing file name")?;
            for part in parts {
                dir = match dir.child(part) {
                    Ok(child) => child,
                    Err(e)
                        if change.before.is_none()
                            && platform::refusal(e.as_ref()) == Some(Refusal::Missing) =>
                    {
                        let parent = dir.reopen()?;
                        dir.mkdir(part)?;
                        created.push((parent, part));
                        dir.child(part)?
                    }
                    Err(e) => return Err(e),
                };
            }
            let key = dir.lock_key()?;
            dirs.entry(key).or_insert(dir);
            targets.push((key, name, change));
        }
        let _locks = dirs.values().map(Dir::lock).collect::<Result<Vec<_>>>()?;
        let mut batch = Vec::new();
        for (key, name, change) in targets {
            let dir = &dirs[&key];
            let mode = change.before.as_ref().map(|(_, mode)| mode.clone());
            let backup = change
                .before
                .as_ref()
                .map(|(bytes, _)| dir.stage(bytes, mode.clone()))
                .transpose()?;
            let replacement = change
                .after
                .as_ref()
                .map(|s| dir.stage(s.as_bytes(), mode))
                .transpose()?;
            batch.push(Entry {
                dir,
                name,
                change,
                backup,
                replacement,
            });
        }
        commit_with(&mut batch, &mut preflight)
    }
}

struct Entry<'a> {
    dir: &'a Dir,
    name: &'a str,
    change: &'a Change<'a>,
    backup: Option<Staged<'a>>,
    replacement: Option<Staged<'a>>,
}

impl Entry<'_> {
    fn publish(&mut self) -> Result<()> {
        if snapshot(self.dir, self.name)? != self.change.before {
            return Err("file changed during patch".into());
        }
        match &mut self.replacement {
            Some(file) => file.publish(OsStr::new(self.name), self.backup.is_some()),
            None => self.dir.remove(self.name),
        }
    }

    fn restore(&mut self) -> Result<()> {
        let current = snapshot(self.dir, self.name)?;
        if current.as_ref().map(|(b, _)| b.as_slice())
            != self.change.after.as_deref().map(str::as_bytes)
        {
            return Err("file changed during rollback".into());
        }
        match &mut self.backup {
            Some(file) => file.publish(OsStr::new(self.name), self.replacement.is_some()),
            None => self.dir.remove(self.name),
        }
    }
}

fn commit_with(
    batch: &mut [Entry<'_>],
    preflight: &mut dyn FnMut(usize) -> Result<()>,
) -> Result<()> {
    for index in 0..batch.len() {
        if let Err(error) = preflight(index).and_then(|()| batch[index].publish()) {
            let mut message = format!("{}: {error}", batch[index].change.path);
            for entry in batch[..index].iter_mut().rev() {
                if let Err(e) = entry.restore() {
                    message.push_str(&format!("; rollback failed for {}: {e}", entry.change.path));
                    if let Some(backup) = entry.backup.take() {
                        message.push_str(&format!("; backup retained as {}", backup.keep()));
                    }
                }
            }
            return Err(message.into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::PathBuf};

    struct Root(PathBuf);

    impl Root {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "lyon-patch-{}-{}",
                std::process::id(),
                platform::serial()
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
        fn tools(&self) -> Tools {
            Tools::new(&self.0, true, false).unwrap()
        }
    }
    impl Drop for Root {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const PATCH: &str = "*** Begin Patch\n*** Add File: nested/new\n+hello\n+world\n*** Update File: a\n@@\n first\n-old\n+new\n@@\n-last\n+end\n*** Delete File: b\n*** End Patch\n";

    #[test]
    fn multiple_files_hunks_and_line_endings() {
        let root = Root::new();
        fs::write(root.0.join("a"), "first\r\nold\r\ngap\r\nlast").unwrap();
        fs::write(root.0.join("b"), "obsolete").unwrap();
        root.tools().apply_patch(PATCH).unwrap();
        assert_eq!(
            fs::read(root.0.join("nested/new")).unwrap(),
            b"hello\nworld\n"
        );
        assert_eq!(
            fs::read(root.0.join("a")).unwrap(),
            b"first\r\nnew\r\ngap\r\nend"
        );
        assert!(!root.0.join("b").exists());
    }

    #[test]
    fn fs_p1_048_patch_matches_first_line_and_preserves_bom() {
        let root = Root::new();
        let tools = root.tools();
        fs::write(root.0.join("bom"), "\u{feff}first\nold\nlast\n").unwrap();
        tools
            .apply_patch("*** Begin Patch\n*** Update File: bom\n@@\n-first\n+begin\n*** End Patch")
            .unwrap();
        assert_eq!(
            fs::read(root.0.join("bom")).unwrap(),
            b"\xEF\xBB\xBFbegin\nold\nlast\n"
        );
        tools
            .apply_patch("*** Begin Patch\n*** Update File: bom\n@@\n begin\n-old\n+new\n*** End Patch")
            .unwrap();
        assert_eq!(
            fs::read(root.0.join("bom")).unwrap(),
            b"\xEF\xBB\xBFbegin\nnew\nlast\n"
        );
        // A hunk copied from read_file carries the BOM on line 1; it still matches
        // and the file keeps exactly one BOM.
        fs::write(root.0.join("bom2"), "\u{feff}first\nold\n").unwrap();
        tools
            .apply_patch("*** Begin Patch\n*** Update File: bom2\n@@\n-\u{feff}first\n+begin\n*** End Patch")
            .unwrap();
        assert_eq!(
            fs::read(root.0.join("bom2")).unwrap(),
            b"\xEF\xBB\xBFbegin\nold\n"
        );
    }

    #[test]
    fn fs_p1_048_return_literal_bom_line_two_patch() {
        let root = Root::new();
        let tools = root.tools();
        fs::write(root.0.join("literal"), "\u{feff}header\n\u{feff}needle\nneedle\n").unwrap();
        tools
            .apply_patch("*** Begin Patch\n*** Update File: literal\n@@\n-\u{feff}needle\n+\u{feff}found\n*** End Patch")
            .unwrap();
        assert_eq!(
            fs::read(root.0.join("literal")).unwrap(),
            b"\xEF\xBB\xBFheader\n\xEF\xBB\xBFfound\nneedle\n"
        );
        fs::write(root.0.join("insert"), "\u{feff}header\nsecond\nthird\n").unwrap();
        tools
            .apply_patch("*** Begin Patch\n*** Update File: insert\n@@\n header\n-second\n+\u{feff}second\n third\n*** End Patch")
            .unwrap();
        assert_eq!(
            fs::read(root.0.join("insert")).unwrap(),
            b"\xEF\xBB\xBFheader\n\xEF\xBB\xBFsecond\nthird\n"
        );
    }

    #[test]
    fn fs_p1_048_return_patch_ambiguity() {
        let root = Root::new();
        let tools = root.tools();
        let path = root.0.join("ambiguous");
        let original = "\u{feff}needle\n\u{feff}needle\n";
        fs::write(&path, original).unwrap();
        let error = tools
            .apply_patch("*** Begin Patch\n*** Update File: ambiguous\n@@\n-\u{feff}needle\n+changed\n*** End Patch")
            .unwrap_err()
            .to_string();
        assert!(error.contains("ambiguous"), "{error}");
        assert!(error.contains("context"), "{error}");
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        // Context line 1 disambiguates the literal second line.
        tools
            .apply_patch("*** Begin Patch\n*** Update File: ambiguous\n@@\n needle\n-\u{feff}needle\n+\u{feff}second\n*** End Patch")
            .unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "\u{feff}needle\n\u{feff}second\n"
        );
    }

    #[test]
    fn fs_p1_048_return_patch_positions() {
        let root = Root::new();
        let tools = root.tools();
        let path = root.0.join("positions");
        fs::write(&path, "\u{feff}header\nneedle\n").unwrap();
        tools
            .apply_patch("*** Begin Patch\n*** Update File: positions\n@@\n-header\n+title\n@@\n-needle\n+\u{feff}literal\n*** End Patch")
            .unwrap();
        assert_eq!(
            fs::read(&path).unwrap(),
            b"\xEF\xBB\xBFtitle\n\xEF\xBB\xBFliteral\n"
        );
        let append = root.0.join("append");
        fs::write(&append, "\u{feff}header\n").unwrap();
        tools
            .apply_patch("*** Begin Patch\n*** Update File: append\n@@\n-header\n+title\n@@\n+\u{feff}appended\n*** End Patch")
            .unwrap();
        assert_eq!(
            fs::read(&append).unwrap(),
            b"\xEF\xBB\xBFtitle\n\xEF\xBB\xBFappended\n"
        );
    }

    #[test]
    fn fs_p1_048_return_delete_header_context_bom() {
        let root = Root::new();
        let tools = root.tools();
        let path = root.0.join("delete-context");
        fs::write(&path, "\u{feff}header\n\u{feff}keep\n").unwrap();
        tools
            .apply_patch("*** Begin Patch\n*** Update File: delete-context\n@@\n-header\n \u{feff}keep\n*** End Patch")
            .unwrap();
        assert_eq!(
            fs::read(&path).unwrap(),
            b"\xEF\xBB\xBF\xEF\xBB\xBFkeep\n"
        );
    }

    #[test]
    fn fs_p1_048_return_patch_ambiguity_line3() {
        let root = Root::new();
        let tools = root.tools();
        let path = root.0.join("ambiguous-line3");
        let original = "\u{feff}needle\nneedle\n\u{feff}needle\n";
        fs::write(&path, original).unwrap();
        let error = tools
            .apply_patch("*** Begin Patch\n*** Update File: ambiguous-line3\n@@\n-\u{feff}needle\n+changed\n*** End Patch")
            .unwrap_err()
            .to_string();
        assert!(error.contains("ambiguous"), "{error}");
        assert!(error.contains("context"), "{error}");
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn fs_p1_048_return_patch_tolerant_first_line_bom() {
        let root = Root::new();
        let tools = root.tools();
        let path = root.0.join("tolerant-bom");
        fs::write(&path, "\u{feff}a  b\na  b\n").unwrap();
        tools
            .apply_patch("*** Begin Patch\n*** Update File: tolerant-bom\n@@\n-\u{feff}a b\n+\u{feff}a b!\n*** End Patch")
            .unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "\u{feff}a b!\na  b\n"
        );
    }

    #[test]
    fn fs_p1_048_return_patch_multiple_tolerant_literal_bom() {
        let root = Root::new();
        let tools = root.tools();
        let path = root.0.join("multiple-tolerant");
        let original = "\u{feff}a  b\n\u{feff}a   b\n\u{feff}a    b\n";
        fs::write(&path, original).unwrap();
        let patch = "*** Begin Patch\n*** Update File: multiple-tolerant\n@@\n-\u{feff}a b\n+\u{feff}a b!\n*** End Patch";
        let error = tools.apply_patch(patch).unwrap_err().to_string();
        assert!(error.contains("ambiguous"), "{error}");
        assert!(error.contains("context"), "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        // Without literal U+FEFF alternatives, the copied BOM still matches line 1.
        fs::write(&path, "\u{feff}a  b\nother\n").unwrap();
        tools.apply_patch(patch).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "\u{feff}a b!\nother\n"
        );
    }

    #[test]
    fn fs_p1_048_return_patch_addition_before_context_bom() {
        let root = Root::new();
        let tools = root.tools();
        let path = root.0.join("addition-context");
        let original = "\u{feff}first\n\u{feff}first\n";
        fs::write(&path, original).unwrap();
        let ambiguous = "*** Begin Patch\n*** Update File: addition-context\n@@\n+new\n \u{feff}first\n*** End Patch";
        let error = tools.apply_patch(ambiguous).unwrap_err().to_string();
        assert!(error.contains("ambiguous"), "{error}");
        assert!(error.contains("context"), "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        // Ordinary context after an addition is inserted before line 1.
        fs::write(&path, "\u{feff}first\nsecond\n").unwrap();
        tools
            .apply_patch("*** Begin Patch\n*** Update File: addition-context\n@@\n+new\n first\n*** End Patch")
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "\u{feff}new\nfirst\nsecond\n"
        );
        // A copied BOM on the first old line is found after leading additions too.
        fs::write(&path, "\u{feff}first\nsecond\n").unwrap();
        tools
            .apply_patch(ambiguous)
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "\u{feff}new\nfirst\nsecond\n"
        );
    }

    #[test]
    fn validation_leaves_no_files_or_directories() {
        let root = Root::new();
        fs::write(root.0.join("a"), "same\nsame\n").unwrap();
        let tools = root.tools();
        for bad in [
            "*** Delete File: missing",
            "*** Add File: a\n+overwrite",
            "*** Update File: a\n@@\n-same\n+x",
            "*** Update File: a\n@@\n-other\n+x",
            "*** Add File: bad\nmissing plus",
            "*** Delete File: a\n*** Delete File: a",
            "*** Add File: ../x",
            "*** Add File: @extra/x",
            "*** Delete File: /x",
            "*** Add File: C:/x",
            "*** Add File: ..\\x",
            "*** Add File: sub",
        ] {
            let patch = format!("*** Begin Patch\n*** Add File: sub/new\n+x\n{bad}\n*** End Patch");
            assert!(tools.apply_patch(&patch).is_err(), "{patch}");
            assert_eq!(fs::read(root.0.join("a")).unwrap(), b"same\nsame\n");
            assert_eq!(fs::read_dir(&root.0).unwrap().count(), 1);
        }
    }

    #[test]
    fn late_conflict_rolls_back_add_update_and_delete() {
        let root = Root::new();
        let tools = root.tools();
        fs::write(root.0.join("a"), "first\nold\nlast\n").unwrap();
        fs::write(root.0.join("b"), "obsolete").unwrap();
        fs::create_dir(root.0.join("nested")).unwrap();
        let patch = PATCH.replace(
            "*** End Patch",
            "*** Add File: conflict\n+ours\n*** End Patch",
        );
        let changes = tools.plan_patch(&patch).unwrap();
        fs::write(root.0.join("conflict"), "theirs").unwrap();
        let error = tools.install(&changes, &mut Vec::new()).unwrap_err();
        assert!(error.to_string().contains("file changed during patch"));
        assert_eq!(fs::read(root.0.join("a")).unwrap(), b"first\nold\nlast\n");
        assert_eq!(fs::read(root.0.join("b")).unwrap(), b"obsolete");
        assert_eq!(fs::read(root.0.join("conflict")).unwrap(), b"theirs");
        assert_eq!(fs::read_dir(root.0.join("nested")).unwrap().count(), 0);
        assert_eq!(fs::read_dir(&root.0).unwrap().count(), 4);
    }

    #[test]
    fn injected_publish_failure_rolls_back_and_drops_staging() {
        let root = Root::new();
        fs::write(root.0.join("a"), "old a\n").unwrap();
        let patch = "*** Begin Patch\n*** Update File: a\n@@\n-old a\n+new a\n*** Add File: b\n+new b\n*** End Patch";
        let changes = root.tools().plan_patch(patch).unwrap();
        let error = root
            .tools()
            .install_with(&changes, &mut Vec::new(), |index| {
                if index == 1 {
                    Err("injected publish failure".into())
                } else {
                    Ok(())
                }
            })
            .unwrap_err();
        assert!(error.to_string().contains("injected publish failure"));
        assert_eq!(fs::read(root.0.join("a")).unwrap(), b"old a\n");
        assert!(!root.0.join("b").exists());
        assert_eq!(fs::read_dir(&root.0).unwrap().count(), 1);
    }

    #[test]
    fn failed_rollback_retains_owned_backup_with_exact_bytes() {
        let root = Root::new();
        fs::write(root.0.join("a"), "old a\n").unwrap();
        let patch = "*** Begin Patch\n*** Update File: a\n@@\n-old a\n+new a\n*** Add File: b\n+new b\n*** End Patch";
        let changes = root.tools().plan_patch(patch).unwrap();
        let error = root
            .tools()
            .install_with(&changes, &mut Vec::new(), |index| {
                if index == 1 {
                    fs::write(root.0.join("a"), "raced\n").unwrap();
                    Err("injected publish failure".into())
                } else {
                    Ok(())
                }
            })
            .unwrap_err();
        let message = error.to_string();
        assert!(message.contains("rollback failed for a"), "{message}");
        assert!(message.contains("backup retained as"), "{message}");
        assert_eq!(fs::read(root.0.join("a")).unwrap(), b"raced\n");
        assert!(!root.0.join("b").exists());
        let backup = message.rsplit("backup retained as ").next().unwrap();
        assert_eq!(fs::read(root.0.join(backup)).unwrap(), b"old a\n");
        assert_eq!(fs::read_dir(&root.0).unwrap().count(), 2);
    }

    #[test]
    fn rejects_links() {
        let root = Root::new();
        let outside = Root::new();
        let file = outside.0.join("data");
        fs::write(&file, "secret").unwrap();
        fs::hard_link(&file, root.0.join("hard")).unwrap();
        let tools = root.tools();
        assert!(
            tools
                .apply_patch("*** Begin Patch\n*** Delete File: hard\n*** End Patch")
                .is_err()
        );
        assert!(root.0.join("hard").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(&outside.0, root.0.join("link")).unwrap();
            symlink(&file, root.0.join("soft")).unwrap();
            assert!(
                tools
                    .apply_patch("*** Begin Patch\n*** Delete File: soft\n*** End Patch")
                    .is_err()
            );
            assert!(
                tools
                    .apply_patch("*** Begin Patch\n*** Add File: link/new\n+x\n*** End Patch")
                    .is_err()
            );
            assert!(!outside.0.join("new").exists());
        }
        assert_eq!(fs::read(file).unwrap(), b"secret");
    }

    #[test]
    fn failed_hunk_quotes_the_closest_passages() {
        let root = Root::new();
        let path = root.0.join("a");
        let original = "fn main() {\n    run(1);\n    finish();\n}\n";
        fs::write(&path, original).unwrap();
        let tools = root.tools();
        // `run(2);` is not in the file; `finish();` is, right below the line that nearly matches.
        let error = tools
            .apply_patch("*** Begin Patch\n*** Update File: a\n@@\n     run(2);\n     finish();\n+    extra();\n*** End Patch")
            .unwrap_err()
            .to_string();
        assert!(error.contains("a: hunk context not found"), "{error}");
        assert!(error.contains("closest passages"), "{error}");
        assert!(error.contains("candidate 1: lines 2-3"), "{error}");
        assert!(error.contains("1: fn main() {"), "{error}");
        assert!(error.contains("2:     run(1);"), "{error}");
        assert!(error.contains("4: }"), "{error}");
        assert!(error.contains("differs: line 2 is \"run(1);\" in the file"), "{error}");
        assert!(error.len() <= 2048, "{} bytes: {error}", error.len());
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        // A hunk of blank lines has nothing to compare against and fails plainly.
        let error = tools
            .apply_patch("*** Begin Patch\n*** Update File: a\n@@\n-\n+x\n*** End Patch")
            .unwrap_err()
            .to_string();
        assert_eq!(error, "a: hunk context not found");
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn hunk_matching_tolerates_whitespace_when_unique() {
        let root = Root::new();
        let path = root.0.join("a");
        fs::write(
            &path,
            "impl A {\n    fn one(&self) {\n        self.two();\n    }\n}\n",
        )
        .unwrap();
        let tools = root.tools();
        // The context lines carry two-space indentation where the file has four.
        let message = tools
            .apply_patch(
                "*** Begin Patch\n*** Update File: a\n@@\n   fn one(&self) {\n     self.two();\n+    self.three();\n   }\n }\n*** End Patch",
            )
            .unwrap();
        assert!(message.contains("Patch applied to 1 file(s)."), "{message}");
        assert!(message.contains("已按空白容错匹配"), "{message}");
        assert!(message.contains(": a"), "{message}");
        // Context keeps the file's whitespace and the added line takes its indentation.
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "impl A {\n    fn one(&self) {\n        self.two();\n      self.three();\n    }\n}\n"
        );
        // Whitespace tolerance is not a license to pick one of two places.
        let ambiguous = root.0.join("b");
        fs::write(&ambiguous, "a {\n    x();\n}\nb {\n\tx();\n}\n").unwrap();
        let error = tools
            .apply_patch("*** Begin Patch\n*** Update File: b\n@@\n   x();\n+  y();\n }\n*** End Patch")
            .unwrap_err()
            .to_string();
        assert!(error.contains("b: hunk context not found"), "{error}");
        assert!(error.contains("candidate 1: lines 2-3"), "{error}");
        assert!(error.contains("candidate 2: lines 5-6"), "{error}");
        assert!(error.contains("indentation"), "{error}");
        assert_eq!(
            fs::read_to_string(&ambiguous).unwrap(),
            "a {\n    x();\n}\nb {\n\tx();\n}\n"
        );
    }

    #[test]
    fn ambiguous_hunk_names_the_matching_lines() {
        let root = Root::new();
        let path = root.0.join("b");
        fs::write(&path, "a\nx\nb\nx\nc\n").unwrap();
        let error = root
            .tools()
            .apply_patch("*** Begin Patch\n*** Update File: b\n@@\n x\n+y\n*** End Patch")
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("b: ambiguous hunk context: matches line 2, line 4"),
            "{error}"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "a\nx\nb\nx\nc\n");
    }

    #[test]
    fn tolerant_hunk_keeps_the_context_that_follows_a_removed_line() {
        // Hunks written with other whitespace than the file holds, so the tolerant match
        // applies them. A removed line still takes up one line of the match: it must not
        // come back, and the context after it must keep its own line of the file.
        for (file, hunk, expected) in [
            // A replacement; the closing brace after it survives.
            (
                "fn main() {\n    run(1);\n    finish();\n}\n",
                "@@\n   run(1);\n-  finish();\n+  done();\n }\n",
                "fn main() {\n    run(1);\n    done();\n}\n",
            ),
            // A deletion alone.
            (
                "fn main() {\n    run(1);\n    finish();\n}\n",
                "@@\n   run(1);\n-  finish();\n }\n",
                "fn main() {\n    run(1);\n}\n",
            ),
            // The removed line comes first.
            (
                "a {\n    x();\n    y();\n}\n",
                "@@\n-  x();\n+  z();\n   y();\n }\n",
                "a {\n    z();\n    y();\n}\n",
            ),
            // Several removed lines in a row.
            (
                "a {\n    keep();\n    drop1();\n    drop2();\n}\n",
                "@@\n   keep();\n-  drop1();\n-  drop2();\n+  added();\n }\n",
                "a {\n    keep();\n    added();\n}\n",
            ),
            // Removed lines separated by context.
            (
                "a {\n    a();\n    b();\n    c();\n    d();\n    e();\n}\n",
                "@@\n   a();\n-  b();\n   c();\n-  d();\n   e();\n }\n",
                "a {\n    a();\n    c();\n    e();\n}\n",
            ),
            // A method body; the brace closing the outer block survives. The added line
            // takes the indentation shift the tolerant match gives added lines.
            (
                "impl A {\n    fn one(&self) {\n        self.two();\n    }\n}\n",
                "@@\n   fn one(&self) {\n-    self.two();\n+    self.three();\n   }\n }\n",
                "impl A {\n    fn one(&self) {\n      self.three();\n    }\n}\n",
            ),
            // CRLF line endings.
            (
                "fn main() {\r\n    run(1);\r\n    finish();\r\n}\r\n",
                "@@\n   run(1);\n-  finish();\n+  done();\n }\n",
                "fn main() {\r\n    run(1);\r\n    done();\r\n}\r\n",
            ),
            // The context after the removed line keeps the file's tabs.
            (
                "a {\n\tx();\n\told();\n\ty();\n}\n",
                "@@\n   x();\n-  old();\n+  new();\n   y();\n }\n",
                "a {\n\tx();\n\tnew();\n\ty();\n}\n",
            ),
            // A match in the middle of the file; all else stays as it was.
            (
                "use x;\n\nfn a() {\n    one();\n    two();\n}\n\nfn b() {\n    three();\n}\n",
                "@@\n   one();\n-  two();\n }\n",
                "use x;\n\nfn a() {\n    one();\n}\n\nfn b() {\n    three();\n}\n",
            ),
        ] {
            let hunks = hunk.lines().collect::<Vec<_>>();
            let (got, tolerant) = update(file, &hunks).unwrap_or_else(|e| panic!("{hunk}: {e}"));
            assert!(tolerant, "{hunk}");
            assert_eq!(got, expected, "{hunk}");
        }
    }

    #[test]
    fn tolerant_removal_leaves_the_file_whole_and_still_reports_the_match() {
        let root = Root::new();
        let tools = root.tools();
        let path = root.0.join("a");
        fs::write(&path, "fn main() {\n    run(1);\n    finish();\n}\n").unwrap();
        let message = tools
            .apply_patch(
                "*** Begin Patch\n*** Update File: a\n@@\n   run(1);\n-  finish();\n+  done();\n }\n*** End Patch",
            )
            .unwrap();
        assert!(message.contains("Patch applied to 1 file(s)."), "{message}");
        assert!(message.contains("已按空白容错匹配"), "{message}");
        assert!(message.contains(": a"), "{message}");
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "fn main() {\n    run(1);\n    done();\n}\n"
        );
        // The hunk after a tolerant one is matched below it, against the untouched tail.
        fs::write(
            &path,
            "fn a() {\n    run(1);\n    finish();\n}\n\nfn b() {\n    run(2);\n}\n",
        )
        .unwrap();
        let message = tools
            .apply_patch(
                "*** Begin Patch\n*** Update File: a\n@@\n   run(1);\n-  finish();\n+  done();\n }\n@@\n     run(2);\n+    later();\n }\n*** End Patch",
            )
            .unwrap();
        assert!(message.contains("已按空白容错匹配"), "{message}");
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "fn a() {\n    run(1);\n    done();\n}\n\nfn b() {\n    run(2);\n    later();\n}\n"
        );
    }

    #[test]
    fn tri32_trailing_blank_line_survives_without_a_final_newline() {
        // (file, hunk, expected)
        for (file, hunk, expected) in [
            // The reported case: the blank line before the removed last line stays.
            ("a\n\nb", "@@\n-b", "a\n\n"),
            ("a\r\n\r\nb", "@@\n-b", "a\r\n\r\n"),
            ("a\n\n\n\nb", "@@\n-b", "a\n\n\n\n"),
            // Deleting everything leaves an empty file, with or without a final newline.
            ("a\n\nb", "@@\n-a\n-\n-b", ""),
            ("a\n\nb\n", "@@\n-a\n-\n-b", ""),
            // A non-empty last line keeps the file's missing final newline.
            ("a\n\nb", "@@\n-\n-b", "a"),
            // A file with a final newline keeps exactly one after its blank line.
            ("a\n\nb\n", "@@\n-b", "a\n\n"),
        ] {
            let hunks = hunk.lines().collect::<Vec<_>>();
            let (got, _) = update(file, &hunks).unwrap_or_else(|e| panic!("{hunk:?}: {e}"));
            assert_eq!(got, expected, "{hunk:?}");
        }
        let root = Root::new();
        let path = root.0.join("a");
        fs::write(&path, "a\n\nb").unwrap();
        root.tools()
            .apply_patch("*** Begin Patch\n*** Update File: a\n@@\n-b\n*** End Patch")
            .unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "a\n\n");
    }

    #[test]
    fn fs_p2_g4_c01_2_no_cross_line_match() {
        // A one-line target never matches across a line break, so the whitespace-tolerant
        // path cannot join two lines of the file into one replacement.
        assert!(whitespace_tolerant_match("fn a() { return x; }", "fn a() { return x; }", "").is_some());
        assert!(
            whitespace_tolerant_match("fn a() {\n    return x;\n}", "fn a() { return x; }", "").is_none(),
            "a single-line target must not span lines"
        );
        assert!(
            whitespace_tolerant_match("let a = 1; let b = 2;", "let a = 1;\nlet b = 2;", "").is_none(),
            "a two-line target must not collapse onto one"
        );
        assert!(
            whitespace_tolerant_match("let a = 1;\r\n    let b = 2;", "let a = 1;\nlet b = 2;", "").is_some(),
            "CRLF against LF is still whitespace"
        );
        assert!(
            whitespace_tolerant_match("fn a() {\n    return x;\n}", "fn a() {\n    return x;\n}", "").is_some(),
            "a multi-line target still matches the same lines"
        );
        // Through the tool: the only tolerant spellings sit on two different lines each.
        let root = Root::new();
        let tools = root.tools();
        let path = root.0.join("cross");
        fs::write(&path, "fn a() {\n    x();\n}\nfn b() {\n    x();\n}\n").unwrap();
        let error = tools
            .apply_patch("*** Begin Patch\n*** Update File: cross\n@@\n-fn a() { x(); }\n+fn a() {}\n*** End Patch")
            .unwrap_err()
            .to_string();
        assert!(!error.contains("found 0 times"), "{error}");
        assert_eq!(fs::read_to_string(&path).unwrap(), "fn a() {\n    x();\n}\nfn b() {\n    x();\n}\n");
    }

    #[test]
    fn fs_p2_g4_c01_3_backslash_patch_paths() {
        let root = Root::new();
        let tools = root.tools();
        // A model writing Windows separators is told the forward-slash spelling, and
        // no file literally named with a backslash appears.
        let error = tools
            .apply_patch("*** Begin Patch\n*** Add File: src\\win.rs\n+fn main() {}\n*** End Patch")
            .unwrap_err()
            .to_string();
        assert!(error.contains(r#"write "src/win.rs""#), "{error}");
        assert!(!root.0.join("src").join("win.rs").exists());
        assert!(!root.0.join(r"src\win.rs").exists());
        // A backslash path that would leave the workspace or name a drive is refused as
        // invalid, never rewritten into something that resolves elsewhere.
        for bad in [r"..\escape", r"C:\windows\system32\evil.dll", r"\\server\share\x", r"dir\\x", r"dir\.\x"] {
            let error = tools
                .apply_patch(&format!("*** Begin Patch\n*** Add File: {bad}\n+x\n*** End Patch"))
                .unwrap_err()
                .to_string();
            assert!(error.contains("invalid") || error.contains("backslashes"), "{bad}: {error}");
        }
        assert_eq!(fs::read_dir(&root.0).unwrap().count(), 0, "nothing was created");
        // Backslashes in the hunk body are content and stay as written.
        let path = root.0.join("code.rs");
        fs::write(&path, "let re = \"a\\\\d\";\n").unwrap();
        tools
            .apply_patch("*** Begin Patch\n*** Update File: code.rs\n@@\n-let re = \"a\\\\d\";\n+let re = \"b\\\\d\";\n*** End Patch")
            .unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "let re = \"b\\\\d\";\n");
        assert_eq!(
            Tools::patch_targets("*** Begin Patch\n*** Add File: src\\win.rs\n+x\n*** End Patch").collect::<Vec<_>>(),
            [r"src\win.rs"],
            "the permission check sees the path as written"
        );
    }
}
