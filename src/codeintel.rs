use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use lyon_codeintel::{
    apply_ast_edit, path_to_file_uri, read_confined_file_bytes, resolve_confined_path, LspPool,
    LspPoolConfig, LspServerSpec,
    RepoMapEngine, SourceLang, DEFAULT_REPOMAP_TOKEN_BUDGET, MAX_DIAGNOSTICS_BUDGET_MS,
};
use lyon_contracts::codeintel::{
    AstEditSpec, CodeIntelAction, CodeIntelRequest, LspLocation, LspPosition, LspRange,
    RepoMapRequest,
};
use serde_json::Value;

use crate::tools::FileChange;

static GLOBAL_LSP_POOL: OnceLock<Mutex<Option<Arc<LspPool>>>> = OnceLock::new();
static GLOBAL_REPOMAP: OnceLock<RepoMapEngine> = OnceLock::new();

fn lsp_slot() -> &'static Mutex<Option<Arc<LspPool>>> {
    GLOBAL_LSP_POOL.get_or_init(|| Mutex::new(None))
}

fn build_default_pool_config() -> LspPoolConfig {
    let mut cfg = LspPoolConfig {
        idle_timeout: Duration::from_secs(300),
        request_timeout: Duration::from_secs(5),
        initialize_timeout: Duration::from_secs(5),
        default_diagnostics_budget_ms: MAX_DIAGNOSTICS_BUDGET_MS,
        overrides: Default::default(),
    };
    for (lang_id, env_key) in [
        ("rust", "LYON_LSP_RUST_CMD"),
        ("go", "LYON_LSP_GO_CMD"),
        ("typescript", "LYON_LSP_TS_CMD"),
        ("python", "LYON_LSP_PYTHON_CMD"),
        ("cpp", "LYON_LSP_CPP_CMD"),
    ] {
        if let Ok(raw) = std::env::var(env_key) {
            let mut parts = raw.split_whitespace();
            if let Some(prog) = parts.next() {
                let args: Vec<String> = parts.map(str::to_owned).collect();
                cfg = cfg.with_override(lang_id, LspServerSpec::new(prog, args));
            }
        }
    }
    cfg
}

fn get_or_init_lsp_pool() -> Arc<LspPool> {
    let mut guard = lsp_slot().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(pool) = guard.as_ref() {
        return Arc::clone(pool);
    }
    let pool = Arc::new(LspPool::new(build_default_pool_config()));
    *guard = Some(Arc::clone(&pool));
    pool
}

fn get_initialized_lsp_pool() -> Option<Arc<LspPool>> {
    GLOBAL_LSP_POOL
        .get()
        .and_then(|m| m.lock().unwrap_or_else(|e| e.into_inner()).clone())
}

fn get_or_init_repomap() -> &'static RepoMapEngine {
    GLOBAL_REPOMAP.get_or_init(RepoMapEngine::new)
}

#[cfg(test)]
pub(crate) fn install_test_lsp_pool(pool: Option<Arc<LspPool>>) {
    let mut guard = lsp_slot().lock().unwrap_or_else(|e| e.into_inner());
    *guard = pool;
}

/// Cleanly shuts down and reaps any lazily spawned LSP servers on process exit.
/// Does ZERO work if no LSP server was ever initialized. Keeps slot armed on failure for retry.
pub fn shutdown_global_lsp_pool() -> crate::Result<()> {
    let Some(pool) = get_initialized_lsp_pool() else {
        return Ok(());
    };
    let pool_run = Arc::clone(&pool);
    let res = match tokio::runtime::Handle::try_current() {
        Ok(handle) => tokio::task::block_in_place(|| handle.block_on(pool_run.shutdown())),
        Err(_) => {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            rt.block_on(pool_run.shutdown())
        }
    };
    res?;
    let mut guard = lsp_slot().lock().unwrap_or_else(|e| e.into_inner());
    if guard.as_ref().is_some_and(|p| Arc::ptr_eq(p, &pool)) {
        *guard = None;
    }
    Ok(())
}

/// Appends concise LSP Error/Warning diagnostics within a `<= 300ms` budget after
/// `edit_file` / `write_file` / `apply_patch` when an LSP pool is active or `LYON_LSP_DIAGNOSTICS=1`.
/// Returns `None` with zero allocation/spawn overhead when inactive or on non-code files.
pub async fn post_edit_diagnostics_note(
    workspace_root: &Path,
    changes: &[FileChange],
) -> Option<String> {
    if changes.is_empty() {
        return None;
    }
    let auto_enabled = std::env::var("LYON_LSP_DIAGNOSTICS")
        .ok()
        .is_some_and(|v| matches!(v.trim(), "1" | "true" | "yes"));
    let pool = match get_initialized_lsp_pool() {
        Some(p) => p,
        None if auto_enabled => get_or_init_lsp_pool(),
        None => return None,
    };

    let deadline =
        std::time::Instant::now() + Duration::from_millis(u64::from(MAX_DIAGNOSTICS_BUDGET_MS));
    let mut lines = Vec::new();
    for ch in changes {
        let rem_ms = deadline
            .saturating_duration_since(std::time::Instant::now())
            .as_millis() as u32;
        if rem_ms == 0 {
            break;
        }
        let Some(after_bytes) = ch.after.as_deref() else {
            continue;
        };
        let abs = workspace_root.join(&ch.path);
        if SourceLang::from_path(&abs).is_none() {
            continue;
        }
        let Ok(content) = std::str::from_utf8(after_bytes) else {
            continue;
        };
        if let Ok(resp) = pool
            .post_edit_diagnostics_until(
                workspace_root,
                &abs,
                content,
                rem_ms.min(MAX_DIAGNOSTICS_BUDGET_MS),
                deadline,
            )
            .await
        {
            if let Some(diags) = resp.diagnostics {
                for d in diags.into_iter().take(12) {
                    let sev = if d.severity == 1 { "error" } else { "warning" };
                    lines.push(format!(
                        "- {}:L{}:{} [{}] {}",
                        ch.path,
                        d.range.start.line + 1,
                        d.range.start.character + 1,
                        sev,
                        d.message
                    ));
                }
            }
        }
    }

    if lines.is_empty() {
        None
    } else {
        Some(format!(
            "\n\n[LSP diagnostics (<=300ms)]\n{}",
            lines.join("\n")
        ))
    }
}

fn path_to_confined_uri(workspace_root: &Path, raw: &str) -> crate::Result<(PathBuf, String)> {
    let abs = resolve_confined_path(workspace_root, raw)?;
    let uri = path_to_file_uri(&abs)?;
    Ok((abs, uri))
}

/// Dispatches all 7 Phase 3 code intelligence tools (`code_definition`, `code_references`,
/// `code_symbols`, `code_hover`, `code_diagnostics`, `repo_map`, `ast_edit`).
pub async fn run_codeintel_tool(
    workspace_root: &Path,
    tool: &str,
    args: &Value,
) -> crate::Result<(String, Vec<FileChange>)> {
    match tool {
        "repo_map" => {
            let root_uri = path_to_file_uri(&std::fs::canonicalize(workspace_root)?)?;
            let budget = args["token_budget"]
                .as_u64()
                .map(|v| v.clamp(64, 8192) as u32)
                .unwrap_or(DEFAULT_REPOMAP_TOKEN_BUDGET);
            let focus_uris = args["focus_paths"].as_array().map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .filter_map(|p| path_to_confined_uri(workspace_root, p).ok().map(|(_, u)| u))
                    .collect::<Vec<_>>()
            });
            let exclude_globs = args["exclude_globs"].as_array().map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            });
            let req = RepoMapRequest {
                root_uri,
                token_budget: budget,
                focus_uris: focus_uris.filter(|v| !v.is_empty()),
                exclude_globs: exclude_globs.filter(|v| !v.is_empty()),
            };
            let resp = get_or_init_repomap().build_in_workspace(workspace_root, &req)?;
            Ok((serde_json::to_string_pretty(&resp)?, Vec::new()))
        }
        "ast_edit" => {
            let raw_path = args["path"].as_str().ok_or("ast_edit: missing path")?;
            let op = args["op"].as_str().ok_or("ast_edit: missing op")?;
            let (before, abs) = read_confined_file_bytes(workspace_root, raw_path, 1024 * 1024)?;
            let uri = path_to_file_uri(&abs)?;
            let start_line = args["start_line"].as_u64().unwrap_or(0) as u32;
            let start_char = args["start_character"].as_u64().unwrap_or(0) as u32;
            let end_line = args["end_line"].as_u64().unwrap_or(u64::from(start_line)) as u32;
            let end_char = args["end_character"].as_u64().unwrap_or(u64::from(start_char)) as u32;
            let spec = AstEditSpec {
                uri,
                op: op.to_owned(),
                range: LspRange {
                    start: LspPosition {
                        line: start_line,
                        character: start_char,
                    },
                    end: LspPosition {
                        line: end_line,
                        character: end_char,
                    },
                },
                new_text: args["new_text"].as_str().map(str::to_owned),
                new_name: args["new_name"].as_str().map(str::to_owned),
                node_kind: args["node_kind"].as_str().map(str::to_owned),
                expected_text: args["expected_text"].as_str().map(str::to_owned),
            };
            let (mut res, updated) = apply_ast_edit(workspace_root, &spec)?;
            if let Some(pool) = get_initialized_lsp_pool() {
                if let Ok(diag_resp) = pool
                    .post_edit_diagnostics(workspace_root, &abs, &updated, MAX_DIAGNOSTICS_BUDGET_MS)
                    .await
                {
                    if let Some(ds) = diag_resp.diagnostics {
                        res.diagnostics = ds;
                    }
                }
            }
            let rel = abs
                .strip_prefix(std::fs::canonicalize(workspace_root)?)
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|_| raw_path.to_owned());
            Ok((
                serde_json::to_string_pretty(&res)?,
                vec![FileChange {
                    path: rel,
                    before: Some(before),
                    after: Some(updated.into_bytes()),
                }],
            ))
        }
        "code_definition" | "code_references" | "code_symbols" | "code_hover"
        | "code_diagnostics" => {
            let raw_path = args["path"].as_str().ok_or("codeintel: missing path")?;
            let (_, uri) = path_to_confined_uri(workspace_root, raw_path)?;
            let line = args["line"].as_u64().unwrap_or(0) as u32;
            let character = args["character"].as_u64().unwrap_or(0) as u32;
            let action = match tool {
                "code_definition" => CodeIntelAction::Definition,
                "code_references" => CodeIntelAction::References,
                "code_symbols" => CodeIntelAction::Symbols,
                "code_hover" => CodeIntelAction::Hover,
                "code_diagnostics" => CodeIntelAction::Diagnostics,
                _ => unreachable!(),
            };
            let budget_ms = args["diagnostics_budget_ms"]
                .as_u64()
                .map(|v| v.clamp(1, u64::from(MAX_DIAGNOSTICS_BUDGET_MS)) as u32);
            let req = CodeIntelRequest {
                action,
                location: LspLocation {
                    uri,
                    range: LspRange {
                        start: LspPosition { line, character },
                        end: LspPosition { line, character },
                    },
                },
                query: args["query"].as_str().map(str::to_owned),
                include_declarations: args["include_declarations"].as_bool(),
                diagnostics_budget_ms: budget_ms,
            };
            let pool = get_or_init_lsp_pool();
            let resp = pool.execute(workspace_root, &req).await?;
            Ok((serde_json::to_string_pretty(&resp)?, Vec::new()))
        }
        other => Err(format!("unknown codeintel tool: {other}").into()),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::tools::Tools;
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;

    #[tokio::test]
    async fn p3_tools_wiring_edit_file_post_diagnostics_ast_edit_and_repomap() {
        let ws = PathBuf::from(format!(
            "/home/linyang/lyon-local/run/.test_xdg_apex_rs/p3_bin_tools_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&ws);
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::set_permissions(&ws, std::fs::Permissions::from_mode(0o700)).unwrap();

        let py = std::fs::canonicalize("/usr/bin/python3").unwrap();
        let mock = ws.join("mock_lsp_bin.py");
        std::fs::write(
            &mock,
            r#"import json, sys
def send(o):
    b = json.dumps(o).encode()
    sys.stdout.buffer.write(f"Content-Length: {len(b)}\r\n\r\n".encode() + b)
    sys.stdout.buffer.flush()
def recv():
    n = None
    while True:
        l = sys.stdin.buffer.readline()
        if not l: return None
        s = l.decode().strip()
        if s == "":
            if n is not None: break
            continue
        if s.lower().startswith("content-length:"):
            n = int(s.split(":", 1)[1].strip())
    return json.loads(sys.stdin.buffer.read(n).decode())
while True:
    m = recv()
    if m is None: break
    meth, rid, p = m.get("method"), m.get("id"), m.get("params") or {}
    if meth == "initialize":
        send({"jsonrpc":"2.0","id":rid,"result":{"capabilities":{}}})
    elif meth in ("textDocument/didOpen","textDocument/didChange"):
        td = p.get("textDocument") or {}
        uri = td.get("uri","")
        txt = td.get("text","") if meth == "textDocument/didOpen" else (p.get("contentChanges") or [{}])[-1].get("text","")
        ds = []
        for idx, line in enumerate(txt.splitlines()):
            if "BAD_TYPE" in line:
                ds.append({"range":{"start":{"line":idx,"character":0},"end":{"line":idx,"character":8}},"severity":1,"code":"E0308","source":"mock","message":"BAD_TYPE detected"})
        ver = td.get("version")
        send({"jsonrpc":"2.0","method":"textDocument/publishDiagnostics","params":{"uri":uri,"version":ver,"diagnostics":ds}})
    elif meth == "textDocument/definition":
        uri = (p.get("textDocument") or {}).get("uri","")
        send({"jsonrpc":"2.0","id":rid,"result":{"uri":uri,"range":{"start":{"line":0,"character":0},"end":{"line":0,"character":6}}}})
    elif meth == "shutdown":
        send({"jsonrpc":"2.0","id":rid,"result":None})
    elif meth == "exit":
        break
"#,
        )
        .unwrap();

        let src = ws.join("lib.rs");
        std::fs::write(&src, "pub fn alpha(x: i32) -> i32 { x + 1 }\n").unwrap();

        let cfg = LspPoolConfig::default()
            .with_override("rust", LspServerSpec::new(py, vec![mock.to_string_lossy().into_owned()]));
        let pool = Arc::new(LspPool::new(cfg));
        install_test_lsp_pool(Some(Arc::clone(&pool)));

        let tools = Tools::new(&ws, true, false).unwrap();

        // 1. code_definition over ToolSet
        let def_out = tools
            .call("code_definition", &json!({"path": "lib.rs", "line": 0, "character": 7}).to_string())
            .await
            .unwrap();
        let def_v: Value = serde_json::from_str(&def_out).unwrap();
        assert_eq!(def_v["ok"], true);
        assert_eq!(def_v["locations"].as_array().unwrap().len(), 1);

        // 2. edit_file triggers automatic <=300ms post-edit LSP diagnostics!
        let edit_out = tools
            .call(
                "edit_file",
                &json!({"path": "lib.rs", "target": "x + 1", "replacement": "BAD_TYPE"}).to_string(),
            )
            .await
            .unwrap();
        assert!(
            edit_out.contains("[LSP diagnostics (<=300ms)]") && edit_out.contains("BAD_TYPE detected"),
            "edit_file must append <=300ms LSP diagnostics when pool is active, got: {edit_out}"
        );

        // 3. ast_edit symbol rename + post-edit diagnostics
        let ast_out = tools
            .call(
                "ast_edit",
                &json!({
                    "path": "lib.rs",
                    "op": "rename",
                    "start_line": 0,
                    "start_character": 7,
                    "end_line": 0,
                    "end_character": 12,
                    "new_name": "beta"
                })
                .to_string(),
            )
            .await
            .unwrap();
        let ast_v: Value = serde_json::from_str(&ast_out).unwrap();
        assert_eq!(ast_v["replacements"], 1);
        assert!(std::fs::read_to_string(&src).unwrap().contains("pub fn beta"));

        // 4. repo_map returns tail-injected RepoMapResponse
        let rm_out = tools
            .call("repo_map", &json!({"token_budget": 1200}).to_string())
            .await
            .unwrap();
        let rm_v: Value = serde_json::from_str(&rm_out).unwrap();
        assert_eq!(rm_v["injection_position"], "tail");
        assert_eq!(rm_v["kv_cache_prefix_preserved"], true);
        assert!(rm_v["map_text"].as_str().unwrap().contains("beta"));

        // Clean shutdown
        pool.shutdown().await.unwrap();
        install_test_lsp_pool(None);
        let _ = std::fs::remove_dir_all(&ws);
    }
}
