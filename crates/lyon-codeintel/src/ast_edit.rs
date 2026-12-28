use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use lyon_contracts::codeintel::{AstEditSpec, LspDiagnostic, LspPosition, LspRange};
use lyon_contracts::validate::codeintel_rules as validate_ci;
use serde::{Deserialize, Serialize};

use crate::repomap::{strip_comments_and_strings, SourceLang};
use crate::uri::resolve_confined_path;

const MAX_EDIT_FILE_BYTES: usize = 1024 * 1024;
static TMP_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AstEditResult {
    pub uri: String,
    pub path: String,
    pub op: String,
    pub replacements: usize,
    pub bytes_before: usize,
    pub bytes_after: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub syntax_warnings: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<LspDiagnostic>,
}

/// Converts a zero-based UTF-16 `LspPosition` into a UTF-8 byte offset within `text`.
pub fn lsp_position_to_byte_offset(text: &str, pos: &LspPosition) -> io::Result<usize> {
    let mut line_start = 0usize;
    let mut cur_line = 0u32;

    if pos.line > 0 {
        for (idx, b) in text.bytes().enumerate() {
            if b == b'\n' {
                cur_line += 1;
                line_start = idx + 1;
                if cur_line == pos.line {
                    break;
                }
            }
        }
        if cur_line != pos.line {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("LSP line {} out of bounds (file has {} lines)", pos.line, cur_line + 1),
            ));
        }
    }

    let line_end = text[line_start..]
        .find('\n')
        .map(|rel| {
            let raw_end = line_start + rel;
            if raw_end > line_start && text.as_bytes()[raw_end - 1] == b'\r' {
                raw_end - 1
            } else {
                raw_end
            }
        })
        .unwrap_or(text.len());

    let line_slice = &text[line_start..line_end];
    let mut utf16_col = 0u32;
    for (rel_byte, ch) in line_slice.char_indices() {
        if utf16_col == pos.character {
            return Ok(line_start + rel_byte);
        }
        utf16_col = utf16_col.saturating_add(ch.len_utf16() as u32);
        if utf16_col > pos.character {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "LSP character {} splits UTF-16 surrogate pair on line {}",
                    pos.character, pos.line
                ),
            ));
        }
    }
    if utf16_col == pos.character {
        Ok(line_end)
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "LSP character {} exceeds line {} length ({utf16_col} UTF-16 units)",
                pos.character, pos.line
            ),
        ))
    }
}

pub fn lsp_range_to_byte_span(text: &str, range: &LspRange) -> io::Result<(usize, usize)> {
    let start = lsp_position_to_byte_offset(text, &range.start)?;
    let end = lsp_position_to_byte_offset(text, &range.end)?;
    if start > end {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "LSP range start exceeds end",
        ));
    }
    Ok((start, end))
}

fn is_valid_identifier(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Applies a validated symbol-level `AstEditSpec` confined to `workspace_root` with atomic write.
pub fn apply_ast_edit(workspace_root: &Path, spec: &AstEditSpec) -> io::Result<(AstEditResult, String)> {
    validate_ci::ast_edit(spec)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, format!("invalid AstEditSpec: {e}")))?;

    let target_path = resolve_confined_path(workspace_root, &spec.uri)?;
    let lmeta = std::fs::symlink_metadata(&target_path)?;
    if lmeta.file_type().is_symlink() || !lmeta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("refusing ast_edit on symlink or non-regular file: {}", target_path.display()),
        ));
    }
    if lmeta.len() as usize > MAX_EDIT_FILE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "file exceeds 1 MiB ast_edit limit",
        ));
    }

    let original = {
        use std::io::Read;
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(libc::O_NOFOLLOW);
        }
        let mut f = opts.open(&target_path)?;
        let mut buf = String::new();
        f.read_to_string(&mut buf)?;
        buf
    };
    let (start, end) = lsp_range_to_byte_span(&original, &spec.range)?;
    let selected = &original[start..end];

    if let Some(expected) = &spec.expected_text {
        if selected != expected {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "ast_edit expected_text mismatch at L{}:{}-L{}:{} (found {:?})",
                    spec.range.start.line,
                    spec.range.start.character,
                    spec.range.end.line,
                    spec.range.end.character,
                    selected
                ),
            ));
        }
    }

    let lang = SourceLang::from_path(&target_path).unwrap_or(SourceLang::Rust);
    let (updated, replacements) = match spec.op.as_str() {
        "replace" => {
            let replacement = spec.new_text.as_deref().unwrap_or("");
            let mut out = String::with_capacity(original.len() - (end - start) + replacement.len());
            out.push_str(&original[..start]);
            out.push_str(replacement);
            out.push_str(&original[end..]);
            (out, 1usize)
        }
        "remove" => {
            let mut out = String::with_capacity(original.len() - (end - start));
            out.push_str(&original[..start]);
            out.push_str(&original[end..]);
            (out, 1usize)
        }
        "insert_before" => {
            let insert = spec.new_text.as_deref().unwrap_or("");
            let mut out = String::with_capacity(original.len() + insert.len());
            out.push_str(&original[..start]);
            out.push_str(insert);
            out.push_str(&original[start..]);
            (out, 1usize)
        }
        "insert_after" => {
            let insert = spec.new_text.as_deref().unwrap_or("");
            let mut out = String::with_capacity(original.len() + insert.len());
            out.push_str(&original[..end]);
            out.push_str(insert);
            out.push_str(&original[end..]);
            (out, 1usize)
        }
        "rename" => {
            let old_name = selected;
            let new_name = spec.new_name.as_deref().unwrap_or("");
            if !is_valid_identifier(old_name) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("ast_edit rename target at range is not a valid identifier: {old_name:?}"),
                ));
            }
            if !is_valid_identifier(new_name) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("ast_edit rename new_name is not a valid identifier: {new_name:?}"),
                ));
            }
            rename_identifier_outside_literals(&original, old_name, new_name, lang)
        }
        other => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("unsupported ast_edit op: {other}"),
            ));
        }
    };

    if updated.len() > MAX_EDIT_FILE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "ast_edit result exceeds 1 MiB limit",
        ));
    }

    let syntax_warnings = check_delimiter_balance(&updated, lang);
    atomic_write_preserving_mode(&target_path, updated.as_bytes())?;

    let result = AstEditResult {
        uri: spec.uri.clone(),
        path: target_path.to_string_lossy().into_owned(),
        op: spec.op.clone(),
        replacements,
        bytes_before: original.len(),
        bytes_after: updated.len(),
        syntax_warnings,
        diagnostics: Vec::new(),
    };
    Ok((result, updated))
}

/// Replaces whole-token occurrences of `old_name` with `new_name`, skipping comments and strings.
fn rename_identifier_outside_literals(
    src: &str,
    old_name: &str,
    new_name: &str,
    lang: SourceLang,
) -> (String, usize) {
    let clean = strip_comments_and_strings(src, lang);
    debug_assert_eq!(clean.len(), src.len());
    let sb = src.as_bytes();
    let cb = clean.as_bytes();
    let ob = old_name.as_bytes();
    let mut out = String::with_capacity(src.len());
    let mut count = 0usize;
    let mut i = 0usize;
    let mut last_copied = 0usize;

    while i + ob.len() <= cb.len() {
        if &cb[i..i + ob.len()] == ob {
            let left_ok = i == 0 || !is_ident_byte(cb[i - 1]);
            let right_ok = i + ob.len() == cb.len() || !is_ident_byte(cb[i + ob.len()]);
            if left_ok && right_ok && &sb[i..i + ob.len()] == ob {
                out.push_str(&src[last_copied..i]);
                out.push_str(new_name);
                i += ob.len();
                last_copied = i;
                count += 1;
                continue;
            }
        }
        i += 1;
    }
    out.push_str(&src[last_copied..]);
    (out, count)
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn check_delimiter_balance(src: &str, lang: SourceLang) -> Vec<String> {
    let clean = strip_comments_and_strings(src, lang);
    let mut stack: Vec<(char, usize)> = Vec::new();
    let mut warnings = Vec::new();
    for (line_idx, line) in clean.lines().enumerate() {
        for ch in line.chars() {
            match ch {
                '(' | '{' | '[' => stack.push((ch, line_idx + 1)),
                ')' | '}' | ']' => {
                    let expected = match ch {
                        ')' => '(',
                        '}' => '{',
                        ']' => '[',
                        _ => unreachable!(),
                    };
                    if stack.last().is_some_and(|(open, _)| *open == expected) {
                        stack.pop();
                    } else {
                        warnings.push(format!("unmatched closing '{ch}' at line {}", line_idx + 1));
                        return warnings;
                    }
                }
                _ => {}
            }
        }
    }
    if let Some((open, line)) = stack.last() {
        warnings.push(format!("unclosed '{open}' opened at line {line}"));
    }
    warnings
}

fn atomic_write_preserving_mode(target: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write;

    let parent = target.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "target file has no parent directory")
    })?;
    let meta = std::fs::symlink_metadata(target)?;
    if meta.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "refusing atomic replace on symlink target",
        ));
    }

    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(
        ".lyon_ast_edit_{}_{}.tmp",
        std::process::id(),
        seq
    );
    let tmp_path: PathBuf = parent.join(tmp_name);

    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        opts.mode(meta.permissions().mode() & 0o777);
    }
    let mut file = opts.open(&tmp_path)?;
    if let Err(e) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }
    drop(file);

    // Re-check symlink before rename and persist atomically.
    let post_meta = std::fs::symlink_metadata(target)?;
    if post_meta.file_type().is_symlink() {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "target became symlink before atomic rename",
        ));
    }
    if let Err(e) = std::fs::rename(&tmp_path, target) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }
    Ok(())
}
