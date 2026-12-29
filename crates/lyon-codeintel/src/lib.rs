//! Lazy Semantic Code Intelligence crate for Lyon Personal (Phase 3).
//!
//! Zero cold-start cost: no LSP servers or RepoMap caches are initialized until
//! a code intelligence tool or post-edit diagnostic hook is actually invoked.

pub mod ast_edit;
pub mod lsp;
pub mod repomap;
pub mod ts_ast;
pub mod uri;

pub use ast_edit::{apply_ast_edit, lsp_position_to_byte_offset, lsp_range_to_byte_span, AstEditResult};
pub use lsp::{validate_lsp_binary, LspPool, LspPoolConfig, LspServerSpec, MAX_DIAGNOSTICS_BUDGET_MS};
pub use repomap::{
    estimate_tokens, extract_symbols_and_refs, format_tail_injection_message, ExtractedSymbol,
    RepoMapEngine, SourceLang, DEFAULT_REPOMAP_TOKEN_BUDGET,
};
pub use uri::{
    file_uri_to_path, format_file_uri_str, parse_file_uri_str, path_to_file_uri,
    read_confined_file_bytes, resolve_confined_path, ConfinedDir,
};
