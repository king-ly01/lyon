use lyon_contracts::{validate, validate_envelope, ContractEnvelope};
use lyon_core::plugin_runtime::{pin_entry, verify_lockfile, verify_plugin_lock, OutOfProcPluginHost};
use lyon_core::tool_router::EffectTracker;
use lyon_core::tool_router::ToolRouter;
use lyon_protocol::acp_jsonrpc::{
    AnswerCommand, ApproveCommand, CancelCommand, FollowUpCommand, RewindCommand, SteerCommand,
    StreamEvent, SubmitCommand,
};
use lyon_protocol::desktop::RiskLevel;
use lyon_protocol::plugins::{PluginLockfile, PluginRuntime};
use lyon_protocol::tool_router::{ToolCluster, ToolDescriptor, ToolRouteRequest, ToolRouteResponse};
use lyon_protocol::{decode_ndjson_line, encode_ndjson_line, make_request, AcpFrame, METHOD_STREAM};
use lyon_server::{
    route_tools, AcpServer, RpcError, SessionHandler, METHOD_ANSWER, METHOD_APPROVE, METHOD_CANCEL,
    METHOD_FOLLOWUP, METHOD_INITIALIZE, METHOD_PLUGINS_LIST, METHOD_PROMPT, METHOD_REWIND,
    METHOD_STEER, METHOD_TOOLS_ROUTE,
};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::Path;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

fn golden_root() -> std::path::PathBuf {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../apex-shared/lyon-contracts/golden");
    assert!(dir.is_dir(), "missing shared golden dir: {}", dir.display());
    dir
}

fn check_domain_manifest(domain_prefix: &str, expected_valid: &[&str], expected_invalid: &[&str]) {
    let root = golden_root();
    let exp_v: BTreeSet<&str> = expected_valid.iter().copied().collect();
    let exp_i: BTreeSet<&str> = expected_invalid.iter().copied().collect();

    let mut act_v = BTreeSet::new();
    for entry in std::fs::read_dir(root.join("valid")).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if !name.starts_with(domain_prefix) || !name.ends_with(".json") {
            continue;
        }
        let raw = std::fs::read_to_string(&path).unwrap();
        let env: ContractEnvelope = serde_json::from_str(&raw)
            .unwrap_or_else(|e| panic!("valid fixture {}: {e}", path.display()));
        validate_envelope(&env)
            .unwrap_or_else(|e| panic!("valid fixture {} failed: {e}", path.display()));
        act_v.insert(name);
    }
    let act_v_refs: BTreeSet<&str> = act_v.iter().map(String::as_str).collect();
    assert_eq!(act_v_refs, exp_v, "valid fixture manifest drift for {domain_prefix}");

    let mut act_i = BTreeSet::new();
    for entry in std::fs::read_dir(root.join("invalid")).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if !name.starts_with(domain_prefix) || !name.ends_with(".json") {
            continue;
        }
        let raw = std::fs::read_to_string(&path).unwrap();
        if let Ok(env) = serde_json::from_str::<ContractEnvelope>(&raw) {
            assert!(
                validate_envelope(&env).is_err(),
                "invalid fixture {} unexpectedly validated",
                path.display()
            );
        }
        act_i.insert(name);
    }
    let act_i_refs: BTreeSet<&str> = act_i.iter().map(String::as_str).collect();
    assert_eq!(act_i_refs, exp_i, "invalid fixture manifest drift for {domain_prefix}");
}

#[test]
fn p1_golden_exact_manifest_acp_jsonrpc_tool_router_plugins() {
    // 1. acp_jsonrpc (13 valid + 7 invalid)
    check_domain_manifest(
        "acp_jsonrpc_",
        &[
            "acp_jsonrpc_AnswerCommand_two.json",
            "acp_jsonrpc_ApproveCommand_always.json",
            "acp_jsonrpc_CancelCommand_turn.json",
            "acp_jsonrpc_Error_invalid_params.json",
            "acp_jsonrpc_FollowUpCommand_next.json",
            "acp_jsonrpc_Notification_stream.json",
            "acp_jsonrpc_Request_submit.json",
            "acp_jsonrpc_Response_error.json",
            "acp_jsonrpc_Response_result.json",
            "acp_jsonrpc_RewindCommand_files.json",
            "acp_jsonrpc_SteerCommand_midturn.json",
            "acp_jsonrpc_StreamEvent_delta.json",
            "acp_jsonrpc_SubmitCommand_cwd.json",
        ],
        &[
            "acp_jsonrpc_AnswerCommand_empty_answers.json",
            "acp_jsonrpc_ApproveCommand_bad_decision.json",
            "acp_jsonrpc_Notification_carries_id.json",
            "acp_jsonrpc_Request_bad_version.json",
            "acp_jsonrpc_Response_both_result_error.json",
            "acp_jsonrpc_Response_neither_result_error.json",
            "acp_jsonrpc_StreamEvent_seq_zero.json",
        ],
    );

    // 2. tool_router (7 valid + 7 invalid)
    check_domain_manifest(
        "tool_router_",
        &[
            "tool_router_EffectRegistration_browser_tab.json",
            "tool_router_EventSourcingEnvelope_chained.json",
            "tool_router_ProfileManifest_department.json",
            "tool_router_ToolDescriptor_codeintel.json",
            "tool_router_ToolDescriptor_desktop.json",
            "tool_router_ToolRouteRequest_candidates.json",
            "tool_router_ToolRouteResponse_eight_active.json",
        ],
        &[
            "tool_router_EffectRegistration_released_no_residue_check.json",
            "tool_router_EventSourcingEnvelope_hash_unchained.json",
            "tool_router_ProfileManifest_max_out_of_range.json",
            "tool_router_ToolRouteRequest_cap_out_of_range.json",
            "tool_router_ToolRouteResponse_denied_overlap.json",
            "tool_router_ToolRouteResponse_too_many_active.json",
            "tool_router_ToolRouteResponse_zero_active.json",
        ],
    );

    // 3. plugins (8 valid + 9 invalid)
    check_domain_manifest(
        "plugins_",
        &[
            "plugins_PluginCapability_ui_widget.json",
            "plugins_PluginLockEntry_pinned.json",
            "plugins_PluginLockfile_two_plugins.json",
            "plugins_PluginManifest_hooks.json",
            "plugins_PluginManifest_tool.json",
            "plugins_PluginRpcHandshake_stdio.json",
            "plugins_PluginToolInvoke_err.json",
            "plugins_PluginToolInvoke_ok.json",
        ],
        &[
            "plugins_PluginCapability_hook_priority_too_high.json",
            "plugins_PluginCapability_register_tool_without_name.json",
            "plugins_PluginLockEntry_git_commit_short.json",
            "plugins_PluginLockEntry_missing_sha256.json",
            "plugins_PluginLockEntry_sha_uppercase.json",
            "plugins_PluginLockfile_duplicate_plugin.json",
            "plugins_PluginManifest_bad_semver.json",
            "plugins_PluginManifest_no_capabilities.json",
            "plugins_PluginToolInvoke_ok_without_result.json",
        ],
    );
}

struct LiveHandler {
    router: ToolRouter,
}

impl LiveHandler {
    fn new() -> Self {
        let mk = |name: &str, cluster: ToolCluster| ToolDescriptor {
            name: name.into(),
            cluster,
            description: Some(format!("tool {name}")),
            risk: RiskLevel::SafeRead,
            cost_ms: 5,
            input_schema: None,
            requires_approval: Some(false),
            plugin: None,
        };
        let descriptors = vec![
            mk("read_file", ToolCluster::Codeintel),
            mk("edit_file", ToolCluster::Codeintel),
            mk("write_file", ToolCluster::Codeintel),
            mk("glob", ToolCluster::Codeintel),
            mk("grep", ToolCluster::Codeintel),
            mk("code_definition", ToolCluster::Codeintel),
            mk("code_references", ToolCluster::Codeintel),
            mk("shell", ToolCluster::SystemDocs),
            mk("update_tasks", ToolCluster::SystemDocs),
            mk("desktop_snapshot", ToolCluster::Desktop),
            mk("desktop_act", ToolCluster::Desktop),
            mk("browser_open", ToolCluster::Browser),
            mk("browser_click", ToolCluster::Browser),
            mk("swarm_spawn", ToolCluster::SwarmCompiler),
            mk("memory_search", ToolCluster::MemoryTimetravel),
            mk("meeting_join", ToolCluster::AutomationMeeting),
            mk("mail_search", ToolCluster::Connectors),
        ];
        Self {
            router: ToolRouter::new(descriptors),
        }
    }
}

impl SessionHandler for LiveHandler {
    fn submit(&mut self, cmd: SubmitCommand) -> Result<Value, RpcError> {
        Ok(json!({ "turn_id": "turn_1", "session_id": cmd.session_id }))
    }
    fn steer(&mut self, cmd: SteerCommand) -> Result<Value, RpcError> {
        Ok(json!({ "accepted": true, "turn_id": cmd.turn_id }))
    }
    fn follow_up(&mut self, cmd: FollowUpCommand) -> Result<Value, RpcError> {
        Ok(json!({ "queued": true, "session_id": cmd.session_id }))
    }
    fn approve(&mut self, cmd: ApproveCommand) -> Result<Value, RpcError> {
        Ok(json!({ "resolved": true, "request_id": cmd.request_id, "decision": cmd.decision }))
    }
    fn answer(&mut self, cmd: AnswerCommand) -> Result<Value, RpcError> {
        Ok(json!({ "answered": cmd.answers.len(), "request_id": cmd.request_id }))
    }
    fn cancel(&mut self, cmd: CancelCommand) -> Result<Value, RpcError> {
        Ok(json!({ "cancelled": true, "session_id": cmd.session_id }))
    }
    fn rewind(&mut self, cmd: RewindCommand) -> Result<Value, RpcError> {
        Ok(json!({ "rewound": true, "node_id": cmd.node_id }))
    }
    fn tools_route(&mut self, req: ToolRouteRequest) -> Result<ToolRouteResponse, RpcError> {
        route_tools(&self.router, &req, &["desktop_act".to_owned()])
    }
    fn plugins_list(&mut self) -> Result<Value, RpcError> {
        Ok(json!({ "plugins": [] }))
    }
}

#[test]
fn p1_live_acp_server_tool_router_and_plugin_runtime_conform() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let (mut client_w, server_r) = tokio::io::duplex(64 * 1024);
        let (server_w, client_r) = tokio::io::duplex(64 * 1024);
        let mut srv = AcpServer::new(LiveHandler::new());
        let task = tokio::spawn(async move {
            srv.run_stdio_loop(tokio::io::BufReader::new(server_r), server_w).await
        });

        let candidates = vec![
            "read_file", "edit_file", "write_file", "glob", "grep",
            "code_definition", "code_references", "shell", "update_tasks",
            "desktop_snapshot", "desktop_act", "browser_open", "browser_click",
            "swarm_spawn", "memory_search", "meeting_join", "mail_search",
        ];
        let reqs = vec![
            make_request("r1", METHOD_INITIALIZE, None).unwrap(),
            make_request("r2", METHOD_PROMPT, Some(json!({"session_id": "s1", "prompt": "fix rust tests"}))).unwrap(),
            make_request("r3", METHOD_STEER, Some(json!({"session_id": "s1", "turn_id": "turn_1", "text": "use unit tests"}))).unwrap(),
            make_request("r4", METHOD_FOLLOWUP, Some(json!({"session_id": "s1", "text": "summarize"}))).unwrap(),
            make_request("r5", METHOD_APPROVE, Some(json!({"session_id": "s1", "request_id": "a1", "decision": "allow"}))).unwrap(),
            make_request("r6", METHOD_ANSWER, Some(json!({"session_id": "s1", "request_id": "q1", "answers": ["yes"]}))).unwrap(),
            make_request("r7", METHOD_CANCEL, Some(json!({"session_id": "s1", "turn_id": "turn_1"}))).unwrap(),
            make_request("r8", METHOD_REWIND, Some(json!({"session_id": "s1", "node_id": "node_1", "restore_files": true}))).unwrap(),
            make_request("r9", METHOD_TOOLS_ROUTE, Some(json!({"turn_id": "turn_1", "intent": "debug rust code definition and grep", "candidate_tools": candidates, "active_tools_cap": 10}))).unwrap(),
            make_request("r10", METHOD_PLUGINS_LIST, None).unwrap(),
        ];

        for req in &reqs {
            validate("acp_jsonrpc", "Request", &serde_json::to_value(req).unwrap()).unwrap();
            client_w.write_all(&encode_ndjson_line(req).unwrap()).await.unwrap();
        }
        client_w.flush().await.unwrap();
        drop(client_w);

        let mut reader = tokio::io::BufReader::new(client_r);
        let mut buf = Vec::new();
        let mut resp_count = 0usize;
        let mut last_seq = 0u64;
        loop {
            buf.clear();
            let n = reader.read_until(b'\n', &mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            let raw: Value = serde_json::from_slice(&buf).unwrap();
            match decode_ndjson_line(&buf).unwrap() {
                AcpFrame::Response(resp) => {
                    validate("acp_jsonrpc", "Response", &raw).unwrap();
                    assert!(resp.error.is_none(), "unexpected rpc error on {}: {:?}", resp.id, resp.error);
                    if resp.id == "r9" {
                        let routed = resp.result.as_ref().unwrap();
                        validate("tool_router", "ToolRouteResponse", routed).unwrap();
                        let active = routed["active_tools"].as_array().unwrap();
                        assert!((8..=10).contains(&active.len()), "expected 8..=10 active tools, got {}", active.len());
                        assert!(!active.iter().any(|v| v == "desktop_act"), "denied tool leaked");
                    }
                    resp_count += 1;
                }
                AcpFrame::Notification(notif) => {
                    validate("acp_jsonrpc", "Notification", &raw).unwrap();
                    assert_eq!(notif.method, METHOD_STREAM);
                    let ev_val = notif.params.unwrap();
                    validate("acp_jsonrpc", "StreamEvent", &ev_val).unwrap();
                    let ev: StreamEvent = serde_json::from_value(ev_val).unwrap();
                    assert!(ev.seq > last_seq, "StreamEvent seq must strictly increase");
                    last_seq = ev.seq;
                }
                AcpFrame::Request(_) => panic!("server must not emit Request frames"),
            }
        }
        assert_eq!(resp_count, reqs.len());
        assert!(last_seq >= 7, "expected stream notifications for session commands");
        task.await.unwrap().unwrap();

        // Live out-of-proc Python JSON-RPC plugin handshake + tool invoke + lockfile validation.
        let dir = std::env::temp_dir().join(format!("lyon-p1-live-plugin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("p1_plugin.py");
        std::fs::write(&script, r#"
import json, os, sys
for line in sys.stdin:
    line = line.strip()
    if not line: continue
    req = json.loads(line)
    m = req.get("method")
    rid = req.get("id")
    if m == "initialize":
        resp = {"jsonrpc": "2.0", "id": rid, "result": {
            "protocol_version": 1,
            "plugin_pid": os.getpid(),
            "host_pid": req.get("params", {}).get("host_pid", 1),
            "manifest": {
                "name": "p1-echo",
                "version": "1.0.0",
                "runtime": "jsonrpc_stdio",
                "capabilities": [{"kind": "register_tool", "tool_name": "p1_echo", "tool_description": "echo"}]
            }
        }}
        print(json.dumps(resp), flush=True)
    elif m == "tools/call":
        p = req["params"]
        resp = {"jsonrpc": "2.0", "id": rid, "result": {
            "request_id": p["request_id"],
            "tool_name": p["tool_name"],
            "arguments": p["arguments"],
            "ok": True,
            "result": {"echo": p["arguments"]}
        }}
        print(json.dumps(resp), flush=True)
    elif m == "shutdown":
        break
"#).unwrap();
        let entry = pin_entry("p1-echo", "1.0.0", &"b".repeat(40), PluginRuntime::JsonrpcStdio, &[], &script).unwrap();
        let lock = PluginLockfile { lockfile_version: 1, plugins: vec![entry.clone()] };
        verify_lockfile(&lock).unwrap();
        validate("plugins", "PluginLockfile", &serde_json::to_value(&lock).unwrap()).unwrap();
        let cmd = vec!["python3".to_owned(), script.to_string_lossy().into_owned()];
        let host = OutOfProcPluginHost::spawn_verified(&entry, &script, &cmd, 5_000).await.unwrap();
        let inv = host.invoke_tool("inv-1", "p1_echo", json!({"x": 42}), Some("turn_1"), 5_000).await.unwrap();
        validate("plugins", "PluginToolInvoke", &serde_json::to_value(&inv).unwrap()).unwrap();
        assert_eq!(inv.ok, Some(true));
        host.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    });
}

#[test]
fn p1_r2_replay_golden_fixtures_through_production_components() {
    let root = golden_root();
    let mut server = AcpServer::new(LiveHandler::new());

    let cmd_method = |ty: &str| -> Option<&'static str> {
        match ty {
            "SubmitCommand" => Some(METHOD_PROMPT),
            "SteerCommand" => Some(METHOD_STEER),
            "FollowUpCommand" => Some(METHOD_FOLLOWUP),
            "ApproveCommand" => Some(METHOD_APPROVE),
            "AnswerCommand" => Some(METHOD_ANSWER),
            "CancelCommand" => Some(METHOD_CANCEL),
            "RewindCommand" => Some(METHOD_REWIND),
            _ => None,
        }
    };

    let mut replayed_valid = 0usize;
    for entry in std::fs::read_dir(root.join("valid")).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if !name.ends_with(".json") {
            continue;
        }
        let raw = std::fs::read_to_string(&path).unwrap();
        let env: ContractEnvelope = serde_json::from_str(&raw).unwrap();
        match (env.contract.as_str(), env.type_name.as_str()) {
            ("acp_jsonrpc", "Request") => {
                let out = server.handle_value(env.payload.clone());
                let resp = out.response.expect("valid Request must produce Response");
                assert!(resp.error.is_none(), "valid Request fixture {name} errored: {resp:?}");
                validate("acp_jsonrpc", "Response", &serde_json::to_value(&resp).unwrap()).unwrap();
                replayed_valid += 1;
            }
            ("acp_jsonrpc", ty) if cmd_method(ty).is_some() => {
                let method = cmd_method(ty).unwrap();
                let req = json!({
                    "jsonrpc": "2.0",
                    "id": format!("gv_{replayed_valid}"),
                    "method": method,
                    "params": env.payload,
                });
                let out = server.handle_value(req);
                let resp = out.response.expect("valid command must produce Response");
                assert!(resp.error.is_none(), "valid command fixture {name} errored: {resp:?}");
                validate("acp_jsonrpc", "Response", &serde_json::to_value(&resp).unwrap()).unwrap();
                replayed_valid += 1;
            }
            ("tool_router", "ToolRouteRequest") => {
                let req: ToolRouteRequest = serde_json::from_value(env.payload.clone()).unwrap();
                // Build router covering all candidate tools in the fixture so production routing runs end-to-end.
                let descriptors: Vec<ToolDescriptor> = req
                    .candidate_tools
                    .iter()
                    .map(|n| ToolDescriptor {
                        name: n.clone(),
                        cluster: ToolCluster::Codeintel,
                        description: Some(format!("fixture tool {n}")),
                        risk: RiskLevel::SafeRead,
                        cost_ms: 5,
                        input_schema: None,
                        requires_approval: Some(false),
                        plugin: None,
                    })
                    .collect();
                let router = ToolRouter::new(descriptors);
                let res = router.route(&req, &[]);
                // Enterprise profile layers fail closed in Personal edition; personal requests must succeed.
                let has_enterprise_layer = req
                    .profile_layers
                    .as_ref()
                    .is_some_and(|l| l.iter().any(|p| *p != lyon_contracts::tool_router::ProfileLayer::Personal));
                if has_enterprise_layer {
                    assert!(res.is_err(), "Personal ToolRouter must reject enterprise profile_layers in {name}");
                } else {
                    let resp = res.unwrap_or_else(|e| panic!("valid ToolRouteRequest {name} failed: {e}"));
                    validate("tool_router", "ToolRouteResponse", &serde_json::to_value(&resp).unwrap()).unwrap();
                }
                replayed_valid += 1;
            }
            ("plugins", "PluginLockfile") => {
                let lf: PluginLockfile = serde_json::from_value(env.payload.clone()).unwrap();
                verify_lockfile(&lf)
                    .unwrap_or_else(|e| panic!("valid PluginLockfile fixture {name} rejected: {e}"));
                replayed_valid += 1;
            }
            _ => {}
        }
    }
    assert!(replayed_valid >= 10, "expected >=10 valid golden fixtures replayed through production, got {replayed_valid}");

    let mut replayed_invalid = 0usize;
    for entry in std::fs::read_dir(root.join("invalid")).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if !name.ends_with(".json") {
            continue;
        }
        let raw = std::fs::read_to_string(&path).unwrap();
        let Ok(env) = serde_json::from_str::<ContractEnvelope>(&raw) else {
            continue;
        };
        match (env.contract.as_str(), env.type_name.as_str()) {
            ("acp_jsonrpc", "Request") => {
                let out = server.handle_value(env.payload.clone());
                let resp = out.response.expect("invalid Request must return JSON-RPC error response");
                assert!(resp.error.is_some(), "invalid Request fixture {name} unexpectedly succeeded");
                replayed_invalid += 1;
            }
            ("acp_jsonrpc", ty) if cmd_method(ty).is_some() => {
                let method = cmd_method(ty).unwrap();
                let req = json!({
                    "jsonrpc": "2.0",
                    "id": format!("gi_{replayed_invalid}"),
                    "method": method,
                    "params": env.payload,
                });
                let out = server.handle_value(req);
                let resp = out.response.expect("invalid command must return JSON-RPC error response");
                assert!(resp.error.is_some(), "invalid command fixture {name} unexpectedly succeeded");
                replayed_invalid += 1;
            }
            ("tool_router", "ToolRouteRequest") => {
                if let Ok(req) = serde_json::from_value::<ToolRouteRequest>(env.payload.clone()) {
                    let router = ToolRouter::new(Vec::new());
                    assert!(
                        router.route(&req, &[]).is_err(),
                        "invalid ToolRouteRequest fixture {name} unexpectedly succeeded"
                    );
                }
                replayed_invalid += 1;
            }
            ("plugins", "PluginLockfile") => {
                if let Ok(lf) = serde_json::from_value::<PluginLockfile>(env.payload.clone()) {
                    assert!(
                        verify_lockfile(&lf).is_err(),
                        "invalid PluginLockfile fixture {name} unexpectedly succeeded"
                    );
                }
                replayed_invalid += 1;
            }
            ("plugins", "PluginLockEntry") => {
                if let Ok(entry) = serde_json::from_value::<lyon_protocol::plugins::PluginLockEntry>(env.payload.clone()) {
                    assert!(
                        verify_plugin_lock(&entry, Path::new("/nonexistent")).is_err(),
                        "invalid PluginLockEntry fixture {name} unexpectedly succeeded"
                    );
                }
                replayed_invalid += 1;
            }
            ("tool_router", "EffectRegistration") => {
                if let Ok(eff) = serde_json::from_value::<lyon_protocol::tool_router::EffectRegistration>(env.payload.clone()) {
                    let mut tracker = EffectTracker::new();
                    assert!(
                        tracker.register(eff).is_err(),
                        "invalid EffectRegistration fixture {name} unexpectedly succeeded"
                    );
                }
                replayed_invalid += 1;
            }
            ("acp_jsonrpc", "Response") => {
                assert!(
                    !matches!(lyon_protocol::validate_acp_frame(&env.payload), Ok(AcpFrame::Response(_))),
                    "invalid ACP Response fixture {name} unexpectedly validated as Response"
                );
                replayed_invalid += 1;
            }
            ("acp_jsonrpc", "Notification") => {
                assert!(
                    !matches!(lyon_protocol::validate_acp_frame(&env.payload), Ok(AcpFrame::Notification(_))),
                    "invalid ACP Notification fixture {name} unexpectedly validated as Notification"
                );
                replayed_invalid += 1;
            }
            _ => {}
        }
    }
    assert!(replayed_invalid >= 6, "expected >=6 invalid golden fixtures rejected by production, got {replayed_invalid}");
}
