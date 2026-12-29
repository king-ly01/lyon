use lyon_contracts::{validate_envelope, ContractEnvelope};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};

macro_rules! typed {
    ($dom:ident :: $t:ident, $payload:expr) => {
        serde_json::from_value::<lyon_contracts::generated::$dom::$t>($payload.clone()).map(|_| ())
    };
}

fn decode_typed(contract: &str, ty: &str, payload: &Value) -> Result<(), serde_json::Error> {
    match (contract, ty) {
        ("steering", "SteeringItem") => typed!(steering::SteeringItem, payload),
        ("steering", "SteeredEvent") => typed!(steering::SteeredEvent, payload),
        ("steering", "SkippedToolResult") => typed!(steering::SkippedToolResult, payload),
        ("steering", "SteeringUserMessage") => typed!(steering::SteeringUserMessage, payload),
        ("steering", "SteerHttpRequest") => typed!(steering::SteerHttpRequest, payload),
        ("steering", "SteerHttpResponse") => typed!(steering::SteerHttpResponse, payload),
        ("acp_jsonrpc", "Request") => typed!(acp_jsonrpc::Request, payload),
        ("acp_jsonrpc", "Response") => typed!(acp_jsonrpc::Response, payload),
        ("acp_jsonrpc", "Notification") => typed!(acp_jsonrpc::Notification, payload),
        ("acp_jsonrpc", "Error") => typed!(acp_jsonrpc::Error, payload),
        ("acp_jsonrpc", "StreamEvent") => typed!(acp_jsonrpc::StreamEvent, payload),
        ("acp_jsonrpc", "SubmitCommand") => typed!(acp_jsonrpc::SubmitCommand, payload),
        ("acp_jsonrpc", "SteerCommand") => typed!(acp_jsonrpc::SteerCommand, payload),
        ("acp_jsonrpc", "FollowUpCommand") => typed!(acp_jsonrpc::FollowUpCommand, payload),
        ("acp_jsonrpc", "ApproveCommand") => typed!(acp_jsonrpc::ApproveCommand, payload),
        ("acp_jsonrpc", "AnswerCommand") => typed!(acp_jsonrpc::AnswerCommand, payload),
        ("acp_jsonrpc", "CancelCommand") => typed!(acp_jsonrpc::CancelCommand, payload),
        ("acp_jsonrpc", "RewindCommand") => typed!(acp_jsonrpc::RewindCommand, payload),
        ("tool_router", "ToolDescriptor") => typed!(tool_router::ToolDescriptor, payload),
        ("tool_router", "ToolRouteRequest") => typed!(tool_router::ToolRouteRequest, payload),
        ("tool_router", "ToolRouteResponse") => typed!(tool_router::ToolRouteResponse, payload),
        ("tool_router", "ProfileManifest") => typed!(tool_router::ProfileManifest, payload),
        ("tool_router", "EffectRegistration") => typed!(tool_router::EffectRegistration, payload),
        ("tool_router", "EventSourcingEnvelope") => typed!(tool_router::EventSourcingEnvelope, payload),
        ("plugins", "PluginManifest") => typed!(plugins::PluginManifest, payload),
        ("plugins", "PluginCapability") => typed!(plugins::PluginCapability, payload),
        ("plugins", "PluginLockEntry") => typed!(plugins::PluginLockEntry, payload),
        ("plugins", "PluginLockfile") => typed!(plugins::PluginLockfile, payload),
        ("plugins", "PluginRpcHandshake") => typed!(plugins::PluginRpcHandshake, payload),
        ("plugins", "PluginToolInvoke") => typed!(plugins::PluginToolInvoke, payload),
        ("desktop", "Rect") => typed!(desktop::Rect, payload),
        ("desktop", "Point") => typed!(desktop::Point, payload),
        ("desktop", "SurfaceInfo") => typed!(desktop::SurfaceInfo, payload),
        ("desktop", "UiNode") => typed!(desktop::UiNode, payload),
        ("desktop", "UiSnapshot") => typed!(desktop::UiSnapshot, payload),
        ("desktop", "DeltaFrame") => typed!(desktop::DeltaFrame, payload),
        ("desktop", "AxDiffEntry") => typed!(desktop::AxDiffEntry, payload),
        ("desktop", "ActionSpec") => typed!(desktop::ActionSpec, payload),
        ("desktop", "WatchAndActSpec") => typed!(desktop::WatchAndActSpec, payload),
        ("desktop", "MacroSpec") => typed!(desktop::MacroSpec, payload),
        ("desktop", "VerifyRule") => typed!(desktop::VerifyRule, payload),
        ("desktop", "ActionReceipt") => typed!(desktop::ActionReceipt, payload),
        ("desktop", "PromptInjectionGuard") => typed!(desktop::PromptInjectionGuard, payload),
        ("desktop", "OverlayConfig") => typed!(desktop::OverlayConfig, payload),
        ("desktop", "UiaAccessStatus") => typed!(desktop::UiaAccessStatus, payload),
        ("desktop", "RelayFrame") => typed!(desktop::RelayFrame, payload),
        ("desktop", "DuplexFrame") => typed!(desktop::DuplexFrame, payload),
        ("codeintel", "LspPosition") => typed!(codeintel::LspPosition, payload),
        ("codeintel", "LspRange") => typed!(codeintel::LspRange, payload),
        ("codeintel", "LspLocation") => typed!(codeintel::LspLocation, payload),
        ("codeintel", "LspDiagnostic") => typed!(codeintel::LspDiagnostic, payload),
        ("codeintel", "SymbolInfo") => typed!(codeintel::SymbolInfo, payload),
        ("codeintel", "CodeIntelRequest") => typed!(codeintel::CodeIntelRequest, payload),
        ("codeintel", "CodeIntelResponse") => typed!(codeintel::CodeIntelResponse, payload),
        ("codeintel", "RepoMapRequest") => typed!(codeintel::RepoMapRequest, payload),
        ("codeintel", "RepoMapResponse") => typed!(codeintel::RepoMapResponse, payload),
        ("codeintel", "AstEditSpec") => typed!(codeintel::AstEditSpec, payload),
        ("memory_dag", "DagNode") => typed!(memory_dag::DagNode, payload),
        ("memory_dag", "BranchSpec") => typed!(memory_dag::BranchSpec, payload),
        ("memory_dag", "MergeBranchRequest") => typed!(memory_dag::MergeBranchRequest, payload),
        ("memory_dag", "CasSnapshot") => typed!(memory_dag::CasSnapshot, payload),
        ("memory_dag", "CasFile") => typed!(memory_dag::CasFile, payload),
        ("memory_dag", "RewindRequest") => typed!(memory_dag::RewindRequest, payload),
        ("memory_dag", "RewindReceipt") => typed!(memory_dag::RewindReceipt, payload),
        ("memory_dag", "MemoryEntry") => typed!(memory_dag::MemoryEntry, payload),
        ("msghub_reme", "RemeRecord") => typed!(msghub_reme::RemeRecord, payload),
        ("msghub_reme", "CompiledSkill") => typed!(msghub_reme::CompiledSkill, payload),
        ("msghub_reme", "SkillStep") => typed!(msghub_reme::SkillStep, payload),
        ("msghub_reme", "MicroVerify") => typed!(msghub_reme::MicroVerify, payload),
        ("msghub_reme", "ActorIdentity") => typed!(msghub_reme::ActorIdentity, payload),
        ("msghub_reme", "MsgHubEnvelope") => typed!(msghub_reme::MsgHubEnvelope, payload),
        ("msghub_reme", "InterruptRequest") => typed!(msghub_reme::InterruptRequest, payload),
        ("msghub_reme", "InterruptResume") => typed!(msghub_reme::InterruptResume, payload),
        ("live_session", "LiveDescriptor") => typed!(live_session::LiveDescriptor, payload),
        ("live_session", "BridgeHandshakeResponse") => typed!(live_session::BridgeHandshakeResponse, payload),
        ("live_session", "SessionContextResponse") => typed!(live_session::SessionContextResponse, payload),
        ("live_session", "LiveRecordRequest") => typed!(live_session::LiveRecordRequest, payload),
        ("live_session", "LiveApprovalRequest") => typed!(live_session::LiveApprovalRequest, payload),
        ("live_session", "LiveEventEnvelope") => typed!(live_session::LiveEventEnvelope, payload),
        ("live_session", "WindowRestoreRequest") => typed!(live_session::WindowRestoreRequest, payload),
        ("live_session", "DesktopLeaseClaim") => typed!(live_session::DesktopLeaseClaim, payload),
        _ => Err(serde::de::Error::custom(format!("unknown type {contract}::{ty}"))),
    }
}

fn fixtures(kind: &str) -> Vec<PathBuf> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../golden").join(kind);
    let mut files: Vec<PathBuf> = fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("read_dir {}: {e}", dir.display()))
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("json"))
        .collect();
    files.sort();
    files
}

fn load(path: &Path) -> (Value, ContractEnvelope) {
    let raw = fs::read_to_string(path).unwrap();
    let value: Value = serde_json::from_str(&raw).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let env: ContractEnvelope =
        serde_json::from_value(value.clone()).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    (value, env)
}

fn assert_domain_coverage(seen: &std::collections::BTreeSet<String>, kind: &str) {
    const EXPECTED: [&str; 9] = [
        "acp_jsonrpc",
        "codeintel",
        "desktop",
        "live_session",
        "memory_dag",
        "msghub_reme",
        "plugins",
        "steering",
        "tool_router",
    ];
    let expected: std::collections::BTreeSet<String> =
        EXPECTED.iter().map(|s| (*s).to_string()).collect();
    assert_eq!(seen.len(), EXPECTED.len(), "{kind} fixtures must cover {EXPECTED:?}, got {seen:?}");
    assert_eq!(seen, &expected, "{kind} fixtures must cover exactly {EXPECTED:?}, got {seen:?}");
}

#[test]
fn golden_valid_fixtures_deserialize_and_validate() {
    let files = fixtures("valid");
    assert!(files.len() >= 130, "expected >= 130 valid fixtures, got {}", files.len());
    let mut seen_domains = std::collections::BTreeSet::new();
    for path in &files {
        let (_, env) = load(path);
        seen_domains.insert(env.contract.clone());
        decode_typed(&env.contract, &env.type_name, &env.payload)
            .unwrap_or_else(|e| panic!("{}: typed decode failed: {e}", path.display()));
        validate_envelope(&env).unwrap_or_else(|e| panic!("{}: validate failed: {e}", path.display()));
    }
    assert_domain_coverage(&seen_domains, "valid");
}

#[test]
fn golden_invalid_fixtures_reject_with_expected_code() {
    let files = fixtures("invalid");
    assert!(files.len() >= 120, "expected >= 120 invalid fixtures, got {}", files.len());
    let mut seen_domains = std::collections::BTreeSet::new();
    let mut failures: Vec<String> = Vec::new();
    for path in &files {
        let (value, env) = load(path);
        let expected = value
            .get("expected_error")
            .and_then(|v| v.as_str())
            .unwrap_or_else(|| panic!("{}: missing expected_error", path.display()));
        seen_domains.insert(env.contract.clone());
        let typed = decode_typed(&env.contract, &env.type_name, &env.payload);
        let checked = validate_envelope(&env);
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        if typed.is_ok() {
            match checked {
                Err(v) if v.code == expected => {}
                Err(v) => failures.push(format!("{name}: expected `{expected}`, got `{}` ({})", v.code, v.detail)),
                Ok(()) => failures.push(format!("{name}: expected `{expected}`, but payload validated Ok")),
            }
        } else {
            // Typed decode failed: validate_envelope must reject too, with the fixture's code.
            match checked {
                Err(v) if v.code == expected => {}
                Err(v) => failures.push(format!("{name}: expected `{expected}`, got `{}`", v.code)),
                Ok(()) => failures.push(format!(
                    "{name}: typed decode failed but validate_envelope accepted the payload"
                )),
            }
        }
    }
    assert_domain_coverage(&seen_domains, "invalid");
    assert!(failures.is_empty(), "{} invalid fixture mismatches:\n{}", failures.len(), failures.join("\n"));
}
