use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::UNIX_EPOCH;

use lyon_contracts::codeintel::{RepoMapRequest, RepoMapResponse};
use lyon_contracts::validate::codeintel_rules as validate_ci;

use crate::uri::{file_uri_to_path, resolve_confined_path};

pub const DEFAULT_REPOMAP_TOKEN_BUDGET: u32 = 1500;
const MAX_CACHED_FILES: usize = 8192;
const MAX_INDEXED_FILE_BYTES: u64 = 512 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceLang {
    Rust,
    Go,
    TypeScript,
    Python,
    CCpp,
}

impl SourceLang {
    pub fn from_path(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        match ext.as_str() {
            "rs" => Some(Self::Rust),
            "go" => Some(Self::Go),
            "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" => Some(Self::TypeScript),
            "py" | "pyi" => Some(Self::Python),
            "c" | "h" | "cc" | "cpp" | "cxx" | "hpp" | "hh" => Some(Self::CCpp),
            _ => None,
        }
    }

    pub fn lsp_language_id(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::Go => "go",
            Self::TypeScript => "typescript",
            Self::Python => "python",
            Self::CCpp => "cpp",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ExtractedSymbol {
    pub name: String,
    pub kind: &'static str,
    pub line: u32,
    pub signature: String,
}

#[derive(Debug, Clone)]
struct CachedFileSymbols {
    mtime_nanos: u128,
    len: u64,
    defs: Vec<ExtractedSymbol>,
    refs: HashSet<String>,
}

/// One source file that missed the cache and must be re-parsed.
struct PendingFile<'a> {
    slot: usize,
    abs: &'a PathBuf,
    lang: SourceLang,
    mtime_nanos: u128,
    len: u64,
}

const MAX_INDEX_THREADS: usize = 8;

/// Extracted `(defs, refs)` of one file, or `None` when the file could not be read.
type ParsedFile = Option<(Vec<ExtractedSymbol>, HashSet<String>)>;
/// One worker-thread batch of parsed files, in input order.
type ParsedGroup = Vec<ParsedFile>;

fn parse_one_file(abs: &Path, lang: SourceLang) -> ParsedFile {
    let src = std::fs::read_to_string(abs).ok()?;
    let ext = abs
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    Some(extract_symbols_and_refs_for(&src, lang, ext.as_deref()))
}

/// Parses `pending` in order, fanning out over scoped worker threads when there is enough work.
fn parse_pending_files(pending: &[PendingFile<'_>]) -> Vec<ParsedFile> {
    let workers = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1)
        .clamp(1, MAX_INDEX_THREADS);
    if pending.len() < 4 || workers <= 1 {
        return pending
            .iter()
            .map(|p| parse_one_file(p.abs, p.lang))
            .collect();
    }
    let chunk = pending.len().div_ceil(workers.min(pending.len()));
    let mut out = Vec::with_capacity(pending.len());
    let groups: Vec<ParsedGroup> =
        std::thread::scope(|scope| {
            let handles: Vec<_> = pending
                .chunks(chunk)
                .map(|part| {
                    let len = part.len();
                    let handle =
                        scope.spawn(move || part.iter().map(|p| parse_one_file(p.abs, p.lang)).collect::<Vec<_>>());
                    (handle, len)
                })
                .collect();
            handles
                .into_iter()
                .map(|(handle, len)| handle.join().unwrap_or_else(|_| vec![None; len]))
                .collect()
        });
    for group in groups {
        out.extend(group);
    }
    out.truncate(pending.len());
    out
}

/// Lazy, incremental multi-language symbol extractor and PageRank RepoMap engine.
/// Allocates zero state until `build()` is invoked.
#[derive(Default)]
pub struct RepoMapEngine {
    cache: Mutex<HashMap<PathBuf, CachedFileSymbols>>,
}

impl RepoMapEngine {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cached_file_count(&self) -> usize {
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    /// Builds a contract-validated, KV-cache-tail-safe PageRank RepoMap for `req`.
    pub fn build(&self, req: &RepoMapRequest) -> io::Result<RepoMapResponse> {
        validate_ci::repo_map_request(req)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, format!("invalid RepoMapRequest: {e}")))?;
        let root_path = file_uri_to_path(&req.root_uri)?;
        self.build_in_workspace(&root_path, req)
    }

    /// Builds a contract-validated PageRank RepoMap strictly confined to `workspace_root`
    /// (rejecting any `req.root_uri` or symlink that escapes `workspace_root`).
    pub fn build_in_workspace(
        &self,
        workspace_root: &Path,
        req: &RepoMapRequest,
    ) -> io::Result<RepoMapResponse> {
        validate_ci::repo_map_request(req)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, format!("invalid RepoMapRequest: {e}")))?;

        let canon_root = resolve_confined_path(workspace_root, &req.root_uri)?;

        let mut focus_rel: HashSet<String> = HashSet::new();
        if let Some(uris) = &req.focus_uris {
            for u in uris {
                if let Ok(p) = resolve_confined_path(&canon_root, u)
                    && let Ok(rel) = p.strip_prefix(&canon_root) {
                        focus_rel.insert(normalize_rel_path(rel));
                    }
            }
        }

        let excludes: Vec<String> = req.exclude_globs.clone().unwrap_or_default();
        let mut files: Vec<(String, PathBuf, SourceLang)> = Vec::new();
        collect_source_files(&canon_root, &canon_root, &excludes, &mut files)?;
        files.sort_by(|a, b| a.0.cmp(&b.0));

        if files.is_empty() {
            let map_text = format!("# RepoMap ({})\n(no supported source files)\n", canon_root.display());
            let token_count = estimate_tokens(&map_text).min(req.token_budget).max(1);
            let resp = RepoMapResponse {
                map_text,
                token_count,
                token_budget: req.token_budget,
                injection_position: "tail".into(),
                files: Some(Vec::new()),
                truncated: Some(false),
                kv_cache_prefix_preserved: Some(true),
            };
            validate_ci::repo_map_response(&resp)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
            return Ok(resp);
        }

        // Incremental index: reuse cached parse for unchanged (mtime, len) files, and parse the
        // rest on scoped worker threads (AST extraction is pure per-file work; slots keep order).
        let mut indexed: Vec<Option<(Vec<ExtractedSymbol>, HashSet<String>)>> =
            vec![None; files.len()];
        let mut pending: Vec<PendingFile<'_>> = Vec::new();
        {
            let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if cache.len() > MAX_CACHED_FILES {
                cache.clear();
            }
            for (slot, (_rel, abs, lang)) in files.iter().enumerate() {
                let meta = match std::fs::symlink_metadata(abs) {
                    Ok(m)
                        if !m.file_type().is_symlink()
                            && m.is_file()
                            && m.len() <= MAX_INDEXED_FILE_BYTES =>
                    {
                        m
                    }
                    _ => {
                        continue;
                    }
                };
                let mtime_nanos = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                let len = meta.len();

                if let Some(hit) = cache.get(abs)
                    && hit.mtime_nanos == mtime_nanos && hit.len == len {
                        indexed[slot] = Some((hit.defs.clone(), hit.refs.clone()));
                        continue;
                    }
                pending.push(PendingFile {
                    slot,
                    abs,
                    lang: *lang,
                    mtime_nanos,
                    len,
                });
            }
        }
        let parsed = parse_pending_files(&pending);
        {
            let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            for (entry, result) in pending.iter().zip(parsed) {
                let (defs, refs) = result.unwrap_or_default();
                indexed[entry.slot] = Some((defs.clone(), refs.clone()));
                if !defs.is_empty() || !refs.is_empty() {
                    cache.insert(
                        entry.abs.clone(),
                        CachedFileSymbols {
                            mtime_nanos: entry.mtime_nanos,
                            len: entry.len,
                            defs,
                            refs,
                        },
                    );
                }
            }
        }
        let mut file_defs: Vec<Vec<ExtractedSymbol>> = Vec::with_capacity(files.len());
        let mut file_refs: Vec<HashSet<String>> = Vec::with_capacity(files.len());
        for slot in indexed {
            let (defs, refs) = slot.unwrap_or_default();
            file_defs.push(defs);
            file_refs.push(refs);
        }

        // Build symbol -> defining file indices map for PageRank graph.
        let n = files.len();
        let mut def_map: HashMap<&str, Vec<usize>> = HashMap::new();
        for (i, defs) in file_defs.iter().enumerate() {
            let mut seen_in_file = HashSet::new();
            for sym in defs {
                if sym.name.len() >= 2 && seen_in_file.insert(sym.name.as_str()) {
                    def_map.entry(sym.name.as_str()).or_default().push(i);
                }
            }
        }

        // Directed weighted adjacency list: src_file -> Vec<(dst_file, weight)>.
        // Identifier iteration is sorted so floating-point summation (and therefore the
        // final ranking) is bit-for-bit deterministic across rebuilds and processes.
        let mut outgoing: Vec<Vec<(usize, f64)>> = vec![Vec::new(); n];
        let mut out_weight_sum: Vec<f64> = vec![0.0; n];
        for i in 0..n {
            let mut target_weights: HashMap<usize, f64> = HashMap::new();
            let mut idents: Vec<&str> = file_refs[i].iter().map(String::as_str).collect();
            idents.sort_unstable();
            for ident in idents {
                if let Some(definers) = def_map.get(ident) {
                    // Skip ubiquitous symbols defined in too many files.
                    if definers.len() > 8 {
                        continue;
                    }
                    let idf = 1.0 / (definers.len() as f64);
                    for &j in definers {
                        if j != i {
                            *target_weights.entry(j).or_insert(0.0) += idf;
                        }
                    }
                }
            }
            let mut edges: Vec<(usize, f64)> = target_weights.into_iter().collect();
            edges.sort_unstable_by_key(|(j, _)| *j);
            out_weight_sum[i] = edges.iter().map(|(_, w)| *w).sum();
            outgoing[i] = edges;
        }

        // Personalized PageRank (d = 0.85, 20 iterations, focus boost = 5.0).
        let mut personal = vec![1.0f64; n];
        for (i, (rel, _, _)) in files.iter().enumerate() {
            if focus_rel.contains(rel) {
                personal[i] = 5.0;
            }
        }
        let p_sum: f64 = personal.iter().sum();
        for v in &mut personal {
            *v /= p_sum;
        }

        let damping = 0.85f64;
        let mut rank = personal.clone();
        let mut next = vec![0.0f64; n];
        for _ in 0..20 {
            let mut dangling = 0.0f64;
            for i in 0..n {
                next[i] = (1.0 - damping) * personal[i];
                if out_weight_sum[i] == 0.0 {
                    dangling += rank[i];
                }
            }
            for i in 0..n {
                next[i] += damping * dangling * personal[i];
            }
            for i in 0..n {
                let denom = out_weight_sum[i];
                if denom > 0.0 {
                    let contrib = damping * rank[i] / denom;
                    for &(j, w) in &outgoing[i] {
                        next[j] += contrib * w;
                    }
                }
            }
            std::mem::swap(&mut rank, &mut next);
        }

        // Sort files deterministically by descending PageRank, then lexicographic path.
        let mut order: Vec<usize> = (0..n).collect();
        order.sort_by(|&a, &b| {
            rank[b]
                .total_cmp(&rank[a])
                .then_with(|| files[a].0.cmp(&files[b].0))
        });

        // Pack ranked files & symbol signatures strictly within `req.token_budget`.
        let budget = req.token_budget;
        let mut map_text = String::new();
        let mut included_files = Vec::new();
        let mut used_tokens: u32 = 0;
        let mut truncated = false;

        for idx in order {
            let rel = &files[idx].0;
            let defs = &file_defs[idx];
            let mut block = String::new();
            block.push_str(rel);
            block.push_str(":\n");
            let max_syms = if focus_rel.contains(rel) { 24 } else { 12 };
            for sym in defs.iter().take(max_syms) {
                block.push_str("  L");
                block.push_str(&sym.line.to_string());
                block.push(' ');
                block.push_str(&sym.signature);
                block.push('\n');
            }
            if defs.len() > max_syms {
                block.push_str(&format!("  ... (+{} symbols)\n", defs.len() - max_syms));
            }

            let block_tokens = estimate_tokens(&block);
            if used_tokens + block_tokens > budget {
                // If nothing fits yet, fit a compact single-line header within budget.
                if map_text.is_empty() {
                    let compact = truncate_to_token_budget(&format!("{rel}: {}\n", defs.first().map(|d| d.name.as_str()).unwrap_or("file")), budget);
                    map_text.push_str(&compact);
                    included_files.push(rel.clone());
                }
                truncated = true;
                break;
            }
            map_text.push_str(&block);
            used_tokens += block_tokens;
            included_files.push(rel.clone());
        }

        if map_text.is_empty() {
            map_text = format!("{}\n", files[0].0);
            included_files.push(files[0].0.clone());
        }

        // Recompute exact token estimate on final string so it never exceeds `budget`.
        let final_tokens = estimate_tokens(&map_text);
        let (final_text, final_count) = if final_tokens > budget {
            truncated = true;
            let trimmed = truncate_to_token_budget(&map_text, budget);
            let tc = estimate_tokens(&trimmed).min(budget).max(1);
            (trimmed, tc)
        } else {
            (map_text, final_tokens.max(1))
        };

        let resp = RepoMapResponse {
            map_text: final_text,
            token_count: final_count,
            token_budget: budget,
            injection_position: "tail".into(),
            files: Some(included_files),
            truncated: Some(truncated),
            kv_cache_prefix_preserved: Some(true),
        };
        validate_ci::repo_map_response(&resp)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        Ok(resp)
    }
}

/// Formats a `RepoMapResponse` as a tail-injected JSON message block, guaranteeing the frozen
/// system+tools prefix is never mutated (KV-cache prefix preserved).
pub fn format_tail_injection_message(resp: &RepoMapResponse) -> io::Result<serde_json::Value> {
    validate_ci::repo_map_response(resp)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
    Ok(serde_json::json!({
        "role": "user",
        "content": format!(
            "[repo_map injection_position=tail tokens={}/{}]\n{}",
            resp.token_count, resp.token_budget, resp.map_text
        )
    }))
}

/// Conservative deterministic token estimator (`ceil(bytes/4)` blended with whitespace tokens).
pub fn estimate_tokens(text: &str) -> u32 {
    if text.is_empty() {
        return 0;
    }
    let by_bytes = text.len().div_ceil(4);
    let by_words = text.split_whitespace().count();
    by_bytes.max(by_words).min(u32::MAX as usize) as u32
}

fn truncate_to_token_budget(text: &str, budget: u32) -> String {
    let mut out = String::new();
    for line in text.lines() {
        let mut cand = out.clone();
        if !cand.is_empty() {
            cand.push('\n');
        }
        cand.push_str(line);
        if estimate_tokens(&cand) > budget {
            break;
        }
        out = cand;
    }
    if out.is_empty() {
        // Hard byte cap so even a single giant line fits within budget.
        let max_bytes = (budget as usize).saturating_mul(3).max(1);
        let mut end = max_bytes.min(text.len());
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        out = text[..end].to_owned();
        if out.is_empty() {
            out.push_str("...");
        }
    }
    out
}

fn normalize_rel_path(rel: &Path) -> String {
    rel.to_string_lossy().replace('\\', "/")
}

fn is_default_excluded_dir(name: &str) -> bool {
    matches!(
        name,
        ".git"
            | "target"
            | "node_modules"
            | "dist"
            | "build"
            | ".venv"
            | "venv"
            | "__pycache__"
            | ".next"
            | ".cargo"
            | "vendor"
    )
}

fn matches_exclude_glob(rel: &str, globs: &[String]) -> bool {
    for g in globs {
        let pat = g.trim().trim_end_matches("/**").trim_end_matches("/*");
        if pat.is_empty() {
            continue;
        }
        if rel == pat
            || rel.starts_with(&format!("{pat}/"))
            || rel.contains(&format!("/{pat}/"))
            || (pat.starts_with("*.") && rel.ends_with(&pat[1..]))
        {
            return true;
        }
    }
    false
}

fn collect_source_files(
    root: &Path,
    dir: &Path,
    excludes: &[String],
    out: &mut Vec<(String, PathBuf, SourceLang)>,
) -> io::Result<()> {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return Ok(()),
    };
    for entry in entries.flatten() {
        let ft = match entry.file_type() {
            Ok(ft) => ft,
            Err(_) => continue,
        };
        // Never follow symlinks during RepoMap traversal (prevents cycles & root escape).
        if ft.is_symlink() {
            continue;
        }
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let rel = match path.strip_prefix(root) {
            Ok(r) => normalize_rel_path(r),
            Err(_) => continue,
        };
        if ft.is_dir() {
            if is_default_excluded_dir(&name_str) || matches_exclude_glob(&rel, excludes) {
                continue;
            }
            collect_source_files(root, &path, excludes, out)?;
        } else if ft.is_file() {
            if matches_exclude_glob(&rel, excludes) {
                continue;
            }
            if let Some(lang) = SourceLang::from_path(&path) {
                out.push((rel, path, lang));
            }
        }
    }
    Ok(())
}

/// Real `tree-sitter` AST extraction with a deterministic line-scanner fallback.
///
/// Rust/Go/Python/JS-TS sources are parsed by `tree_sitter::Parser` (`crate::ts_ast`) whenever
/// their grammar is statically linked or available as a `dlopen`ed language pack; the line
/// scanner handles C/C++, missing grammars and any file whose AST reports syntax errors.
pub fn extract_symbols_and_refs_for(
    src: &str,
    lang: SourceLang,
    ext: Option<&str>,
) -> (Vec<ExtractedSymbol>, HashSet<String>) {
    if let Some(dialect) = crate::ts_ast::dialect_for(lang, ext)
        && let Some(ast) = crate::ts_ast::parse(src, dialect)
        && !ast.has_error
    {
        return (ast.defs, ast.refs);
    }
    line_scan_symbols_and_refs(src, lang)
}

/// Fast single-pass comment/string-aware symbol definition & identifier reference extractor.
pub fn extract_symbols_and_refs(
    src: &str,
    lang: SourceLang,
) -> (Vec<ExtractedSymbol>, HashSet<String>) {
    extract_symbols_and_refs_for(src, lang, None)
}

fn line_scan_symbols_and_refs(
    src: &str,
    lang: SourceLang,
) -> (Vec<ExtractedSymbol>, HashSet<String>) {
    let stripped = strip_comments_and_strings(src, lang);
    let mut defs = Vec::new();
    let mut refs = HashSet::new();

    for (idx, (raw_line, clean_line)) in src.lines().zip(stripped.lines()).enumerate() {
        let line_no = (idx as u32) + 1;
        let trimmed = clean_line.trim();
        if !trimmed.is_empty() {
            if let Some((kind, name)) = extract_def_from_line(trimmed, lang) {
                let sig = compact_signature(raw_line.trim());
                defs.push(ExtractedSymbol {
                    name,
                    kind,
                    line: line_no,
                    signature: sig,
                });
            }
            collect_idents(trimmed, &mut refs);
        }
    }
    (defs, refs)
}

fn compact_signature(line: &str) -> String {
    let cut = line
        .split('{')
        .next()
        .unwrap_or(line)
        .trim_end_matches(':')
        .trim();
    if cut.len() <= 100 {
        cut.to_owned()
    } else {
        let mut end = 97;
        while end > 0 && !cut.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}...", &cut[..end])
    }
}

fn extract_def_from_line(line: &str, lang: SourceLang) -> Option<(&'static str, String)> {
    match lang {
        SourceLang::Rust => extract_rust_def(line),
        SourceLang::Go => extract_go_def(line),
        SourceLang::TypeScript => extract_ts_def(line),
        SourceLang::Python => extract_py_def(line),
        SourceLang::CCpp => extract_ccpp_def(line),
    }
}

fn take_ident(s: &str) -> Option<String> {
    let s = s.trim_start();
    let mut chars = s.chars();
    let first = chars.next()?;
    if !(first.is_ascii_alphabetic() || first == '_') {
        return None;
    }
    let mut end = first.len_utf8();
    for ch in chars {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            end += ch.len_utf8();
        } else {
            break;
        }
    }
    Some(s[..end].to_owned())
}

fn strip_rust_vis_and_mods(mut s: &str) -> &str {
    loop {
        let t = s.trim_start();
        if let Some(rest) = t.strip_prefix("pub(")
            && let Some(close) = rest.find(')') {
                s = &rest[close + 1..];
                continue;
            }
        let mut advanced = false;
        for kw in ["pub ", "async ", "unsafe ", "const ", "extern \"C\" ", "extern "] {
            if let Some(rest) = t.strip_prefix(kw) {
                s = rest;
                advanced = true;
                break;
            }
        }
        if !advanced {
            return t;
        }
    }
}

fn extract_rust_def(line: &str) -> Option<(&'static str, String)> {
    let s = strip_rust_vis_and_mods(line);
    for (kw, kind) in [
        ("fn ", "fn"),
        ("struct ", "struct"),
        ("enum ", "enum"),
        ("trait ", "trait"),
        ("type ", "type"),
        ("mod ", "mod"),
    ] {
        if let Some(rest) = s.strip_prefix(kw) {
            return take_ident(rest).map(|n| (kind, n));
        }
    }
    if let Some(rest) = s.strip_prefix("impl")
        && rest.starts_with([' ', '<']) {
            let after_generics = skip_angle_block(rest.trim_start());
            if let Some(for_idx) = after_generics.find(" for ")
                && let Some(n) = take_ident(&after_generics[for_idx + 5..]) {
                    return Some(("impl", n));
                }
            if let Some(n) = take_ident(after_generics) {
                return Some(("impl", n));
            }
        }
    None
}

fn skip_angle_block(s: &str) -> &str {
    if !s.starts_with('<') {
        return s;
    }
    let mut depth = 0usize;
    for (i, b) in s.bytes().enumerate() {
        match b {
            b'<' => depth += 1,
            b'>' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return s[i + 1..].trim_start();
                }
            }
            _ => {}
        }
    }
    s
}

fn extract_go_def(line: &str) -> Option<(&'static str, String)> {
    if let Some(rest) = line.strip_prefix("func ") {
        let rest = rest.trim_start();
        if let Some(after_recv) = rest.strip_prefix('(')
            && let Some(close) = after_recv.find(')') {
                return take_ident(&after_recv[close + 1..]).map(|n| ("method", n));
            }
        return take_ident(rest).map(|n| ("func", n));
    }
    if let Some(rest) = line.strip_prefix("type ") {
        return take_ident(rest).map(|n| ("type", n));
    }
    None
}

fn extract_ts_def(line: &str) -> Option<(&'static str, String)> {
    let mut s = line;
    for kw in ["export default ", "export ", "declare ", "async ", "abstract "] {
        if let Some(rest) = s.strip_prefix(kw) {
            s = rest.trim_start();
        }
    }
    for (kw, kind) in [
        ("function ", "fn"),
        ("class ", "class"),
        ("interface ", "interface"),
        ("type ", "type"),
        ("enum ", "enum"),
    ] {
        if let Some(rest) = s.strip_prefix(kw) {
            return take_ident(rest).map(|n| (kind, n));
        }
    }
    for kw in ["const ", "let ", "var "] {
        if let Some(rest) = s.strip_prefix(kw)
            && (rest.contains("=>") || rest.contains("function")) {
                return take_ident(rest).map(|n| ("fn", n));
            }
    }
    None
}

fn extract_py_def(line: &str) -> Option<(&'static str, String)> {
    let s = line.strip_prefix("async ").unwrap_or(line);
    if let Some(rest) = s.strip_prefix("def ") {
        return take_ident(rest).map(|n| ("def", n));
    }
    if let Some(rest) = s.strip_prefix("class ") {
        return take_ident(rest).map(|n| ("class", n));
    }
    None
}

fn extract_ccpp_def(line: &str) -> Option<(&'static str, String)> {
    for (kw, kind) in [("class ", "class"), ("struct ", "struct"), ("enum ", "enum")] {
        if let Some(rest) = line.strip_prefix(kw) {
            let rest = rest.strip_prefix("class ").unwrap_or(rest);
            return take_ident(rest).map(|n| (kind, n));
        }
    }
    if let Some(paren) = line.find('(') {
        let prefix = line[..paren].trim_end();
        let head = prefix.split_whitespace().next().unwrap_or_default();
        // Statement keywords (`if (`, `while (`, `for (` ...) are not definitions; a return
        // type such as `int`/`std::size_t`/`auto` is part of the signature.
        let statement = matches!(
            head,
            "if" | "while" | "for" | "switch" | "return" | "sizeof" | "catch" | "else" | "do"
        );
        if !prefix.is_empty()
            && !statement
            && !head.starts_with('#')
            && (line.contains('{') || line.ends_with(')'))
        {
            let last_tok = prefix
                .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .rfind(|t| !t.is_empty())?;
            if !is_common_keyword(last_tok) {
                return Some(("fn", last_tok.to_owned()));
            }
        }
    }
    None
}

fn collect_idents(line: &str, out: &mut HashSet<String>) {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let tok = &line[start..i];
            if tok.len() >= 3 && !is_common_keyword(tok) {
                out.insert(tok.to_owned());
            }
        } else {
            i += 1;
        }
    }
}

fn is_common_keyword(tok: &str) -> bool {
    matches!(
        tok,
        "pub" | "fn" | "let" | "mut" | "const" | "struct" | "enum" | "impl" | "trait" | "use"
            | "mod" | "for" | "while" | "loop" | "match" | "return" | "self" | "Self" | "true"
            | "false" | "None" | "Some" | "Result" | "Option" | "String" | "Vec" | "func"
            | "package" | "import" | "type" | "interface" | "class" | "def" | "async" | "await"
            | "export" | "default" | "from" | "void" | "int" | "char" | "bool" | "auto"
            | "static" | "inline" | "extern" | "where" | "else" | "elif" | "break" | "continue"
            | "pass" | "with" | "try" | "catch" | "finally" | "throw" | "new" | "this" | "var"
    )
}

/// Replaces comments and string literals with spaces while preserving line structure (`\n`).
pub fn strip_comments_and_strings(src: &str, lang: SourceLang) -> String {
    let b = src.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    let is_py = lang == SourceLang::Python;
    while i < b.len() {
        // Python `#` line comment
        if is_py && b[i] == b'#' {
            while i < b.len() && b[i] != b'\n' {
                out.push(b' ');
                i += 1;
            }
            continue;
        }
        // C-style `//` line comment
        if !is_py && i + 1 < b.len() && b[i] == b'/' && b[i + 1] == b'/' {
            while i < b.len() && b[i] != b'\n' {
                out.push(b' ');
                i += 1;
            }
            continue;
        }
        // C-style `/* ... */` block comment
        if !is_py && i + 1 < b.len() && b[i] == b'/' && b[i + 1] == b'*' {
            out.push(b' ');
            out.push(b' ');
            i += 2;
            while i < b.len() {
                if i + 1 < b.len() && b[i] == b'*' && b[i + 1] == b'/' {
                    out.push(b' ');
                    out.push(b' ');
                    i += 2;
                    break;
                }
                out.push(if b[i] == b'\n' { b'\n' } else { b' ' });
                i += 1;
            }
            continue;
        }
        // Quoted strings `"..."`, `'...'` (excluding Rust lifetimes like `'a`), `` `...` ``
        if b[i] == b'"' || b[i] == b'`' || (b[i] == b'\'' && should_start_single_quote(b, i, lang)) {
            let quote = b[i];
            out.push(b' ');
            i += 1;
            while i < b.len() {
                let c = b[i];
                if c == b'\\' && quote != b'`' && i + 1 < b.len() {
                    out.push(b' ');
                    out.push(if b[i + 1] == b'\n' { b'\n' } else { b' ' });
                    i += 2;
                    continue;
                }
                out.push(if c == b'\n' { b'\n' } else { b' ' });
                i += 1;
                if c == quote {
                    break;
                }
            }
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| src.to_owned())
}

fn should_start_single_quote(b: &[u8], i: usize, lang: SourceLang) -> bool {
    if lang != SourceLang::Rust {
        return true;
    }
    // In Rust, `'x'` or `'\n'` is a char literal, while `'a` or `'static` is a lifetime.
    if i + 2 < b.len() && b[i + 1] != b'\\' && b[i + 2] == b'\'' {
        return true;
    }
    if i + 3 < b.len() && b[i + 1] == b'\\' {
        return true;
    }
    false
}
