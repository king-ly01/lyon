package contracts

import "testing"

func TestDesktopWatchAndActSpec(t *testing.T) {
	cases := []struct {
		payload map[string]any
		code    string
	}{
		{map[string]any{"id": "w1", "timeout_ms": 50}, ""},
		{map[string]any{"id": "w1", "timeout_ms": 15000}, ""},
		{map[string]any{"timeout_ms": 500}, "desktop_watch_id"},
		{map[string]any{"id": "", "timeout_ms": 500}, "desktop_watch_id"},
		{map[string]any{"id": "w1"}, "desktop_watch_timeout"},
		{map[string]any{"id": "w1", "timeout_ms": 49.0}, "desktop_watch_timeout"},
		{map[string]any{"id": "w1", "timeout_ms": 15001.0}, "desktop_watch_timeout"},
		{map[string]any{"id": "w1", "timeout_ms": 500.5}, "desktop_watch_timeout"},
		{map[string]any{"id": "w1", "timeout_ms": 500.0, "provenance": "made_up"}, "desktop_watch_provenance"},
	}
	for i, c := range cases {
		v := Validate("desktop", "WatchAndActSpec", c.payload)
		if c.code == "" && v != nil {
			t.Fatalf("case %d: unexpected violation %v", i, v)
		}
		if c.code != "" && (v == nil || v.Code != c.code) {
			t.Fatalf("case %d: want code %q, got %v", i, c.code, v)
		}
	}
}

func TestDesktopErrorCodesOnReceipt(t *testing.T) {
	codes := []string{
		"STALE_REF", "STALE_FRAME", "SAFETY_BLOCKED", "APPROVAL_REQUIRED", "HUMAN_TAKEOVER",
		"VERIFY_MISMATCH", "S2_UNAVAILABLE", "UIPI_BLOCKED", "OVERLAY_UNSAFE", "LEASE_EXPIRED",
		"MODIFIER_CONFLICT", "COPILOT_MODE_READONLY", "TARGET_OCCLUDED", "DESKTOP_LOCKED_OR_UAC",
	}
	for _, code := range codes {
		v := Validate("desktop", "ActionReceipt", map[string]any{
			"action_id": "a1", "primitive": "click", "stealth_tier": "S1_semantic",
			"latency_ms": 1.0, "verified": false, "micro_verify_ms": 0.5, "stale_ref": false,
			"ok": false, "error": "failed", "error_code": code,
		})
		if v != nil {
			t.Fatalf("error_code %s rejected: %v", code, v)
		}
	}
	v := Validate("desktop", "ActionReceipt", map[string]any{
		"action_id": "a1", "primitive": "click", "stealth_tier": "S1_semantic",
		"latency_ms": 1.0, "verified": false, "micro_verify_ms": 0.5, "stale_ref": false,
		"ok": false, "error": "failed", "error_code": "MADE_UP_CODE",
	})
	if v == nil || v.Code != "deserialize" {
		t.Fatalf("unknown error_code: want deserialize, got %v", v)
	}
}

func TestDesktopSignedCoordsAndExecutionMode(t *testing.T) {
	valid := []map[string]any{
		{"primitive": "move", "x": -32768.0, "y": -400.0},
		{"primitive": "click", "ref_id": "@s1:e10", "x": 32768.0, "y": -1920.0},
		{"primitive": "down", "x": -1920.0, "point": map[string]any{"x": -100.0, "y": 200.0}},
		{"primitive": "scroll", "dx": -32768.0, "dy": 32768.0},
		{"primitive": "drag_path", "ref_id": "@s1:e10", "execution_mode": "copilot_guide",
			"path": []any{map[string]any{"x": -32768.0, "y": -32768.0}, map[string]any{"x": 32768.0, "y": 32768.0}}},
		{"primitive": "move", "x": -1920.0, "y": -400.0, "execution_mode": "auto_act", "monitor_id": 64.0},
	}
	for i, p := range valid {
		if v := Validate("desktop", "ActionSpec", p); v != nil {
			t.Fatalf("valid case %d rejected: %v", i, v)
		}
	}
	invalid := []map[string]any{
		{"primitive": "move", "x": -32769.0, "y": 0.0},
		{"primitive": "move", "x": 0.0, "y": 32769.0},
		{"primitive": "release", "x": -40000.0, "y": 0.0},
		{"primitive": "scroll", "dx": 40000.0, "dy": 0.0},
		{"primitive": "drag_path", "ref_id": "@s1:e10",
			"path": []any{map[string]any{"x": -40000.0, "y": 0.0}, map[string]any{"x": 0.0, "y": 0.0}}},
	}
	for i, p := range invalid {
		v := Validate("desktop", "ActionSpec", p)
		if v == nil || v.Code != "desktop_coords" {
			t.Fatalf("invalid case %d: want desktop_coords, got %v", i, v)
		}
	}
	v := Validate("desktop", "ActionSpec", map[string]any{
		"primitive": "click", "ref_id": "@s1:e10", "execution_mode": "ghost_mode",
	})
	if v == nil || v.Code != "deserialize" {
		t.Fatalf("bad execution_mode: want deserialize, got %v", v)
	}
}
