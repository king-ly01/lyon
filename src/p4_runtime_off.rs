//! Fallback used when the `compiler`/`memory` features are disabled at build time.
//!
//! Keeps the public surface of `p4_runtime.rs` so slash-command dispatch compiles
//! unchanged; Phase 4 commands report that the runtime is not built in.

use std::path::Path;

const DISABLED: &str = "Phase 4 运行时（memory/compiler）未编译进当前构建，请使用 --features memory,compiler 重新编译。";

pub async fn shutdown_p4_runtime_async() {}

pub fn shutdown_p4_runtime() {}

pub fn handle_slash_command_with_store(
    _name: &str,
    _arg: &str,
    _cwd: &Path,
    _session_id: Option<&str>,
    _allow_write: bool,
    _store: Option<&crate::store::Store>,
) -> crate::Result<String> {
    Err(DISABLED.into())
}
