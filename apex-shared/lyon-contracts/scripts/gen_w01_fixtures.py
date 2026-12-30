#!/usr/bin/env python3
"""W0-1 fixture generator: WatchAndActSpec, signed coords, execution_mode, 14 DesktopErrorCode, live_session."""
import json
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
VALID = ROOT / "golden" / "valid"
INVALID = ROOT / "golden" / "invalid"

CODES = [
    "STALE_REF", "STALE_FRAME", "SAFETY_BLOCKED", "APPROVAL_REQUIRED", "HUMAN_TAKEOVER",
    "VERIFY_MISMATCH", "S2_UNAVAILABLE", "UIPI_BLOCKED", "OVERLAY_UNSAFE", "LEASE_EXPIRED",
    "MODIFIER_CONFLICT", "COPILOT_MODE_READONLY", "TARGET_OCCLUDED", "DESKTOP_LOCKED_OR_UAC",
]
HASH64 = "a" * 64


def write(kind_dir: Path, name: str, contract: str, typ: str, payload: dict, err: str | None = None) -> None:
    doc = {"contract": contract, "type": typ, "payload": payload}
    if err is not None:
        doc["expected_error"] = err
    (kind_dir / f"{name}.json").write_text(json.dumps(doc, indent=2, sort_keys=True) + "\n", encoding="utf-8")


def receipt(code: str | None, ok: bool) -> dict:
    p = {
        "action_id": "act_1", "primitive": "click", "stealth_tier": "S1_semantic",
        "latency_ms": 12.5, "verified": False, "micro_verify_ms": 3.0,
        "stale_ref": False, "ok": ok,
    }
    if not ok:
        p["error"] = "click failed"
    if code is not None:
        p["error_code"] = code
    return p


def valid() -> list[tuple[str, str, str, dict]]:
    out: list[tuple[str, str, str, dict]] = []
    d = lambda n, t, p: out.append((n, "desktop", t, p))
    d("desktop_WatchAndActSpec_min", "WatchAndActSpec", {"id": "w1", "timeout_ms": 50})
    d("desktop_WatchAndActSpec_max", "WatchAndActSpec", {
        "id": "w2", "timeout_ms": 15000, "surface": "@s1", "expect_text": "Saved",
        "expect_role": "button", "provenance": "user_voice"})
    d("desktop_WatchAndActSpec_then_action", "WatchAndActSpec", {
        "id": "w3", "timeout_ms": 1000, "provenance": "user_text",
        "then_action": {"primitive": "click", "ref_id": "@s1:e10"}})
    d("desktop_WatchAndActSpec_model_proposed", "WatchAndActSpec", {
        "id": "w4", "timeout_ms": 500, "provenance": "model_proposed"})
    d("desktop_WatchAndActSpec_screen_untrusted", "WatchAndActSpec", {
        "id": "w5", "timeout_ms": 500, "provenance": "screen_untrusted"})
    d("desktop_ActionSpec_negative_coords", "ActionSpec", {"primitive": "move", "x": -1920, "y": -400})
    d("desktop_ActionSpec_scroll_negative", "ActionSpec", {
        "primitive": "scroll", "ref_id": "@s1:e10", "dx": -120, "dy": -400})
    d("desktop_ActionSpec_monitor_boundary_1", "ActionSpec", {"primitive": "move", "x": 0, "y": 0, "monitor_id": 1})
    d("desktop_ActionSpec_monitor_boundary_64", "ActionSpec", {
        "primitive": "click", "ref_id": "@s1:e10", "monitor_id": 64})
    d("desktop_ActionSpec_copilot_guide", "ActionSpec", {
        "primitive": "click", "ref_id": "@s1:e10", "execution_mode": "copilot_guide"})
    d("desktop_ActionSpec_auto_act", "ActionSpec", {
        "primitive": "click", "ref_id": "@s1:e10", "execution_mode": "auto_act"})
    d("desktop_ActionSpec_approval_nonce_min", "ActionSpec", {
        "primitive": "click", "ref_id": "@s1:e10", "approval_nonce": "0123456789abcdef"})
    d("desktop_ActionSpec_approval_nonce_max", "ActionSpec", {
        "primitive": "click", "ref_id": "@s1:e10", "approval_nonce": "n" * 128,
        "provenance": "user_voice", "expected_target_hash": HASH64, "execution_mode": "auto_act"})
    d("desktop_ActionSpec_drag_path_negative", "ActionSpec", {
        "primitive": "drag_path", "ref_id": "@s1:e10",
        "path": [{"x": -32768, "y": -400}, {"x": 32768, "y": 400}]})
    d("desktop_ActionSpec_wait", "ActionSpec", {"primitive": "wait", "timeout_ms": 250})
    d("desktop_ActionSpec_observe", "ActionSpec", {"primitive": "observe", "surface": "@s0"})
    d("desktop_ActionSpec_text_input", "ActionSpec", {"primitive": "text", "text": "hello"})
    d("desktop_ActionSpec_move_point", "ActionSpec", {"primitive": "move", "point": {"x": -1920, "y": 1080}})
    d("desktop_Point_negative_min", "Point", {"x": -32768, "y": -400, "button": "left"})
    d("desktop_Point_positive_max", "Point", {"x": 32768, "y": 32768, "button": "middle"})
    for code in CODES:
        d(f"desktop_ActionReceipt_code_{code.lower()}", "ActionReceipt", receipt(code, False))
    d("desktop_ActionReceipt_ok", "ActionReceipt", receipt(None, True))
    # W0-1b: remaining 22-op primitives, negative multi-monitor coordinates.
    d("desktop_ActionSpec_down", "ActionSpec", {"primitive": "down", "x": -1920, "y": -400, "button": "left"})
    d("desktop_ActionSpec_up", "ActionSpec", {"primitive": "up", "point": {"x": -100, "y": 200}, "button": "right"})
    d("desktop_ActionSpec_keyDown", "ActionSpec", {"primitive": "keyDown", "text": "a", "monitor_id": 2})
    d("desktop_ActionSpec_keyUp", "ActionSpec", {"primitive": "keyUp", "text": "a"})
    d("desktop_ActionSpec_release", "ActionSpec", {"primitive": "release", "ref_id": "@s1:e10"})
    d("desktop_ActionSpec_hotkey", "ActionSpec", {"primitive": "hotkey", "hotkey": "CTRL+SHIFT+S"})
    d("desktop_ActionSpec_invoke", "ActionSpec", {"primitive": "invoke", "ref_id": "@s1:e10"})
    d("desktop_ActionSpec_set_value", "ActionSpec", {"primitive": "set_value", "ref_id": "@s1:e10", "value": "42"})
    d("desktop_ActionSpec_toggle", "ActionSpec", {"primitive": "toggle", "ref_id": "@s1:e10", "value": True})
    d("desktop_ActionSpec_context_menu_negative", "ActionSpec", {
        "primitive": "context_menu", "point": {"x": -2500, "y": -100}})
    d("desktop_ActionSpec_hover_cascade_negative", "ActionSpec", {
        "primitive": "hover_cascade", "ref_id": "@s1:e10",
        "path": [{"x": -1920, "y": -400}, {"x": -1000, "y": 0}]})
    l = lambda n, t, p: out.append((n, "live_session", t, p))
    l("live_session_LiveDescriptor_basic", "LiveDescriptor", {
        "session_id": "ls1", "min_bridge_v": 1, "max_bridge_v": 3, "capabilities": ["observe", "act"],
        "execution_mode": "auto_act", "hide_mode": "tray"})
    l("live_session_LiveDescriptor_relay", "LiveDescriptor", {
        "session_id": "ls1", "min_bridge_v": 2, "max_bridge_v": 2, "capabilities": ["observe"],
        "execution_mode": "copilot_guide", "hide_mode": "tray", "remote_relay_url": "wss://relay.example/live"})
    l("live_session_BridgeHandshakeResponse_ok", "BridgeHandshakeResponse", {
        "negotiated_v": 2, "host_version": "1.4.0", "capabilities": ["observe"], "accepted": True})
    l("live_session_BridgeHandshakeResponse_rejected", "BridgeHandshakeResponse", {
        "negotiated_v": 1, "host_version": "1.4.0", "capabilities": ["observe"], "accepted": False})
    l("live_session_SessionContextResponse", "SessionContextResponse", {
        "session_id": "ls1", "workspace": "/repo", "active_model": "m1",
        "execution_mode": "copilot_guide", "turn_active": False})
    l("live_session_LiveRecordRequest_verified", "LiveRecordRequest", {
        "session_id": "ls1", "action_id": "act_1", "status": "verified", "summary": "clicked",
        "timestamp_ms": 1700000000000})
    l("live_session_LiveRecordRequest_uncertain", "LiveRecordRequest", {
        "session_id": "ls1", "action_id": "act_2", "status": "uncertain", "summary": "maybe clicked",
        "timestamp_ms": 7})
    l("live_session_LiveRecordRequest_blocked", "LiveRecordRequest", {
        "session_id": "ls1", "action_id": "act_3", "status": "blocked", "summary": "policy blocked",
        "timestamp_ms": 9})
    l("live_session_LiveApprovalRequest", "LiveApprovalRequest", {
        "session_id": "ls1", "action_id": "act_1", "risk_level": "reversible_ui",
        "approval_nonce": "0123456789abcdef", "summary": "click pay"})
    l("live_session_LiveEventEnvelope", "LiveEventEnvelope", {
        "seq": 1, "session_id": "ls1", "event_type": "heartbeat", "payload_json": '{"ok": true}'})
    l("live_session_WindowRestoreRequest_force", "WindowRestoreRequest", {
        "session_id": "ls1", "reason": "user_toggle", "force": True})
    l("live_session_WindowRestoreRequest_min", "WindowRestoreRequest", {
        "session_id": "ls1", "reason": "disconnect"})
    l("live_session_DesktopLeaseClaim_min", "DesktopLeaseClaim", {
        "lease_id": "l1", "session_id": "ls1", "holder_pid": 1, "fencing_token": 1, "ttl_ms": 1000})
    l("live_session_DesktopLeaseClaim_long", "DesktopLeaseClaim", {
        "lease_id": "l2", "session_id": "ls1", "holder_pid": 4242, "fencing_token": 42, "ttl_ms": 60000})
    return out


def invalid() -> list[tuple[str, str, str, dict, str]]:
    out: list[tuple[str, str, str, dict, str]] = []
    d = lambda n, t, p, e: out.append((n, "desktop", t, p, e))
    d("desktop_WatchAndActSpec_timeout_too_low", "WatchAndActSpec", {"id": "w1", "timeout_ms": 49},
      "desktop_watch_timeout")
    d("desktop_WatchAndActSpec_timeout_too_high", "WatchAndActSpec", {"id": "w1", "timeout_ms": 15001},
      "desktop_watch_timeout")
    d("desktop_WatchAndActSpec_timeout_zero", "WatchAndActSpec", {"id": "w1", "timeout_ms": 0},
      "desktop_watch_timeout")
    d("desktop_WatchAndActSpec_id_empty", "WatchAndActSpec", {"id": "", "timeout_ms": 500},
      "desktop_watch_id")
    d("desktop_WatchAndActSpec_bad_provenance", "WatchAndActSpec",
      {"id": "w1", "timeout_ms": 500, "provenance": "robot"}, "desktop_watch_provenance")
    d("desktop_WatchAndActSpec_empty_surface", "WatchAndActSpec",
      {"id": "w1", "timeout_ms": 500, "surface": ""}, "desktop_empty_field")
    d("desktop_WatchAndActSpec_then_action_bad_primitive", "WatchAndActSpec", {
        "id": "w1", "timeout_ms": 500, "then_action": {"primitive": "teleport", "ref_id": "@s1:e10"}},
      "desktop_action_primitive")
    d("desktop_ActionSpec_x_neg_out_of_range", "ActionSpec", {"primitive": "click", "x": -40000, "y": 0},
      "desktop_coords")
    d("desktop_ActionSpec_y_high_out_of_range", "ActionSpec", {"primitive": "click", "x": 0, "y": 40000},
      "desktop_coords")
    d("desktop_ActionSpec_dx_out_of_range", "ActionSpec", {"primitive": "scroll", "ref_id": "@s1:e10", "dx": -40000},
      "desktop_coords")
    d("desktop_ActionSpec_dy_out_of_range", "ActionSpec", {"primitive": "scroll", "ref_id": "@s1:e10", "dy": 40000},
      "desktop_coords")
    d("desktop_ActionSpec_path_point_out_of_range", "ActionSpec", {
        "primitive": "drag_path", "path": [{"x": 0, "y": 0}, {"x": -40000, "y": 0}]}, "desktop_coords")
    d("desktop_Point_x_out_of_range", "Point", {"x": -40000, "y": 0}, "desktop_coords")
    d("desktop_Point_y_out_of_range", "Point", {"x": 0, "y": 40000}, "desktop_coords")
    d("desktop_Point_bad_button", "Point", {"x": 0, "y": 0, "button": "thumb"}, "desktop_point_button")
    d("desktop_ActionSpec_monitor_id_zero", "ActionSpec", {
        "primitive": "click", "ref_id": "@s1:e10", "monitor_id": 0}, "desktop_monitor_id")
    d("desktop_ActionSpec_monitor_id_high", "ActionSpec", {
        "primitive": "click", "ref_id": "@s1:e10", "monitor_id": 65}, "desktop_monitor_id")
    d("desktop_ActionSpec_monitor_id_string", "ActionSpec", {
        "primitive": "click", "ref_id": "@s1:e10", "monitor_id": "2"}, "deserialize")
    d("desktop_ActionSpec_approval_nonce_short", "ActionSpec", {
        "primitive": "click", "ref_id": "@s1:e10", "approval_nonce": "0123456789abcde"}, "desktop_approval_nonce")
    d("desktop_ActionSpec_approval_nonce_long", "ActionSpec", {
        "primitive": "click", "ref_id": "@s1:e10", "approval_nonce": "n" * 129}, "desktop_approval_nonce")
    d("desktop_ActionSpec_target_hash_short", "ActionSpec", {
        "primitive": "click", "ref_id": "@s1:e10", "expected_target_hash": "a" * 63}, "desktop_target_hash")
    d("desktop_ActionSpec_target_hash_uppercase", "ActionSpec", {
        "primitive": "click", "ref_id": "@s1:e10", "expected_target_hash": "A" * 64}, "desktop_target_hash")
    d("desktop_ActionSpec_invalid_execution_mode", "ActionSpec", {
        "primitive": "click", "ref_id": "@s1:e10", "execution_mode": "ghost_mode"}, "deserialize")
    d("desktop_ActionSpec_unknown_primitive", "ActionSpec", {"primitive": "teleport", "ref_id": "@s1:e10"},
      "desktop_action_primitive")
    d("desktop_ActionReceipt_unknown_error_code", "ActionReceipt", receipt("MADE_UP_CODE", False), "deserialize")
    l = lambda n, t, p, e: out.append((n, "live_session", t, p, e))
    l("live_session_LiveDescriptor_min_bridge_zero", "LiveDescriptor", {
        "session_id": "ls1", "min_bridge_v": 0, "max_bridge_v": 3, "capabilities": ["observe"],
        "execution_mode": "auto_act", "hide_mode": "tray"}, "live_session_versions")
    l("live_session_LiveDescriptor_max_lt_min", "LiveDescriptor", {
        "session_id": "ls1", "min_bridge_v": 3, "max_bridge_v": 2, "capabilities": ["observe"],
        "execution_mode": "auto_act", "hide_mode": "tray"}, "live_session_versions")
    l("live_session_LiveDescriptor_empty_caps", "LiveDescriptor", {
        "session_id": "ls1", "min_bridge_v": 1, "max_bridge_v": 2, "capabilities": [],
        "execution_mode": "auto_act", "hide_mode": "tray"}, "live_session_capabilities")
    l("live_session_BridgeHandshakeResponse_negotiated_zero", "BridgeHandshakeResponse", {
        "negotiated_v": 0, "host_version": "1.4.0", "capabilities": ["observe"], "accepted": False},
      "live_session_versions")
    l("live_session_LiveRecordRequest_bad_status", "LiveRecordRequest", {
        "session_id": "ls1", "action_id": "act_1", "status": "maybe", "summary": "x",
        "timestamp_ms": 1}, "live_session_record_status")
    l("live_session_LiveEventEnvelope_seq_zero", "LiveEventEnvelope", {
        "seq": 0, "session_id": "ls1", "event_type": "heartbeat", "payload_json": "{}"}, "live_session_event")
    l("live_session_LiveEventEnvelope_bad_payload", "LiveEventEnvelope", {
        "seq": 2, "session_id": "ls1", "event_type": "heartbeat", "payload_json": "{oops"}, "live_session_event")
    l("live_session_LiveApprovalRequest_bad_risk", "LiveApprovalRequest", {
        "session_id": "ls1", "action_id": "act_1", "risk_level": "nuclear",
        "approval_nonce": "0123456789abcdef", "summary": "x"}, "deserialize")
    l("live_session_DesktopLeaseClaim_ttl_too_low", "DesktopLeaseClaim", {
        "lease_id": "l1", "session_id": "ls1", "holder_pid": 7, "fencing_token": 1, "ttl_ms": 500},
      "live_session_lease")
    l("live_session_DesktopLeaseClaim_pid_zero", "DesktopLeaseClaim", {
        "lease_id": "l1", "session_id": "ls1", "holder_pid": 0, "fencing_token": 1, "ttl_ms": 5000},
      "live_session_lease")
    l("live_session_DesktopLeaseClaim_fencing_zero", "DesktopLeaseClaim", {
        "lease_id": "l1", "session_id": "ls1", "holder_pid": 7, "fencing_token": 0, "ttl_ms": 5000},
      "live_session_lease")
    l("live_session_SessionContextResponse_bad_execution_mode", "SessionContextResponse", {
        "session_id": "ls1", "workspace": "/repo", "active_model": "m1",
        "execution_mode": "auto_pilot", "turn_active": True}, "deserialize")
    # W0-1b: required-field and negative-coordinate rejection.
    d("desktop_WatchAndActSpec_missing_id", "WatchAndActSpec", {"timeout_ms": 500},
      "desktop_watch_id")
    d("desktop_WatchAndActSpec_missing_timeout", "WatchAndActSpec", {"id": "w1"},
      "desktop_watch_timeout")
    d("desktop_WatchAndActSpec_timeout_not_integer", "WatchAndActSpec",
      {"id": "w1", "timeout_ms": 500.5}, "desktop_watch_timeout")
    d("desktop_ActionSpec_point_x_out_of_range", "ActionSpec",
      {"primitive": "move", "point": {"x": -40000, "y": 0}}, "desktop_coords")
    d("desktop_ActionSpec_release_x_out_of_range", "ActionSpec",
      {"primitive": "release", "x": 40000, "y": 0}, "desktop_coords")
    d("desktop_ActionSpec_down_dx_out_of_range", "ActionSpec",
      {"primitive": "down", "x": 0, "y": 0, "dx": 40000}, "desktop_coords")
    d("desktop_ActionSpec_keyDown_wrong_case_primitive", "ActionSpec",
      {"primitive": "keydown", "text": "a"}, "desktop_action_primitive")
    d("desktop_ActionReceipt_error_code_lowercase", "ActionReceipt",
      receipt("stale_ref", False), "deserialize")
    l("live_session_WindowRestoreRequest_empty_session", "WindowRestoreRequest",
      {"session_id": "", "reason": "hidden"}, "live_session_required_field")
    l("live_session_WindowRestoreRequest_empty_reason", "WindowRestoreRequest",
      {"session_id": "ls1", "reason": ""}, "live_session_required_field")
    l("live_session_DesktopLeaseClaim_ttl_low", "DesktopLeaseClaim",
      {"lease_id": "l1", "session_id": "ls1", "holder_pid": 7, "fencing_token": 3, "ttl_ms": 999},
      "live_session_lease")
    l("live_session_LiveEventEnvelope_empty_event_type", "LiveEventEnvelope",
      {"seq": 1, "session_id": "ls1", "event_type": "", "payload_json": "{}"},
      "live_session_required_field")
    return out


def main() -> None:
    v, i = valid(), invalid()
    for name, contract, typ, payload in v:
        write(VALID, name, contract, typ, payload)
    for name, contract, typ, payload, err in i:
        write(INVALID, name, contract, typ, payload, err)
    print(f"wrote {len(v)} valid, {len(i)} invalid")
    print(f"totals: valid={len(list(VALID.glob('*.json')))} invalid={len(list(INVALID.glob('*.json')))}")


if __name__ == "__main__":
    main()
