//! Fallback used when the `codeintel` feature is disabled at build time.
//!
//! Every entry point keeps the exact signature of the real implementation in
//! `codeintel.rs` so callers stay feature-agnostic; tools that need LSP/AST
//! support report a clear message instead of failing to compile.

use std::path::Path;

use serde_json::Value;

use crate::tools::FileChange;

const DISABLED: &str = "codeintel 支持未编译进当前构建，请使用 --features codeintel 重新编译后再使用该工具。";

pub fn shutdown_global_lsp_pool() -> crate::Result<()> {
    Ok(())
}

pub async fn post_edit_diagnostics_note(
    _workspace_root: &Path,
    _changes: &[FileChange],
) -> Option<String> {
    None
}

pub async fn run_codeintel_tool(
    _workspace_root: &Path,
    _tool: &str,
    _args: &Value,
) -> crate::Result<(String, Vec<FileChange>)> {
    Err(DISABLED.into())
}
