package contracts

import "testing"

func TestLiveSessionRules(t *testing.T) {
	cases := []struct {
		typ     string
		payload map[string]any
		code    string
	}{
		{"LiveDescriptor", map[string]any{"session_id": "s1", "min_bridge_v": 2, "max_bridge_v": 1, "capabilities": []string{"a"}, "execution_mode": "auto_act", "hide_mode": "tray"}, "live_session_versions"},
		{"LiveDescriptor", map[string]any{"session_id": "s1", "min_bridge_v": 1, "max_bridge_v": 2, "capabilities": []string{}, "execution_mode": "auto_act", "hide_mode": "tray"}, "live_session_capabilities"},
		{"LiveDescriptor", map[string]any{"session_id": "s1", "min_bridge_v": 1, "max_bridge_v": 2, "capabilities": []string{"a"}, "execution_mode": "auto_act", "hide_mode": "tray"}, ""},
		{"DesktopLeaseClaim", map[string]any{"lease_id": "l1", "session_id": "s1", "holder_pid": 7, "fencing_token": 1, "ttl_ms": 0}, "live_session_lease"},
		{"LiveEventEnvelope", map[string]any{"seq": 1, "session_id": "s1", "event_type": "tick", "payload_json": "{not json"}, "live_session_event"},
		{"LiveEventEnvelope", map[string]any{"seq": 1, "session_id": "s1", "event_type": "tick", "payload_json": "{\"ok\":true}"}, ""},
		{"LiveApprovalRequest", map[string]any{"session_id": "s1", "action_id": "a1", "risk_level": "safe_read", "approval_nonce": "", "summary": "s"}, "live_session_required_field"},
	}
	for i, c := range cases {
		v := Validate("live_session", c.typ, c.payload)
		if c.code == "" && v != nil {
			t.Fatalf("case %d (%s): unexpected violation %v", i, c.typ, v)
		}
		if c.code != "" && (v == nil || v.Code != c.code) {
			t.Fatalf("case %d (%s): want code %q, got %v", i, c.typ, c.code, v)
		}
	}
}

func TestLiveSessionSequences(t *testing.T) {
	desc := &LiveDescriptor{SessionId: "s1", MinBridgeV: 2, MaxBridgeV: 3}
	if v := ValidateLiveHandshake(desc, &BridgeHandshakeResponse{NegotiatedV: 4, Accepted: true}); v == nil || v.Code != "live_session_versions" {
		t.Fatalf("handshake out of window not rejected: %v", v)
	}
	if v := ValidateLiveHandshake(desc, &BridgeHandshakeResponse{NegotiatedV: 3, Accepted: true}); v != nil {
		t.Fatalf("handshake in window rejected: %v", v)
	}
	claims := []DesktopLeaseClaim{
		{LeaseId: "l1", SessionId: "s1", TtlMs: 100, FencingToken: 5},
		{LeaseId: "l1", SessionId: "s1", TtlMs: 100, FencingToken: 5},
	}
	if v := ValidateLiveLeaseSequence(claims); v == nil || v.Code != "live_session_lease" {
		t.Fatalf("non-increasing fencing token not rejected: %v", v)
	}
	events := []LiveEventEnvelope{
		{Seq: 2, SessionId: "s1", EventType: "tick", PayloadJson: "{}"},
		{Seq: 2, SessionId: "s1", EventType: "tick", PayloadJson: "{}"},
	}
	if v := ValidateLiveEventSequence(events); v == nil || v.Code != "live_session_event" {
		t.Fatalf("non-monotonic seq not rejected: %v", v)
	}
}
