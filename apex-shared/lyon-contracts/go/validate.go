// Semantic validators for every contract domain.
//
// Mirrors rust/src/validate.rs rule-for-rule; both run the same golden fixtures in
// ../golden/{valid,invalid} so Rust (lyon) and Go (lyon-business) accept and reject
// identically, with the same error codes.
package contracts

import (
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"strings"
)

type Violation struct {
	Code   string
	Detail string
}

func (v *Violation) Error() string { return v.Code + ": " + v.Detail }

func vnew(code, detail string) *Violation { return &Violation{Code: code, Detail: detail} }

func okIf(cond bool, code, detail string) *Violation {
	if cond {
		return nil
	}
	return vnew(code, detail)
}

func decode[T any](payload map[string]any) (T, *Violation) {
	var out T
	b, err := json.Marshal(payload)
	if err == nil {
		err = json.Unmarshal(b, &out)
	}
	if err != nil {
		return out, vnew("deserialize", err.Error())
	}
	return out, nil
}

func nonempty(s string) bool { return s != "" }

func optNonempty(s *string) bool { return s == nil || *s != "" }

func hexLowerOf(s string, n int) bool {
	if len(s) != n {
		return false
	}
	for i := 0; i < len(s); i++ {
		c := s[i]
		if !((c >= '0' && c <= '9') || (c >= 'a' && c <= 'f')) {
			return false
		}
	}
	return true
}

func hex64(s string) bool { return hexLowerOf(s, 64) }
func hex40(s string) bool { return hexLowerOf(s, 40) }

func lowerAlnum(c byte) bool { return (c >= 'a' && c <= 'z') || (c >= '0' && c <= '9') }

func allLowerAlnum(s string) bool {
	for i := 0; i < len(s); i++ {
		if !lowerAlnum(s[i]) {
			return false
		}
	}
	return true
}

func isRefID(s string) bool {
	rest, ok := strings.CutPrefix(s, "@s")
	if !ok {
		return false
	}
	surf, ent, ok := strings.Cut(rest, ":e")
	if !ok || surf == "" || ent == "" || !allLowerAlnum(surf) {
		return false
	}
	for i := 0; i < len(ent); i++ {
		if ent[i] < '0' || ent[i] > '9' {
			return false
		}
	}
	return true
}

func isSurfaceID(s string) bool { return s != "" && allLowerAlnum(s) }

func isNodeID(s string) bool {
	r, ok := strings.CutPrefix(s, "n_")
	return ok && len(r) >= 4 && len(r) <= 32 && allLowerAlnum(r)
}

func isBranchID(s string) bool {
	r, ok := strings.CutPrefix(s, "b_")
	return ok && len(r) >= 2 && len(r) <= 32 && allLowerAlnum(r)
}

func isToolName(s string) bool {
	if s == "" || s[0] < 'a' || s[0] > 'z' {
		return false
	}
	rest := s[1:]
	if len(rest) < 1 || len(rest) > 47 {
		return false
	}
	for i := 0; i < len(rest); i++ {
		c := rest[i]
		if !(lowerAlnum(c) || c == '_') {
			return false
		}
	}
	return true
}

func isPluginName(s string) bool {
	if s == "" || s[0] < 'a' || s[0] > 'z' {
		return false
	}
	rest := s[1:]
	if len(rest) < 1 || len(rest) > 63 {
		return false
	}
	for i := 0; i < len(rest); i++ {
		c := rest[i]
		if !(lowerAlnum(c) || c == '_' || c == '-') {
			return false
		}
	}
	return true
}

func isSemver(s string) bool {
	parts := strings.Split(s, ".")
	if len(parts) != 3 {
		return false
	}
	for _, p := range parts {
		if p == "" {
			return false
		}
		for i := 0; i < len(p); i++ {
			if p[i] < '0' || p[i] > '9' {
				return false
			}
		}
	}
	return true
}

func isFileURI(s string) bool { return strings.HasPrefix(s, "file://") && len(s) > 7 }

func isRFC3339(s string) bool {
	if len(s) < 20 {
		return false
	}
	d := func(i int) bool { return s[i] >= '0' && s[i] <= '9' }
	if !(d(0) && d(1) && d(2) && d(3) && s[4] == '-') {
		return false
	}
	if !(d(5) && d(6) && s[7] == '-' && d(8) && d(9)) {
		return false
	}
	if !(s[10] == 'T' || s[10] == 't') {
		return false
	}
	if !(d(11) && d(12) && s[13] == ':' && d(14) && d(15)) {
		return false
	}
	if !(s[16] == ':' && d(17) && d(18)) {
		return false
	}
	num := func(a, n int) int {
		v := 0
		for i := a; i < a+n; i++ {
			v = v*10 + int(s[i]-'0')
		}
		return v
	}
	month, day := num(5, 2), num(8, 2)
	hour, minute, second := num(11, 2), num(14, 2), num(17, 2)
	if month < 1 || month > 12 || day < 1 || day > 31 || hour > 23 || minute > 59 || second > 60 {
		return false
	}
	i := 19
	if i < len(s) && s[i] == '.' {
		i++
		start := i
		for i < len(s) && d(i) {
			i++
		}
		if i == start {
			return false
		}
	}
	if i >= len(s) {
		return false
	}
	switch s[i] {
	case 'Z', 'z':
		return i+1 == len(s)
	case '+', '-':
		return len(s) == i+6 && s[i+3] == ':' && d(i+1) && d(i+2) && d(i+4) && d(i+5)
	}
	return false
}

func unique[T comparable](items []T) bool {
	seen := make(map[T]struct{}, len(items))
	for _, it := range items {
		if _, dup := seen[it]; dup {
			return false
		}
		seen[it] = struct{}{}
	}
	return true
}

// ---------------------------------------------------------------- live_session

func liveField(name, value string) *Violation {
	return okIf(nonempty(value), "live_session_required_field", name)
}

func liveCaps(caps []string) *Violation {
	if len(caps) == 0 {
		return vnew("live_session_capabilities", "capabilities must not be empty")
	}
	for _, c := range caps {
		if !nonempty(c) {
			return vnew("live_session_capabilities", "capabilities entries must not be empty")
		}
	}
	return nil
}

func liveDescriptor(d *LiveDescriptor) *Violation {
	if v := liveField("session_id", d.SessionId); v != nil {
		return v
	}
	if v := okIf(d.MinBridgeV >= 1, "live_session_versions", "min_bridge_v must be >= 1"); v != nil {
		return v
	}
	if v := okIf(d.MaxBridgeV >= d.MinBridgeV, "live_session_versions", "max_bridge_v must be >= min_bridge_v"); v != nil {
		return v
	}
	if v := liveCaps(d.Capabilities); v != nil {
		return v
	}
	if v := liveField("hide_mode", d.HideMode); v != nil {
		return v
	}
	return okIf(optNonempty(d.RemoteRelayUrl), "live_session_required_field", "remote_relay_url")
}

func liveHandshake(h *BridgeHandshakeResponse) *Violation {
	if v := liveField("host_version", h.HostVersion); v != nil {
		return v
	}
	if v := liveCaps(h.Capabilities); v != nil {
		return v
	}
	return okIf(h.NegotiatedV >= 1, "live_session_versions", "negotiated_v must be >= 1")
}

func liveSessionContext(c *SessionContextResponse) *Violation {
	if v := liveField("session_id", c.SessionId); v != nil {
		return v
	}
	if v := liveField("workspace", c.Workspace); v != nil {
		return v
	}
	return liveField("active_model", c.ActiveModel)
}

func liveRecord(r *LiveRecordRequest) *Violation {
	if v := liveField("session_id", r.SessionId); v != nil {
		return v
	}
	if v := liveField("action_id", r.ActionId); v != nil {
		return v
	}
	if v := liveField("status", r.Status); v != nil {
		return v
	}
	switch r.Status {
	case "verified", "uncertain", "blocked":
	default:
		return vnew("live_session_record_status", r.Status)
	}
	return liveField("summary", r.Summary)
}

func liveApproval(a *LiveApprovalRequest) *Violation {
	if v := liveField("session_id", a.SessionId); v != nil {
		return v
	}
	if v := liveField("action_id", a.ActionId); v != nil {
		return v
	}
	if v := liveField("approval_nonce", a.ApprovalNonce); v != nil {
		return v
	}
	return liveField("summary", a.Summary)
}

func liveEvent(e *LiveEventEnvelope) *Violation {
	if v := liveField("session_id", e.SessionId); v != nil {
		return v
	}
	if v := liveField("event_type", e.EventType); v != nil {
		return v
	}
	if v := okIf(e.Seq >= 1, "live_session_event", "seq must be >= 1"); v != nil {
		return v
	}
	return okIf(json.Valid([]byte(e.PayloadJson)), "live_session_event", "payload_json must be valid JSON")
}

func liveWindowRestore(w *WindowRestoreRequest) *Violation {
	if v := liveField("session_id", w.SessionId); v != nil {
		return v
	}
	return liveField("reason", w.Reason)
}

func liveLease(l *DesktopLeaseClaim) *Violation {
	if v := liveField("lease_id", l.LeaseId); v != nil {
		return v
	}
	if v := liveField("session_id", l.SessionId); v != nil {
		return v
	}
	if v := okIf(l.HolderPid >= 1, "live_session_lease", "holder_pid must be >= 1"); v != nil {
		return v
	}
	if v := okIf(l.FencingToken >= 1, "live_session_lease", "fencing_token must be >= 1"); v != nil {
		return v
	}
	return okIf(l.TtlMs >= 1000, "live_session_lease", "ttl_ms must be >= 1000")
}

func liveSessionCheck(t string, p map[string]any) *Violation {
	switch t {
	case "LiveDescriptor":
		v, err := decode[LiveDescriptor](p)
		if err != nil {
			return err
		}
		return liveDescriptor(&v)
	case "BridgeHandshakeResponse":
		v, err := decode[BridgeHandshakeResponse](p)
		if err != nil {
			return err
		}
		return liveHandshake(&v)
	case "SessionContextResponse":
		v, err := decode[SessionContextResponse](p)
		if err != nil {
			return err
		}
		return liveSessionContext(&v)
	case "LiveRecordRequest":
		v, err := decode[LiveRecordRequest](p)
		if err != nil {
			return err
		}
		return liveRecord(&v)
	case "LiveApprovalRequest":
		v, err := decode[LiveApprovalRequest](p)
		if err != nil {
			return err
		}
		return liveApproval(&v)
	case "LiveEventEnvelope":
		v, err := decode[LiveEventEnvelope](p)
		if err != nil {
			return err
		}
		return liveEvent(&v)
	case "WindowRestoreRequest":
		v, err := decode[WindowRestoreRequest](p)
		if err != nil {
			return err
		}
		return liveWindowRestore(&v)
	case "DesktopLeaseClaim":
		v, err := decode[DesktopLeaseClaim](p)
		if err != nil {
			return err
		}
		return liveLease(&v)
	default:
		return vnew("unknown_type", t)
	}
}

// ValidateLiveHandshake enforces the negotiated version window against the descriptor.
func ValidateLiveHandshake(desc *LiveDescriptor, hs *BridgeHandshakeResponse) *Violation {
	if !hs.Accepted {
		return nil
	}
	return okIf(hs.NegotiatedV >= desc.MinBridgeV && hs.NegotiatedV <= desc.MaxBridgeV,
		"live_session_versions",
		fmt.Sprintf("negotiated_v %d outside [%d, %d]", hs.NegotiatedV, desc.MinBridgeV, desc.MaxBridgeV))
}

// ValidateLiveLeaseSequence enforces strictly increasing fencing tokens per lease_id.
func ValidateLiveLeaseSequence(claims []DesktopLeaseClaim) *Violation {
	seen := map[string]uint64{}
	for i := range claims {
		c := &claims[i]
		if v := liveLease(c); v != nil {
			return v
		}
		if prev, ok := seen[c.LeaseId]; ok && c.FencingToken <= prev {
			return vnew("live_session_lease",
				fmt.Sprintf("fencing_token %d not increasing for lease %s", c.FencingToken, c.LeaseId))
		}
		seen[c.LeaseId] = c.FencingToken
	}
	return nil
}

// ValidateLiveEventSequence enforces monotonic seq per session_id.
func ValidateLiveEventSequence(events []LiveEventEnvelope) *Violation {
	seen := map[string]uint64{}
	for i := range events {
		e := &events[i]
		if v := liveEvent(e); v != nil {
			return v
		}
		if prev, ok := seen[e.SessionId]; ok && e.Seq <= prev {
			return vnew("live_session_event",
				fmt.Sprintf("seq %d not monotonic after %d for session %s", e.Seq, prev, e.SessionId))
		}
		seen[e.SessionId] = e.Seq
	}
	return nil
}

// ---------------------------------------------------------------- public API

func Validate(contract, typeName string, payload map[string]any) *Violation {
	if payload == nil {
		return vnew("payload_not_object", "payload must be a JSON object")
	}
	switch contract {
	case "steering":
		return steeringCheck(typeName, payload)
	case "acp_jsonrpc":
		return acpCheck(typeName, payload)
	case "tool_router":
		return toolRouterCheck(typeName, payload)
	case "plugins":
		return pluginsCheck(typeName, payload)
	case "desktop":
		return desktopCheck(typeName, payload)
	case "codeintel":
		return codeintelCheck(typeName, payload)
	case "memory_dag":
		return memoryDagCheck(typeName, payload)
	case "msghub_reme":
		return msghubCheck(typeName, payload)
	case "live_session":
		return liveSessionCheck(typeName, payload)
	default:
		return vnew("unknown_contract", contract)
	}
}

func ValidateEnvelope(env *Envelope) *Violation {
	return Validate(env.Contract, env.Type, env.Payload)
}

// Per-domain entry points wired into the generated registry.
func validateSteering(t string, p map[string]any) *Violation   { return steeringCheck(t, p) }
func validateAcpJsonrpc(t string, p map[string]any) *Violation { return acpCheck(t, p) }
func validateToolRouter(t string, p map[string]any) *Violation { return toolRouterCheck(t, p) }
func validatePlugins(t string, p map[string]any) *Violation    { return pluginsCheck(t, p) }
func validateDesktop(t string, p map[string]any) *Violation    { return desktopCheck(t, p) }
func validateCodeintel(t string, p map[string]any) *Violation  { return codeintelCheck(t, p) }
func validateMemoryDag(t string, p map[string]any) *Violation  { return memoryDagCheck(t, p) }
func validateMsghubReme(t string, p map[string]any) *Violation {
	return msghubCheck(t, p)
}
func validateLiveSession(t string, p map[string]any) *Violation {
	return liveSessionCheck(t, p)
}

func ValidateBytesSHA256(b []byte, expectedHex string) *Violation {
	if !hex64(expectedHex) {
		return vnew("plugins_sha256_hex", expectedHex)
	}
	sum := sha256.Sum256(b)
	got := hex.EncodeToString(sum[:])
	return okIf(got == expectedHex, "plugins_sha256_mismatch", fmt.Sprintf("expected %s, got %s", expectedHex, got))
}

func ValidateStreamSequence(events []StreamEvent) *Violation {
	var prev *StreamEvent
	for i := range events {
		ev := &events[i]
		if prev != nil {
			if prev.StreamId != ev.StreamId {
				return vnew("stream_id_mismatch", ev.StreamId)
			}
			if ev.Seq <= prev.Seq {
				return vnew("acp_stream_seq", fmt.Sprintf("seq %d after %d", ev.Seq, prev.Seq))
			}
		}
		prev = ev
	}
	return nil
}

func ValidateManifestAgainstLock(manifest *PluginManifest, lock *PluginLockfile) *Violation {
	var entry *PluginLockEntry
	for i := range lock.Plugins {
		if lock.Plugins[i].Name == manifest.Name {
			entry = &lock.Plugins[i]
			break
		}
	}
	if entry == nil {
		return vnew("plugins_lock_missing", manifest.Name)
	}
	if entry.Version != manifest.Version {
		return vnew("plugins_version_mismatch", fmt.Sprintf("manifest %s vs lock %s", manifest.Version, entry.Version))
	}
	for _, perm := range manifest.Permissions {
		found := false
		for _, ep := range entry.Permissions {
			if ep == perm {
				found = true
				break
			}
		}
		if !found {
			return vnew("plugins_permission_escalation", perm)
		}
	}
	return nil
}

// ---------------------------------------------------------------- steering

func steeringCheck(t string, p map[string]any) *Violation {
	switch t {
	case "SteeringItem":
		v, err := decode[SteeringItem](p)
		if err != nil {
			return err
		}
		return steeringItem(&v)
	case "SteeredEvent":
		v, err := decode[SteeredEvent](p)
		if err != nil {
			return err
		}
		return steeringEvent(&v)
	case "SkippedToolResult":
		v, err := decode[SkippedToolResult](p)
		if err != nil {
			return err
		}
		return steeringSkipped(&v)
	case "SteeringUserMessage":
		v, err := decode[SteeringUserMessage](p)
		if err != nil {
			return err
		}
		return steeringUserMessage(&v)
	case "SteerHttpRequest":
		v, err := decode[SteerHttpRequest](p)
		if err != nil {
			return err
		}
		return steeringHTTPRequest(&v)
	case "SteerHttpResponse":
		v, err := decode[SteerHttpResponse](p)
		if err != nil {
			return err
		}
		return steeringHTTPResponse(&v)
	}
	return vnew("unknown_type", t)
}

func steeringItem(i *SteeringItem) *Violation {
	if e := okIf(i.Id >= 1, "steering_item_id", "id must be >= 1"); e != nil {
		return e
	}
	if e := okIf(nonempty(i.Text), "steering_item_text", "text must not be empty"); e != nil {
		return e
	}
	if i.Seq != nil {
		if e := okIf(*i.Seq >= 1, "steering_item_seq", "seq must be >= 1"); e != nil {
			return e
		}
	}
	return nil
}

func steeringEvent(e *SteeredEvent) *Violation {
	if err := okIf(nonempty(e.TurnId), "steering_turn_id", "turn_id must not be empty"); err != nil {
		return err
	}
	if err := okIf(len(e.Delivered) >= 1 && len(e.Delivered) <= SteeringQueueCapacity,
		"steering_queue_capacity", fmt.Sprintf("delivered must have 1..=%d items", SteeringQueueCapacity)); err != nil {
		return err
	}
	if e.QueueDepthAfter != nil {
		if err := okIf(*e.QueueDepthAfter <= SteeringQueueCapacity, "steering_queue_depth",
			fmt.Sprintf("queue_depth_after must be <= %d", SteeringQueueCapacity)); err != nil {
			return err
		}
	}
	for i := range e.Delivered {
		if err := steeringItem(&e.Delivered[i]); err != nil {
			return err
		}
	}
	for i := 1; i < len(e.Delivered); i++ {
		a, b := e.Delivered[i-1], e.Delivered[i]
		if err := okIf(int32(a.Priority) >= int32(b.Priority), "steering_priority_ordering",
			"delivered items must be ordered by descending priority"); err != nil {
			return err
		}
		if a.Priority == b.Priority && a.Seq != nil && b.Seq != nil {
			if err := okIf(*a.Seq <= *b.Seq, "steering_priority_ordering", "equal priorities must be ordered by seq ascending"); err != nil {
				return err
			}
		}
	}
	return nil
}

func steeringSkipped(s *SkippedToolResult) *Violation {
	if err := okIf(nonempty(s.ToolCallId), "steering_skipped_pairing", "tool_call_id must not be empty"); err != nil {
		return err
	}
	if err := okIf(strings.Contains(s.Content, "[skipped]"), "steering_skipped_pairing", "content must contain the [skipped] marker"); err != nil {
		return err
	}
	if err := okIf(optNonempty(s.Name), "steering_skipped_pairing", "name must not be empty"); err != nil {
		return err
	}
	return okIf(optNonempty(s.Reason), "steering_skipped_pairing", "reason must not be empty")
}

func steeringUserMessage(m *SteeringUserMessage) *Violation {
	if err := okIf(m.LyonSteering && m.StrippedBeforeModel, "steering_user_message_stripped",
		"lyon_steering user messages must be stripped before reaching the model"); err != nil {
		return err
	}
	return okIf(nonempty(m.Text), "steering_item_text", "text must not be empty")
}

func steeringHTTPRequest(r *SteerHttpRequest) *Violation {
	if err := okIf(nonempty(r.TurnId), "steering_turn_id", "turn_id must not be empty"); err != nil {
		return err
	}
	return okIf(nonempty(r.Text), "steering_text", "text must not be empty")
}

func steeringHTTPResponse(r *SteerHttpResponse) *Violation {
	switch r.Status {
	case 200, 404, 409, 410, 422:
	default:
		return vnew("steering_http_status", fmt.Sprintf("unexpected status %d", r.Status))
	}
	if err := okIf(r.Accepted == (r.Status == 200), "steering_http_accepted", "accepted must be true exactly when status == 200"); err != nil {
		return err
	}
	if r.Status == 404 {
		if err := okIf(r.Fallback != nil && *r.Fallback == "queue_next_turn", "steering_http_fallback",
			"404 must carry fallback queue_next_turn for legacy daemons"); err != nil {
			return err
		}
	}
	if r.Accepted {
		if err := okIf(r.Error == nil, "steering_http_error", "accepted response must not carry an error"); err != nil {
			return err
		}
	} else if err := okIf(r.Error != nil && nonempty(*r.Error), "steering_http_error", "rejected response must carry a non-empty error"); err != nil {
		return err
	}
	if r.QueueDepth != nil {
		if err := okIf(*r.QueueDepth <= SteeringQueueCapacity, "steering_queue_depth",
			fmt.Sprintf("queue_depth must be <= %d", SteeringQueueCapacity)); err != nil {
			return err
		}
	}
	if r.ItemId != nil {
		if err := okIf(*r.ItemId >= 1, "steering_item_id", "item_id must be >= 1"); err != nil {
			return err
		}
	}
	return nil
}

// ---------------------------------------------------------------- acp_jsonrpc

func acpCheck(t string, p map[string]any) *Violation {
	switch t {
	case "Request":
		v, err := decode[Request](p)
		if err != nil {
			return err
		}
		return acpRequest(&v)
	case "Response":
		v, err := decode[Response](p)
		if err != nil {
			return err
		}
		return acpResponse(&v)
	case "Notification":
		v, err := decode[Notification](p)
		if err != nil {
			return err
		}
		return acpNotification(&v, p)
	case "Error":
		v, err := decode[Error](p)
		if err != nil {
			return err
		}
		return acpError(&v)
	case "StreamEvent":
		v, err := decode[StreamEvent](p)
		if err != nil {
			return err
		}
		return acpStreamEvent(&v)
	case "SubmitCommand":
		v, err := decode[SubmitCommand](p)
		if err != nil {
			return err
		}
		return acpSubmit(&v)
	case "SteerCommand":
		v, err := decode[SteerCommand](p)
		if err != nil {
			return err
		}
		return acpSteer(&v)
	case "FollowUpCommand":
		v, err := decode[FollowUpCommand](p)
		if err != nil {
			return err
		}
		return acpFollowUp(&v)
	case "ApproveCommand":
		v, err := decode[ApproveCommand](p)
		if err != nil {
			return err
		}
		return acpApprove(&v)
	case "AnswerCommand":
		v, err := decode[AnswerCommand](p)
		if err != nil {
			return err
		}
		return acpAnswer(&v)
	case "CancelCommand":
		v, err := decode[CancelCommand](p)
		if err != nil {
			return err
		}
		return acpCancel(&v)
	case "RewindCommand":
		v, err := decode[RewindCommand](p)
		if err != nil {
			return err
		}
		return acpRewind(&v)
	}
	return vnew("unknown_type", t)
}

func acpVersion(jsonrpc string) *Violation {
	return okIf(jsonrpc == "2.0", "acp_jsonrpc_version", "jsonrpc must be \"2.0\"")
}

func acpRequest(r *Request) *Violation {
	if err := acpVersion(r.Jsonrpc); err != nil {
		return err
	}
	if err := okIf(nonempty(r.Id), "acp_request_id", "id must not be empty"); err != nil {
		return err
	}
	return okIf(nonempty(r.Method), "acp_method", "method must not be empty")
}

func acpResponse(r *Response) *Violation {
	if err := acpVersion(r.Jsonrpc); err != nil {
		return err
	}
	if err := okIf(nonempty(r.Id), "acp_request_id", "id must not be empty"); err != nil {
		return err
	}
	if err := okIf((r.Result != nil) != (r.Error != nil), "acp_response_exclusive", "exactly one of result or error must be present"); err != nil {
		return err
	}
	if r.Error != nil {
		return acpError(r.Error)
	}
	return nil
}

func acpNotification(n *Notification, raw map[string]any) *Violation {
	if err := acpVersion(n.Jsonrpc); err != nil {
		return err
	}
	if err := okIf(nonempty(n.Method), "acp_method", "method must not be empty"); err != nil {
		return err
	}
	_, hasID := raw["id"]
	return okIf(!hasID, "acp_notification_id", "notifications must not carry an id")
}

func acpError(e *Error) *Violation {
	return okIf(nonempty(e.Message), "acp_error_message", "error message must not be empty")
}

func acpStreamEvent(e *StreamEvent) *Violation {
	if err := okIf(nonempty(e.StreamId), "acp_stream_id", "stream_id must not be empty"); err != nil {
		return err
	}
	if err := okIf(e.Seq >= 1, "acp_stream_seq", "seq must be >= 1"); err != nil {
		return err
	}
	return okIf(nonempty(e.Event), "acp_stream_event", "event must not be empty")
}

func acpSubmit(c *SubmitCommand) *Violation {
	if err := okIf(nonempty(c.SessionId), "acp_required_field", "session_id must not be empty"); err != nil {
		return err
	}
	if err := okIf(nonempty(c.Prompt), "acp_required_field", "prompt must not be empty"); err != nil {
		return err
	}
	return okIf(optNonempty(c.Cwd), "acp_required_field", "cwd must not be empty")
}

func acpSteer(c *SteerCommand) *Violation {
	if err := okIf(nonempty(c.SessionId), "acp_required_field", "session_id must not be empty"); err != nil {
		return err
	}
	if err := okIf(nonempty(c.TurnId), "acp_required_field", "turn_id must not be empty"); err != nil {
		return err
	}
	return okIf(nonempty(c.Text), "acp_required_field", "text must not be empty")
}

func acpFollowUp(c *FollowUpCommand) *Violation {
	if err := okIf(nonempty(c.SessionId), "acp_required_field", "session_id must not be empty"); err != nil {
		return err
	}
	return okIf(nonempty(c.Text), "acp_required_field", "text must not be empty")
}

func acpApprove(c *ApproveCommand) *Violation {
	if err := okIf(nonempty(c.SessionId), "acp_required_field", "session_id must not be empty"); err != nil {
		return err
	}
	if err := okIf(nonempty(c.RequestId), "acp_required_field", "request_id must not be empty"); err != nil {
		return err
	}
	switch c.Decision {
	case "allow", "deny", "always":
	default:
		return vnew("acp_decision", fmt.Sprintf("decision %q must be allow|deny|always", c.Decision))
	}
	return nil
}

func acpAnswer(c *AnswerCommand) *Violation {
	if err := okIf(nonempty(c.SessionId), "acp_required_field", "session_id must not be empty"); err != nil {
		return err
	}
	if err := okIf(nonempty(c.RequestId), "acp_required_field", "request_id must not be empty"); err != nil {
		return err
	}
	if err := okIf(len(c.Answers) >= 1, "acp_answers_empty", "answers must not be empty"); err != nil {
		return err
	}
	for _, a := range c.Answers {
		if err := okIf(nonempty(a), "acp_answers_empty", "answers entries must not be empty"); err != nil {
			return err
		}
	}
	return nil
}

func acpCancel(c *CancelCommand) *Violation {
	if err := okIf(nonempty(c.SessionId), "acp_required_field", "session_id must not be empty"); err != nil {
		return err
	}
	return okIf(optNonempty(c.TurnId), "acp_required_field", "turn_id must not be empty")
}

func acpRewind(c *RewindCommand) *Violation {
	if err := okIf(nonempty(c.SessionId), "acp_required_field", "session_id must not be empty"); err != nil {
		return err
	}
	return okIf(nonempty(c.NodeId), "acp_required_field", "node_id must not be empty")
}

// ---------------------------------------------------------------- tool_router

func toolRouterCheck(t string, p map[string]any) *Violation {
	switch t {
	case "ToolDescriptor":
		v, err := decode[ToolDescriptor](p)
		if err != nil {
			return err
		}
		return toolRouterDescriptor(&v)
	case "ToolRouteRequest":
		v, err := decode[ToolRouteRequest](p)
		if err != nil {
			return err
		}
		return toolRouterRequest(&v)
	case "ToolRouteResponse":
		v, err := decode[ToolRouteResponse](p)
		if err != nil {
			return err
		}
		return toolRouterResponse(&v)
	case "ProfileManifest":
		v, err := decode[ProfileManifest](p)
		if err != nil {
			return err
		}
		return toolRouterProfile(&v)
	case "EffectRegistration":
		v, err := decode[EffectRegistration](p)
		if err != nil {
			return err
		}
		return toolRouterEffect(&v)
	case "EventSourcingEnvelope":
		v, err := decode[EventSourcingEnvelope](p)
		if err != nil {
			return err
		}
		return toolRouterEvent(&v)
	}
	return vnew("unknown_type", t)
}

func toolNames(names []string) *Violation {
	for _, n := range names {
		if err := okIf(isToolName(n), "toolrouter_tool_name", n); err != nil {
			return err
		}
	}
	return okIf(unique(names), "toolrouter_duplicate_tool", "duplicate tool name")
}

func toolRouterDescriptor(d *ToolDescriptor) *Violation {
	if err := okIf(isToolName(d.Name), "toolrouter_tool_name", d.Name); err != nil {
		return err
	}
	if err := okIf(optNonempty(d.Description), "toolrouter_empty_field", "description"); err != nil {
		return err
	}
	return okIf(optNonempty(d.Plugin), "toolrouter_empty_field", "plugin")
}

func toolRouterRequest(r *ToolRouteRequest) *Violation {
	if err := okIf(nonempty(r.TurnId), "toolrouter_empty_field", "turn_id"); err != nil {
		return err
	}
	if err := okIf(nonempty(r.Intent), "toolrouter_empty_field", "intent"); err != nil {
		return err
	}
	if err := okIf(len(r.CandidateTools) >= 1 && len(r.CandidateTools) <= 64, "toolrouter_candidates_bounds", "candidate_tools must have 1..=64 entries"); err != nil {
		return err
	}
	if err := toolNames(r.CandidateTools); err != nil {
		return err
	}
	if r.ActiveToolsCap != nil {
		if err := okIf(*r.ActiveToolsCap >= ActiveToolsMin && *r.ActiveToolsCap <= ActiveToolsMax, "toolrouter_cap", "active_tools_cap must be 1..=15"); err != nil {
			return err
		}
	}
	if r.ProfileLayers != nil {
		if err := okIf(unique(r.ProfileLayers), "toolrouter_duplicate_layer", "duplicate profile layer"); err != nil {
			return err
		}
	}
	return nil
}

func toolRouterResponse(r *ToolRouteResponse) *Violation {
	if err := okIf(nonempty(r.TurnId), "toolrouter_empty_field", "turn_id"); err != nil {
		return err
	}
	if err := okIf(len(r.ActiveTools) >= ActiveToolsMin && len(r.ActiveTools) <= ActiveToolsMax, "toolrouter_active_tools_bounds", "active_tools must have 1..=15 entries"); err != nil {
		return err
	}
	if err := toolNames(r.ActiveTools); err != nil {
		return err
	}
	if err := okIf(len(r.Clusters) >= 1 && len(r.Clusters) <= 8, "toolrouter_clusters_bounds", "clusters must have 1..=8 entries"); err != nil {
		return err
	}
	if err := okIf(unique(r.Clusters), "toolrouter_duplicate_cluster", "duplicate cluster"); err != nil {
		return err
	}
	if r.DeniedTools != nil {
		if err := toolNames(r.DeniedTools); err != nil {
			return err
		}
		for _, d := range r.DeniedTools {
			for _, a := range r.ActiveTools {
				if err := okIf(d != a, "toolrouter_denied_overlap", d); err != nil {
					return err
				}
			}
		}
	}
	if r.LayersApplied != nil {
		if err := okIf(unique(r.LayersApplied), "toolrouter_duplicate_layer", "duplicate profile layer"); err != nil {
			return err
		}
	}
	return nil
}

func toolRouterProfile(p *ProfileManifest) *Violation {
	if p.MaxActiveTools != nil {
		if err := okIf(*p.MaxActiveTools >= ActiveToolsMin && *p.MaxActiveTools <= ActiveToolsMax, "toolrouter_profile_max", "max_active_tools must be 1..=15"); err != nil {
			return err
		}
	}
	if err := toolNames(p.AllowTools); err != nil {
		return err
	}
	if err := toolNames(p.DenyTools); err != nil {
		return err
	}
	if err := okIf(optNonempty(p.OrgId), "toolrouter_empty_field", "org_id"); err != nil {
		return err
	}
	if err := okIf(optNonempty(p.Version), "toolrouter_empty_field", "version"); err != nil {
		return err
	}
	for _, role := range p.RbacRoles {
		if err := okIf(nonempty(role), "toolrouter_empty_field", "rbac_roles entries must not be empty"); err != nil {
			return err
		}
	}
	return nil
}

func toolRouterEffect(e *EffectRegistration) *Violation {
	if err := okIf(nonempty(e.EffectId), "toolrouter_empty_field", "effect_id"); err != nil {
		return err
	}
	if err := okIf(nonempty(e.TurnId), "toolrouter_empty_field", "turn_id"); err != nil {
		return err
	}
	if err := okIf(nonempty(e.ReleaseFn), "toolrouter_empty_field", "release_fn"); err != nil {
		return err
	}
	switch e.Kind {
	case "process", "temp_file", "browser_tab", "daemon", "overlay", "virtual_desktop", "relay_lease":
	default:
		return vnew("toolrouter_effect_kind", e.Kind)
	}
	if e.ToolName != nil {
		if err := okIf(isToolName(*e.ToolName), "toolrouter_tool_name", *e.ToolName); err != nil {
			return err
		}
	}
	if e.Released != nil && *e.Released {
		if err := okIf(e.ResidueCheck != nil && nonempty(*e.ResidueCheck), "toolrouter_zero_residue", "released effects must carry a non-empty residue_check"); err != nil {
			return err
		}
	}
	return okIf(optNonempty(e.ResidueCheck), "toolrouter_empty_field", "residue_check")
}

func toolRouterEvent(e *EventSourcingEnvelope) *Violation {
	if err := okIf(nonempty(e.StreamId), "toolrouter_empty_field", "stream_id"); err != nil {
		return err
	}
	if err := okIf(nonempty(e.EventType), "toolrouter_empty_field", "event_type"); err != nil {
		return err
	}
	if err := okIf(e.Seq >= 1, "toolrouter_event_seq", "seq must be >= 1"); err != nil {
		return err
	}
	if err := okIf(hex64(e.PrevHash), "toolrouter_event_hash", "prev_hash must be 64 lowercase hex chars"); err != nil {
		return err
	}
	if err := okIf(hex64(e.EventHash), "toolrouter_event_hash", "event_hash must be 64 lowercase hex chars"); err != nil {
		return err
	}
	return okIf(e.EventHash != e.PrevHash, "toolrouter_event_hash_chain", "event_hash must differ from prev_hash")
}

// ---------------------------------------------------------------- plugins

var pluginPermissions = map[string]bool{
	"fs_read": true, "fs_write": true, "net": true, "spawn": true,
	"ui": true, "clipboard": true, "env_read": true, "secrets": true,
}

func pluginPermissionsValid(perms []string) *Violation {
	for _, p := range perms {
		if err := okIf(pluginPermissions[p], "plugins_permission", p); err != nil {
			return err
		}
	}
	return okIf(unique(perms), "plugins_permission_duplicate", "duplicate permission")
}

func pluginsCheck(t string, p map[string]any) *Violation {
	switch t {
	case "PluginManifest":
		v, err := decode[PluginManifest](p)
		if err != nil {
			return err
		}
		return pluginsManifest(&v)
	case "PluginCapability":
		v, err := decode[PluginCapability](p)
		if err != nil {
			return err
		}
		return pluginsCapability(&v)
	case "PluginLockEntry":
		v, err := decode[PluginLockEntry](p)
		if err != nil {
			return err
		}
		return pluginsLockEntry(&v)
	case "PluginLockfile":
		v, err := decode[PluginLockfile](p)
		if err != nil {
			return err
		}
		return pluginsLockfile(&v)
	case "PluginRpcHandshake":
		v, err := decode[PluginRpcHandshake](p)
		if err != nil {
			return err
		}
		return pluginsHandshake(&v)
	case "PluginToolInvoke":
		v, err := decode[PluginToolInvoke](p)
		if err != nil {
			return err
		}
		return pluginsInvoke(&v)
	}
	return vnew("unknown_type", t)
}

func pluginsCapability(c *PluginCapability) *Violation {
	switch c.Kind {
	case "register_tool", "on_context_build", "on_before_tool", "on_after_tool", "on_steer", "on_compact", "register_ui_widget":
	default:
		return vnew("plugins_capability_kind", c.Kind)
	}
	if c.Kind == "register_tool" {
		if err := okIf(c.ToolName != nil && isToolName(*c.ToolName), "plugins_register_tool_missing_name", "register_tool requires a valid tool_name"); err != nil {
			return err
		}
	}
	if c.Kind == "register_ui_widget" {
		if err := okIf(c.WidgetId != nil && nonempty(*c.WidgetId), "plugins_register_ui_widget_missing_id", "register_ui_widget requires widget_id"); err != nil {
			return err
		}
	}
	if c.ToolName != nil {
		if err := okIf(isToolName(*c.ToolName), "plugins_tool_name", *c.ToolName); err != nil {
			return err
		}
	}
	if err := okIf(optNonempty(c.WidgetId), "plugins_empty_field", "widget_id"); err != nil {
		return err
	}
	if err := okIf(optNonempty(c.ToolDescription), "plugins_empty_field", "tool_description"); err != nil {
		return err
	}
	if c.HookPriority != nil {
		if err := okIf(*c.HookPriority <= 1000, "plugins_hook_priority", "hook_priority must be 0..=1000"); err != nil {
			return err
		}
	}
	return nil
}

func pluginsManifest(m *PluginManifest) *Violation {
	if err := okIf(isPluginName(m.Name), "plugins_name", m.Name); err != nil {
		return err
	}
	if err := okIf(isSemver(m.Version), "plugins_version", m.Version); err != nil {
		return err
	}
	if err := okIf(len(m.Capabilities) >= 1, "plugins_capabilities_empty", "capabilities must not be empty"); err != nil {
		return err
	}
	if err := okIf(optNonempty(m.Entrypoint), "plugins_empty_field", "entrypoint"); err != nil {
		return err
	}
	for i := range m.Capabilities {
		if err := pluginsCapability(&m.Capabilities[i]); err != nil {
			return err
		}
	}
	if m.Permissions != nil {
		return pluginPermissionsValid(m.Permissions)
	}
	return nil
}

func pluginsLockEntry(e *PluginLockEntry) *Violation {
	if err := okIf(isPluginName(e.Name), "plugins_name", e.Name); err != nil {
		return err
	}
	if err := okIf(isSemver(e.Version), "plugins_version", e.Version); err != nil {
		return err
	}
	if err := okIf(hex64(e.Sha256), "plugins_sha256_hex", e.Sha256); err != nil {
		return err
	}
	if err := okIf(hex40(e.GitCommit), "plugins_git_commit", e.GitCommit); err != nil {
		return err
	}
	if err := pluginPermissionsValid(e.Permissions); err != nil {
		return err
	}
	return okIf(optNonempty(e.SourceUrl), "plugins_empty_field", "source_url")
}

func pluginsLockfile(l *PluginLockfile) *Violation {
	if err := okIf(l.LockfileVersion >= 1, "plugins_lock_version", "lockfile_version must be >= 1"); err != nil {
		return err
	}
	if err := okIf(len(l.Plugins) >= 1, "plugins_lock_empty", "plugins must not be empty"); err != nil {
		return err
	}
	names := make([]string, 0, len(l.Plugins))
	for i := range l.Plugins {
		if err := pluginsLockEntry(&l.Plugins[i]); err != nil {
			return err
		}
		names = append(names, l.Plugins[i].Name)
	}
	return okIf(unique(names), "plugins_lock_unique", "duplicate plugin name in lockfile")
}

func pluginsHandshake(h *PluginRpcHandshake) *Violation {
	if err := okIf(h.ProtocolVersion >= 1, "plugins_handshake_version", "protocol_version >= 1"); err != nil {
		return err
	}
	if h.HostPid != nil {
		if err := okIf(*h.HostPid >= 1, "plugins_pid", "host_pid must be >= 1"); err != nil {
			return err
		}
	}
	if h.PluginPid != nil {
		if err := okIf(*h.PluginPid >= 1, "plugins_pid", "plugin_pid must be >= 1"); err != nil {
			return err
		}
	}
	return pluginsManifest(&h.Manifest)
}

func pluginsInvoke(i *PluginToolInvoke) *Violation {
	if err := okIf(nonempty(i.RequestId), "plugins_empty_field", "request_id"); err != nil {
		return err
	}
	if err := okIf(isToolName(i.ToolName), "plugins_tool_name", i.ToolName); err != nil {
		return err
	}
	if i.TimeoutMs != nil {
		if err := okIf(*i.TimeoutMs >= 1 && *i.TimeoutMs <= 600000, "plugins_timeout_bounds", "timeout_ms must be 1..=600000"); err != nil {
			return err
		}
	}
	if i.Ok == nil {
		return nil
	}
	if *i.Ok {
		if err := okIf(i.Result != nil, "plugins_invoke_ok_missing_result", "ok=true requires result"); err != nil {
			return err
		}
		return okIf(i.Error == nil || *i.Error == "", "plugins_invoke_err_missing_error", "ok=true must not carry an error")
	}
	if err := okIf(i.Result == nil, "plugins_invoke_ok_missing_result", "ok=false must not carry a result"); err != nil {
		return err
	}
	return okIf(i.Error != nil && nonempty(*i.Error), "plugins_invoke_err_missing_error", "ok=false requires a non-empty error")
}

// ---------------------------------------------------------------- desktop

func desktopCheck(t string, p map[string]any) *Violation {
	switch t {
	case "Rect":
		v, err := decode[Rect](p)
		if err != nil {
			return err
		}
		return desktopRect(&v)
	case "Point":
		v, err := decode[Point](p)
		if err != nil {
			return err
		}
		return desktopPoint(&v)
	case "SurfaceInfo":
		v, err := decode[SurfaceInfo](p)
		if err != nil {
			return err
		}
		return desktopSurface(&v)
	case "UiNode":
		v, err := decode[UiNode](p)
		if err != nil {
			return err
		}
		return desktopNode(&v)
	case "UiSnapshot":
		v, err := decode[UiSnapshot](p)
		if err != nil {
			return err
		}
		return desktopSnapshot(&v)
	case "DeltaFrame":
		v, err := decode[DeltaFrame](p)
		if err != nil {
			return err
		}
		return desktopDelta(&v)
	case "AxDiffEntry":
		v, err := decode[AxDiffEntry](p)
		if err != nil {
			return err
		}
		return desktopAxEntry(&v)
	case "ActionSpec":
		v, err := decode[ActionSpec](p)
		if err != nil {
			return err
		}
		return desktopAction(&v)
	case "WatchAndActSpec":
		// Required fields are checked on the raw map so a missing `id` /
		// `timeout_ms` yields the same domain codes as an empty `id` or an
		// out-of-window timeout instead of a generic parse error (Rust parity).
		id, _ := p["id"].(string)
		if err := okIf(nonempty(id), "desktop_watch_id", "id is required and must not be empty"); err != nil {
			return err
		}
		if err := okIf(watchTimeoutOK(p["timeout_ms"]), "desktop_watch_timeout", "timeout_ms is required and must be an integer in [50, 15000]"); err != nil {
			return err
		}
		v, err := decode[WatchAndActSpec](p)
		if err != nil {
			return err
		}
		return desktopWatchAndAct(&v)
	case "MacroSpec":
		v, err := decode[MacroSpec](p)
		if err != nil {
			return err
		}
		return desktopMacro(&v)
	case "VerifyRule":
		v, err := decode[VerifyRule](p)
		if err != nil {
			return err
		}
		return desktopVerify(&v)
	case "ActionReceipt":
		v, err := decode[ActionReceipt](p)
		if err != nil {
			return err
		}
		return desktopReceipt(&v)
	case "PromptInjectionGuard":
		v, err := decode[PromptInjectionGuard](p)
		if err != nil {
			return err
		}
		return desktopGuard(&v)
	case "OverlayConfig":
		v, err := decode[OverlayConfig](p)
		if err != nil {
			return err
		}
		return desktopOverlay(&v)
	case "UiaAccessStatus":
		v, err := decode[UiaAccessStatus](p)
		if err != nil {
			return err
		}
		return desktopUia(&v)
	case "RelayFrame":
		v, err := decode[RelayFrame](p)
		if err != nil {
			return err
		}
		return desktopRelay(&v)
	case "DuplexFrame":
		v, err := decode[DuplexFrame](p)
		if err != nil {
			return err
		}
		return desktopDuplex(&v)
	}
	return vnew("unknown_type", t)
}

func desktopRect(r *Rect) *Violation {
	if err := okIf(r.W > 0 && r.H > 0 && r.Scale > 0, "desktop_rect", "w, h and scale must be > 0"); err != nil {
		return err
	}
	if r.LogicalX != nil {
		if err := okIf(*r.LogicalX >= 0, "desktop_rect", "logical_x must be >= 0"); err != nil {
			return err
		}
	}
	if r.LogicalY != nil {
		if err := okIf(*r.LogicalY >= 0, "desktop_rect", "logical_y must be >= 0"); err != nil {
			return err
		}
	}
	return nil
}

// watchTimeoutOK mirrors Rust's `Value::as_i64()`: only an integral number in
// [50, 15000] passes, so floats and strings are rejected identically.
func watchTimeoutOK(v any) bool {
	var f float64
	switch n := v.(type) {
	case float64:
		f = n
	case int:
		f = float64(n)
	case int64:
		f = float64(n)
	case json.Number:
		parsed, err := n.Float64()
		if err != nil {
			return false
		}
		f = parsed
	default:
		return false
	}
	return float64(int64(f)) == f && f >= 50 && f <= 15000
}

func coordOK(v int32, what string) *Violation {
	if v < -32768 || v > 32768 {
		return vnew("desktop_coords", fmt.Sprintf("%s=%d outside [-32768, 32768]", what, v))
	}
	return nil
}

func desktopPoint(p *Point) *Violation {
	if err := coordOK(p.X, "x"); err != nil {
		return err
	}
	if err := coordOK(p.Y, "y"); err != nil {
		return err
	}
	if p.Button != nil {
		switch *p.Button {
		case "left", "right", "middle":
		default:
			return vnew("desktop_point_button", *p.Button)
		}
	}
	return nil
}

func desktopWatchAndAct(w *WatchAndActSpec) *Violation {
	if err := okIf(nonempty(w.Id), "desktop_watch_id", "id must not be empty"); err != nil {
		return err
	}
	if err := okIf(w.TimeoutMs >= 50 && w.TimeoutMs <= 15000, "desktop_watch_timeout", fmt.Sprintf("timeout_ms=%d outside [50, 15000]", w.TimeoutMs)); err != nil {
		return err
	}
	if err := okIf(optNonempty(w.Surface), "desktop_empty_field", "surface"); err != nil {
		return err
	}
	if err := okIf(optNonempty(w.ExpectText), "desktop_empty_field", "expect_text"); err != nil {
		return err
	}
	if err := okIf(optNonempty(w.ExpectRole), "desktop_empty_field", "expect_role"); err != nil {
		return err
	}
	if err := okIf(optNonempty(w.Provenance), "desktop_empty_field", "provenance"); err != nil {
		return err
	}
	if w.Provenance != nil {
		switch *w.Provenance {
		case "user_voice", "user_text", "model_proposed", "screen_untrusted":
		default:
			return vnew("desktop_watch_provenance", *w.Provenance)
		}
	}
	if w.ThenAction != nil {
		return desktopAction(w.ThenAction)
	}
	return nil
}

func desktopSurface(s *SurfaceInfo) *Violation {
	if err := okIf(isSurfaceID(s.SurfaceId), "desktop_surface_id", s.SurfaceId); err != nil {
		return err
	}
	switch s.Kind {
	case "window", "display", "virtual_desktop", "overlay":
	default:
		return vnew("desktop_surface_kind", s.Kind)
	}
	if err := okIf(nonempty(s.Title), "desktop_surface_title", "title must not be empty"); err != nil {
		return err
	}
	return desktopRect(&s.Rect)
}

func desktopNode(n *UiNode) *Violation {
	if err := okIf(isRefID(n.RefId), "desktop_refid", n.RefId); err != nil {
		return err
	}
	if err := okIf(nonempty(n.Role), "desktop_node_role", "role must not be empty"); err != nil {
		return err
	}
	if n.Rect != nil {
		if err := desktopRect(n.Rect); err != nil {
			return err
		}
	}
	for i := range n.Children {
		if err := desktopNode(&n.Children[i]); err != nil {
			return err
		}
	}
	return nil
}

func findRef(n *UiNode, ref string) bool {
	if n.RefId == ref {
		return true
	}
	for i := range n.Children {
		if findRef(&n.Children[i], ref) {
			return true
		}
	}
	return false
}

func desktopSnapshot(s *UiSnapshot) *Violation {
	if err := okIf(nonempty(s.SnapshotId), "desktop_snapshot_id", "snapshot_id must not be empty"); err != nil {
		return err
	}
	if err := okIf(isSurfaceID(s.SurfaceId), "desktop_surface_id", s.SurfaceId); err != nil {
		return err
	}
	switch s.Mode {
	case "skeleton", "drill":
	default:
		return vnew("desktop_snapshot_mode", s.Mode)
	}
	if s.NodeCount != nil {
		if err := okIf(*s.NodeCount >= 1, "desktop_snapshot_node_count", "node_count must be >= 1"); err != nil {
			return err
		}
	}
	if err := desktopNode(&s.Root); err != nil {
		return err
	}
	if s.Mode == "drill" {
		if s.RefId == nil {
			return vnew("desktop_drill_ref", "drill snapshot requires ref_id")
		}
		if err := okIf(isRefID(*s.RefId), "desktop_refid", *s.RefId); err != nil {
			return err
		}
		return okIf(findRef(&s.Root, *s.RefId), "desktop_drill_ref", "drill ref_id must exist in the snapshot tree")
	}
	if s.RefId != nil {
		return vnew("desktop_skeleton_ref", "skeleton snapshot must not carry ref_id")
	}
	return nil
}

func desktopAxEntry(a *AxDiffEntry) *Violation {
	if err := okIf(isRefID(a.RefId), "desktop_refid", a.RefId); err != nil {
		return err
	}
	switch a.Op {
	case "add", "remove", "update", "reorder", "focus":
	default:
		return vnew("desktop_ax_op", a.Op)
	}
	if err := okIf(optNonempty(a.Role), "desktop_empty_field", "role"); err != nil {
		return err
	}
	if err := okIf(optNonempty(a.Name), "desktop_empty_field", "name"); err != nil {
		return err
	}
	return nil
}

func desktopDelta(d *DeltaFrame) *Violation {
	if err := okIf(isSurfaceID(d.SurfaceId), "desktop_surface_id", d.SurfaceId); err != nil {
		return err
	}
	if err := okIf(nonempty(d.PrevSnapshotId), "desktop_snapshot_id", "prev_snapshot_id"); err != nil {
		return err
	}
	if err := okIf(nonempty(d.SnapshotId), "desktop_snapshot_id", "snapshot_id"); err != nil {
		return err
	}
	if err := okIf(d.PrevSnapshotId != d.SnapshotId, "desktop_delta_snapshot_same", "snapshot_id must differ from prev_snapshot_id"); err != nil {
		return err
	}
	for i := range d.DirtyRects {
		if err := desktopRect(&d.DirtyRects[i]); err != nil {
			return err
		}
	}
	for i := range d.AxDiff {
		if err := desktopAxEntry(&d.AxDiff[i]); err != nil {
			return err
		}
	}
	empty := len(d.DirtyRects) == 0 && len(d.AxDiff) == 0
	return okIf(empty == d.ZeroFrame, "desktop_zero_frame", "zero_frame must be true exactly when there are no dirty rects and no AX diff")
}

func actionNeedsTarget(prim string) bool {
	switch prim {
	case "invoke", "set_value", "toggle", "click", "hold", "drag_path", "hover_cascade", "context_menu", "virtual_scroll_find", "watch_and_act":
		return true
	}
	return false
}

var actionPrimitives = map[string]bool{
	"observe": true, "move": true, "down": true, "up": true, "click": true, "scroll": true,
	"keyDown": true, "keyUp": true, "text": true, "type_text": true, "wait": true, "release": true,
	"invoke": true, "set_value": true, "toggle": true, "hold": true, "drag_path": true,
	"hover_cascade": true, "context_menu": true, "virtual_scroll_find": true,
	"native_file_dialog": true, "watch_and_act": true, "hotkey": true,
}

func desktopAction(a *ActionSpec) *Violation {
	if err := okIf(actionPrimitives[a.Primitive], "desktop_action_primitive", a.Primitive); err != nil {
		return err
	}
	if a.RefId != nil {
		if err := okIf(isRefID(*a.RefId), "desktop_refid", *a.RefId); err != nil {
			return err
		}
	}
	if a.SurfaceId != nil {
		if err := okIf(isSurfaceID(*a.SurfaceId), "desktop_surface_id", *a.SurfaceId); err != nil {
			return err
		}
	}
	if err := okIf(optNonempty(a.SnapshotId), "desktop_snapshot_id", "snapshot_id"); err != nil {
		return err
	}
	if a.Point != nil {
		if err := desktopPoint(a.Point); err != nil {
			return err
		}
	}
	for _, c := range []struct {
		v *int32
		n string
	}{{a.X, "x"}, {a.Y, "y"}, {a.Dx, "dx"}, {a.Dy, "dy"}} {
		if c.v != nil {
			if err := coordOK(*c.v, c.n); err != nil {
				return err
			}
		}
	}
	if a.MonitorId != nil {
		if err := okIf(*a.MonitorId >= 1 && *a.MonitorId <= 64, "desktop_monitor_id", fmt.Sprintf("monitor_id=%d outside 1..64", *a.MonitorId)); err != nil {
			return err
		}
	}
	if a.ApprovalNonce != nil {
		n := len([]rune(*a.ApprovalNonce))
		if err := okIf(n >= 16 && n <= 128, "desktop_approval_nonce", "approval_nonce must be 16..128 chars"); err != nil {
			return err
		}
	}
	if a.ExpectedTargetHash != nil {
		if err := okIf(hex64(*a.ExpectedTargetHash), "desktop_target_hash", *a.ExpectedTargetHash); err != nil {
			return err
		}
	}
	for i := range a.Path {
		if err := desktopPoint(&a.Path[i]); err != nil {
			return err
		}
	}
	if actionNeedsTarget(a.Primitive) {
		if err := okIf(a.RefId != nil || a.Point != nil, "desktop_action_target", "ref_id or point required for this primitive"); err != nil {
			return err
		}
	}
	switch a.Primitive {
	case "drag_path":
		if err := okIf(len(a.Path) >= 2, "desktop_action_path", "drag_path needs >= 2 path points"); err != nil {
			return err
		}
	case "type_text":
		if err := okIf(a.Text != nil && nonempty(*a.Text), "desktop_action_text", "type_text needs text"); err != nil {
			return err
		}
	case "hotkey":
		if err := okIf(a.Hotkey != nil && nonempty(*a.Hotkey), "desktop_action_hotkey", "hotkey needs hotkey"); err != nil {
			return err
		}
	case "native_file_dialog":
		if err := okIf(a.FilePath != nil && nonempty(*a.FilePath), "desktop_action_file_path", "native_file_dialog needs file_path"); err != nil {
			return err
		}
	case "set_value":
		if err := okIf(a.Value != nil, "desktop_action_value", "set_value needs value"); err != nil {
			return err
		}
	case "watch_and_act":
		if err := okIf(a.Watch != nil, "desktop_action_watch", "watch_and_act needs watch"); err != nil {
			return err
		}
	}
	if a.Text != nil {
		if err := okIf(nonempty(*a.Text), "desktop_action_text", "text must not be empty"); err != nil {
			return err
		}
	}
	if err := okIf(optNonempty(a.Hotkey), "desktop_action_hotkey", "hotkey"); err != nil {
		return err
	}
	if err := okIf(optNonempty(a.FilePath), "desktop_action_file_path", "file_path"); err != nil {
		return err
	}
	return nil
}

func desktopMacro(m *MacroSpec) *Violation {
	if err := okIf(nonempty(m.MacroId), "desktop_macro_id", "macro_id"); err != nil {
		return err
	}
	if err := okIf(optNonempty(m.Name), "desktop_empty_field", "name"); err != nil {
		return err
	}
	if err := okIf(len(m.Steps) >= 1, "desktop_macro_steps", "steps must not be empty"); err != nil {
		return err
	}
	for i := range m.Steps {
		if err := desktopAction(&m.Steps[i]); err != nil {
			return err
		}
	}
	if m.TimeoutMs != nil {
		if err := okIf(*m.TimeoutMs >= 1, "desktop_macro_timeout", "timeout_ms must be >= 1"); err != nil {
			return err
		}
	}
	return desktopVerify(&m.Verify)
}

func desktopVerify(v *VerifyRule) *Violation {
	switch v.Kind {
	case "node_exists", "node_gone", "value_equals", "value_contains", "rect_contains_point", "window_title_contains", "image_match", "ax_event":
	default:
		return vnew("desktop_verify_kind", v.Kind)
	}
	if v.RefId != nil {
		if err := okIf(isRefID(*v.RefId), "desktop_refid", *v.RefId); err != nil {
			return err
		}
	}
	switch v.Kind {
	case "node_exists", "node_gone", "value_equals", "value_contains":
		if err := okIf(v.RefId != nil, "desktop_verify_ref", "ref_id required for this rule"); err != nil {
			return err
		}
	}
	if v.TimeoutMs != nil {
		if err := okIf(*v.TimeoutMs >= 1, "desktop_verify_timeout", "timeout_ms must be >= 1"); err != nil {
			return err
		}
	}
	if v.RetryIntervalMs != nil {
		if err := okIf(*v.RetryIntervalMs >= 1, "desktop_verify_timeout", "retry_interval_ms must be >= 1"); err != nil {
			return err
		}
	}
	return nil
}

func desktopReceipt(r *ActionReceipt) *Violation {
	if err := okIf(nonempty(r.ActionId), "desktop_receipt_action_id", "action_id"); err != nil {
		return err
	}
	if r.StaleRef && r.Verified {
		return vnew("desktop_receipt_stale_verified", "stale_ref receipts must not be verified")
	}
	if err := okIf(r.LatencyMs >= 0 && r.MicroVerifyMs >= 0, "desktop_receipt_latency", "latency_ms and micro_verify_ms must be >= 0"); err != nil {
		return err
	}
	if r.RefId != nil {
		if err := okIf(isRefID(*r.RefId), "desktop_refid", *r.RefId); err != nil {
			return err
		}
	}
	if err := okIf(optNonempty(r.SnapshotId), "desktop_snapshot_id", "snapshot_id"); err != nil {
		return err
	}
	if err := okIf(optNonempty(r.PostSnapshotId), "desktop_snapshot_id", "post_snapshot_id"); err != nil {
		return err
	}
	if !r.Ok {
		if err := okIf(r.Error != nil && nonempty(*r.Error), "desktop_receipt_error", "failed receipt must carry a non-empty error"); err != nil {
			return err
		}
	}
	return okIf(optNonempty(r.Error), "desktop_receipt_error", "error must not be empty")
}

func desktopGuard(g *PromptInjectionGuard) *Violation {
	if !ValidRiskLevel(g.Risk) {
		return vnew("deserialize", fmt.Sprintf("invalid RiskLevel: %q", g.Risk))
	}
	if !ValidIntentProvenance(g.IntentProvenance) {
		return vnew("deserialize", fmt.Sprintf("invalid IntentProvenance: %q", g.IntentProvenance))
	}
	// Fail closed: any irreversible_commit with non-user_direct provenance must be blocked unless explicitly user_confirmed.
	untrusted := g.Risk == RiskLevelIrreversibleCommit && g.IntentProvenance != IntentProvenanceUserDirect
	if untrusted && !(g.UserConfirmed != nil && *g.UserConfirmed) {
		if err := okIf(g.Blocked, "desktop_injection_blocked", "irreversible_commit + untrusted provenance must be blocked unless user_confirmed"); err != nil {
			return err
		}
	}
	if g.Blocked {
		if err := okIf(g.Reason != nil && nonempty(*g.Reason), "desktop_blocked_reason", "blocked guard must carry a non-empty reason"); err != nil {
			return err
		}
	}
	if err := okIf(optNonempty(g.Reason), "desktop_blocked_reason", "reason must not be empty"); err != nil {
		return err
	}
	return okIf(optNonempty(g.ActionId), "desktop_empty_field", "action_id")
}

func desktopOverlay(o *OverlayConfig) *Violation {
	if err := okIf(nonempty(o.OverlayId), "desktop_empty_field", "overlay_id"); err != nil {
		return err
	}
	if err := okIf(o.ExcludeFromCapture && o.ClickThrough, "desktop_overlay_capture", "exclude_from_capture and click_through must both be true"); err != nil {
		return err
	}
	if o.Opacity != nil {
		if err := okIf(*o.Opacity >= 0 && *o.Opacity <= 1, "desktop_overlay_opacity", "opacity in 0..=1"); err != nil {
			return err
		}
	}
	if o.Rect != nil {
		return desktopRect(o.Rect)
	}
	return nil
}

func desktopUia(u *UiaAccessStatus) *Violation {
	if err := okIf(optNonempty(u.Detail), "desktop_empty_field", "detail"); err != nil {
		return err
	}
	if u.Backend != nil {
		switch *u.Backend {
		case "uia", "at_spi", "ax", "none":
		default:
			return vnew("desktop_uia_backend", *u.Backend)
		}
	}
	return nil
}

func desktopRelay(r *RelayFrame) *Violation {
	for _, f := range []struct{ v, name string }{{r.NodeId, "node_id"}, {r.TenantId, "tenant_id"}, {r.LeaseId, "lease_id"}} {
		if err := okIf(nonempty(f.v), "desktop_relay_field", f.name); err != nil {
			return err
		}
	}
	if err := okIf(r.Transport == "wss" || r.Transport == "quic", "desktop_relay_transport", r.Transport); err != nil {
		return err
	}
	switch r.Kind {
	case "hello", "lease_request", "lease_grant", "frame_delta", "action", "receipt", "ping", "pong", "close":
	default:
		return vnew("desktop_relay_kind", r.Kind)
	}
	return nil
}

func desktopDuplex(d *DuplexFrame) *Violation {
	if err := okIf(nonempty(d.SessionId), "desktop_empty_field", "session_id"); err != nil {
		return err
	}
	if err := okIf(d.FpsBudget <= 4, "desktop_duplex_fps", "fps_budget must be 0..=4"); err != nil {
		return err
	}
	return okIf(d.BargeInCancelMs <= 2000, "desktop_duplex_barge", "barge_in_cancel_ms must be 0..=2000")
}

// ---------------------------------------------------------------- codeintel

func codeintelCheck(t string, p map[string]any) *Violation {
	switch t {
	case "LspPosition":
		return nil
	case "LspRange":
		v, err := decode[LspRange](p)
		if err != nil {
			return err
		}
		return codeintelRange(&v)
	case "LspLocation":
		v, err := decode[LspLocation](p)
		if err != nil {
			return err
		}
		return codeintelLocation(&v)
	case "LspDiagnostic":
		v, err := decode[LspDiagnostic](p)
		if err != nil {
			return err
		}
		return codeintelDiagnostic(&v)
	case "SymbolInfo":
		v, err := decode[SymbolInfo](p)
		if err != nil {
			return err
		}
		return codeintelSymbol(&v)
	case "CodeIntelRequest":
		v, err := decode[CodeIntelRequest](p)
		if err != nil {
			return err
		}
		return codeintelRequest(&v)
	case "CodeIntelResponse":
		v, err := decode[CodeIntelResponse](p)
		if err != nil {
			return err
		}
		return codeintelResponse(&v)
	case "RepoMapRequest":
		v, err := decode[RepoMapRequest](p)
		if err != nil {
			return err
		}
		return codeintelRepoMapRequest(&v)
	case "RepoMapResponse":
		v, err := decode[RepoMapResponse](p)
		if err != nil {
			return err
		}
		return codeintelRepoMapResponse(&v)
	case "AstEditSpec":
		v, err := decode[AstEditSpec](p)
		if err != nil {
			return err
		}
		return codeintelAstEdit(&v)
	}
	return vnew("unknown_type", t)
}

func codeintelRange(r *LspRange) *Violation {
	s := [2]uint32{r.Start.Line, r.Start.Character}
	e := [2]uint32{r.End.Line, r.End.Character}
	ok := s[0] < e[0] || (s[0] == e[0] && s[1] <= e[1])
	return okIf(ok, "codeintel_range_order", "start must be <= end")
}

func codeintelLocation(l *LspLocation) *Violation {
	if err := okIf(isFileURI(l.Uri), "codeintel_uri", l.Uri); err != nil {
		return err
	}
	return codeintelRange(&l.Range)
}

func codeintelDiagnostic(d *LspDiagnostic) *Violation {
	if err := codeintelRange(&d.Range); err != nil {
		return err
	}
	if err := okIf(d.Severity >= 1 && d.Severity <= 4, "codeintel_severity", "severity must be 1..=4"); err != nil {
		return err
	}
	if err := okIf(nonempty(d.Message), "codeintel_message", "message must not be empty"); err != nil {
		return err
	}
	if d.Uri != nil {
		if err := okIf(isFileURI(*d.Uri), "codeintel_uri", *d.Uri); err != nil {
			return err
		}
	}
	if d.CodeDescriptionHref != nil {
		if err := okIf(isFileURI(*d.CodeDescriptionHref), "codeintel_uri", *d.CodeDescriptionHref); err != nil {
			return err
		}
	}
	return okIf(optNonempty(d.Source), "codeintel_empty_field", "source")
}

func codeintelSymbol(s *SymbolInfo) *Violation {
	if err := okIf(nonempty(s.Name), "codeintel_symbol_name", "name must not be empty"); err != nil {
		return err
	}
	if err := codeintelLocation(&s.Location); err != nil {
		return err
	}
	return okIf(optNonempty(s.Detail), "codeintel_empty_field", "detail")
}

func codeintelRequest(r *CodeIntelRequest) *Violation {
	if err := codeintelLocation(&r.Location); err != nil {
		return err
	}
	if r.DiagnosticsBudgetMs != nil {
		if err := okIf(*r.DiagnosticsBudgetMs >= 1 && *r.DiagnosticsBudgetMs <= DiagnosticsBudgetMaxMs, "codeintel_diagnostics_budget", fmt.Sprintf("diagnostics_budget_ms %d must be 1..=300", *r.DiagnosticsBudgetMs)); err != nil {
			return err
		}
	}
	return okIf(optNonempty(r.Query), "codeintel_empty_field", "query")
}

func codeintelResponse(r *CodeIntelResponse) *Violation {
	if err := okIf(r.ElapsedMs >= 0, "codeintel_elapsed", "elapsed_ms must be >= 0"); err != nil {
		return err
	}
	if err := okIf(r.DiagnosticsBudgetMs >= 1 && r.DiagnosticsBudgetMs <= DiagnosticsBudgetMaxMs, "codeintel_diagnostics_budget", fmt.Sprintf("diagnostics_budget_ms %d must be 1..=300", r.DiagnosticsBudgetMs)); err != nil {
		return err
	}
	for i := range r.Locations {
		if err := codeintelLocation(&r.Locations[i]); err != nil {
			return err
		}
	}
	for i := range r.Symbols {
		if err := codeintelSymbol(&r.Symbols[i]); err != nil {
			return err
		}
	}
	for i := range r.Diagnostics {
		if err := codeintelDiagnostic(&r.Diagnostics[i]); err != nil {
			return err
		}
	}
	if !r.Ok {
		if err := okIf(r.Error != nil && nonempty(*r.Error), "codeintel_error", "failed response must carry a non-empty error"); err != nil {
			return err
		}
	}
	return okIf(optNonempty(r.Error), "codeintel_error", "error must not be empty")
}

func codeintelRepoMapRequest(r *RepoMapRequest) *Violation {
	if err := okIf(isFileURI(r.RootUri), "codeintel_uri", r.RootUri); err != nil {
		return err
	}
	if err := okIf(r.TokenBudget >= 1, "codeintel_repomap_budget", "token_budget must be >= 1"); err != nil {
		return err
	}
	for _, u := range r.FocusUris {
		if err := okIf(isFileURI(u), "codeintel_uri", u); err != nil {
			return err
		}
	}
	for _, g := range r.ExcludeGlobs {
		if err := okIf(nonempty(g), "codeintel_empty_field", "exclude_globs entries must not be empty"); err != nil {
			return err
		}
	}
	return nil
}

func codeintelRepoMapResponse(r *RepoMapResponse) *Violation {
	if err := okIf(nonempty(r.MapText), "codeintel_repomap_text", "map_text must not be empty"); err != nil {
		return err
	}
	if err := okIf(r.TokenCount >= 1, "codeintel_repomap_budget", "token_count must be >= 1"); err != nil {
		return err
	}
	if err := okIf(r.TokenBudget >= 1, "codeintel_repomap_budget", "token_budget must be >= 1"); err != nil {
		return err
	}
	if err := okIf(r.TokenCount <= r.TokenBudget, "codeintel_repomap_budget", "token_count must be <= token_budget"); err != nil {
		return err
	}
	if err := okIf(r.InjectionPosition == "tail", "codeintel_repomap_tail", "injection_position must be \"tail\" to preserve the KV-cache prefix"); err != nil {
		return err
	}
	if err := okIf(r.KvCachePrefixPreserved == nil || *r.KvCachePrefixPreserved, "codeintel_repomap_prefix", "kv_cache_prefix_preserved must not be false"); err != nil {
		return err
	}
	for _, f := range r.Files {
		if err := okIf(nonempty(f), "codeintel_empty_field", "files entries must not be empty"); err != nil {
			return err
		}
	}
	return nil
}

func codeintelAstEdit(a *AstEditSpec) *Violation {
	if err := okIf(isFileURI(a.Uri), "codeintel_uri", a.Uri); err != nil {
		return err
	}
	switch a.Op {
	case "replace", "remove", "insert_before", "insert_after", "rename":
	default:
		return vnew("codeintel_ast_op", a.Op)
	}
	if err := codeintelRange(&a.Range); err != nil {
		return err
	}
	switch a.Op {
	case "replace":
		if err := okIf(a.NewText != nil, "codeintel_ast_replace", "replace needs new_text"); err != nil {
			return err
		}
	case "rename":
		if err := okIf(a.NewName != nil && nonempty(*a.NewName), "codeintel_ast_rename", "rename needs new_name"); err != nil {
			return err
		}
	}
	if err := okIf(optNonempty(a.NewName), "codeintel_ast_rename", "new_name must not be empty"); err != nil {
		return err
	}
	return okIf(optNonempty(a.ExpectedText), "codeintel_empty_field", "expected_text")
}

// ---------------------------------------------------------------- memory_dag

func memoryDagCheck(t string, p map[string]any) *Violation {
	switch t {
	case "DagNode":
		v, err := decode[DagNode](p)
		if err != nil {
			return err
		}
		return memoryDagNode(&v)
	case "BranchSpec":
		v, err := decode[BranchSpec](p)
		if err != nil {
			return err
		}
		return memoryBranch(&v)
	case "MergeBranchRequest":
		v, err := decode[MergeBranchRequest](p)
		if err != nil {
			return err
		}
		return memoryMerge(&v)
	case "CasSnapshot":
		v, err := decode[CasSnapshot](p)
		if err != nil {
			return err
		}
		return memoryCas(&v)
	case "CasFile":
		v, err := decode[CasFile](p)
		if err != nil {
			return err
		}
		return memoryCasFile(&v)
	case "RewindRequest":
		v, err := decode[RewindRequest](p)
		if err != nil {
			return err
		}
		return memoryRewindRequest(&v)
	case "RewindReceipt":
		v, err := decode[RewindReceipt](p)
		if err != nil {
			return err
		}
		return memoryRewindReceipt(&v)
	case "MemoryEntry":
		v, err := decode[MemoryEntry](p)
		if err != nil {
			return err
		}
		return memoryEntry(&v)
	}
	return vnew("unknown_type", t)
}

func memoryDagNode(n *DagNode) *Violation {
	if err := okIf(isNodeID(n.NodeId), "memory_node_id", n.NodeId); err != nil {
		return err
	}
	if err := okIf(isBranchID(n.BranchId), "memory_branch_id", n.BranchId); err != nil {
		return err
	}
	if err := okIf(hex64(n.SnapshotRef), "memory_snapshot_hex", n.SnapshotRef); err != nil {
		return err
	}
	if n.ParentId != nil {
		if err := okIf(isNodeID(*n.ParentId), "memory_node_id", *n.ParentId); err != nil {
			return err
		}
	}
	for _, c := range n.Children {
		if err := okIf(isNodeID(c), "memory_node_id", c); err != nil {
			return err
		}
	}
	isRoot := n.Role == "root"
	rootShape := n.ParentId == nil && n.Depth == 0
	return okIf(isRoot == rootShape, "memory_root_parent", "role=root <=> no parent_id and depth == 0")
}

func memoryBranch(b *BranchSpec) *Violation {
	if err := okIf(isBranchID(b.BranchId), "memory_branch_id", b.BranchId); err != nil {
		return err
	}
	if err := okIf(isNodeID(b.FromNode), "memory_node_id", b.FromNode); err != nil {
		return err
	}
	return okIf(nonempty(b.Name), "memory_branch_name", "name must not be empty")
}

func memoryMerge(m *MergeBranchRequest) *Violation {
	if err := okIf(isBranchID(m.SourceBranchId), "memory_branch_id", m.SourceBranchId); err != nil {
		return err
	}
	if err := okIf(isNodeID(m.SourceHead), "memory_node_id", m.SourceHead); err != nil {
		return err
	}
	if err := okIf(isNodeID(m.TargetNode), "memory_node_id", m.TargetNode); err != nil {
		return err
	}
	if err := okIf(m.SourceHead != m.TargetNode, "memory_merge_same_head", "source_head must differ from target_node"); err != nil {
		return err
	}
	switch m.Strategy {
	case "ours", "theirs", "union", "replay":
	default:
		return vnew("memory_merge_strategy", m.Strategy)
	}
	if m.ExpectedSnapshotRef != nil {
		if err := okIf(hex64(*m.ExpectedSnapshotRef), "memory_snapshot_hex", *m.ExpectedSnapshotRef); err != nil {
			return err
		}
	}
	return nil
}

func memoryCasFile(f *CasFile) *Violation {
	if err := okIf(nonempty(f.Path), "memory_cas_path", "path must not be empty"); err != nil {
		return err
	}
	return okIf(hex64(f.Sha256), "memory_cas_sha", f.Sha256)
}

func memoryCas(c *CasSnapshot) *Violation {
	if err := okIf(hex64(c.SnapshotRef), "memory_snapshot_hex", c.SnapshotRef); err != nil {
		return err
	}
	if err := okIf(isFileURI(c.RootUri), "memory_root_uri", c.RootUri); err != nil {
		return err
	}
	for i := range c.Files {
		if err := memoryCasFile(&c.Files[i]); err != nil {
			return err
		}
	}
	return nil
}

func memoryRewindRequest(r *RewindRequest) *Violation {
	if err := okIf(nonempty(r.SessionId), "memory_rewind_field", "session_id"); err != nil {
		return err
	}
	if err := okIf(isNodeID(r.TargetNode), "memory_node_id", r.TargetNode); err != nil {
		return err
	}
	if r.ExpectedCurrentNode != nil {
		if err := okIf(isNodeID(*r.ExpectedCurrentNode), "memory_node_id", *r.ExpectedCurrentNode); err != nil {
			return err
		}
	}
	return nil
}

func memoryRewindReceipt(r *RewindReceipt) *Violation {
	if err := okIf(isNodeID(r.TargetNode), "memory_node_id", r.TargetNode); err != nil {
		return err
	}
	if r.SnapshotRef != nil {
		if err := okIf(hex64(*r.SnapshotRef), "memory_snapshot_hex", *r.SnapshotRef); err != nil {
			return err
		}
	}
	if r.Ok {
		if err := okIf(r.Atomic != nil && *r.Atomic, "memory_rewind_atomic", "ok receipt must have atomic == true"); err != nil {
			return err
		}
		return okIf(optNonempty(r.Error), "memory_rewind_error", "error must not be empty when present")
	}
	if err := okIf(r.Error != nil && nonempty(*r.Error), "memory_rewind_error", "failed receipt must carry a non-empty error"); err != nil {
		return err
	}
	return okIf(r.FilesRestored == 0 && r.MessagesRewound == 0 && r.TasksRewound == 0, "memory_rewind_counts", "failed receipt must report zero counts")
}

func memoryEntry(e *MemoryEntry) *Violation {
	if err := okIf(nonempty(e.EntryId), "memory_entry_field", "entry_id"); err != nil {
		return err
	}
	if err := okIf(nonempty(e.Key), "memory_entry_field", "key"); err != nil {
		return err
	}
	if e.NodeId != nil {
		if err := okIf(isNodeID(*e.NodeId), "memory_node_id", *e.NodeId); err != nil {
			return err
		}
	}
	return okIf(optNonempty(e.ProjectId), "memory_entry_field", "project_id")
}

// ---------------------------------------------------------------- msghub_reme

func msghubCheck(t string, p map[string]any) *Violation {
	switch t {
	case "RemeRecord":
		v, err := decode[RemeRecord](p)
		if err != nil {
			return err
		}
		return msghubReme(&v)
	case "CompiledSkill":
		v, err := decode[CompiledSkill](p)
		if err != nil {
			return err
		}
		return msghubSkill(&v)
	case "SkillStep":
		v, err := decode[SkillStep](p)
		if err != nil {
			return err
		}
		return msghubStep(&v)
	case "MicroVerify":
		v, err := decode[MicroVerify](p)
		if err != nil {
			return err
		}
		return msghubMicroVerify(&v)
	case "ActorIdentity":
		v, err := decode[ActorIdentity](p)
		if err != nil {
			return err
		}
		return msghubActor(&v)
	case "MsgHubEnvelope":
		v, err := decode[MsgHubEnvelope](p)
		if err != nil {
			return err
		}
		return msghubEnvelope(&v)
	case "InterruptRequest":
		v, err := decode[InterruptRequest](p)
		if err != nil {
			return err
		}
		return msghubInterrupt(&v)
	case "InterruptResume":
		v, err := decode[InterruptResume](p)
		if err != nil {
			return err
		}
		return msghubResume(&v)
	}
	return vnew("unknown_type", t)
}

func msghubReme(r *RemeRecord) *Violation {
	if err := okIf(nonempty(r.RecordId), "msghub_required_field", "record_id"); err != nil {
		return err
	}
	if err := okIf(nonempty(r.Content), "msghub_required_field", "content"); err != nil {
		return err
	}
	if err := okIf(r.Confidence >= 0 && r.Confidence <= 1, "msghub_confidence", fmt.Sprintf("confidence %v must be 0..=1", r.Confidence)); err != nil {
		return err
	}
	if err := okIf(len(r.SourceFiles) >= 1, "msghub_source_files", "source_files must not be empty"); err != nil {
		return err
	}
	for _, s := range r.SourceFiles {
		if err := okIf(nonempty(s), "msghub_source_files", "source_files entries must not be empty"); err != nil {
			return err
		}
	}
	if r.ExpiresAt != nil {
		if err := okIf(isRFC3339(*r.ExpiresAt), "msghub_expires_at", *r.ExpiresAt); err != nil {
			return err
		}
	}
	if err := okIf(optNonempty(r.OwnerActor), "msghub_required_field", "owner_actor"); err != nil {
		return err
	}
	for _, tag := range r.Tags {
		if err := okIf(nonempty(tag), "msghub_required_field", "tags entries must not be empty"); err != nil {
			return err
		}
	}
	return nil
}

func msghubStep(s *SkillStep) *Violation {
	if err := okIf(nonempty(s.StepId), "msghub_required_field", "step_id"); err != nil {
		return err
	}
	if err := okIf(nonempty(s.Tool), "msghub_required_field", "tool"); err != nil {
		return err
	}
	if s.OnFail != nil {
		switch *s.OnFail {
		case "abort", "fallback", "retry", "ask_user":
		default:
			return vnew("msghub_step_on_fail", *s.OnFail)
		}
	}
	return nil
}

func msghubMicroVerify(m *MicroVerify) *Violation {
	if err := okIf(nonempty(m.AfterStep), "msghub_required_field", "after_step"); err != nil {
		return err
	}
	if m.BudgetMs != nil {
		if err := okIf(*m.BudgetMs >= 1, "msghub_required_field", "budget_ms must be >= 1"); err != nil {
			return err
		}
	}
	return nil
}

func msghubSkill(s *CompiledSkill) *Violation {
	if err := okIf(nonempty(s.SkillId), "msghub_required_field", "skill_id"); err != nil {
		return err
	}
	if err := okIf(nonempty(s.Name), "msghub_required_field", "name"); err != nil {
		return err
	}
	if err := okIf(nonempty(s.FallbackNode), "msghub_required_field", "fallback_node"); err != nil {
		return err
	}
	if err := okIf(s.TokenCost == 0, "msghub_skill_token_cost", fmt.Sprintf("compiled skill token_cost must be 0, got %d", s.TokenCost)); err != nil {
		return err
	}
	if err := okIf(len(s.Steps) >= 1, "msghub_skill_steps", "steps must not be empty"); err != nil {
		return err
	}
	if err := okIf(len(s.MicroVerify) >= 1, "msghub_skill_micro_verify", "micro_verify must not be empty"); err != nil {
		return err
	}
	if err := okIf(s.Deterministic == nil || *s.Deterministic, "msghub_skill_deterministic", "deterministic must not be false"); err != nil {
		return err
	}
	for i := range s.Steps {
		if err := msghubStep(&s.Steps[i]); err != nil {
			return err
		}
	}
	for i := range s.MicroVerify {
		mv := &s.MicroVerify[i]
		if err := msghubMicroVerify(mv); err != nil {
			return err
		}
		found := false
		for j := range s.Steps {
			if s.Steps[j].StepId == mv.AfterStep {
				found = true
				break
			}
		}
		if err := okIf(found, "msghub_skill_after_step", fmt.Sprintf("micro_verify.after_step %s not in steps", mv.AfterStep)); err != nil {
			return err
		}
	}
	if s.Version != nil {
		if err := okIf(*s.Version >= 1, "msghub_required_field", "version must be >= 1"); err != nil {
			return err
		}
	}
	return okIf(optNonempty(s.SourceRecordId), "msghub_required_field", "source_record_id")
}

func msghubActor(a *ActorIdentity) *Violation {
	if err := okIf(nonempty(a.ActorId), "msghub_required_field", "actor_id"); err != nil {
		return err
	}
	if err := okIf(nonempty(a.DisplayName), "msghub_required_field", "display_name"); err != nil {
		return err
	}
	if err := okIf(nonempty(a.DepartmentId), "msghub_required_field", "department_id"); err != nil {
		return err
	}
	switch a.Kind {
	case "human", "agent", "service":
	default:
		return vnew("msghub_actor_kind", a.Kind)
	}
	if err := okIf(len(a.Roles) >= 1, "msghub_required_field", "roles must not be empty"); err != nil {
		return err
	}
	for _, r := range a.Roles {
		if err := okIf(nonempty(r), "msghub_required_field", "roles entries must not be empty"); err != nil {
			return err
		}
	}
	return okIf(optNonempty(a.TenantId), "msghub_required_field", "tenant_id")
}

func msghubEnvelope(e *MsgHubEnvelope) *Violation {
	if err := okIf(nonempty(e.MessageId), "msghub_required_field", "message_id"); err != nil {
		return err
	}
	if err := okIf(nonempty(e.CorrelationId), "msghub_envelope_correlation", "correlation_id must not be empty"); err != nil {
		return err
	}
	if err := okIf(len(e.RbacScope) >= 1, "msghub_envelope_rbac", "rbac_scope must not be empty"); err != nil {
		return err
	}
	if err := okIf(e.FromActor.ActorId != e.ToActor.ActorId, "msghub_envelope_self_send", "from_actor and to_actor must differ"); err != nil {
		return err
	}
	if err := msghubActor(&e.FromActor); err != nil {
		return err
	}
	if err := msghubActor(&e.ToActor); err != nil {
		return err
	}
	switch e.Kind {
	case "request", "reply", "event", "interrupt", "resume", "broadcast":
	default:
		return vnew("msghub_envelope_kind", e.Kind)
	}
	if e.Kind == "reply" {
		if err := okIf(e.ReplyTo != nil && nonempty(*e.ReplyTo), "msghub_envelope_reply_to", "kind=reply requires reply_to"); err != nil {
			return err
		}
	}
	if e.TtlMs != nil {
		if err := okIf(*e.TtlMs >= 1, "msghub_required_field", "ttl_ms must be >= 1"); err != nil {
			return err
		}
	}
	return okIf(optNonempty(e.ReplyTo), "msghub_envelope_reply_to", "reply_to")
}

func msghubInterrupt(i *InterruptRequest) *Violation {
	for _, f := range []struct{ v, name string }{
		{i.InterruptId, "interrupt_id"}, {i.SessionId, "session_id"}, {i.TurnId, "turn_id"},
		{i.Reason, "reason"}, {i.RequestedBy, "requested_by"},
	} {
		if err := okIf(nonempty(f.v), "msghub_required_field", f.name); err != nil {
			return err
		}
	}
	if i.SnapshotRef != nil {
		if err := okIf(hex64(*i.SnapshotRef), "memory_snapshot_hex", *i.SnapshotRef); err != nil {
			return err
		}
	}
	if i.Durable {
		if err := okIf(i.SnapshotRef != nil && hex64(*i.SnapshotRef), "msghub_interrupt_durable_snapshot", "durable interrupt requires a 64-hex snapshot_ref"); err != nil {
			return err
		}
	}
	if i.DeadlineMs != nil {
		if err := okIf(*i.DeadlineMs >= 1, "msghub_required_field", "deadline_ms must be >= 1"); err != nil {
			return err
		}
	}
	return nil
}

func msghubResume(r *InterruptResume) *Violation {
	for _, f := range []struct{ v, name string }{
		{r.InterruptId, "interrupt_id"}, {r.SessionId, "session_id"}, {r.TurnId, "turn_id"}, {r.ResumedBy, "resumed_by"},
	} {
		if err := okIf(nonempty(f.v), "msghub_required_field", f.name); err != nil {
			return err
		}
	}
	if err := okIf(r.StatePersisted, "msghub_resume_state", "state_persisted must be true"); err != nil {
		return err
	}
	if r.SnapshotRef != nil {
		if err := okIf(hex64(*r.SnapshotRef), "memory_snapshot_hex", *r.SnapshotRef); err != nil {
			return err
		}
	}
	if r.SuspendedAtMs != nil && r.ResumedAtMs != nil {
		if err := okIf(*r.ResumedAtMs >= *r.SuspendedAtMs, "msghub_resume_time_order",
			fmt.Sprintf("resumed_at_ms %d < suspended_at_ms %d", *r.ResumedAtMs, *r.SuspendedAtMs)); err != nil {
			return err
		}
	}
	return okIf(optNonempty(r.InjectText), "msghub_required_field", "inject_text")
}
