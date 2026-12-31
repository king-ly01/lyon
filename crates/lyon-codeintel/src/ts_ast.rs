//! Real `tree-sitter` AST extraction for Rust, Go, Python and JS/TS sources.
//!
//! `repomap` prefers this AST path: declarations are read from grammar nodes (so multi-line
//! signatures, nested `impl`/`class` methods and generics are understood exactly) and identifier
//! references come from real token nodes, so comments and string literals can never leak into the
//! PageRank graph. The deterministic line scanner stays as the fallback for C/C++ and for files
//! whose parse tree contains syntax errors.
//!
//! Grammar tables are optional Cargo features (`grammar-go`, `grammar-rust`, ...): the release
//! binary links only the enabled tables and resolves every other dialect from a language pack
//! shared library (`$LYON_GRAMMAR_DIR/libtree-sitter-<lang>.so`, falling back to
//! and the platform user directory) via `dlopen` or `LoadLibraryA`. A dialect that is neither built in nor installed
//! yields `None` here, so `repomap` transparently falls back to the line scanner.

use std::collections::HashSet;

use tree_sitter::{Node, Parser};

use crate::repomap::{ExtractedSymbol, SourceLang};

const MAX_SIGNATURE_CHARS: usize = 100;
const MAX_SIGNATURE_SCAN: usize = 400;

/// JS/TS/Rust/Go/Python grammar families understood by the AST extractor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AstDialect {
    Rust,
    Go,
    Python,
    JavaScript,
    TypeScript,
    Tsx,
}

/// Resolves the grammar for `lang`, using the file extension to separate JS from TS/TSX.
pub fn dialect_for(lang: SourceLang, ext: Option<&str>) -> Option<AstDialect> {
    match lang {
        SourceLang::Rust => Some(AstDialect::Rust),
        SourceLang::Go => Some(AstDialect::Go),
        SourceLang::Python => Some(AstDialect::Python),
        SourceLang::TypeScript => Some(match ext {
            Some("ts") | Some("mts") | Some("cts") => AstDialect::TypeScript,
            Some("js") | Some("jsx") | Some("mjs") | Some("cjs") => AstDialect::JavaScript,
            // Unknown extension: the TSX grammar is a superset of TS, JS and JSX.
            _ => AstDialect::Tsx,
        }),
        SourceLang::CCpp => None,
    }
}

/// Grammar table for `dialect`: the statically linked feature build when enabled, otherwise a
/// dynamically loaded language pack, otherwise `None` so the caller can fall back.
fn grammar(dialect: AstDialect) -> Option<tree_sitter::Language> {
    builtin_grammar(dialect).or_else(|| dynamic_grammar(dialect))
}

/// Statically linked grammar for `dialect`, present only when its Cargo feature is enabled.
fn builtin_grammar(dialect: AstDialect) -> Option<tree_sitter::Language> {
    macro_rules! when_enabled {
        ($feature:literal, $language:expr) => {{
            #[cfg(feature = $feature)]
            let language: Option<tree_sitter::Language> = Some($language.into());
            #[cfg(not(feature = $feature))]
            let language: Option<tree_sitter::Language> = None;
            language
        }};
    }
    match dialect {
        AstDialect::Rust => when_enabled!("grammar-rust", tree_sitter_rust::LANGUAGE),
        AstDialect::Go => when_enabled!("grammar-go", tree_sitter_go::LANGUAGE),
        AstDialect::Python => when_enabled!("grammar-python", tree_sitter_python::LANGUAGE),
        AstDialect::JavaScript => {
            when_enabled!("grammar-javascript", tree_sitter_javascript::LANGUAGE)
        }
        AstDialect::TypeScript => {
            when_enabled!("grammar-typescript", tree_sitter_typescript::LANGUAGE_TYPESCRIPT)
        }
        AstDialect::Tsx => when_enabled!("grammar-typescript", tree_sitter_typescript::LANGUAGE_TSX),
    }
}

/// Resolves `dialect` from a language pack shared library, memoized for the process lifetime.
fn dynamic_grammar(dialect: AstDialect) -> Option<tree_sitter::Language> {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};

    static CACHE: OnceLock<Mutex<HashMap<AstDialect, Option<tree_sitter::Language>>>> =
        OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut cache = cache.lock().ok()?;
    if let Some(cached) = cache.get(&dialect) {
        return cached.clone();
    }
    let loaded = load_language_pack(dyn_lang_name(dialect));
    cache.insert(dialect, loaded.clone());
    loaded
}

/// Language-pack file stem and exported symbol suffix for `dialect`.
fn dyn_lang_name(dialect: AstDialect) -> &'static str {
    match dialect {
        AstDialect::Rust => "rust",
        AstDialect::Go => "go",
        AstDialect::Python => "python",
        AstDialect::JavaScript => "javascript",
        AstDialect::TypeScript => "typescript",
        AstDialect::Tsx => "tsx",
    }
}

/// The shared-library suffix of a language pack on this platform.
const PACK_EXT: &str = if cfg!(windows) {
    "dll"
} else if cfg!(target_os = "macos") {
    "dylib"
} else {
    "so"
};

/// `libtree-sitter-<lang>.<so|dylib|dll>`: the file a language pack is installed as.
fn pack_filename(lang: &str) -> String {
    format!("libtree-sitter-{lang}.{PACK_EXT}")
}

/// Directories searched for language packs: `LYON_GRAMMAR_DIR` first, then the per-user
/// share directory of each platform.
fn grammar_search_dirs() -> Vec<std::path::PathBuf> {
    let mut dirs = Vec::new();
    if let Some(dir) = std::env::var_os("LYON_GRAMMAR_DIR") {
        dirs.push(std::path::PathBuf::from(dir));
    }
    let user = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(|base| std::path::PathBuf::from(base).join("lyon").join("grammars"))
    } else if cfg!(target_os = "macos") {
        std::env::var_os("HOME").map(|home| std::path::PathBuf::from(home).join("Library/Application Support/lyon/grammars"))
    } else {
        std::env::var_os("HOME").map(|home| std::path::PathBuf::from(home).join(".local/share/lyon/grammars"))
    };
    dirs.extend(user);
    dirs
}

/// A loaded language pack library. The handle is kept open for the rest of the process:
/// the returned [`tree_sitter::Language`] points into the mapped grammar tables and
/// would dangle after the library were unloaded.
#[cfg(unix)]
type PackHandle = *mut std::ffi::c_void;

/// Opens a language pack with `dlopen`, resolving every symbol eagerly without polluting
/// the global namespace.
///
/// # Safety
/// `path` must be NUL-terminated.
#[cfg(unix)]
unsafe fn open_pack(path: *const std::ffi::c_char) -> Option<PackHandle> {
    let handle = unsafe { libc::dlopen(path, libc::RTLD_NOW | libc::RTLD_LOCAL) };
    (!handle.is_null()).then_some(handle)
}

/// # Safety
/// `handle` comes from [`open_pack`]; `symbol` is NUL-terminated.
#[cfg(unix)]
unsafe fn pack_symbol(handle: PackHandle, symbol: *const std::ffi::c_char) -> Option<unsafe extern "C" fn() -> *const ()> {
    let sym = unsafe { libc::dlsym(handle, symbol) };
    (!sym.is_null()).then(|| unsafe { std::mem::transmute(sym) })
}

#[cfg(windows)]
type PackHandle = *mut std::ffi::c_void;

#[cfg(windows)]
unsafe extern "system" {
    fn LoadLibraryA(file_name: *const u8) -> *mut std::ffi::c_void;
    fn GetProcAddress(module: *mut std::ffi::c_void, name: *const u8) -> *mut std::ffi::c_void;
}

/// Opens a language pack with `LoadLibraryA`, the ASCII entry point, so no path
/// conversion is needed.
///
/// # Safety
/// `path` must be NUL-terminated.
#[cfg(windows)]
unsafe fn open_pack(path: *const u8) -> Option<PackHandle> {
    let handle = unsafe { LoadLibraryA(path) };
    (!handle.is_null()).then_some(handle)
}

/// # Safety
/// `handle` comes from [`open_pack`]; `symbol` is NUL-terminated.
#[cfg(windows)]
unsafe fn pack_symbol(handle: PackHandle, symbol: *const u8) -> Option<unsafe extern "C" fn() -> *const ()> {
    let sym = unsafe { GetProcAddress(handle, symbol) };
    (!sym.is_null()).then(|| unsafe { std::mem::transmute(sym) })
}

/// Loads `libtree-sitter-<lang>.<ext>` from the grammar directories (`dlopen` on Unix,
/// `LoadLibraryA` on Windows) and wraps its exported `tree_sitter_<lang>` entry point.
fn load_language_pack(lang: &str) -> Option<tree_sitter::Language> {
    let filename = pack_filename(lang);
    for dir in grammar_search_dirs() {
        let path = dir.join(&filename);
        let Some(bytes) = path.as_os_str().to_str().map(str::as_bytes) else { continue };
        let mut c_path = Vec::with_capacity(bytes.len() + 1);
        c_path.extend_from_slice(bytes);
        c_path.push(0);
        #[cfg(unix)]
        let handle = {
            // SAFETY: `c_path` is NUL-terminated and alive for the call.
            let path = c_path.as_ptr().cast::<std::ffi::c_char>();
            unsafe { open_pack(path) }?
        };
        #[cfg(windows)]
        // SAFETY: `c_path` is NUL-terminated and alive for the call.
        let handle = unsafe { open_pack(c_path.as_ptr()) }?;
        let mut c_symbol = format!("tree_sitter_{lang}").into_bytes();
        c_symbol.push(0);
        #[cfg(unix)]
        // SAFETY: `handle` comes from `open_pack`; `c_symbol` is NUL-terminated.
        let language_fn = unsafe { pack_symbol(handle, c_symbol.as_ptr().cast()) };
        #[cfg(windows)]
        // SAFETY: as above.
        let language_fn = unsafe { pack_symbol(handle, c_symbol.as_ptr()) };
        let Some(language_fn) = language_fn else { continue };
        // SAFETY: calling the entry point validates that the library really exports a grammar
        // table before the function pointer is wrapped in a `Language`.
        if unsafe { language_fn() }.is_null() {
            continue;
        }
        // The handle is intentionally leaked: see [`dynamic_grammar`].
        return Some(tree_sitter::Language::new(unsafe {
            tree_sitter_language::LanguageFn::from_raw(language_fn)
        }));
    }
    None
}

/// Symbols and identifier references recovered from one real parse tree.
pub struct AstParse {
    pub defs: Vec<ExtractedSymbol>,
    pub refs: HashSet<String>,
    /// `true` when the grammar reported `ERROR`/`MISSING` nodes, i.e. the line scanner is safer.
    pub has_error: bool,
}

/// Parses `src` with the real tree-sitter parser for `dialect` and walks the AST.
pub fn parse(src: &str, dialect: AstDialect) -> Option<AstParse> {
    let language = grammar(dialect)?;
    let mut parser = Parser::new();
    parser.set_language(&language).ok()?;
    let tree = parser.parse(src, None)?;
    let root = tree.root_node();
    let mut out = AstParse {
        defs: Vec::new(),
        refs: HashSet::new(),
        has_error: root.has_error(),
    };
    let src_bytes = src.as_bytes();
    let mut cursor = root.walk();
    loop {
        let node = cursor.node();
        if node.is_named() {
            record_node(node, dialect, src_bytes, &mut out);
        }
        if cursor.goto_first_child() {
            continue;
        }
        loop {
            if cursor.goto_next_sibling() {
                break;
            }
            if !cursor.goto_parent() {
                return Some(out);
            }
        }
    }
}

fn record_node(node: Node, dialect: AstDialect, src: &[u8], out: &mut AstParse) {
    let kind = node.kind();
    if is_identifier_kind(kind) {
        if let Ok(text) = node.utf8_text(src)
            && !text.is_empty()
            && !out.refs.contains(text)
        {
            out.refs.insert(text.to_owned());
        }
        return;
    }
    if let Some((sym_kind, name)) = def_of(node, dialect, src) {
        let signature = signature_of(node, src);
        if !signature.is_empty() {
            out.defs.push(ExtractedSymbol {
                name,
                kind: sym_kind,
                line: node.start_position().row as u32 + 1,
                signature,
            });
        }
    }
}

/// Every grammar names its own identifier tokens `*_identifier` (or plain `identifier`).
fn is_identifier_kind(kind: &str) -> bool {
    kind == "identifier" || kind.ends_with("_identifier")
}

fn def_of(node: Node, dialect: AstDialect, src: &[u8]) -> Option<(&'static str, String)> {
    let kind = node.kind();
    let named = |field: &str| -> Option<String> {
        let child = node.child_by_field_name(field)?;
        let text = child.utf8_text(src).ok()?;
        let last = text.rsplit("::").next().unwrap_or(text);
        let head = last.split('<').next().unwrap_or(last).trim();
        if head.is_empty() {
            None
        } else {
            Some(head.to_owned())
        }
    };
    match dialect {
        AstDialect::Rust => match kind {
            "function_item" | "function_signature_item" => Some(("fn", named("name")?)),
            "struct_item" => Some(("struct", named("name")?)),
            "enum_item" => Some(("enum", named("name")?)),
            "union_item" => Some(("union", named("name")?)),
            "trait_item" => Some(("trait", named("name")?)),
            "type_item" => Some(("type", named("name")?)),
            "const_item" => Some(("const", named("name")?)),
            "static_item" => Some(("static", named("name")?)),
            "mod_item" => Some(("mod", named("name")?)),
            "macro_definition" => Some(("macro", named("name")?)),
            "impl_item" => {
                let target = node.child_by_field_name("type")?;
                let text = target.utf8_text(src).ok()?;
                let last = text.rsplit("::").next().unwrap_or(text);
                let head = last.split('<').next().unwrap_or(last).trim();
                (!head.is_empty()).then(|| ("impl", head.to_owned()))
            }
            _ => None,
        },
        AstDialect::Go => match kind {
            "function_declaration" => Some(("func", named("name")?)),
            "method_declaration" => Some(("method", named("name")?)),
            "type_spec" | "type_alias" => Some(("type", named("name")?)),
            _ => None,
        },
        AstDialect::Python => match kind {
            "function_definition" => Some(("def", named("name")?)),
            "class_definition" => Some(("class", named("name")?)),
            _ => None,
        },
        AstDialect::JavaScript | AstDialect::TypeScript | AstDialect::Tsx => match kind {
            "function_declaration" | "generator_function_declaration" => {
                Some(("fn", named("name")?))
            }
            "variable_declarator" => {
                let value = node.child_by_field_name("value")?;
                let kind = value.kind();
                (kind == "arrow_function" || kind == "function_expression")
                    .then(|| named("name"))
                    .flatten()
                    .map(|n| ("fn", n))
            }
            "class_declaration" | "abstract_class_declaration" => Some(("class", named("name")?)),
            "method_definition" => Some(("method", named("name")?)),
            "interface_declaration" => Some(("interface", named("name")?)),
            "type_alias_declaration" => Some(("type", named("name")?)),
            "enum_declaration" => Some(("enum", named("name")?)),
            _ => None,
        },
    }
}

/// Renders `fn foo(a: u32) -> u32` in one line by slicing source up to the node body.
fn signature_of(node: Node, src: &[u8]) -> String {
    let start = node.start_byte();
    let body_start = ["body", "value"]
        .iter()
        .filter_map(|f| node.child_by_field_name(f))
        .map(|c| c.start_byte())
        .find(|&b| b > start)
        .unwrap_or(node.end_byte());
    let mut end = body_start.min(node.end_byte());
    if end <= start {
        return String::new();
    }
    end = end.min(start + MAX_SIGNATURE_SCAN);
    while end > start && !src[end - 1].is_ascii_graphic() && !src[end - 1].is_ascii_alphanumeric() {
        end -= 1;
    }
    let raw = String::from_utf8_lossy(&src[start..end]);
    let mut compact = String::with_capacity(raw.len());
    for tok in raw.split_whitespace() {
        if !compact.is_empty() {
            compact.push(' ');
        }
        compact.push_str(tok);
    }
    let compact = compact.trim_end_matches('{').trim_end();
    if compact.chars().count() <= MAX_SIGNATURE_CHARS {
        return compact.to_owned();
    }
    let cut: String = compact.chars().take(MAX_SIGNATURE_CHARS - 3).collect();
    format!("{}...", cut.trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repomap::extract_symbols_and_refs_for;

    fn scan(src: &str, lang: SourceLang, ext: &str) -> (Vec<(String, String, u32)>, HashSet<String>) {
        let (defs, refs) = extract_symbols_and_refs_for(src, lang, Some(ext));
        let defs = defs
            .into_iter()
            .map(|d| (d.kind.to_owned(), d.name, d.line))
            .collect();
        (defs, refs)
    }

    #[cfg(feature = "grammar-rust")]
    #[test]
    fn tree_sitter_ignores_fake_declarations_in_comments_and_strings() {
        let src = r#"
// fn fake_in_line_comment() -> u32 { 1 }
/// struct FakeDocStruct;
/* fn fake_in_block_comment() {} */
const NOTE: &str = "fn fake_in_string() { struct FakeInString }";
fn real_fn() -> u32 { comment_only_ident() }
struct RealStruct { field: u32 }
"#;
        let (defs, refs) = scan(src, SourceLang::Rust, "rs");
        let names: Vec<&str> = defs.iter().map(|(_, n, _)| n.as_str()).collect();
        assert_eq!(names, vec!["NOTE", "real_fn", "RealStruct"], "{defs:?}");
        assert!(defs.iter().any(|(k, _, _)| k == "fn"));
        for ghost in ["fake_in_line_comment", "FakeDocStruct", "fake_in_block_comment", "fake_in_string"] {
            assert!(!refs.contains(ghost), "comment/string text leaked into refs: {ghost}");
        }
        assert!(refs.contains("comment_only_ident"));
    }

    #[cfg(feature = "grammar-rust")]
    #[test]
    fn tree_sitter_extracts_multiline_and_nested_declarations() {
        let src = r#"
pub fn multi_line<T: Clone>(
    first: T,
    second: u32,
) -> u32 {
    second
}

trait Store {
    fn abstract_method(&self) -> u32;
}

impl Store for RealStruct {
    pub fn impl_method(&self) -> u32 {
        self.inner_field
    }
}

fn with_closure() -> u32 {
    let f = |x: u32| x + 1;
    f(1)
}
"#;
        let (defs, refs) = scan(src, SourceLang::Rust, "rs");
        let find = |name: &str| defs.iter().find(|(_, n, _)| n == name).cloned();
        let multi = find("multi_line").expect("multi-line fn must be extracted");
        assert_eq!(multi.2, 2, "declaration line");
        assert!(find("abstract_method").is_some(), "trait method must be nested-extracted");
        assert!(find("impl_method").is_some(), "impl method must be nested-extracted");
        assert!(defs.iter().any(|(k, n, _)| k == "impl" && n == "RealStruct"));
        assert!(defs.iter().any(|(k, n, _)| k == "trait" && n == "Store"));
        assert!(find("with_closure").is_some());
        assert!(!defs.iter().any(|(_, n, _)| n == "inner_field"), "fields are not decls");
        assert!(refs.contains("RealStruct") && refs.contains("inner_field"));
    }

    #[cfg(all(
        feature = "grammar-go",
        feature = "grammar-python",
        feature = "grammar-typescript"
    ))]
    #[test]
    fn tree_sitter_extracts_go_python_and_typescript_declarations() {
        let go = "package main\ntype Record struct { ID int }\nfunc (r *Record) Method(a int) int { return helper(a) }\nfunc helper(a int) int { return a }\n";
        let (defs, refs) = scan(go, SourceLang::Go, "go");
        assert!(defs.iter().any(|(k, n, _)| k == "type" && n == "Record"), "{defs:?}");
        assert!(defs.iter().any(|(k, n, _)| k == "method" && n == "Method"));
        assert!(defs.iter().any(|(k, n, _)| k == "func" && n == "helper"));
        assert!(refs.contains("helper"));

        let py = "class Service:\n    def run(self):\n        return load()\n\ndef load():\n    return 1\n";
        let (defs, refs) = scan(py, SourceLang::Python, "py");
        assert!(defs.iter().any(|(k, n, _)| k == "class" && n == "Service"), "{defs:?}");
        assert!(defs.iter().any(|(k, n, _)| k == "def" && n == "run"));
        assert!(defs.iter().any(|(k, n, _)| k == "def" && n == "load"));
        assert!(refs.contains("load"));

        let ts = "export interface Shape { area(): number }\nexport class Circle implements Shape {\n  area(): number {\n    return pi(1);\n  }\n}\nexport function pi(r: number): number { return 3 * r * r; }\n";
        let (defs, refs) = scan(ts, SourceLang::TypeScript, "ts");
        assert!(defs.iter().any(|(k, n, _)| k == "interface" && n == "Shape"), "{defs:?}");
        assert!(defs.iter().any(|(k, n, _)| k == "class" && n == "Circle"));
        assert!(defs.iter().any(|(k, n, _)| k == "method" && n == "area"));
        assert!(defs.iter().any(|(k, n, _)| k == "fn" && n == "pi"));
        assert!(refs.contains("pi") && refs.contains("Shape"));
    }

    #[cfg(not(feature = "grammar-python"))]
    #[test]
    fn line_scanner_is_the_fallback_without_a_python_grammar() {
        let py = "class Service:\n    def run(self):\n        return load()\n";
        let (defs, refs) = scan(py, SourceLang::Python, "py");
        assert!(defs.iter().any(|(k, n, _)| k == "class" && n == "Service"), "{defs:?}");
        assert!(defs.iter().any(|(k, n, _)| k == "def" && n == "run"), "{defs:?}");
        assert!(refs.contains("load"));
    }

    #[cfg(unix)]
    #[test]
    fn language_pack_lookup_without_a_shared_library_returns_none() {
        assert!(load_language_pack("lyon-no-such-grammar").is_none());
    }

    #[test]
    fn language_pack_file_name_per_platform() {
        let ext = if cfg!(windows) { "dll" } else if cfg!(target_os = "macos") { "dylib" } else { "so" };
        assert_eq!(pack_filename("python"), format!("libtree-sitter-python.{ext}"));
        assert_eq!(dyn_lang_name(AstDialect::Tsx), "tsx");
    }

    #[cfg(feature = "grammars-full")]
    #[test]
    fn every_dialect_resolves_a_builtin_grammar() {
        for dialect in [AstDialect::Rust, AstDialect::Go, AstDialect::Python, AstDialect::JavaScript, AstDialect::TypeScript, AstDialect::Tsx] {
            let src = match dialect {
                AstDialect::Rust => "pub fn a() {}",
                AstDialect::Go => "package a\nfunc a() {}",
                AstDialect::Python => "def a():\n    pass",
                AstDialect::JavaScript => "function a() {}",
                AstDialect::TypeScript => "function a(): void {}",
                AstDialect::Tsx => "function a() { return <b/>; }",
            };
            let parsed = parse(src, dialect).expect("grammar is linked");
            assert!(parsed.defs.iter().any(|def| def.name == "a"), "{dialect:?}: {:?}", parsed.defs);
        }
    }
}
