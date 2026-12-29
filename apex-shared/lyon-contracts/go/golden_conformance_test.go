package contracts

import (
	"encoding/json"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"testing"
)

func typed[T any](p map[string]any) *Violation {
	_, err := decode[T](p)
	return err
}

// typedDecode mirrors the Rust golden_conformance.rs typed! macro: every valid
// payload must deserialize into its generated struct before semantic validation.
func typedDecode(contract, t string, p map[string]any) *Violation {
	switch t {
	case "SteeringItem":
		return typed[SteeringItem](p)
	case "SteeredEvent":
		return typed[SteeredEvent](p)
	case "SkippedToolResult":
		return typed[SkippedToolResult](p)
	case "SteeringUserMessage":
		return typed[SteeringUserMessage](p)
	case "SteerHttpRequest":
		return typed[SteerHttpRequest](p)
	case "SteerHttpResponse":
		return typed[SteerHttpResponse](p)
	case "Request":
		return typed[Request](p)
	case "Response":
		return typed[Response](p)
	case "Notification":
		return typed[Notification](p)
	case "Error":
		return typed[Error](p)
	case "StreamEvent":
		return typed[StreamEvent](p)
	case "SubmitCommand":
		return typed[SubmitCommand](p)
	case "SteerCommand":
		return typed[SteerCommand](p)
	case "FollowUpCommand":
		return typed[FollowUpCommand](p)
	case "ApproveCommand":
		return typed[ApproveCommand](p)
	case "AnswerCommand":
		return typed[AnswerCommand](p)
	case "CancelCommand":
		return typed[CancelCommand](p)
	case "RewindCommand":
		return typed[RewindCommand](p)
	case "ToolDescriptor":
		return typed[ToolDescriptor](p)
	case "ToolRouteRequest":
		return typed[ToolRouteRequest](p)
	case "ToolRouteResponse":
		return typed[ToolRouteResponse](p)
	case "ProfileManifest":
		return typed[ProfileManifest](p)
	case "EffectRegistration":
		return typed[EffectRegistration](p)
	case "EventSourcingEnvelope":
		return typed[EventSourcingEnvelope](p)
	case "PluginManifest":
		return typed[PluginManifest](p)
	case "PluginCapability":
		return typed[PluginCapability](p)
	case "PluginLockEntry":
		return typed[PluginLockEntry](p)
	case "PluginLockfile":
		return typed[PluginLockfile](p)
	case "PluginRpcHandshake":
		return typed[PluginRpcHandshake](p)
	case "PluginToolInvoke":
		return typed[PluginToolInvoke](p)
	case "Rect":
		return typed[Rect](p)
	case "Point":
		return typed[Point](p)
	case "SurfaceInfo":
		return typed[SurfaceInfo](p)
	case "UiNode":
		return typed[UiNode](p)
	case "UiSnapshot":
		return typed[UiSnapshot](p)
	case "DeltaFrame":
		return typed[DeltaFrame](p)
	case "AxDiffEntry":
		return typed[AxDiffEntry](p)
	case "WatchAndActSpec":
		return typed[WatchAndActSpec](p)
	case "ActionSpec":
		return typed[ActionSpec](p)
	case "MacroSpec":
		return typed[MacroSpec](p)
	case "VerifyRule":
		return typed[VerifyRule](p)
	case "ActionReceipt":
		return typed[ActionReceipt](p)
	case "PromptInjectionGuard":
		return typed[PromptInjectionGuard](p)
	case "OverlayConfig":
		return typed[OverlayConfig](p)
	case "UiaAccessStatus":
		return typed[UiaAccessStatus](p)
	case "RelayFrame":
		return typed[RelayFrame](p)
	case "DuplexFrame":
		return typed[DuplexFrame](p)
	case "LspPosition":
		return typed[LspPosition](p)
	case "LspRange":
		return typed[LspRange](p)
	case "LspLocation":
		return typed[LspLocation](p)
	case "LspDiagnostic":
		return typed[LspDiagnostic](p)
	case "SymbolInfo":
		return typed[SymbolInfo](p)
	case "CodeIntelRequest":
		return typed[CodeIntelRequest](p)
	case "CodeIntelResponse":
		return typed[CodeIntelResponse](p)
	case "RepoMapRequest":
		return typed[RepoMapRequest](p)
	case "RepoMapResponse":
		return typed[RepoMapResponse](p)
	case "AstEditSpec":
		return typed[AstEditSpec](p)
	case "DagNode":
		return typed[DagNode](p)
	case "BranchSpec":
		return typed[BranchSpec](p)
	case "MergeBranchRequest":
		return typed[MergeBranchRequest](p)
	case "CasSnapshot":
		return typed[CasSnapshot](p)
	case "CasFile":
		return typed[CasFile](p)
	case "RewindRequest":
		return typed[RewindRequest](p)
	case "RewindReceipt":
		return typed[RewindReceipt](p)
	case "MemoryEntry":
		return typed[MemoryEntry](p)
	case "RemeRecord":
		return typed[RemeRecord](p)
	case "CompiledSkill":
		return typed[CompiledSkill](p)
	case "SkillStep":
		return typed[SkillStep](p)
	case "MicroVerify":
		return typed[MicroVerify](p)
	case "ActorIdentity":
		return typed[ActorIdentity](p)
	case "MsgHubEnvelope":
		return typed[MsgHubEnvelope](p)
	case "InterruptRequest":
		return typed[InterruptRequest](p)
	case "InterruptResume":
		return typed[InterruptResume](p)
	case "LiveDescriptor":
		return typed[LiveDescriptor](p)
	case "BridgeHandshakeResponse":
		return typed[BridgeHandshakeResponse](p)
	case "SessionContextResponse":
		return typed[SessionContextResponse](p)
	case "LiveRecordRequest":
		return typed[LiveRecordRequest](p)
	case "LiveApprovalRequest":
		return typed[LiveApprovalRequest](p)
	case "LiveEventEnvelope":
		return typed[LiveEventEnvelope](p)
	case "WindowRestoreRequest":
		return typed[WindowRestoreRequest](p)
	case "DesktopLeaseClaim":
		return typed[DesktopLeaseClaim](p)
	}
	return vnew("unknown_type", contract+"/"+t)
}

type fixture struct {
	name string
	env  Envelope
}

func loadFixtures(t *testing.T, sub string) []fixture {
	t.Helper()
	dir := filepath.Join("..", "golden", sub)
	entries, err := os.ReadDir(dir)
	if err != nil {
		t.Fatalf("read %s: %v", dir, err)
	}
	var out []fixture
	for _, e := range entries {
		if e.IsDir() || !strings.HasSuffix(e.Name(), ".json") {
			continue
		}
		raw, err := os.ReadFile(filepath.Join(dir, e.Name()))
		if err != nil {
			t.Fatalf("read fixture %s: %v", e.Name(), err)
		}
		var env Envelope
		if err := json.Unmarshal(raw, &env); err != nil {
			t.Errorf("%s: envelope does not parse: %v", e.Name(), err)
			continue
		}
		out = append(out, fixture{name: e.Name(), env: env})
	}
	if len(out) == 0 {
		t.Fatalf("no fixtures in %s", dir)
	}
	return out
}

func TestGoldenValidFixturesDeserializeAndValidate(t *testing.T) {
	fixtures := loadFixtures(t, "valid")
	if len(fixtures) < 24 {
		t.Fatalf("need >= 24 valid fixtures, got %d", len(fixtures))
	}
	domains := map[string]int{}
	for _, f := range fixtures {
		domains[f.env.Contract]++
		if e := typedDecode(f.env.Contract, f.env.Type, f.env.Payload); e != nil {
			t.Errorf("%s: typed decode failed: %v", f.name, e)
			continue
		}
		if e := ValidateEnvelope(&f.env); e != nil {
			t.Errorf("%s: expected valid, got %v", f.name, e)
		}
	}
	want := []string{"acp_jsonrpc", "codeintel", "desktop", "live_session", "memory_dag", "msghub_reme", "plugins", "steering", "tool_router"}
	for _, d := range want {
		if domains[d] == 0 {
			t.Errorf("valid fixtures missing domain %s", d)
		}
	}
	t.Logf("valid fixtures: %d across %d domains", len(fixtures), len(domains))
}

func TestGoldenInvalidFixturesRejectWithExpectedCode(t *testing.T) {
	fixtures := loadFixtures(t, "invalid")
	if len(fixtures) < 16 {
		t.Fatalf("need >= 16 invalid fixtures, got %d", len(fixtures))
	}
	domains := map[string]int{}
	for _, f := range fixtures {
		domains[f.env.Contract]++
		if f.env.ExpectedError == "" {
			t.Errorf("%s: invalid fixture missing expected_error", f.name)
			continue
		}
		typedErr := typedDecode(f.env.Contract, f.env.Type, f.env.Payload)
		verr := ValidateEnvelope(&f.env)
		if typedErr == nil && verr == nil {
			t.Errorf("%s: expected rejection (%s), but both decode and validate accepted", f.name, f.env.ExpectedError)
			continue
		}
		if verr != nil && verr.Code != f.env.ExpectedError {
			t.Errorf("%s: expected code %s, got %s (%s)", f.name, f.env.ExpectedError, verr.Code, verr.Detail)
		}
	}
	seen := make([]string, 0, len(domains))
	for d := range domains {
		seen = append(seen, d)
	}
	sort.Strings(seen)
	if len(seen) != 9 {
		t.Errorf("invalid fixtures should cover 9 domains, got %v", seen)
	}
	t.Logf("invalid fixtures: %d across %d domains", len(fixtures), len(seen))
}

func TestUnknownContractAndTypeRejected(t *testing.T) {
	if v := Validate("nope", "X", map[string]any{}); v == nil || v.Code != "unknown_contract" {
		t.Errorf("want unknown_contract, got %v", v)
	}
	if v := Validate("steering", "Nope", map[string]any{}); v == nil || v.Code != "unknown_type" {
		t.Errorf("want unknown_type, got %v", v)
	}
	if v := Validate("steering", "SteeringItem", nil); v == nil || v.Code != "payload_not_object" {
		t.Errorf("want payload_not_object, got %v", v)
	}
}

func TestSHA256CheckerMatchesBytes(t *testing.T) {
	const empty = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
	if v := ValidateBytesSHA256([]byte{}, empty); v != nil {
		t.Errorf("empty sha256 mismatch: %v", v)
	}
	if v := ValidateBytesSHA256([]byte("x"), empty); v == nil || v.Code != "plugins_sha256_mismatch" {
		t.Errorf("want plugins_sha256_mismatch, got %v", v)
	}
	if v := ValidateBytesSHA256([]byte{}, "zz"); v == nil || v.Code != "plugins_sha256_hex" {
		t.Errorf("want plugins_sha256_hex, got %v", v)
	}
}

func TestStreamSequenceStrictlyIncreasing(t *testing.T) {
	ev := func(seq uint64) StreamEvent {
		return StreamEvent{StreamId: "s1", Seq: seq, Event: "delta"}
	}
	if v := ValidateStreamSequence([]StreamEvent{ev(1), ev(2), ev(3)}); v != nil {
		t.Errorf("increasing seq rejected: %v", v)
	}
	if v := ValidateStreamSequence([]StreamEvent{ev(1), ev(1)}); v == nil || v.Code != "acp_stream_seq" {
		t.Errorf("want acp_stream_seq, got %v", v)
	}
	other := ev(2)
	other.StreamId = "s2"
	if v := ValidateStreamSequence([]StreamEvent{ev(1), other}); v == nil || v.Code != "stream_id_mismatch" {
		t.Errorf("want stream_id_mismatch, got %v", v)
	}
}

func TestSteeringPriorityOrderingEnforced(t *testing.T) {
	item := func(id uint64, prio SteeringPriority, seq uint64) map[string]any {
		return map[string]any{"id": id, "text": "t", "priority": prio, "source": "terminal", "seq": seq}
	}
	good := map[string]any{
		"turn_id":    "t1",
		"checkpoint": "cp2_tool_wave_skip",
		"delivered":  []any{item(1, 4, 1), item(2, 2, 2)},
	}
	if v := Validate("steering", "SteeredEvent", good); v != nil {
		t.Errorf("priority-descending event rejected: %v", v)
	}
	bad := map[string]any{
		"turn_id":    "t1",
		"checkpoint": "cp2_tool_wave_skip",
		"delivered":  []any{item(1, 2, 1), item(2, 4, 2)},
	}
	if v := Validate("steering", "SteeredEvent", bad); v == nil || v.Code != "steering_priority_ordering" {
		t.Errorf("want steering_priority_ordering, got %v", v)
	}
}

func TestManifestAgainstLock(t *testing.T) {
	manifest := &PluginManifest{
		Name: "lyon-git", Version: "1.2.3",
		Capabilities: []PluginCapability{{Kind: "on_steer"}},
		Permissions:  []string{"fs_read"},
	}
	lock := &PluginLockfile{LockfileVersion: 1, Plugins: []PluginLockEntry{{
		Name: "lyon-git", Version: "1.2.3",
		Sha256:      strings.Repeat("a", 64),
		GitCommit:   strings.Repeat("b", 40),
		Permissions: []string{"fs_read", "net"},
	}}}
	if v := ValidateManifestAgainstLock(manifest, lock); v != nil {
		t.Errorf("matching manifest/lock rejected: %v", v)
	}
	manifest.Permissions = append(manifest.Permissions, "secrets")
	if v := ValidateManifestAgainstLock(manifest, lock); v == nil || v.Code != "plugins_permission_escalation" {
		t.Errorf("want plugins_permission_escalation, got %v", v)
	}
	lock.Plugins[0].Version = "1.2.4"
	if v := ValidateManifestAgainstLock(manifest, lock); v == nil || v.Code != "plugins_version_mismatch" {
		t.Errorf("want plugins_version_mismatch, got %v", v)
	}
	lock.Plugins = nil
	if v := ValidateManifestAgainstLock(manifest, lock); v == nil || v.Code != "plugins_lock_missing" {
		t.Errorf("want plugins_lock_missing, got %v", v)
	}
}


func TestPromptInjectionGuardStrictParity(t *testing.T) {
	// Unknown enum values in JSON must fail deserialization (matching Rust serde)
	for _, tc := range []struct {
		name    string
		payload map[string]any
	}{
		{"unknown_risk", map[string]any{"untrusted_envelope": true, "intent_provenance": "screen_untrusted", "risk": "bogus", "blocked": false}},
		{"unknown_provenance", map[string]any{"untrusted_envelope": true, "intent_provenance": "bogus", "risk": "irreversible_commit", "blocked": false}},
		{"missing_risk", map[string]any{"untrusted_envelope": true, "intent_provenance": "screen_untrusted", "blocked": false}},
		{"null_provenance", map[string]any{"untrusted_envelope": true, "intent_provenance": nil, "risk": "irreversible_commit", "blocked": false}},
	} {
		v := Validate("desktop", "PromptInjectionGuard", tc.payload)
		if v == nil || v.Code != "deserialize" {
			t.Errorf("%s: want deserialize violation, got %v", tc.name, v)
		}
	}
	// Exact case-sensitive key matching: "USER_CONFIRMED" must NOT satisfy user_confirmed (matching Rust serde)
	if v := Validate("desktop", "PromptInjectionGuard", map[string]any{
		"untrusted_envelope": true,
		"intent_provenance":  "screen_untrusted",
		"risk":               "irreversible_commit",
		"blocked":            false,
		"USER_CONFIRMED":     true,
	}); v == nil || v.Code != "desktop_injection_blocked" {
		t.Errorf("case_mismatch USER_CONFIRMED: want desktop_injection_blocked, got %v", v)
	}
	// Defense-in-depth: direct struct construction with unknown enum must also be rejected
	badStruct := &PromptInjectionGuard{
		UntrustedEnvelope: true,
		IntentProvenance:  IntentProvenance("unknown_origin"),
		Risk:              RiskLevelIrreversibleCommit,
		Blocked:           false,
	}
	if v := desktopGuard(badStruct); v == nil {
		t.Errorf("direct struct with unknown IntentProvenance must fail closed")
	}
}
