//! Fallback used when the `p5`/`memory` features are disabled at build time.
//!
//! Keeps the public surface of `p5_runtime.rs` so slash-command dispatch compiles
//! unchanged; Phase 5 commands report that the runtime is not built in.

use std::io;
use std::path::Path;
use std::sync::Arc;

use lyon_desktop_client::ManagedDesktopClient;

const DISABLED: &str = "Phase 5 运行时（p5/memory）未编译进当前构建（/meeting /routine /hidden-bot /activity /library /wasm-plugin），请使用 --features p5,memory 重新编译。";

pub async fn shutdown_workspace_routine_engine_async(_cwd: &Path) -> io::Result<bool> {
    Ok(false)
}

pub fn shutdown_p5_runtime() {}

pub async fn handle_slash_command_async(
    _name: &str,
    _arg: &str,
    _cwd: &Path,
    _allow_write: bool,
    _desktop_client: Option<Arc<ManagedDesktopClient>>,
) -> crate::Result<String> {
    Err(DISABLED.into())
}
