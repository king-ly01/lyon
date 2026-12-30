//! Acceptance benchmark: a *cold* structural RepoMap over a synthetic 100k-LOC multi-language
//! repository (Rust, Go, TypeScript, Python, C/C++) must complete in under 500 ms, even in the
//! unoptimized `cargo test` build, and the warm rebuild must only re-index changed files.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use lyon_codeintel::{extract_symbols_and_refs, path_to_file_uri, RepoMapEngine, SourceLang};
use lyon_contracts::codeintel::RepoMapRequest;

const FILES_PER_LANG: usize = 85;
const FUNCS_PER_FILE: usize = 20;
const BODY_LINES: usize = 10;

fn scratch_dir() -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let dir = std::env::temp_dir().join(format!("lyon-repomap-bench-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// One function body per language: dense identifier references to the previous module (so the
/// dependency graph has real cross-file edges) plus comments and strings the scanner must skip.
fn function(lang: &str, file: usize, prev: usize, k: usize) -> Vec<String> {
    let head = match lang {
        "rust" => format!("pub fn f_{file}_{k}(a: u32) -> u32 {{"),
        "go" => format!("func F{file}_{k}(a int) int {{"),
        "ts" => format!("export function f{file}_{k}(a: number): number {{"),
        "py" => format!("def f_{file}_{k}(a: int) -> int:"),
        _ => format!("int f_{file}_{k}(int a) {{"),
    };
    let tail = match lang {
        "rust" => "    total",
        "go" => "\treturn total",
        "ts" => "  return total;",
        "py" => "    return total",
        _ => "    return total;",
    };
    let end = if lang == "py" { "" } else { "}" };
    let mut lines = vec![head];
    lines.push(if lang == "py" {
        "    # block comment \"quoted\" with 'strings'".to_owned()
    } else {
        format!("    /* block */ let note_{k} = \"quoted string {k}\"; // trailing comment")
    });
    lines.push(
        match lang {
            "rust" => "    let mut total = a;",
            "go" => "\ttotal := a",
            "ts" => "  let total = a;",
            "py" => "    total = a",
            _ => "    int total = a;",
        }
        .to_owned(),
    );
    for j in 0..BODY_LINES - 4 {
        let expr = match lang {
            "rust" => format!("    total = total.wrapping_add(f_{prev}_{j}(a)) + State{prev}::Idle as u32;"),
            "go" => format!("\ttotal += F{prev}_{j}(a) + Record{prev}{{}}.ID"),
            "ts" => format!("  total += f{prev}_{j}(a) + new Record{prev}().id;"),
            "py" => format!("    total = total + f_{prev}_{j}(a) + Record{prev}(a).id"),
            _ => format!("    total += f_{prev}_{j}(a) + Record{prev}{{}}.id;"),
        };
        lines.push(expr);
    }
    lines.push(tail.to_owned());
    if !end.is_empty() {
        lines.push(end.to_owned());
    }
    lines
}

fn file_text(lang: &str, file: usize) -> String {
    let prev = (file + FILES_PER_LANG - 1) % FILES_PER_LANG;
    let mut out = String::with_capacity(12 * 1024);
    match lang {
        "rust" => {
            out.push_str(&format!("//! Synthetic module {file}.\nuse crate::module_{prev}::helper_{prev};\n\n"));
            out.push_str(&format!("pub struct Record{file} {{ pub id: u32, pub name: String }}\n\n"));
            out.push_str(&format!("pub enum State{file} {{ Idle, Busy{prev} }}\n\n"));
            out.push_str(&format!("impl Record{file} {{ pub fn helper_{file}(&self, v: u32) -> u32 {{ self.id + v + Record{prev}::{{ id: {prev}, name: String::new() }}.helper_{prev}(1) }} }}\n\n"));
        }
        "go" => {
            out.push_str(&format!("package mod{file}\n\nimport \"fmt\"\n\ntype Record{file} struct {{\n\tID int\n}}\n\n"));
            out.push_str(&format!("func Helper{file}(a int) int {{ return Helper{prev}(a) + {file} }}\n\n"));
        }
        "ts" => {
            out.push_str(&format!("import {{ helper{prev} }} from './module{prev}';\n\nexport interface Record{file} {{ id: number; name: string }}\n\n"));
            out.push_str(&format!("export class Container{file} extends Container{prev} {{ static helper{file}(a: number): number {{ return helper{prev}(a); }} }}\n\n"));
        }
        "py" => {
            out.push_str(&format!("\"\"\"Synthetic module {file}.\"\"\"\nfrom module{prev} import helper{prev}\n\n\nclass Record{file}:\n    def __init__(self, id: int):\n        self.id = id\n\n"));
            out.push_str(&format!("def helper_{file}(a: int) -> int:\n    return helper_{prev}(a) + {file}\n\n\n"));
        }
        _ => {
            out.push_str(&format!("#include \"module{prev}.h\"\n\nstruct Record{file} {{ int id; }};\n\nclass Container{file} {{ public: int helper{file}(int a); }};\n\n"));
            out.push_str(&format!("int Container{file}::helper{file}(int a) {{ return Container{prev}::helper{prev}(a) + {file}; }}\n\n"));
        }
    }
    for k in 0..FUNCS_PER_FILE {
        out.push_str(&function(lang, file, prev, k).join("\n"));
        out.push('\n');
        out.push('\n');
    }
    out
}

fn synthetic_repo(root: &Path) -> (usize, usize) {
    let exts = [("rust", "rs"), ("go", "go"), ("ts", "ts"), ("py", "py"), ("cpp", "cc")];
    let mut lines = 0usize;
    let mut files = 0usize;
    for (lang, ext) in exts {
        let dir = root.join(lang);
        fs::create_dir_all(&dir).unwrap();
        for file in 0..FILES_PER_LANG {
            let text = file_text(lang, file);
            lines += text.lines().count();
            files += 1;
            fs::write(dir.join(format!("module{file}.{ext}")), text).unwrap();
        }
    }
    (files, lines)
}

#[test]
fn repomap_cold_build_over_100k_loc_completes_under_500ms() {
    let root = scratch_dir();
    let (files, loc) = synthetic_repo(&root);
    assert!(files == 5 * FILES_PER_LANG, "expected 5 languages, got {files} files");
    assert!(loc >= 100_000, "synthetic repo has only {loc} LOC");
    let req = RepoMapRequest {
        root_uri: path_to_file_uri(&root).unwrap(),
        token_budget: 1500,
        focus_uris: Some(vec![path_to_file_uri(&root.join("rust/module7.rs")).unwrap()]),
        exclude_globs: None,
    };

    let engine = RepoMapEngine::new();
    let started = Instant::now();
    let cold = engine.build_in_workspace(&root, &req).unwrap();
    let cold_elapsed = started.elapsed();
    println!("REPOMAP_BENCH files={files} loc={loc} cold={cold_elapsed:?} tokens={} files_in_map={}", cold.token_count, cold.files.as_deref().map(<[_]>::len).unwrap_or(0));
    assert_eq!(engine.cached_file_count(), files, "every source file must be indexed");
    fs::remove_dir_all(&root).ok();

    assert!(
        cold_elapsed.as_millis() < 500,
        "cold RepoMap over {loc} LOC / {files} files took {cold_elapsed:?} (> 500ms)"
    );
    assert_eq!(cold.injection_position, "tail");
    assert_eq!(cold.kv_cache_prefix_preserved, Some(true));
    assert!(cold.token_count > 0 && cold.token_count <= 1500, "token budget violated: {}", cold.token_count);
    let included = cold.files.as_deref().unwrap_or_default();
    let langs = ["rust/", "go/", "ts/", "py/", "cpp/"]
        .iter()
        .filter(|l| included.iter().any(|f| f.starts_with(**l)))
        .count();
    assert!(langs >= 2, "multi-language ranking collapsed to one language: {included:?}");
    assert!(
        included.iter().any(|f| f.contains("rust/module7")),
        "focused file must be boosted into the map: {included:?}"
    );
    assert!(cold.map_text.contains("f_7_"), "signatures of the focused file missing");
    assert!(cold.map_text.len() > 200, "map is suspiciously small");
}

#[test]
fn repomap_structural_extractor_understands_all_five_languages() {
    for (lang, ext, fn_kind, type_kind, fn_prefix) in [
        ("rust", "rs", "fn", "struct", "f_0_3"),
        ("go", "go", "func", "type", "F0_3"),
        ("ts", "ts", "fn", "interface", "f0_3"),
        ("py", "py", "def", "class", "f_0_3"),
        ("cpp", "cpp", "fn", "class", "f_0_3"),
    ] {
        let (defs, refs) = extract_symbols_and_refs(
            &file_text(lang, 0),
            SourceLang::from_path(&PathBuf::from(format!("x.{ext}"))).unwrap(),
        );
        assert!(defs.iter().any(|d| d.name == fn_prefix && d.kind == fn_kind), "{lang}: function def missing: {defs:?}");
        assert!(defs.iter().any(|d| d.kind == type_kind && d.name.starts_with(|c: char| c.is_ascii_uppercase() || c == 'R')), "{lang}: type def missing: {defs:?}");
        assert!(defs.iter().all(|d| d.line > 0 && !d.signature.is_empty()), "{lang}: incomplete signature");
        let prev = FILES_PER_LANG - 1;
        assert!(refs.contains(&format!("Record{prev}")), "{lang}: cross-file reference not collected: {refs:?}");
        assert!(!refs.contains("quoted") && !refs.contains("block"), "{lang}: comment/string content leaked into refs");
    }
}

#[test]
fn repomap_warm_rebuild_skips_unchanged_files() {
    let root = scratch_dir();
    let (files, loc) = synthetic_repo(&root);
    let req = RepoMapRequest {
        root_uri: path_to_file_uri(&root).unwrap(),
        token_budget: 512,
        focus_uris: None,
        exclude_globs: Some(vec!["go".to_owned()]),
    };
    let engine = RepoMapEngine::new();
    let first = engine.build_in_workspace(&root, &req).unwrap();
    let indexed = engine.cached_file_count();
    let started = Instant::now();
    let warm = engine.build_in_workspace(&root, &req).unwrap();
    let warm_elapsed = started.elapsed();
    println!("REPOMAP_BENCH warm={warm_elapsed:?} indexed={indexed}");
    fs::remove_dir_all(&root).ok();
    assert!(indexed == files - FILES_PER_LANG, "excluded Go files must not be indexed: {indexed}");
    assert!(warm.map_text == first.map_text, "deterministic output expected");
    assert!(
        warm_elapsed.as_millis() < 200,
        "warm rebuild over {loc} LOC took {warm_elapsed:?}"
    );
}
