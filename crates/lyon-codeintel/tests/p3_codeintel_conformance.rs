use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use lyon_ai::KvCachePrefixGuard;
use lyon_codeintel::{
    apply_ast_edit, format_file_uri_str, format_tail_injection_message, parse_file_uri_str,
    path_to_file_uri, resolve_confined_path, validate_lsp_binary, LspPool, LspPoolConfig,
    LspServerSpec, RepoMapEngine, SourceLang, DEFAULT_REPOMAP_TOKEN_BUDGET,
};
use lyon_contracts::codeintel::{
    AstEditSpec, CodeIntelAction, CodeIntelRequest, CodeIntelResponse, LspDiagnostic, LspLocation,
    LspPosition, LspRange, RepoMapRequest, RepoMapResponse, SymbolInfo,
};
use lyon_contracts::validate::codeintel_rules as validate_ci;
use serde_json::{json, Value};

fn golden_dir() -> PathBuf {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest
        .join("../../..")
        .join("apex-shared/lyon-contracts/golden")
}

fn test_root(tag: &str) -> PathBuf {
    let dir = PathBuf::from(format!(
        "/home/linyang/lyon-local/run/.test_xdg_apex_rs/p3_codeintel_{}_{}",
        tag,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    dir
}

fn validate_fixture_payload(ty: &str, payload: Value) -> Result<(), String> {
    match ty {
        "LspPosition" => {
            let _v: LspPosition = serde_json::from_value(payload).map_err(|e| e.to_string())?;
            Ok(())
        }
        "LspRange" => {
            let v: LspRange = serde_json::from_value(payload).map_err(|e| e.to_string())?;
            validate_ci::range(&v).map_err(|e| e.code.to_string())
        }
        "LspLocation" => {
            let v: LspLocation = serde_json::from_value(payload).map_err(|e| e.to_string())?;
            validate_ci::location(&v).map_err(|e| e.code.to_string())
        }
        "LspDiagnostic" => {
            let v: LspDiagnostic = serde_json::from_value(payload).map_err(|e| e.to_string())?;
            validate_ci::diagnostic(&v).map_err(|e| e.code.to_string())
        }
        "SymbolInfo" => {
            let v: SymbolInfo = serde_json::from_value(payload).map_err(|e| e.to_string())?;
            validate_ci::symbol(&v).map_err(|e| e.code.to_string())
        }
        "CodeIntelRequest" => {
            let v: CodeIntelRequest = serde_json::from_value(payload).map_err(|e| e.to_string())?;
            validate_ci::request(&v).map_err(|e| e.code.to_string())
        }
        "CodeIntelResponse" => {
            let v: CodeIntelResponse =
                serde_json::from_value(payload).map_err(|e| e.to_string())?;
            validate_ci::response(&v).map_err(|e| e.code.to_string())
        }
        "RepoMapRequest" => {
            let v: RepoMapRequest = serde_json::from_value(payload).map_err(|e| e.to_string())?;
            validate_ci::repo_map_request(&v).map_err(|e| e.code.to_string())
        }
        "RepoMapResponse" => {
            let v: RepoMapResponse = serde_json::from_value(payload).map_err(|e| e.to_string())?;
            validate_ci::repo_map_response(&v).map_err(|e| e.code.to_string())
        }
        "AstEditSpec" => {
            let v: AstEditSpec = serde_json::from_value(payload).map_err(|e| e.to_string())?;
            validate_ci::ast_edit(&v).map_err(|e| e.code.to_string())
        }
        other => Err(format!("unexpected codeintel type: {other}")),
    }
}

#[test]
fn p3_codeintel_exact_18_fixture_golden_manifest() {
    let gdir = golden_dir();
    let expected_valid: BTreeSet<&str> = [
        "codeintel_AstEditSpec_rename.json",
        "codeintel_AstEditSpec_replace.json",
        "codeintel_CodeIntelRequest_definition.json",
        "codeintel_CodeIntelRequest_diagnostics.json",
        "codeintel_CodeIntelResponse_diagnostics.json",
        "codeintel_LspDiagnostic_type_error.json",
        "codeintel_RepoMapRequest_focused.json",
        "codeintel_RepoMapResponse_tail_budget.json",
    ]
    .into_iter()
    .collect();

    let expected_invalid: BTreeSet<&str> = [
        "codeintel_AstEditSpec_rename_without_name.json",
        "codeintel_CodeIntelRequest_budget_zero.json",
        "codeintel_CodeIntelResponse_budget_over_300ms.json",
        "codeintel_CodeIntelResponse_failed_without_error.json",
        "codeintel_LspDiagnostic_severity_out_of_range.json",
        "codeintel_LspLocation_non_file_uri.json",
        "codeintel_LspRange_reversed_range.json",
        "codeintel_RepoMapResponse_injection_head.json",
        "codeintel_RepoMapResponse_over_budget.json",
        "codeintel_RepoMapResponse_prefix_broken.json",
    ]
    .into_iter()
    .collect();

    let mut actual_valid = BTreeSet::new();
    for entry in std::fs::read_dir(gdir.join("valid")).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap().to_owned();
        if !name.starts_with("codeintel_") {
            continue;
        }
        actual_valid.insert(name.clone());
        let doc: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let ty = doc["type"].as_str().unwrap();
        let res = validate_fixture_payload(ty, doc["payload"].clone());
        assert!(res.is_ok(), "valid fixture {name} failed: {res:?}");
    }
    assert_eq!(
        actual_valid.iter().map(String::as_str).collect::<BTreeSet<_>>(),
        expected_valid,
        "valid codeintel golden manifest mismatch"
    );

    let mut actual_invalid = BTreeSet::new();
    for entry in std::fs::read_dir(gdir.join("invalid")).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap().to_owned();
        if !name.starts_with("codeintel_") {
            continue;
        }
        actual_invalid.insert(name.clone());
        let doc: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let ty = doc["type"].as_str().unwrap();
        let expected_err = doc["expected_error"].as_str().unwrap();
        let err = validate_fixture_payload(ty, doc["payload"].clone())
            .expect_err(&format!("invalid fixture {name} unexpectedly validated"));
        assert_eq!(
            err, expected_err,
            "invalid fixture {name} wrong error code"
        );
    }
    assert_eq!(
        actual_invalid.iter().map(String::as_str).collect::<BTreeSet<_>>(),
        expected_invalid,
        "invalid codeintel golden manifest mismatch"
    );
}

#[cfg(unix)]
fn write_mock_lsp_script(dir: &Path) -> (PathBuf, PathBuf) {
    let py = std::fs::canonicalize("/usr/bin/python3").expect("python3 installed");
    let script = dir.join("mock_lsp.py");
    std::fs::write(
        &script,
        r#"#!/usr/bin/env python3
import json, sys, time

def send(obj):
    body = json.dumps(obj).encode("utf-8")
    header = f"Content-Length: {len(body)}\r\n\r\n".encode("ascii")
    sys.stdout.buffer.write(header + body)
    sys.stdout.buffer.flush()

def recv():
    length = None
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        s = line.decode("utf-8").strip()
        if s == "":
            if length is not None:
                break
            continue
        if s.lower().startswith("content-length:"):
            length = int(s.split(":", 1)[1].strip())
    body = sys.stdin.buffer.read(length)
    if not body:
        return None
    return json.loads(body.decode("utf-8"))

docs = {}
while True:
    msg = recv()
    if msg is None:
        break
    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params") or {}

    if method == "initialize":
        # Send a server->client request first to verify client replies without deadlocking!
        send({"jsonrpc": "2.0", "id": 9001, "method": "workspace/configuration", "params": {"items": []}})
        send({"jsonrpc": "2.0", "id": req_id, "result": {"capabilities": {"definitionProvider": True, "referencesProvider": True, "hoverProvider": True, "documentSymbolProvider": True}}})
    elif method in ("textDocument/didOpen", "textDocument/didChange"):
        td = params.get("textDocument") or {}
        uri = td.get("uri", "")
        if method == "textDocument/didOpen":
            text = td.get("text", "")
        else:
            changes = params.get("contentChanges") or []
            text = changes[-1].get("text", "") if changes else ""
        docs[uri] = text
        diags = []
        for idx, line in enumerate(text.splitlines()):
            if "TYPE_ERROR" in line:
                diags.append({
                    "range": {"start": {"line": idx, "character": 0}, "end": {"line": idx, "character": len(line)}},
                    "severity": 1,
                    "code": "E0308",
                    "source": "mock-rustc",
                    "message": "mismatched types: TYPE_ERROR"
                })
            if "UNUSED_WARN" in line:
                diags.append({
                    "range": {"start": {"line": idx, "character": 0}, "end": {"line": idx, "character": len(line)}},
                    "severity": 2,
                    "code": "W001",
                    "source": "mock-rustc",
                    "message": "unused variable: UNUSED_WARN"
                })
            if "INFO_HINT" in line:
                diags.append({
                    "range": {"start": {"line": idx, "character": 0}, "end": {"line": idx, "character": len(line)}},
                    "severity": 3,
                    "code": "I001",
                    "source": "mock-rustc",
                    "message": "informational note"
                })
        ver = td.get("version")
        send({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": {"uri": uri, "version": ver, "diagnostics": diags}})
    elif method == "textDocument/definition":
        uri = (params.get("textDocument") or {}).get("uri", "")
        send({"jsonrpc": "2.0", "id": req_id, "result": {"uri": uri, "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 12}}}})
    elif method == "textDocument/references":
        uri = (params.get("textDocument") or {}).get("uri", "")
        send({"jsonrpc": "2.0", "id": req_id, "result": [
            {"uri": uri, "range": {"start": {"line": 0, "character": 4}, "end": {"line": 0, "character": 11}}},
            {"uri": uri, "range": {"start": {"line": 2, "character": 4}, "end": {"line": 2, "character": 11}}}
        ]})
    elif method == "textDocument/documentSymbol":
        send({"jsonrpc": "2.0", "id": req_id, "result": [
            {"name": "compute_sum", "kind": 12, "detail": "fn(xs: &[i32]) -> i32",
             "range": {"start": {"line": 0, "character": 0}, "end": {"line": 3, "character": 1}},
             "selectionRange": {"start": {"line": 0, "character": 7}, "end": {"line": 0, "character": 18}}}
        ]})
    elif method == "textDocument/hover":
        pos = params.get("position") or {}
        if pos.get("line") == 999:
            time.sleep(1.5)
        send({"jsonrpc": "2.0", "id": req_id, "result": {"contents": {"kind": "markdown", "value": "```rust\npub fn compute_sum(xs: &[i32]) -> i32\n```"}}})
    elif method == "shutdown":
        send({"jsonrpc": "2.0", "id": req_id, "result": None})
    elif method == "exit":
        break
"#,
    )
    .unwrap();
    (py, script)
}

#[cfg(unix)]
fn pid_is_alive(pid: u32) -> bool {
    // SAFETY: `kill(pid, 0)` probes liveness without delivering a signal.
    let rc = unsafe { libc::kill(pid as i32, 0) };
    rc == 0
}

#[cfg(unix)]
#[tokio::test]
async fn p3_live_mock_lsp_pool_5_tools_300ms_diagnostics_idle_reap_crash_recovery_and_shutdown() {
    let ws = test_root("lsp_e2e");
    let (py, script) = write_mock_lsp_script(&ws);
    let src_file = ws.join("lib.rs");
    std::fs::write(
        &src_file,
        "pub fn compute_sum(xs: &[i32]) -> i32 {\n    let UNUSED_WARN = 1;\n    compute_sum(xs)\n}\n",
    )
    .unwrap();
    let uri = path_to_file_uri(&src_file).unwrap();

    let cfg = LspPoolConfig {
        idle_timeout: Duration::from_millis(80),
        request_timeout: Duration::from_millis(400),
        initialize_timeout: Duration::from_secs(3),
        default_diagnostics_budget_ms: 300,
        overrides: Default::default(),
    }
    .with_override("rust", LspServerSpec::new(py, vec![script.to_string_lossy().into_owned()]));

    let pool = LspPool::new(cfg);
    // 1. Lazy start invariant: 0 spawns and 0 active servers before first query!
    assert_eq!(pool.total_spawns(), 0);
    assert_eq!(pool.active_server_count().await, 0);

    let loc = LspLocation {
        uri: uri.clone(),
        range: LspRange {
            start: LspPosition { line: 0, character: 7 },
            end: LspPosition { line: 0, character: 18 },
        },
    };

    // 2. All 5 semantic actions over live stdio LSP JSON-RPC 2.0
    let def_resp = pool
        .execute(
            &ws,
            &CodeIntelRequest {
                action: CodeIntelAction::Definition,
                location: loc.clone(),
                query: None,
                include_declarations: None,
                diagnostics_budget_ms: Some(250),
            },
        )
        .await
        .unwrap();
    assert!(def_resp.ok);
    assert_eq!(def_resp.locations.as_ref().unwrap().len(), 1);
    assert_eq!(pool.total_spawns(), 1);

    let refs_resp = pool
        .execute(
            &ws,
            &CodeIntelRequest {
                action: CodeIntelAction::References,
                location: loc.clone(),
                query: None,
                include_declarations: Some(true),
                diagnostics_budget_ms: Some(250),
            },
        )
        .await
        .unwrap();
    assert!(refs_resp.ok);
    assert_eq!(refs_resp.locations.as_ref().unwrap().len(), 2);

    let syms_resp = pool
        .execute(
            &ws,
            &CodeIntelRequest {
                action: CodeIntelAction::Symbols,
                location: loc.clone(),
                query: None,
                include_declarations: None,
                diagnostics_budget_ms: Some(250),
            },
        )
        .await
        .unwrap();
    assert!(syms_resp.ok);
    assert_eq!(syms_resp.symbols.as_ref().unwrap()[0].name, "compute_sum");

    let hover_resp = pool
        .execute(
            &ws,
            &CodeIntelRequest {
                action: CodeIntelAction::Hover,
                location: loc.clone(),
                query: None,
                include_declarations: None,
                diagnostics_budget_ms: Some(250),
            },
        )
        .await
        .unwrap();
    assert!(hover_resp.ok);
    assert!(hover_resp.hover_markdown.as_deref().unwrap().contains("compute_sum"));

    let diag_resp = pool
        .execute(
            &ws,
            &CodeIntelRequest {
                action: CodeIntelAction::Diagnostics,
                location: loc.clone(),
                query: None,
                include_declarations: None,
                diagnostics_budget_ms: Some(300),
            },
        )
        .await
        .unwrap();
    assert!(diag_resp.ok);
    assert_eq!(diag_resp.diagnostics.as_ref().unwrap().len(), 1);

    // 3. Post-edit diagnostics within <= 300ms (filtering out severity 3 Info/Hint, keeping Error 1 + Warning 2)
    let edited = "pub fn compute_sum(xs: &[i32]) -> i32 {\n    let TYPE_ERROR = 1;\n    let UNUSED_WARN = 2;\n    let INFO_HINT = 3;\n    0\n}\n";
    let t0 = Instant::now();
    let post = pool.post_edit_diagnostics(&ws, &src_file, edited, 300).await.unwrap();
    let wall_ms = t0.elapsed().as_secs_f64() * 1000.0;
    println!("P3 LIVE POST-EDIT DIAGNOSTICS: wall={wall_ms:.2}ms elapsed={:.2}ms count={}", post.elapsed_ms, post.diagnostics.as_ref().unwrap().len());
    assert!(post.ok);
    assert!(wall_ms < 300.0, "post-edit diagnostics exceeded 300ms: {wall_ms:.2}ms");
    assert_eq!(post.diagnostics_budget_ms, 300);
    let diags = post.diagnostics.as_ref().unwrap();
    assert_eq!(diags.len(), 2, "expected 1 Error + 1 Warning (Info filtered out): {diags:?}");
    assert!(diags.iter().all(|d| (1..=2).contains(&d.severity)));

    // 4. Request timeout enforcement (line=999 triggers 1.5s sleep > 400ms request_timeout)
    let timeout_resp = pool
        .execute(
            &ws,
            &CodeIntelRequest {
                action: CodeIntelAction::Hover,
                location: LspLocation {
                    uri: uri.clone(),
                    range: LspRange {
                        start: LspPosition { line: 999, character: 0 },
                        end: LspPosition { line: 999, character: 0 },
                    },
                },
                query: None,
                include_declarations: None,
                diagnostics_budget_ms: Some(200),
            },
        )
        .await
        .unwrap();
    assert!(!timeout_resp.ok);
    assert!(timeout_resp.error.as_deref().unwrap().contains("timed out"));

    // 5. Crash isolation & transparent recovery: SIGKILL live server mid-session
    let pid1 = pool.server_pid(&ws, SourceLang::Rust).await.expect("live pid1");
    assert!(pid_is_alive(pid1));
    unsafe { libc::kill(pid1 as i32, libc::SIGKILL) };
    tokio::time::sleep(Duration::from_millis(60)).await;
    let recovered = pool
        .execute(
            &ws,
            &CodeIntelRequest {
                action: CodeIntelAction::Definition,
                location: loc.clone(),
                query: None,
                include_declarations: None,
                diagnostics_budget_ms: Some(250),
            },
        )
        .await
        .unwrap();
    assert!(recovered.ok, "pool must cleanly recover after server crash");
    let pid2 = pool.server_pid(&ws, SourceLang::Rust).await.expect("live pid2");
    assert_ne!(pid1, pid2);
    assert_eq!(pool.total_spawns(), 2);

    // 6. Idle auto-sleep / reap
    tokio::time::sleep(Duration::from_millis(100)).await;
    let reaped = pool.reap_idle().await;
    assert_eq!(reaped, 1, "idle LSP server must be reaped");
    assert_eq!(pool.active_server_count().await, 0);
    assert!(!pid_is_alive(pid2), "reaped LSP pid must not remain alive");

    // 7. Clean shutdown with zero residue
    pool.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn p3_repomap_100k_loc_under_500ms_and_kv_cache_prefix_invariant() {
    let ws = test_root("repomap_100k");
    let src_dir = ws.join("src");
    std::fs::create_dir_all(&src_dir).unwrap();

    // Create a core hub file referenced across the repo + 199 files * ~505 lines = >100,000 LOC!
    let mut core_src = String::from(
        "pub struct ApexKernelHub {}\npub fn apex_dispatch_core(v: usize) -> usize { v + 1 }\n",
    );
    for k in 0..500 {
        core_src.push_str(&format!("// hub padding line {k}\n"));
    }
    let hub_path = src_dir.join("hub.rs");
    std::fs::write(&hub_path, &core_src).unwrap();

    let mut total_lines = core_src.lines().count();
    for i in 0..199 {
        let mut content = String::with_capacity(24 * 1024);
        match i % 4 {
            0 => {
                content.push_str(&format!(
                    "pub struct WorkerMod{i} {{ pub id: usize }}\npub fn run_worker_{i}(x: usize) -> usize {{\n    apex_dispatch_core(x)\n}}\n"
                ));
                for j in 0..500 {
                    content.push_str(&format!("    // worker {i} line {j}\n"));
                }
                let p = src_dir.join(format!("worker_{i:03}.rs"));
                std::fs::write(&p, &content).unwrap();
            }
            1 => {
                content.push_str(&format!(
                    "package workers\ntype Service{i} struct {{ Id int }}\nfunc HandleReq{i}(v int) int {{\n    return apex_dispatch_core(v)\n}}\n"
                ));
                for j in 0..500 {
                    content.push_str(&format!("// go worker {i} line {j}\n"));
                }
                let p = src_dir.join(format!("service_{i:03}.go"));
                std::fs::write(&p, &content).unwrap();
            }
            2 => {
                content.push_str(&format!(
                    "export interface Route{i} {{ path: string }}\nexport function dispatchRoute{i}(x: number) {{ return apex_dispatch_core(x); }}\n"
                ));
                for j in 0..500 {
                    content.push_str(&format!("// ts route {i} line {j}\n"));
                }
                let p = src_dir.join(format!("route_{i:03}.ts"));
                std::fs::write(&p, &content).unwrap();
            }
            _ => {
                content.push_str(&format!(
                    "class Pipeline{i}:\n    pass\ndef execute_pipe_{i}(x):\n    return apex_dispatch_core(x)\n"
                ));
                for j in 0..500 {
                    content.push_str(&format!("# py pipe {i} line {j}\n"));
                }
                let p = src_dir.join(format!("pipe_{i:03}.py"));
                std::fs::write(&p, &content).unwrap();
            }
        }
        total_lines += content.lines().count();
    }
    assert!(total_lines >= 100_000, "expected >= 100k LOC, got {total_lines}");

    let engine = RepoMapEngine::new();
    // Lazy invariant: zero cached files before first build!
    assert_eq!(engine.cached_file_count(), 0);

    let root_uri = path_to_file_uri(&ws).unwrap();
    let focus_uri = path_to_file_uri(&src_dir.join("worker_000.rs")).unwrap();
    let req = RepoMapRequest {
        root_uri,
        token_budget: DEFAULT_REPOMAP_TOKEN_BUDGET,
        focus_uris: Some(vec![focus_uri]),
        exclude_globs: Some(vec!["target/**".into()]),
    };

    let t0 = Instant::now();
    let resp = engine.build(&req).unwrap();
    let cold_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let t1 = Instant::now();
    let resp_inc = engine.build(&req).unwrap();
    let warm_ms = t1.elapsed().as_secs_f64() * 1000.0;
    println!(
        "P3 REPOMAP 100K LOC ({total_lines} lines): cold={cold_ms:.2}ms incremental={warm_ms:.2}ms tokens={}/{}",
        resp.token_count, resp.token_budget
    );

    assert!(cold_ms < 500.0, "100k LOC RepoMap exceeded 500ms budget: {cold_ms:.2}ms");
    assert_eq!(resp.injection_position, "tail");
    assert_eq!(resp.kv_cache_prefix_preserved, Some(true));
    assert!(resp.token_count >= 1 && resp.token_count <= DEFAULT_REPOMAP_TOKEN_BUDGET);
    assert_eq!(resp.map_text, resp_inc.map_text, "RepoMap output must be deterministic");

    // Hub file (referenced by 199 files) and focus file must rank at the very top!
    let top_files = resp.files.as_ref().unwrap();
    assert!(
        top_files.iter().take(3).any(|f| f.ends_with("hub.rs")),
        "PageRank must rank highly-referenced hub.rs in top 3: {top_files:?}"
    );
    assert!(
        top_files.iter().take(3).any(|f| f.ends_with("worker_000.rs")),
        "Personalized PageRank must rank focus file worker_000.rs in top 3: {top_files:?}"
    );

    // Prove KV-Cache prefix immutability when injecting RepoMap at tail across turns!
    let mut guard = KvCachePrefixGuard::freeze(
        "You are Lyon Personal.",
        vec![("read_file".into(), json!({"type": "function"}))],
        "glm-5.4",
    );
    let prefix_before = guard.prefix_hash().to_owned();
    for turn in 0..10 {
        let tail_msg = format_tail_injection_message(if turn % 2 == 0 { &resp } else { &resp_inc }).unwrap();
        let _ = guard.assemble(&[
            json!({"role": "user", "content": format!("turn {turn}: inspect hub")}),
            tail_msg,
        ]);
    }
    assert_eq!(guard.prefix_hash(), prefix_before);
    assert!(
        guard.reuse_rate() >= 0.85,
        "KV-cache prefix reuse rate must stay >= 85% with tail RepoMap injection, got {:.2}",
        guard.reuse_rate()
    );

    // RepoMap workspace confinement: root_uri escaping workspace_root MUST fail closed!
    let escape_req = RepoMapRequest {
        root_uri: format!("file://{}/..", ws.display()),
        token_budget: 500,
        focus_uris: None,
        exclude_globs: None,
    };
    assert!(
        engine.build_in_workspace(&ws, &escape_req).is_err(),
        "RepoMap build_in_workspace must reject escaping root_uri"
    );

    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn p3_ast_edit_all_ops_utf16_comment_safe_rename_and_confinement() {
    let ws = test_root("ast_edit");
    let file = ws.join("sample.rs");
    let initial = "// add comment should stay add\npub fn add(a: i32, b: i32) -> i32 {\n    let note = \"add string 👋\";\n    let add_extra = add(a, b);\n    add_extra\n}\n";
    std::fs::write(&file, initial).unwrap();
    let uri = path_to_file_uri(&file).unwrap();

    // 1. Rename `add` -> `sum_all` (must NOT touch comment, string literal, or `add_extra`!)
    let rename_spec = AstEditSpec {
        uri: uri.clone(),
        op: "rename".into(),
        range: LspRange {
            start: LspPosition { line: 1, character: 7 },
            end: LspPosition { line: 1, character: 10 },
        },
        new_text: None,
        new_name: Some("sum_all".into()),
        node_kind: Some("identifier".into()),
        expected_text: Some("add".into()),
    };
    let (res, updated) = apply_ast_edit(&ws, &rename_spec).unwrap();
    assert_eq!(res.replacements, 2);
    assert!(res.syntax_warnings.is_empty());
    assert!(updated.contains("// add comment should stay add"));
    assert!(updated.contains("\"add string 👋\""));
    assert!(updated.contains("let add_extra = sum_all(a, b);"));
    assert!(updated.contains("pub fn sum_all(a: i32, b: i32)"));

    // 2. UTF-16 offset accuracy after surrogate-pair emoji `👋` (2 UTF-16 code units!)
    // Line 2 is: `    let note = "add string 👋";`
    // Column of `";` after 👋: 4+4+4+3+1+11+2 = 29 UTF-16 units -> `"` at 29, `;` at 30
    let replace_spec = AstEditSpec {
        uri: uri.clone(),
        op: "replace".into(),
        range: LspRange {
            start: LspPosition { line: 2, character: 27 },
            end: LspPosition { line: 2, character: 29 },
        },
        new_text: Some("OK".into()),
        new_name: None,
        node_kind: None,
        expected_text: Some("👋".into()),
    };
    let (_, after_utf16) = apply_ast_edit(&ws, &replace_spec).unwrap();
    assert!(after_utf16.contains("\"add string OK\";"));

    // 3. `expected_text` mismatch fails closed without modifying file!
    let bad_expected = AstEditSpec {
        uri: uri.clone(),
        op: "replace".into(),
        range: LspRange {
            start: LspPosition { line: 1, character: 7 },
            end: LspPosition { line: 1, character: 14 },
        },
        new_text: Some("oops".into()),
        new_name: None,
        node_kind: None,
        expected_text: Some("wrong_text".into()),
    };
    assert!(apply_ast_edit(&ws, &bad_expected).is_err());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), after_utf16);

    // 4. `insert_before`, `insert_after`, `remove`
    let ins_before = AstEditSpec {
        uri: uri.clone(),
        op: "insert_before".into(),
        range: LspRange {
            start: LspPosition { line: 1, character: 0 },
            end: LspPosition { line: 1, character: 0 },
        },
        new_text: Some("#[inline]\n".into()),
        new_name: None,
        node_kind: None,
        expected_text: None,
    };
    let (_, after_ins) = apply_ast_edit(&ws, &ins_before).unwrap();
    assert!(after_ins.contains("#[inline]\npub fn sum_all"));

    let remove_inline = AstEditSpec {
        uri: uri.clone(),
        op: "remove".into(),
        range: LspRange {
            start: LspPosition { line: 1, character: 0 },
            end: LspPosition { line: 2, character: 0 },
        },
        new_text: None,
        new_name: None,
        node_kind: None,
        expected_text: Some("#[inline]\n".into()),
    };
    let (_, after_rm) = apply_ast_edit(&ws, &remove_inline).unwrap();
    assert!(!after_rm.contains("#[inline]"));

    // 5. Security: path traversal & symlink escape MUST be denied fail-closed!
    let traversal = AstEditSpec {
        uri: format!("file://{}/../escape.rs", ws.display()),
        op: "replace".into(),
        range: LspRange {
            start: LspPosition { line: 0, character: 0 },
            end: LspPosition { line: 0, character: 0 },
        },
        new_text: Some("x".into()),
        new_name: None,
        node_kind: None,
        expected_text: None,
    };
    assert!(apply_ast_edit(&ws, &traversal).is_err());

    #[cfg(unix)]
    {
        let outside = test_root("ast_outside");
        let secret = outside.join("secret.rs");
        std::fs::write(&secret, "fn secret() {}\n").unwrap();
        let sym = ws.join("escape_link.rs");
        std::os::unix::fs::symlink(&secret, &sym).unwrap();
        assert!(resolve_confined_path(&ws, &path_to_file_uri(&sym).unwrap()).is_err());
        let _ = std::fs::remove_dir_all(&outside);
    }

    // 6. Cross-platform URI & binary trust check
    assert_eq!(
        format_file_uri_str(r"C:\Work\My Repo\lib.rs").unwrap(),
        "file:///C:/Work/My%20Repo/lib.rs"
    );
    assert_eq!(
        parse_file_uri_str("file:///C:/Work/My%20Repo/lib.rs", true).unwrap(),
        r"C:\Work\My Repo\lib.rs"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let bad_bin = ws.join("world_writable_lsp");
        std::fs::write(&bad_bin, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&bad_bin, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(
            validate_lsp_binary(&bad_bin).is_err(),
            "world-writable LSP binary must be rejected fail-closed"
        );
    }

    let _ = std::fs::remove_dir_all(&ws);
}


#[cfg(unix)]
#[tokio::test]
async fn p3_r2_init_timeout_recovery_exact_version_and_ancestor_symlink_confinement() {
    let ws = test_root("r2_hardening");
    let py = std::fs::canonicalize("/usr/bin/python3").unwrap();
    let marker = ws.join("first_init_done");
    let script = ws.join("flaky_init_lsp.py");
    std::fs::write(
        &script,
        format!(
            r#"import json, os, sys, time
MARKER = {marker:?}
def send(o):
    b = json.dumps(o).encode()
    sys.stdout.buffer.write(f"Content-Length: {{len(b)}}\r\n\r\n".encode() + b)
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
    meth, rid, p = m.get("method"), m.get("id"), m.get("params") or {{}}
    if meth == "initialize":
        if not os.path.exists(MARKER):
            open(MARKER, "w").write("1")
            time.sleep(2.0)
        send({{"jsonrpc":"2.0","id":rid,"result":{{"capabilities":{{}}}}}})
    elif meth in ("textDocument/didOpen", "textDocument/didChange"):
        td = p.get("textDocument") or {{}}
        uri = td.get("uri", "")
        ver = td.get("version")
        txt = td.get("text", "") if meth == "textDocument/didOpen" else (p.get("contentChanges") or [{{}}])[-1].get("text", "")
        if "UNVERSIONED_ONLY" in txt:
            # Publish WITHOUT version field -> must be rejected by strict version correlation!
            send({{"jsonrpc":"2.0","method":"textDocument/publishDiagnostics","params":{{"uri":uri,"diagnostics":[{{"range":{{"start":{{"line":0,"character":0}},"end":{{"line":0,"character":4}}}},"severity":1,"code":"E1","message":"unversioned"}}]}}}})
        elif "WRONG_VERSION" in txt:
            # Publish with version+1 mismatch -> must be rejected!
            send({{"jsonrpc":"2.0","method":"textDocument/publishDiagnostics","params":{{"uri":uri,"version":ver+1,"diagnostics":[{{"range":{{"start":{{"line":0,"character":0}},"end":{{"line":0,"character":4}}}},"severity":1,"code":"E2","message":"future version"}}]}}}})
        else:
            send({{"jsonrpc":"2.0","method":"textDocument/publishDiagnostics","params":{{"uri":uri,"version":ver,"diagnostics":[{{"range":{{"start":{{"line":0,"character":0}},"end":{{"line":0,"character":4}}}},"severity":1,"code":"E3","message":"exact version"}}]}}}})
    elif meth == "shutdown":
        send({{"jsonrpc":"2.0","id":rid,"result":None}})
    elif meth == "exit":
        break
"#,
            marker = marker.to_string_lossy()
        ),
    )
    .unwrap();

    let src = ws.join("app.rs");
    std::fs::write(&src, "fn ok() {}\n").unwrap();

    let cfg = LspPoolConfig {
        idle_timeout: Duration::from_secs(60),
        request_timeout: Duration::from_millis(500),
        initialize_timeout: Duration::from_millis(200),
        default_diagnostics_budget_ms: 200,
        overrides: Default::default(),
    }
    .with_override("rust", LspServerSpec::new(py, vec![script.to_string_lossy().into_owned()]));
    let pool = LspPool::new(cfg);

    // 1. P1 #3: First call times out DURING initialize -> cleanly reaps hung server & returns ok=false
    let first = pool
        .post_edit_diagnostics(&ws, &src, "fn ok() {}\n", 150)
        .await
        .unwrap();
    assert!(!first.ok, "hung init must fail within budget");
    assert_eq!(pool.active_server_count().await, 0);

    // 2. P1 #3: Next query auto-recovers cleanly (not permanently poisoned by failed init!)
    let second = pool
        .post_edit_diagnostics(&ws, &src, "fn ok() {}\n", 250)
        .await
        .unwrap();
    assert!(second.ok, "pool must recover cleanly after init timeout: {:?}", second.error);
    assert_eq!(second.diagnostics.as_ref().unwrap().len(), 1);
    assert_eq!(second.diagnostics.as_ref().unwrap()[0].message, "exact version");

    // 3. P1 #4: Unversioned and mismatched-version publications MUST be rejected!
    let unv = pool
        .post_edit_diagnostics(&ws, &src, "let UNVERSIONED_ONLY = 1;\n", 100)
        .await
        .unwrap();
    assert!(unv.ok);
    assert!(
        unv.diagnostics.as_ref().unwrap().is_empty(),
        "unversioned publishDiagnostics must be rejected"
    );

    let wrong_v = pool
        .post_edit_diagnostics(&ws, &src, "let WRONG_VERSION = 1;\n", 100)
        .await
        .unwrap();
    assert!(wrong_v.ok);
    assert!(
        wrong_v.diagnostics.as_ref().unwrap().is_empty(),
        "mismatched-version publishDiagnostics must be rejected"
    );

    // 4. P1 #1: Ancestor symlink directory MUST be refused by ConfinedDir openat(O_NOFOLLOW|O_DIRECTORY)
    let outside = test_root("r2_outside_dir");
    std::fs::write(outside.join("victim.rs"), "fn victim() {}\n").unwrap();
    let link_dir = ws.join("sub_link");
    std::os::unix::fs::symlink(&outside, &link_dir).unwrap();
    let sym_edit = AstEditSpec {
        uri: path_to_file_uri(&link_dir.join("victim.rs")).unwrap(),
        op: "replace".into(),
        range: LspRange {
            start: LspPosition { line: 0, character: 0 },
            end: LspPosition { line: 0, character: 2 },
        },
        new_text: Some("pub fn".into()),
        new_name: None,
        node_kind: None,
        expected_text: None,
    };
    assert!(
        apply_ast_edit(&ws, &sym_edit).is_err(),
        "ancestor symlink directory must be rejected fail-closed"
    );
    assert_eq!(
        std::fs::read_to_string(outside.join("victim.rs")).unwrap(),
        "fn victim() {}\n"
    );

    pool.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&outside);
    let _ = std::fs::remove_dir_all(&ws);
}


#[cfg(unix)]
#[tokio::test]
async fn p3_r3_stalled_init_and_contention_respects_absolute_300ms_deadline() {
    let ws = test_root("r3_abs_deadline");
    let py = std::fs::canonicalize("/usr/bin/python3").unwrap();
    let marker = ws.join("stalled_once");
    let script = ws.join("stalled_init_lsp.py");
    std::fs::write(
        &script,
        format!(
            r#"import json, os, signal, sys, time
# Ignore SIGTERM on first hung start to prove caller returns strictly within <=300ms without blocking on 2s reap!
MARKER = {marker:?}
def send(o):
    b = json.dumps(o).encode()
    sys.stdout.buffer.write(f"Content-Length: {{len(b)}}\r\n\r\n".encode() + b)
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
    meth, rid, p = m.get("method"), m.get("id"), m.get("params") or {{}}
    if meth == "initialize":
        if not os.path.exists(MARKER):
            open(MARKER, "w").write("1")
            signal.signal(signal.SIGTERM, signal.SIG_IGN)
            time.sleep(3.0)
        send({{"jsonrpc":"2.0","id":rid,"result":{{"capabilities":{{}}}}}})
    elif meth in ("textDocument/didOpen", "textDocument/didChange"):
        td = p.get("textDocument") or {{}}
        send({{"jsonrpc":"2.0","method":"textDocument/publishDiagnostics","params":{{"uri":td.get("uri",""),"version":td.get("version"),"diagnostics":[]}}}})
    elif meth == "shutdown":
        send({{"jsonrpc":"2.0","id":rid,"result":None}})
    elif meth == "exit":
        break
"#,
            marker = marker.to_string_lossy()
        ),
    )
    .unwrap();

    let src_a = ws.join("a.rs");
    let src_b = ws.join("b.rs");
    std::fs::write(&src_a, "fn a() {}\n").unwrap();
    std::fs::write(&src_b, "fn b() {}\n").unwrap();

    let cfg = LspPoolConfig {
        idle_timeout: Duration::from_secs(60),
        request_timeout: Duration::from_millis(500),
        initialize_timeout: Duration::from_secs(3),
        default_diagnostics_budget_ms: 200,
        overrides: Default::default(),
    }
    .with_override("rust", LspServerSpec::new(py, vec![script.to_string_lossy().into_owned()]));
    let pool = std::sync::Arc::new(LspPool::new(cfg));

    // Fire TWO concurrent post_edit_diagnostics calls sharing one 200ms absolute deadline under stalled SIGTERM-ignoring init!
    let t0 = Instant::now();
    let deadline = t0 + Duration::from_millis(200);
    let p1 = std::sync::Arc::clone(&pool);
    let p2 = std::sync::Arc::clone(&pool);
    let (ws1, ws2) = (ws.clone(), ws.clone());
    let (r1, r2) = tokio::join!(
        p1.post_edit_diagnostics_until(&ws1, &src_a, "fn a() {}\n", 200, deadline),
        p2.post_edit_diagnostics_until(&ws2, &src_b, "fn b() {}\n", 200, deadline),
    );
    let wall_ms = t0.elapsed().as_secs_f64() * 1000.0;
    println!("P3 R3 STALLED-INIT+CONTENTION WALL={wall_ms:.2}ms (budget=200ms, ceiling=300ms)");
    assert!(!r1.unwrap().ok, "stalled init call 1 must fail cleanly within deadline");
    assert!(!r2.unwrap().ok, "contended call 2 must fail cleanly within deadline");
    assert!(
        wall_ms < 300.0,
        "stalled init + contention must return strictly under 300ms (got {wall_ms:.2}ms)"
    );

    // Wait briefly for detached background SIGKILL reap to finish, then confirm clean recovery!
    tokio::time::sleep(Duration::from_millis(600)).await;
    let recovered = pool
        .post_edit_diagnostics(&ws, &src_a, "fn a() {}\n", 300)
        .await
        .unwrap();
    assert!(
        recovered.ok,
        "pool must recover cleanly once background reap finishes: {:?}",
        recovered.error
    );

    pool.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&ws);
}
