//! Semantic validators for every contract domain.
//!
//! Mirrors `go/validate.go` rule-for-rule; both run the same golden fixtures in
//! `../golden/{valid,invalid}` so Rust (`lyon`) and Go (`lyon-business`) accept and
//! reject identically, with the same error codes.

use crate::generated::*;
use serde::de::DeserializeOwned;
use serde_json::Value;
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Violation {
    pub code: String,
    pub detail: String,
}

impl Violation {
    pub fn new(code: &str, detail: impl Into<String>) -> Self {
        Self { code: code.to_string(), detail: detail.into() }
    }
}

impl std::fmt::Display for Violation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.detail)
    }
}

impl std::error::Error for Violation {}

type V = Violation;
type R = Result<(), Violation>;

fn ok_if(cond: bool, code: &str, detail: &str) -> R {
    if cond {
        Ok(())
    } else {
        Err(V::new(code, detail))
    }
}

fn decode<T: DeserializeOwned>(payload: &Value) -> Result<T, Violation> {
    serde_json::from_value(payload.clone()).map_err(|e| V::new("deserialize", e.to_string()))
}

// --------------------------------------------------------------------------- helpers

fn nonempty(s: &str) -> bool {
    !s.is_empty()
}

fn opt_nonempty(s: &Option<String>) -> bool {
    match s {
        None => true,
        Some(v) => nonempty(v),
    }
}

fn hex_lower_of(s: &str, n: usize) -> bool {
    s.len() == n && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn hex64(s: &str) -> bool {
    hex_lower_of(s, 64)
}

fn hex40(s: &str) -> bool {
    hex_lower_of(s, 40)
}

fn lower_alnum(c: char) -> bool {
    c.is_ascii_lowercase() || c.is_ascii_digit()
}

/// `^@s[a-z0-9]+:e[0-9]+$`
fn is_ref_id(s: &str) -> bool {
    let rest = match s.strip_prefix("@s") {
        Some(r) => r,
        None => return false,
    };
    let (surf, ent) = match rest.split_once(":e") {
        Some(x) => x,
        None => return false,
    };
    !surf.is_empty()
        && surf.chars().all(lower_alnum)
        && !ent.is_empty()
        && ent.chars().all(|c| c.is_ascii_digit())
}

/// `^[a-z0-9]+$`
fn is_surface_id(s: &str) -> bool {
    !s.is_empty() && s.chars().all(lower_alnum)
}

/// `^n_[0-9a-z]{4,32}$`
fn is_node_id(s: &str) -> bool {
    match s.strip_prefix("n_") {
        Some(r) => (4..=32).contains(&r.len()) && r.chars().all(lower_alnum),
        None => false,
    }
}

/// `^b_[0-9a-z]{2,32}$`
fn is_branch_id(s: &str) -> bool {
    match s.strip_prefix("b_") {
        Some(r) => (2..=32).contains(&r.len()) && r.chars().all(lower_alnum),
        None => false,
    }
}

/// `^[a-z][a-z0-9_]{1,47}$`
fn is_tool_name(s: &str) -> bool {
    let mut it = s.chars();
    match it.next() {
        Some(c) if c.is_ascii_lowercase() => {}
        _ => return false,
    }
    let rest: Vec<char> = it.collect();
    (1..=47).contains(&rest.len()) && rest.iter().all(|c| lower_alnum(*c) || *c == '_')
}

/// `^[a-z][a-z0-9_-]{1,63}$`
fn is_plugin_name(s: &str) -> bool {
    let mut it = s.chars();
    match it.next() {
        Some(c) if c.is_ascii_lowercase() => {}
        _ => return false,
    }
    let rest: Vec<char> = it.collect();
    (1..=63).contains(&rest.len()) && rest.iter().all(|c| lower_alnum(*c) || *c == '_' || *c == '-')
}

/// `^\d+\.\d+\.\d+$`
fn is_semver(s: &str) -> bool {
    let parts: Vec<&str> = s.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
}

fn is_file_uri(s: &str) -> bool {
    s.starts_with("file://") && s.len() > 7
}

/// RFC 3339 date-time: `YYYY-MM-DDTHH:MM:SS[.frac](Z|±HH:MM)`
fn is_rfc3339(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() < 20 {
        return false;
    }
    let digits = |i: usize| b[i].is_ascii_digit();
    if !(digits(0) && digits(1) && digits(2) && digits(3) && b[4] == b'-') {
        return false;
    }
    if !(digits(5) && digits(6) && b[7] == b'-' && digits(8) && digits(9)) {
        return false;
    }
    if !(b[10] == b'T' || b[10] == b't') {
        return false;
    }
    if !(digits(11) && digits(12) && b[13] == b':' && digits(14) && digits(15)) {
        return false;
    }
    if !(b[16] == b':' && digits(17) && digits(18)) {
        return false;
    }
    let num = |a: usize, n: usize| s[a..a + n].parse::<u32>().unwrap_or(999);
    let month = num(5, 2);
    let day = num(8, 2);
    let hour = num(11, 2);
    let minute = num(14, 2);
    let second = num(17, 2);
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return false;
    }
    let mut i = 19;
    if i < b.len() && b[i] == b'.' {
        i += 1;
        let start = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        if i == start {
            return false;
        }
    }
    if i >= b.len() {
        return false;
    }
    match b[i] {
        b'Z' | b'z' => i + 1 == b.len(),
        b'+' | b'-' => {
            b.len() == i + 6
                && b[i + 3] == b':'
                && b[i + 1].is_ascii_digit()
                && b[i + 2].is_ascii_digit()
                && b[i + 4].is_ascii_digit()
                && b[i + 5].is_ascii_digit()
        }
        _ => false,
    }
}

fn unique<T: PartialEq>(items: &[T]) -> bool {
    for i in 0..items.len() {
        for j in (i + 1)..items.len() {
            if items[i] == items[j] {
                return false;
            }
        }
    }
    true
}

// --------------------------------------------------------------------------- public checks

/// Validate one contract payload by contract domain and type name.
pub fn validate(contract: &str, type_name: &str, payload: &Value) -> R {
    if !payload.is_object() {
        return Err(V::new("payload_not_object", "payload must be a JSON object"));
    }
    match contract {
        "steering" => steering_rules::check(type_name, payload),
        "acp_jsonrpc" => acp_rules::check(type_name, payload),
        "tool_router" => tool_router_rules::check(type_name, payload),
        "plugins" => plugins_rules::check(type_name, payload),
        "desktop" => desktop_rules::check(type_name, payload),
        "codeintel" => codeintel_rules::check(type_name, payload),
        "memory_dag" => memory_dag_rules::check(type_name, payload),
        "msghub_reme" => msghub_rules::check(type_name, payload),
        "live_session" => live_session_rules::check(type_name, payload),
        other => Err(V::new("unknown_contract", other)),
    }
}

/// Validate a golden-fixture / wire envelope.
pub fn validate_envelope(env: &ContractEnvelope) -> R {
    validate(&env.contract, &env.type_name, &env.payload)
}

/// Verify that `bytes` hash to `expected_hex` (64 lowercase hex chars).
pub fn validate_bytes_sha256(bytes: &[u8], expected_hex: &str) -> R {
    if !hex64(expected_hex) {
        return Err(V::new("plugins_sha256_hex", expected_hex));
    }
    let mut h = Sha256::new();
    h.update(bytes);
    let got: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
    ok_if(
        got == expected_hex,
        "plugins_sha256_mismatch",
        &format!("expected {expected_hex}, got {got}"),
    )
}

/// A stream's events must share a `stream_id` and have strictly increasing `seq`.
pub fn validate_stream_sequence(events: &[acp_jsonrpc::StreamEvent]) -> R {
    let mut prev: Option<(&str, u64)> = None;
    for ev in events {
        if let Some((sid, seq)) = prev {
            if sid != ev.stream_id {
                return Err(V::new("stream_id_mismatch", &ev.stream_id));
            }
            if ev.seq <= seq {
                return Err(V::new(
                    "acp_stream_seq",
                    format!("seq {} after {}", ev.seq, seq),
                ));
            }
        }
        prev = Some((&ev.stream_id, ev.seq));
    }
    Ok(())
}

/// A plugin manifest may only use permissions granted to it in the lockfile, at a
/// pinned version.
pub fn validate_manifest_against_lock(
    manifest: &plugins::PluginManifest,
    lock: &plugins::PluginLockfile,
) -> R {
    let entry = lock
        .plugins
        .iter()
        .find(|e| e.name == manifest.name)
        .ok_or_else(|| V::new("plugins_lock_missing", &manifest.name))?;
    if entry.version != manifest.version {
        return Err(V::new(
            "plugins_version_mismatch",
            format!("manifest {} vs lock {}", manifest.version, entry.version),
        ));
    }
    for perm in manifest.permissions.iter().flatten() {
        if !entry.permissions.contains(perm) {
            return Err(V::new("plugins_permission_escalation", perm.as_str()));
        }
    }
    Ok(())
}

// --------------------------------------------------------------------------- steering

pub mod steering_rules {
    use super::*;

    pub fn check(t: &str, p: &Value) -> R {
        match t {
            "SteeringItem" => item(&decode(p)?),
            "SteeredEvent" => event(&decode(p)?),
            "SkippedToolResult" => skipped(&decode(p)?),
            "SteeringUserMessage" => user_message(&decode(p)?),
            "SteerHttpRequest" => http_request(&decode(p)?),
            "SteerHttpResponse" => http_response(&decode(p)?),
            other => Err(V::new("unknown_type", other)),
        }
    }

    pub fn item(i: &crate::generated::steering::SteeringItem) -> R {
        ok_if(i.id >= 1, "steering_item_id", "id must be >= 1")?;
        ok_if(nonempty(&i.text), "steering_item_text", "text must not be empty")?;
        if let Some(seq) = i.seq {
            ok_if(seq >= 1, "steering_item_seq", "seq must be >= 1")?;
        }
        Ok(())
    }

    pub fn event(e: &crate::generated::steering::SteeredEvent) -> R {
        ok_if(nonempty(&e.turn_id), "steering_turn_id", "turn_id must not be empty")?;
        ok_if(
            !e.delivered.is_empty() && e.delivered.len() <= STEERING_QUEUE_CAPACITY,
            "steering_queue_capacity",
            &format!("delivered has {} items (1..=16)", e.delivered.len()),
        )?;
        if let Some(depth) = e.queue_depth_after {
            ok_if(
                depth as usize <= STEERING_QUEUE_CAPACITY,
                "steering_queue_depth",
                "queue_depth_after > 16",
            )?;
        }
        for it in &e.delivered {
            item(it)?;
        }
        // priority desc, then seq asc among equal priorities
        for w in e.delivered.windows(2) {
            let a = &w[0];
            let b = &w[1];
            if a.priority.code() < b.priority.code() {
                return Err(V::new(
                    "steering_priority_ordering",
                    "delivered not sorted by priority descending",
                ));
            }
            if a.priority.code() == b.priority.code() {
                if let (Some(sa), Some(sb)) = (a.seq, b.seq) {
                    if sa > sb {
                        return Err(V::new(
                            "steering_priority_ordering",
                            "equal priorities must be sorted by seq ascending",
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    pub fn skipped(s: &crate::generated::steering::SkippedToolResult) -> R {
        ok_if(
            nonempty(&s.tool_call_id),
            "steering_skipped_pairing",
            "tool_call_id must not be empty",
        )?;
        ok_if(
            s.content.contains("[skipped]"),
            "steering_skipped_pairing",
            "content must contain the [skipped] marker",
        )?;
        ok_if(opt_nonempty(&s.name), "steering_skipped_pairing", "name must not be empty")?;
        ok_if(opt_nonempty(&s.reason), "steering_skipped_pairing", "reason must not be empty")?;
        Ok(())
    }

    pub fn user_message(m: &crate::generated::steering::SteeringUserMessage) -> R {
        ok_if(
            m.lyon_steering && m.stripped_before_model,
            "steering_user_message_stripped",
            "lyon_steering and stripped_before_model must both be true",
        )?;
        ok_if(nonempty(&m.text), "steering_item_text", "text must not be empty")
    }

    pub fn http_request(r: &crate::generated::steering::SteerHttpRequest) -> R {
        ok_if(nonempty(&r.turn_id), "steering_turn_id", "turn_id must not be empty")?;
        ok_if(nonempty(&r.text), "steering_text", "text must not be empty")
    }

    pub fn http_response(r: &crate::generated::steering::SteerHttpResponse) -> R {
        ok_if(
            [200, 404, 409, 410, 422].contains(&r.status),
            "steering_http_status",
            &format!("status {} not in 200/404/409/410/422", r.status),
        )?;
        ok_if(
            r.accepted == (r.status == 200),
            "steering_http_accepted",
            "accepted must equal (status == 200)",
        )?;
        if r.status == 404 {
            ok_if(
                r.fallback.as_deref() == Some("queue_next_turn"),
                "steering_http_fallback",
                "404 must carry fallback=queue_next_turn",
            )?;
        }
        if r.accepted {
            ok_if(r.error.is_none(), "steering_http_error", "accepted response must not carry error")?;
        } else {
            ok_if(
                r.error.as_deref().map(nonempty).unwrap_or(false),
                "steering_http_error",
                "rejected response must carry a non-empty error",
            )?;
        }
        if let Some(d) = r.queue_depth {
            ok_if(d as usize <= STEERING_QUEUE_CAPACITY, "steering_queue_depth", "queue_depth > 16")?;
        }
        if let Some(id) = r.item_id {
            ok_if(id >= 1, "steering_item_id", "item_id must be >= 1")?;
        }
        Ok(())
    }
}

// --------------------------------------------------------------------------- acp_jsonrpc

pub mod acp_rules {
    use super::*;

    pub fn check(t: &str, p: &Value) -> R {
        match t {
            "Request" => request(&decode(p)?),
            "Response" => response(&decode(p)?, p),
            "Notification" => notification(&decode(p)?, p),
            "Error" => error(&decode(p)?),
            "StreamEvent" => stream_event(&decode(p)?),
            "SubmitCommand" => submit(&decode(p)?),
            "SteerCommand" => steer(&decode(p)?),
            "FollowUpCommand" => follow_up(&decode(p)?),
            "ApproveCommand" => approve(&decode(p)?),
            "AnswerCommand" => answer(&decode(p)?),
            "CancelCommand" => cancel(&decode(p)?),
            "RewindCommand" => rewind(&decode(p)?),
            other => Err(V::new("unknown_type", other)),
        }
    }

    fn version(v: &str) -> R {
        ok_if(v == "2.0", "acp_jsonrpc_version", "jsonrpc must be \"2.0\"")
    }

    pub fn request(r: &crate::generated::acp_jsonrpc::Request) -> R {
        version(&r.jsonrpc)?;
        ok_if(nonempty(&r.id), "acp_request_id", "id must not be empty")?;
        ok_if(nonempty(&r.method), "acp_method", "method must not be empty")
    }

    pub fn response(r: &crate::generated::acp_jsonrpc::Response, _raw: &Value) -> R {
        version(&r.jsonrpc)?;
        ok_if(nonempty(&r.id), "acp_request_id", "id must not be empty")?;
        ok_if(
            r.result.is_some() != r.error.is_some(),
            "acp_response_exclusive",
            "exactly one of result/error must be present",
        )?;
        if let Some(e) = &r.error {
            error(e)?;
        }
        Ok(())
    }

    pub fn notification(n: &crate::generated::acp_jsonrpc::Notification, raw: &Value) -> R {
        version(&n.jsonrpc)?;
        ok_if(nonempty(&n.method), "acp_method", "method must not be empty")?;
        ok_if(
            raw.get("id").is_none(),
            "acp_notification_id",
            "notification must not carry an id",
        )
    }

    pub fn error(e: &crate::generated::acp_jsonrpc::Error) -> R {
        ok_if(nonempty(&e.message), "acp_error_message", "message must not be empty")
    }

    pub fn stream_event(e: &crate::generated::acp_jsonrpc::StreamEvent) -> R {
        ok_if(nonempty(&e.stream_id), "acp_stream_id", "stream_id must not be empty")?;
        ok_if(e.seq >= 1, "acp_stream_seq", "seq must be >= 1")?;
        ok_if(nonempty(&e.event), "acp_stream_event", "event must not be empty")
    }

    pub fn submit(c: &crate::generated::acp_jsonrpc::SubmitCommand) -> R {
        ok_if(nonempty(&c.session_id), "acp_required_field", "session_id must not be empty")?;
        ok_if(nonempty(&c.prompt), "acp_required_field", "prompt must not be empty")?;
        ok_if(opt_nonempty(&c.cwd), "acp_required_field", "cwd must not be empty")
    }

    pub fn steer(c: &crate::generated::acp_jsonrpc::SteerCommand) -> R {
        ok_if(nonempty(&c.session_id), "acp_required_field", "session_id must not be empty")?;
        ok_if(nonempty(&c.turn_id), "acp_required_field", "turn_id must not be empty")?;
        ok_if(nonempty(&c.text), "acp_required_field", "text must not be empty")
    }

    pub fn follow_up(c: &crate::generated::acp_jsonrpc::FollowUpCommand) -> R {
        ok_if(nonempty(&c.session_id), "acp_required_field", "session_id must not be empty")?;
        ok_if(nonempty(&c.text), "acp_required_field", "text must not be empty")
    }

    pub fn approve(c: &crate::generated::acp_jsonrpc::ApproveCommand) -> R {
        ok_if(nonempty(&c.session_id), "acp_required_field", "session_id must not be empty")?;
        ok_if(nonempty(&c.request_id), "acp_required_field", "request_id must not be empty")?;
        ok_if(
            ["allow", "deny", "always"].contains(&c.decision.as_str()),
            "acp_decision",
            "decision must be allow|deny|always",
        )
    }

    pub fn answer(c: &crate::generated::acp_jsonrpc::AnswerCommand) -> R {
        ok_if(nonempty(&c.session_id), "acp_required_field", "session_id must not be empty")?;
        ok_if(nonempty(&c.request_id), "acp_required_field", "request_id must not be empty")?;
        ok_if(!c.answers.is_empty(), "acp_answers_empty", "answers must not be empty")?;
        ok_if(
            c.answers.iter().all(|a| nonempty(a)),
            "acp_answers_empty",
            "answers entries must not be empty",
        )
    }

    pub fn cancel(c: &crate::generated::acp_jsonrpc::CancelCommand) -> R {
        ok_if(nonempty(&c.session_id), "acp_required_field", "session_id must not be empty")?;
        ok_if(opt_nonempty(&c.turn_id), "acp_required_field", "turn_id must not be empty")
    }

    pub fn rewind(c: &crate::generated::acp_jsonrpc::RewindCommand) -> R {
        ok_if(nonempty(&c.session_id), "acp_required_field", "session_id must not be empty")?;
        ok_if(nonempty(&c.node_id), "acp_required_field", "node_id must not be empty")
    }
}

// --------------------------------------------------------------------------- tool_router

pub mod tool_router_rules {
    use super::*;
    use crate::generated::tool_router::*;

    pub fn check(t: &str, p: &Value) -> R {
        match t {
            "ToolDescriptor" => descriptor(&decode(p)?),
            "ToolRouteRequest" => route_request(&decode(p)?),
            "ToolRouteResponse" => route_response(&decode(p)?),
            "ProfileManifest" => profile(&decode(p)?),
            "EffectRegistration" => effect(&decode(p)?),
            "EventSourcingEnvelope" => event(&decode(p)?),
            other => Err(V::new("unknown_type", other)),
        }
    }

    fn tool_names(names: &[String]) -> R {
        for n in names {
            ok_if(is_tool_name(n), "toolrouter_tool_name", n)?;
        }
        ok_if(unique(names), "toolrouter_duplicate_tool", "duplicate tool name")
    }

    pub fn descriptor(d: &ToolDescriptor) -> R {
        ok_if(is_tool_name(&d.name), "toolrouter_tool_name", &d.name)?;
        ok_if(opt_nonempty(&d.description), "toolrouter_empty_field", "description")?;
        ok_if(opt_nonempty(&d.plugin), "toolrouter_empty_field", "plugin")
    }

    pub fn route_request(r: &ToolRouteRequest) -> R {
        ok_if(nonempty(&r.turn_id), "toolrouter_empty_field", "turn_id")?;
        ok_if(nonempty(&r.intent), "toolrouter_empty_field", "intent")?;
        ok_if(
            !r.candidate_tools.is_empty() && r.candidate_tools.len() <= 64,
            "toolrouter_candidates_bounds",
            "candidate_tools must have 1..=64 entries",
        )?;
        tool_names(&r.candidate_tools)?;
        if let Some(cap) = r.active_tools_cap {
            ok_if(
                (ACTIVE_TOOLS_MIN as u32..=ACTIVE_TOOLS_MAX as u32).contains(&cap),
                "toolrouter_cap",
                "active_tools_cap must be 1..=15",
            )?;
        }
        if let Some(layers) = &r.profile_layers {
            ok_if(unique(layers), "toolrouter_duplicate_layer", "duplicate profile layer")?;
        }
        Ok(())
    }

    pub fn route_response(r: &ToolRouteResponse) -> R {
        ok_if(nonempty(&r.turn_id), "toolrouter_empty_field", "turn_id")?;
        ok_if(
            (ACTIVE_TOOLS_MIN..=ACTIVE_TOOLS_MAX).contains(&r.active_tools.len()),
            "toolrouter_active_tools_bounds",
            &format!("active_tools has {} entries (1..=15)", r.active_tools.len()),
        )?;
        tool_names(&r.active_tools)?;
        ok_if(
            !r.clusters.is_empty() && r.clusters.len() <= 8,
            "toolrouter_clusters_bounds",
            "clusters must have 1..=8 entries",
        )?;
        ok_if(unique(&r.clusters), "toolrouter_duplicate_cluster", "duplicate cluster")?;
        if let Some(denied) = &r.denied_tools {
            tool_names(denied)?;
            for d in denied {
                if r.active_tools.contains(d) {
                    return Err(V::new("toolrouter_denied_overlap", d));
                }
            }
        }
        if let Some(layers) = &r.layers_applied {
            ok_if(unique(layers), "toolrouter_duplicate_layer", "duplicate profile layer")?;
        }
        Ok(())
    }

    pub fn profile(p: &ProfileManifest) -> R {
        if let Some(max) = p.max_active_tools {
            ok_if(
                (ACTIVE_TOOLS_MIN as u32..=ACTIVE_TOOLS_MAX as u32).contains(&max),
                "toolrouter_profile_max",
                &format!("max_active_tools {max} not in 1..=15"),
            )?;
        }
        tool_names(&p.allow_tools)?;
        tool_names(&p.deny_tools)?;
        ok_if(opt_nonempty(&p.org_id), "toolrouter_empty_field", "org_id")?;
        ok_if(opt_nonempty(&p.version), "toolrouter_empty_field", "version")?;
        if let Some(roles) = &p.rbac_roles {
            ok_if(
                roles.iter().all(|r| nonempty(r)),
                "toolrouter_empty_field",
                "rbac_roles entries must not be empty",
            )?;
        }
        Ok(())
    }

    pub fn effect(e: &EffectRegistration) -> R {
        ok_if(nonempty(&e.effect_id), "toolrouter_empty_field", "effect_id")?;
        ok_if(nonempty(&e.turn_id), "toolrouter_empty_field", "turn_id")?;
        ok_if(nonempty(&e.release_fn), "toolrouter_empty_field", "release_fn")?;
        ok_if(
            ["process", "temp_file", "browser_tab", "daemon", "overlay", "virtual_desktop", "relay_lease"]
                .contains(&e.kind.as_str()),
            "toolrouter_effect_kind",
            &e.kind,
        )?;
        if let Some(tn) = &e.tool_name {
            ok_if(is_tool_name(tn), "toolrouter_tool_name", tn)?;
        }
        if e.released == Some(true) {
            ok_if(
                e.residue_check.as_deref().map(nonempty).unwrap_or(false),
                "toolrouter_zero_residue",
                "released effect must carry a non-empty residue_check",
            )?;
        }
        ok_if(opt_nonempty(&e.residue_check), "toolrouter_empty_field", "residue_check")
    }

    pub fn event(e: &EventSourcingEnvelope) -> R {
        ok_if(nonempty(&e.stream_id), "toolrouter_empty_field", "stream_id")?;
        ok_if(nonempty(&e.event_type), "toolrouter_empty_field", "event_type")?;
        ok_if(e.seq >= 1, "toolrouter_event_seq", "seq must be >= 1")?;
        ok_if(hex64(&e.prev_hash), "toolrouter_event_hash", "prev_hash must be 64 lowercase hex")?;
        ok_if(hex64(&e.event_hash), "toolrouter_event_hash", "event_hash must be 64 lowercase hex")?;
        ok_if(
            e.event_hash != e.prev_hash,
            "toolrouter_event_hash_chain",
            "event_hash must differ from prev_hash",
        )
    }
}

// --------------------------------------------------------------------------- plugins

pub mod plugins_rules {
    use super::*;
    use crate::generated::plugins::*;

    pub fn check(t: &str, p: &Value) -> R {
        match t {
            "PluginManifest" => manifest(&decode(p)?),
            "PluginCapability" => capability(&decode(p)?),
            "PluginLockEntry" => lock_entry(&decode(p)?),
            "PluginLockfile" => lockfile(&decode(p)?),
            "PluginRpcHandshake" => handshake(&decode(p)?),
            "PluginToolInvoke" => invoke(&decode(p)?),
            other => Err(V::new("unknown_type", other)),
        }
    }

    fn permissions(perms: &[String]) -> R {
        const VALID: [&str; 8] = [
            "fs_read", "fs_write", "net", "spawn", "ui", "clipboard", "env_read", "secrets",
        ];
        for p in perms {
            ok_if(VALID.contains(&p.as_str()), "plugins_permission", p)?;
        }
        ok_if(unique(perms), "plugins_permission_duplicate", "duplicate permission")
    }

    pub fn capability(c: &PluginCapability) -> R {
        const KINDS: [&str; 7] = [
            "register_tool",
            "on_context_build",
            "on_before_tool",
            "on_after_tool",
            "on_steer",
            "on_compact",
            "register_ui_widget",
        ];
        ok_if(KINDS.contains(&c.kind.as_str()), "plugins_capability_kind", &c.kind)?;
        if c.kind == "register_tool" {
            match &c.tool_name {
                Some(n) if is_tool_name(n) => {}
                _ => {
                    return Err(V::new(
                        "plugins_register_tool_missing_name",
                        "register_tool requires a valid tool_name",
                    ))
                }
            }
        }
        if c.kind == "register_ui_widget" {
            match &c.widget_id {
                Some(w) if nonempty(w) => {}
                _ => {
                    return Err(V::new(
                        "plugins_register_ui_widget_missing_id",
                        "register_ui_widget requires a non-empty widget_id",
                    ))
                }
            }
        }
        if let Some(n) = &c.tool_name {
            ok_if(is_tool_name(n), "plugins_tool_name", n)?;
        }
        ok_if(opt_nonempty(&c.widget_id), "plugins_empty_field", "widget_id")?;
        ok_if(opt_nonempty(&c.tool_description), "plugins_empty_field", "tool_description")?;
        if let Some(hp) = c.hook_priority {
            ok_if(hp <= 1000, "plugins_hook_priority", "hook_priority must be <= 1000")?;
        }
        Ok(())
    }

    pub fn manifest(mn: &PluginManifest) -> R {
        ok_if(is_plugin_name(&mn.name), "plugins_name", &mn.name)?;
        ok_if(is_semver(&mn.version), "plugins_version", &mn.version)?;
        ok_if(!mn.capabilities.is_empty(), "plugins_capabilities_empty", "capabilities")?;
        ok_if(opt_nonempty(&mn.entrypoint), "plugins_empty_field", "entrypoint")?;
        for c in &mn.capabilities {
            capability(c)?;
        }
        if let Some(perms) = &mn.permissions {
            permissions(perms)?;
        }
        Ok(())
    }

    pub fn lock_entry(e: &PluginLockEntry) -> R {
        ok_if(is_plugin_name(&e.name), "plugins_name", &e.name)?;
        ok_if(is_semver(&e.version), "plugins_version", &e.version)?;
        ok_if(hex64(&e.sha256), "plugins_sha256_hex", &e.sha256)?;
        ok_if(hex40(&e.git_commit), "plugins_git_commit", &e.git_commit)?;
        permissions(&e.permissions)?;
        ok_if(opt_nonempty(&e.source_url), "plugins_empty_field", "source_url")
    }

    pub fn lockfile(l: &PluginLockfile) -> R {
        ok_if(l.lockfile_version >= 1, "plugins_lock_version", "lockfile_version >= 1")?;
        ok_if(!l.plugins.is_empty(), "plugins_lock_empty", "plugins must not be empty")?;
        let names: Vec<&str> = l.plugins.iter().map(|e| e.name.as_str()).collect();
        ok_if(unique(&names), "plugins_lock_unique", "duplicate plugin name in lockfile")?;
        for e in &l.plugins {
            lock_entry(e)?;
        }
        Ok(())
    }

    pub fn handshake(h: &PluginRpcHandshake) -> R {
        ok_if(h.protocol_version >= 1, "plugins_handshake_version", "protocol_version >= 1")?;
        if let Some(pid) = h.host_pid {
            ok_if(pid >= 1, "plugins_pid", "host_pid must be >= 1")?;
        }
        if let Some(pid) = h.plugin_pid {
            ok_if(pid >= 1, "plugins_pid", "plugin_pid must be >= 1")?;
        }
        manifest(&h.manifest)
    }

    pub fn invoke(i: &PluginToolInvoke) -> R {
        ok_if(nonempty(&i.request_id), "plugins_empty_field", "request_id")?;
        ok_if(is_tool_name(&i.tool_name), "plugins_tool_name", &i.tool_name)?;
        if let Some(ms) = i.timeout_ms {
            ok_if(
                (1..=600_000).contains(&ms),
                "plugins_timeout_bounds",
                "timeout_ms must be 1..=600000",
            )?;
        }
        match i.ok {
            Some(true) => {
                ok_if(
                    i.result.is_some(),
                    "plugins_invoke_ok_missing_result",
                    "ok=true requires a result",
                )?;
                ok_if(
                    i.error.as_deref().map(|e| e.is_empty()).unwrap_or(true),
                    "plugins_invoke_err_missing_error",
                    "ok=true must not carry an error",
                )?;
            }
            Some(false) => {
                ok_if(
                    i.result.is_none(),
                    "plugins_invoke_ok_missing_result",
                    "ok=false must not carry a result",
                )?;
                ok_if(
                    i.error.as_deref().map(nonempty).unwrap_or(false),
                    "plugins_invoke_err_missing_error",
                    "ok=false requires a non-empty error",
                )?;
            }
            None => {}
        }
        Ok(())
    }
}

// --------------------------------------------------------------------------- desktop

pub mod desktop_rules {
    use super::*;
    use crate::generated::desktop::*;

    pub fn check(t: &str, p: &Value) -> R {
        match t {
            "Rect" => rect(&decode(p)?),
            "Point" => point(&decode(p)?),
            "SurfaceInfo" => surface(&decode(p)?),
            "UiNode" => node(&decode(p)?),
            "UiSnapshot" => snapshot(&decode(p)?),
            "DeltaFrame" => delta(&decode(p)?),
            "AxDiffEntry" => ax_entry(&decode(p)?),
            "ActionSpec" => action(&decode(p)?),
            // Required fields are checked on the raw object so a missing `id` /
            // `timeout_ms` yields the same domain codes as an empty `id` or an
            // out-of-window timeout instead of a generic parse error (Go parity).
            "WatchAndActSpec" => {
                ok_if(
                    p.get("id").and_then(Value::as_str).map(nonempty).unwrap_or(false),
                    "desktop_watch_id",
                    "id is required and must not be empty",
                )?;
                ok_if(
                    p.get("timeout_ms")
                        .and_then(Value::as_i64)
                        .map(|n| (50..=15000).contains(&n))
                        .unwrap_or(false),
                    "desktop_watch_timeout",
                    "timeout_ms is required and must be an integer in [50, 15000]",
                )?;
                watch_and_act(&decode(p)?)
            }
            "MacroSpec" => macro_spec(&decode(p)?),
            "VerifyRule" => verify(&decode(p)?),
            "ActionReceipt" => receipt(&decode(p)?),
            "PromptInjectionGuard" => guard(&decode(p)?),
            "OverlayConfig" => overlay(&decode(p)?),
            "UiaAccessStatus" => uia(&decode(p)?),
            "RelayFrame" => relay(&decode(p)?),
            "DuplexFrame" => duplex(&decode(p)?),
            other => Err(V::new("unknown_type", other)),
        }
    }

    pub fn rect(r: &Rect) -> R {
        ok_if(
            r.w > 0.0 && r.h > 0.0 && r.scale > 0.0,
            "desktop_rect",
            "w>0, h>0, scale>0 required",
        )?;
        ok_if(r.logical_x.unwrap_or(0.0) >= 0.0, "desktop_rect", "logical_x >= 0")?;
        ok_if(r.logical_y.unwrap_or(0.0) >= 0.0, "desktop_rect", "logical_y >= 0")?;
        Ok(())
    }

    pub fn coord(v: i32, what: &str) -> R {
        ok_if(
            (-32768..=32768).contains(&v),
            "desktop_coords",
            &format!("{what}={v} outside [-32768, 32768]"),
        )
    }

    pub fn point(p: &Point) -> R {
        coord(p.x, "x")?;
        coord(p.y, "y")?;
        if let Some(b) = &p.button {
            ok_if(
                ["left", "right", "middle"].contains(&b.as_str()),
                "desktop_point_button",
                b,
            )?;
        }
        Ok(())
    }

    pub fn surface(s: &SurfaceInfo) -> R {
        ok_if(is_surface_id(&s.surface_id), "desktop_surface_id", &s.surface_id)?;
        ok_if(
            ["window", "display", "virtual_desktop", "overlay"].contains(&s.kind.as_str()),
            "desktop_surface_kind",
            &s.kind,
        )?;
        ok_if(nonempty(&s.title), "desktop_surface_title", "title must not be empty")?;
        rect(&s.rect)
    }

    pub fn node(n: &UiNode) -> R {
        ok_if(is_ref_id(&n.ref_id), "desktop_refid", &n.ref_id)?;
        ok_if(nonempty(&n.role), "desktop_node_role", "role must not be empty")?;
        if let Some(r) = &n.rect {
            rect(r)?;
        }
        for c in n.children.iter().flatten() {
            node(c)?;
        }
        Ok(())
    }

    fn find_ref(n: &UiNode, want: &str) -> bool {
        if n.ref_id == want {
            return true;
        }
        n.children.iter().flatten().any(|c| find_ref(c, want))
    }

    pub fn snapshot(s: &UiSnapshot) -> R {
        ok_if(nonempty(&s.snapshot_id), "desktop_snapshot_id", "snapshot_id must not be empty")?;
        ok_if(is_surface_id(&s.surface_id), "desktop_surface_id", &s.surface_id)?;
        ok_if(
            s.mode == "skeleton" || s.mode == "drill",
            "desktop_snapshot_mode",
            &s.mode,
        )?;
        if let Some(cnt) = s.node_count {
            ok_if(cnt >= 1, "desktop_snapshot_node_count", "node_count must be >= 1")?;
        }
        node(&s.root)?;
        match (&s.mode[..], &s.ref_id) {
            ("drill", Some(rid)) => {
                ok_if(is_ref_id(rid), "desktop_refid", rid)?;
                ok_if(
                    find_ref(&s.root, rid),
                    "desktop_drill_ref",
                    "drill snapshot ref_id must exist in the node tree",
                )?;
            }
            ("drill", None) => {
                return Err(V::new(
                    "desktop_drill_ref",
                    "mode=drill requires ref_id present in the node tree",
                ))
            }
            (_, Some(_)) => {
                return Err(V::new(
                    "desktop_skeleton_ref",
                    "mode=skeleton must not carry ref_id",
                ))
            }
            _ => {}
        }
        Ok(())
    }

    pub fn ax_entry(e: &AxDiffEntry) -> R {
        ok_if(is_ref_id(&e.ref_id), "desktop_refid", &e.ref_id)?;
        ok_if(
            ["add", "remove", "update", "reorder", "focus"].contains(&e.op.as_str()),
            "desktop_ax_op",
            &e.op,
        )?;
        ok_if(opt_nonempty(&e.role), "desktop_empty_field", "role")?;
        ok_if(opt_nonempty(&e.name), "desktop_empty_field", "name")?;
        Ok(())
    }

    pub fn delta(d: &DeltaFrame) -> R {
        ok_if(is_surface_id(&d.surface_id), "desktop_surface_id", &d.surface_id)?;
        ok_if(nonempty(&d.prev_snapshot_id), "desktop_snapshot_id", "prev_snapshot_id")?;
        ok_if(nonempty(&d.snapshot_id), "desktop_snapshot_id", "snapshot_id")?;
        ok_if(
            d.prev_snapshot_id != d.snapshot_id,
            "desktop_delta_snapshot_same",
            "snapshot_id must differ from prev_snapshot_id",
        )?;
        for r in &d.dirty_rects {
            rect(r)?;
        }
        for a in &d.ax_diff {
            ax_entry(a)?;
        }
        let empty_payload = d.dirty_rects.is_empty() && d.ax_diff.is_empty();
        ok_if(
            d.zero_frame == empty_payload,
            "desktop_zero_frame",
            "zero_frame <=> dirty_rects and ax_diff both empty",
        )
    }

    fn needs_target(prim: &str) -> bool {
        matches!(
            prim,
            "invoke"
                | "set_value"
                | "toggle"
                | "click"
                | "hold"
                | "drag_path"
                | "hover_cascade"
                | "context_menu"
                | "virtual_scroll_find"
                | "watch_and_act"
        )
    }

    pub fn action(a: &ActionSpec) -> R {
        const PRIMS: [&str; 23] = [
            "observe",
            "move",
            "down",
            "up",
            "click",
            "scroll",
            "keyDown",
            "keyUp",
            "text",
            "type_text",
            "wait",
            "release",
            "invoke",
            "set_value",
            "toggle",
            "hold",
            "drag_path",
            "hover_cascade",
            "context_menu",
            "virtual_scroll_find",
            "native_file_dialog",
            "watch_and_act",
            "hotkey",
        ];
        ok_if(PRIMS.contains(&a.primitive.as_str()), "desktop_action_primitive", &a.primitive)?;
        if let Some(r) = &a.ref_id {
            ok_if(is_ref_id(r), "desktop_refid", r)?;
        }
        if let Some(s) = &a.surface_id {
            ok_if(is_surface_id(s), "desktop_surface_id", s)?;
        }
        ok_if(opt_nonempty(&a.snapshot_id), "desktop_snapshot_id", "snapshot_id")?;
        if let Some(p) = &a.point {
            point(p)?;
        }
        if let Some(v) = a.x {
            coord(v, "x")?;
        }
        if let Some(v) = a.y {
            coord(v, "y")?;
        }
        if let Some(v) = a.dx {
            coord(v, "dx")?;
        }
        if let Some(v) = a.dy {
            coord(v, "dy")?;
        }
        if let Some(m) = a.monitor_id {
            ok_if(
                (1..=64).contains(&m),
                "desktop_monitor_id",
                &format!("monitor_id={m} outside 1..64"),
            )?;
        }
        if let Some(n) = &a.approval_nonce {
            ok_if(
                (16..=128).contains(&n.chars().count()),
                "desktop_approval_nonce",
                "approval_nonce must be 16..128 chars",
            )?;
        }
        if let Some(h) = &a.expected_target_hash {
            ok_if(hex64(h), "desktop_target_hash", h)?;
        }
        if let Some(path) = &a.path {
            for p in path {
                point(p)?;
            }
        }
        if needs_target(&a.primitive) {
            ok_if(
                a.ref_id.is_some() || a.point.is_some(),
                "desktop_action_target",
                "ref_id or point required for this primitive",
            )?;
        }
        match a.primitive.as_str() {
            "drag_path" => {
                ok_if(
                    a.path.as_ref().map(|p| p.len() >= 2).unwrap_or(false),
                    "desktop_action_path",
                    "drag_path needs >= 2 path points",
                )?;
            }
            "type_text" => {
                ok_if(
                    a.text.as_deref().map(nonempty).unwrap_or(false),
                    "desktop_action_text",
                    "type_text needs text",
                )?;
            }
            "hotkey" => {
                ok_if(
                    a.hotkey.as_deref().map(nonempty).unwrap_or(false),
                    "desktop_action_hotkey",
                    "hotkey needs hotkey",
                )?;
            }
            "native_file_dialog" => {
                ok_if(
                    a.file_path.as_deref().map(nonempty).unwrap_or(false),
                    "desktop_action_file_path",
                    "native_file_dialog needs file_path",
                )?;
            }
            "set_value" => {
                ok_if(a.value.is_some(), "desktop_action_value", "set_value needs value")?;
            }
            "watch_and_act" => {
                ok_if(a.watch.is_some(), "desktop_action_watch", "watch_and_act needs watch")?;
            }
            _ => {}
        }
        if let Some(t) = &a.text {
            ok_if(nonempty(t), "desktop_action_text", "text must not be empty")?;
        }
        ok_if(opt_nonempty(&a.hotkey), "desktop_action_hotkey", "hotkey")?;
        ok_if(opt_nonempty(&a.file_path), "desktop_action_file_path", "file_path")?;
        Ok(())
    }

    pub fn watch_and_act(w: &WatchAndActSpec) -> R {
        const PROVENANCE: [&str; 4] =
            ["user_voice", "user_text", "model_proposed", "screen_untrusted"];
        ok_if(nonempty(&w.id), "desktop_watch_id", "id must not be empty")?;
        ok_if(
            (50..=15000).contains(&w.timeout_ms),
            "desktop_watch_timeout",
            &format!("timeout_ms={} outside [50, 15000]", w.timeout_ms),
        )?;
        ok_if(opt_nonempty(&w.surface), "desktop_empty_field", "surface")?;
        ok_if(opt_nonempty(&w.expect_text), "desktop_empty_field", "expect_text")?;
        ok_if(opt_nonempty(&w.expect_role), "desktop_empty_field", "expect_role")?;
        ok_if(opt_nonempty(&w.provenance), "desktop_empty_field", "provenance")?;
        if let Some(p) = &w.provenance {
            ok_if(PROVENANCE.contains(&p.as_str()), "desktop_watch_provenance", p)?;
        }
        if let Some(t) = &w.then_action {
            action(t)?;
        }
        Ok(())
    }

    pub fn macro_spec(m: &MacroSpec) -> R {
        ok_if(nonempty(&m.macro_id), "desktop_macro_id", "macro_id")?;
        ok_if(opt_nonempty(&m.name), "desktop_empty_field", "name")?;
        ok_if(!m.steps.is_empty(), "desktop_macro_steps", "steps must not be empty")?;
        for s in &m.steps {
            action(s)?;
        }
        if let Some(t) = m.timeout_ms {
            ok_if(t >= 1, "desktop_macro_timeout", "timeout_ms must be >= 1")?;
        }
        verify(&m.verify)
    }

    pub fn verify(v: &VerifyRule) -> R {
        const KINDS: [&str; 8] = [
            "node_exists",
            "node_gone",
            "value_equals",
            "value_contains",
            "rect_contains_point",
            "window_title_contains",
            "image_match",
            "ax_event",
        ];
        ok_if(KINDS.contains(&v.kind.as_str()), "desktop_verify_kind", &v.kind)?;
        if let Some(r) = &v.ref_id {
            ok_if(is_ref_id(r), "desktop_refid", r)?;
        }
        if matches!(v.kind.as_str(), "node_exists" | "node_gone" | "value_equals" | "value_contains")
        {
            ok_if(v.ref_id.is_some(), "desktop_verify_ref", "ref_id required for this rule")?;
        }
        if let Some(t) = v.timeout_ms {
            ok_if(t >= 1, "desktop_verify_timeout", "timeout_ms must be >= 1")?;
        }
        if let Some(t) = v.retry_interval_ms {
            ok_if(t >= 1, "desktop_verify_timeout", "retry_interval_ms must be >= 1")?;
        }
        Ok(())
    }

    pub fn receipt(r: &ActionReceipt) -> R {
        ok_if(nonempty(&r.action_id), "desktop_receipt_action_id", "action_id")?;
        if !r.stale_ref {
            // only non-stale receipts are required to reference a live node
        } else if r.verified {
            return Err(V::new(
                "desktop_receipt_stale_verified",
                "stale_ref receipts must not be verified",
            ));
        }
        ok_if(
            r.latency_ms >= 0.0 && r.micro_verify_ms >= 0.0,
            "desktop_receipt_latency",
            "latency_ms and micro_verify_ms must be >= 0",
        )?;
        if let Some(x) = &r.ref_id {
            ok_if(is_ref_id(x), "desktop_refid", x)?;
        }
        ok_if(opt_nonempty(&r.snapshot_id), "desktop_snapshot_id", "snapshot_id")?;
        ok_if(opt_nonempty(&r.post_snapshot_id), "desktop_snapshot_id", "post_snapshot_id")?;
        if !r.ok {
            ok_if(
                r.error.as_deref().map(nonempty).unwrap_or(false),
                "desktop_receipt_error",
                "failed receipt must carry a non-empty error",
            )?;
        }
        ok_if(opt_nonempty(&r.error), "desktop_receipt_error", "error must not be empty")
    }

    pub fn guard(g: &PromptInjectionGuard) -> R {
        let untrusted = g.risk == RiskLevel::IrreversibleCommit
            && matches!(
                g.intent_provenance,
                IntentProvenance::ScreenUntrusted | IntentProvenance::DocUntrusted
            );
        if untrusted && g.user_confirmed != Some(true) {
            ok_if(
                g.blocked,
                "desktop_injection_blocked",
                "irreversible_commit + untrusted provenance must be blocked unless user_confirmed",
            )?;
        }
        if g.blocked {
            ok_if(
                g.reason.as_deref().map(nonempty).unwrap_or(false),
                "desktop_blocked_reason",
                "blocked guard must carry a non-empty reason",
            )?;
        }
        ok_if(opt_nonempty(&g.reason), "desktop_blocked_reason", "reason must not be empty")?;
        ok_if(opt_nonempty(&g.action_id), "desktop_empty_field", "action_id")?;
        Ok(())
    }

    pub fn overlay(o: &OverlayConfig) -> R {
        ok_if(nonempty(&o.overlay_id), "desktop_empty_field", "overlay_id")?;
        ok_if(
            o.exclude_from_capture && o.click_through,
            "desktop_overlay_capture",
            "exclude_from_capture and click_through must both be true",
        )?;
        if let Some(op) = o.opacity {
            ok_if((0.0..=1.0).contains(&op), "desktop_overlay_opacity", "opacity in 0..=1")?;
        }
        if let Some(r) = &o.rect {
            rect(r)?;
        }
        Ok(())
    }

    pub fn uia(u: &UiaAccessStatus) -> R {
        ok_if(opt_nonempty(&u.detail), "desktop_empty_field", "detail")?;
        if let Some(b) = &u.backend {
            ok_if(
                ["uia", "at_spi", "ax", "none"].contains(&b.as_str()),
                "desktop_uia_backend",
                b,
            )?;
        }
        Ok(())
    }

    pub fn relay(r: &RelayFrame) -> R {
        ok_if(nonempty(&r.node_id), "desktop_relay_field", "node_id")?;
        ok_if(nonempty(&r.tenant_id), "desktop_relay_field", "tenant_id")?;
        ok_if(nonempty(&r.lease_id), "desktop_relay_field", "lease_id")?;
        ok_if(
            r.transport == "wss" || r.transport == "quic",
            "desktop_relay_transport",
            &r.transport,
        )?;
        ok_if(
            [
                "hello",
                "lease_request",
                "lease_grant",
                "frame_delta",
                "action",
                "receipt",
                "ping",
                "pong",
                "close",
            ]
            .contains(&r.kind.as_str()),
            "desktop_relay_kind",
            &r.kind,
        )
    }

    pub fn duplex(d: &DuplexFrame) -> R {
        ok_if(nonempty(&d.session_id), "desktop_empty_field", "session_id")?;
        ok_if(d.fps_budget <= 4, "desktop_duplex_fps", "fps_budget must be 0..=4")?;
        ok_if(
            d.barge_in_cancel_ms <= 2000,
            "desktop_duplex_barge",
            "barge_in_cancel_ms must be 0..=2000",
        )
    }
}

// --------------------------------------------------------------------------- codeintel

pub mod codeintel_rules {
    use super::*;
    use crate::generated::codeintel::*;

    pub fn check(t: &str, p: &Value) -> R {
        match t {
            "LspPosition" => Ok(()),
            "LspRange" => range(&decode(p)?),
            "LspLocation" => location(&decode(p)?),
            "LspDiagnostic" => diagnostic(&decode(p)?),
            "SymbolInfo" => symbol(&decode(p)?),
            "CodeIntelRequest" => request(&decode(p)?),
            "CodeIntelResponse" => response(&decode(p)?),
            "RepoMapRequest" => repo_map_request(&decode(p)?),
            "RepoMapResponse" => repo_map_response(&decode(p)?),
            "AstEditSpec" => ast_edit(&decode(p)?),
            other => Err(V::new("unknown_type", other)),
        }
    }

    pub fn range(r: &LspRange) -> R {
        let s = (r.start.line, r.start.character);
        let e = (r.end.line, r.end.character);
        ok_if(s <= e, "codeintel_range_order", "start must be <= end")
    }

    pub fn location(l: &LspLocation) -> R {
        ok_if(is_file_uri(&l.uri), "codeintel_uri", &l.uri)?;
        range(&l.range)
    }

    pub fn diagnostic(d: &LspDiagnostic) -> R {
        range(&d.range)?;
        ok_if((1..=4).contains(&d.severity), "codeintel_severity", "severity must be 1..=4")?;
        ok_if(nonempty(&d.message), "codeintel_message", "message must not be empty")?;
        if let Some(u) = &d.uri {
            ok_if(is_file_uri(u), "codeintel_uri", u)?;
        }
        if let Some(u) = &d.code_description_href {
            ok_if(is_file_uri(u), "codeintel_uri", u)?;
        }
        ok_if(opt_nonempty(&d.source), "codeintel_empty_field", "source")
    }

    pub fn symbol(s: &SymbolInfo) -> R {
        ok_if(nonempty(&s.name), "codeintel_symbol_name", "name must not be empty")?;
        location(&s.location)?;
        ok_if(opt_nonempty(&s.detail), "codeintel_empty_field", "detail")
    }

    pub fn request(r: &CodeIntelRequest) -> R {
        location(&r.location)?;
        if let Some(b) = r.diagnostics_budget_ms {
            ok_if(
                (1..=DIAGNOSTICS_BUDGET_MAX_MS).contains(&b),
                "codeintel_diagnostics_budget",
                &format!("diagnostics_budget_ms {b} must be 1..=300"),
            )?;
        }
        ok_if(opt_nonempty(&r.query), "codeintel_empty_field", "query")
    }

    pub fn response(r: &CodeIntelResponse) -> R {
        ok_if(r.elapsed_ms >= 0.0, "codeintel_elapsed", "elapsed_ms must be >= 0")?;
        let b = r.diagnostics_budget_ms;
        ok_if(
            (1..=DIAGNOSTICS_BUDGET_MAX_MS).contains(&b),
            "codeintel_diagnostics_budget",
            &format!("diagnostics_budget_ms {b} must be 1..=300"),
        )?;
        if let Some(locs) = &r.locations {
            for l in locs {
                location(l)?;
            }
        }
        if let Some(syms) = &r.symbols {
            for s in syms {
                symbol(s)?;
            }
        }
        if let Some(ds) = &r.diagnostics {
            for d in ds {
                diagnostic(d)?;
            }
        }
        if !r.ok {
            ok_if(
                r.error.as_deref().map(nonempty).unwrap_or(false),
                "codeintel_error",
                "failed response must carry a non-empty error",
            )?;
        }
        ok_if(opt_nonempty(&r.error), "codeintel_error", "error must not be empty")
    }

    pub fn repo_map_request(r: &RepoMapRequest) -> R {
        ok_if(is_file_uri(&r.root_uri), "codeintel_uri", &r.root_uri)?;
        ok_if(r.token_budget >= 1, "codeintel_repomap_budget", "token_budget must be >= 1")?;
        if let Some(uris) = &r.focus_uris {
            for u in uris {
                ok_if(is_file_uri(u), "codeintel_uri", u)?;
            }
        }
        if let Some(globs) = &r.exclude_globs {
            ok_if(
                globs.iter().all(|g| nonempty(g)),
                "codeintel_empty_field",
                "exclude_globs entries must not be empty",
            )?;
        }
        Ok(())
    }

    pub fn repo_map_response(r: &RepoMapResponse) -> R {
        ok_if(nonempty(&r.map_text), "codeintel_repomap_text", "map_text must not be empty")?;
        ok_if(r.token_count >= 1, "codeintel_repomap_budget", "token_count must be >= 1")?;
        ok_if(r.token_budget >= 1, "codeintel_repomap_budget", "token_budget must be >= 1")?;
        ok_if(
            r.token_count <= r.token_budget,
            "codeintel_repomap_budget",
            "token_count must be <= token_budget",
        )?;
        ok_if(
            r.injection_position == "tail",
            "codeintel_repomap_tail",
            "injection_position must be \"tail\" to preserve the KV-cache prefix",
        )?;
        ok_if(
            r.kv_cache_prefix_preserved != Some(false),
            "codeintel_repomap_prefix",
            "kv_cache_prefix_preserved must not be false",
        )?;
        if let Some(files) = &r.files {
            ok_if(
                files.iter().all(|f| nonempty(f)),
                "codeintel_empty_field",
                "files entries must not be empty",
            )?;
        }
        Ok(())
    }

    pub fn ast_edit(a: &AstEditSpec) -> R {
        ok_if(is_file_uri(&a.uri), "codeintel_uri", &a.uri)?;
        ok_if(
            ["replace", "remove", "insert_before", "insert_after", "rename"].contains(&a.op.as_str()),
            "codeintel_ast_op",
            &a.op,
        )?;
        range(&a.range)?;
        match a.op.as_str() {
            "replace" => {
                ok_if(a.new_text.is_some(), "codeintel_ast_replace", "replace needs new_text")?;
            }
            "rename" => {
                ok_if(
                    a.new_name.as_deref().map(nonempty).unwrap_or(false),
                    "codeintel_ast_rename",
                    "rename needs new_name",
                )?;
            }
            _ => {}
        }
        ok_if(opt_nonempty(&a.new_name), "codeintel_ast_rename", "new_name must not be empty")?;
        ok_if(opt_nonempty(&a.expected_text), "codeintel_empty_field", "expected_text")?;
        Ok(())
    }
}

// --------------------------------------------------------------------------- memory_dag

pub mod memory_dag_rules {
    use super::*;
    use crate::generated::memory_dag::*;

    pub fn check(t: &str, p: &Value) -> R {
        match t {
            "DagNode" => dag_node(&decode(p)?),
            "BranchSpec" => branch(&decode(p)?),
            "MergeBranchRequest" => merge(&decode(p)?),
            "CasSnapshot" => cas(&decode(p)?),
            "CasFile" => cas_file(&decode(p)?),
            "RewindRequest" => rewind_request(&decode(p)?),
            "RewindReceipt" => rewind_receipt(&decode(p)?),
            "MemoryEntry" => memory_entry(&decode(p)?),
            other => Err(V::new("unknown_type", other)),
        }
    }

    pub fn dag_node(n: &DagNode) -> R {
        ok_if(is_node_id(&n.node_id), "memory_node_id", &n.node_id)?;
        ok_if(is_branch_id(&n.branch_id), "memory_branch_id", &n.branch_id)?;
        ok_if(hex64(&n.snapshot_ref), "memory_snapshot_hex", &n.snapshot_ref)?;
        if let Some(p) = &n.parent_id {
            ok_if(is_node_id(p), "memory_node_id", p)?;
        }
        if let Some(children) = &n.children {
            for c in children {
                ok_if(is_node_id(c), "memory_node_id", c)?;
            }
        }
        let is_root = n.role == "root";
        let root_shape = n.parent_id.is_none() && n.depth == 0;
        ok_if(
            is_root == root_shape,
            "memory_root_parent",
            "role=root <=> no parent_id and depth == 0",
        )
    }

    pub fn branch(b: &BranchSpec) -> R {
        ok_if(is_branch_id(&b.branch_id), "memory_branch_id", &b.branch_id)?;
        ok_if(is_node_id(&b.from_node), "memory_node_id", &b.from_node)?;
        ok_if(nonempty(&b.name), "memory_branch_name", "name must not be empty")
    }

    pub fn merge(m: &MergeBranchRequest) -> R {
        ok_if(is_branch_id(&m.source_branch_id), "memory_branch_id", &m.source_branch_id)?;
        ok_if(is_node_id(&m.source_head), "memory_node_id", &m.source_head)?;
        ok_if(is_node_id(&m.target_node), "memory_node_id", &m.target_node)?;
        ok_if(
            m.source_head != m.target_node,
            "memory_merge_same_head",
            "source_head must differ from target_node",
        )?;
        ok_if(
            ["ours", "theirs", "union", "replay"].contains(&m.strategy.as_str()),
            "memory_merge_strategy",
            &m.strategy,
        )?;
        if let Some(h) = &m.expected_snapshot_ref {
            ok_if(hex64(h), "memory_snapshot_hex", h)?;
        }
        Ok(())
    }

    pub fn cas_file(f: &CasFile) -> R {
        ok_if(nonempty(&f.path), "memory_cas_path", "path must not be empty")?;
        ok_if(hex64(&f.sha256), "memory_cas_sha", &f.sha256)
    }

    pub fn cas(c: &CasSnapshot) -> R {
        ok_if(hex64(&c.snapshot_ref), "memory_snapshot_hex", &c.snapshot_ref)?;
        ok_if(is_file_uri(&c.root_uri), "memory_root_uri", &c.root_uri)?;
        for f in &c.files {
            cas_file(f)?;
        }
        Ok(())
    }

    pub fn rewind_request(r: &RewindRequest) -> R {
        ok_if(nonempty(&r.session_id), "memory_rewind_field", "session_id")?;
        ok_if(is_node_id(&r.target_node), "memory_node_id", &r.target_node)?;
        if let Some(n) = &r.expected_current_node {
            ok_if(is_node_id(n), "memory_node_id", n)?;
        }
        Ok(())
    }

    pub fn rewind_receipt(r: &RewindReceipt) -> R {
        ok_if(is_node_id(&r.target_node), "memory_node_id", &r.target_node)?;
        if let Some(h) = &r.snapshot_ref {
            ok_if(hex64(h), "memory_snapshot_hex", h)?;
        }
        if r.ok {
            ok_if(
                r.atomic == Some(true),
                "memory_rewind_atomic",
                "ok receipt must have atomic == true",
            )?;
            ok_if(
                opt_nonempty(&r.error),
                "memory_rewind_error",
                "error must not be empty when present",
            )?;
        } else {
            ok_if(
                r.error.as_deref().map(nonempty).unwrap_or(false),
                "memory_rewind_error",
                "failed receipt must carry a non-empty error",
            )?;
            ok_if(
                r.files_restored == 0 && r.messages_rewound == 0 && r.tasks_rewound == 0,
                "memory_rewind_counts",
                "failed receipt must report zero counts",
            )?;
        }
        Ok(())
    }

    pub fn memory_entry(e: &MemoryEntry) -> R {
        ok_if(nonempty(&e.entry_id), "memory_entry_field", "entry_id")?;
        ok_if(nonempty(&e.key), "memory_entry_field", "key")?;
        if let Some(n) = &e.node_id {
            ok_if(is_node_id(n), "memory_node_id", n)?;
        }
        ok_if(opt_nonempty(&e.project_id), "memory_entry_field", "project_id")
    }
}

// --------------------------------------------------------------------------- msghub_reme

pub mod msghub_rules {
    use super::*;
    use crate::generated::msghub_reme::*;

    pub fn check(t: &str, p: &Value) -> R {
        match t {
            "RemeRecord" => reme(&decode(p)?),
            "CompiledSkill" => skill(&decode(p)?),
            "SkillStep" => step(&decode(p)?),
            "MicroVerify" => micro_verify(&decode(p)?),
            "ActorIdentity" => actor(&decode(p)?),
            "MsgHubEnvelope" => envelope(&decode(p)?),
            "InterruptRequest" => interrupt(&decode(p)?),
            "InterruptResume" => resume(&decode(p)?),
            other => Err(V::new("unknown_type", other)),
        }
    }

    pub fn reme(r: &RemeRecord) -> R {
        ok_if(nonempty(&r.record_id), "msghub_required_field", "record_id")?;
        ok_if(nonempty(&r.content), "msghub_required_field", "content")?;
        ok_if(
            (0.0..=1.0).contains(&r.confidence),
            "msghub_confidence",
            &format!("confidence {} must be 0..=1", r.confidence),
        )?;
        ok_if(!r.source_files.is_empty(), "msghub_source_files", "source_files must not be empty")?;
        ok_if(
            r.source_files.iter().all(|s| nonempty(s)),
            "msghub_source_files",
            "source_files entries must not be empty",
        )?;
        if let Some(e) = &r.expires_at {
            ok_if(is_rfc3339(e), "msghub_expires_at", e)?;
        }
        ok_if(opt_nonempty(&r.owner_actor), "msghub_required_field", "owner_actor")?;
        if let Some(tags) = &r.tags {
            ok_if(
                tags.iter().all(|t| nonempty(t)),
                "msghub_required_field",
                "tags entries must not be empty",
            )?;
        }
        Ok(())
    }

    pub fn step(s: &SkillStep) -> R {
        ok_if(nonempty(&s.step_id), "msghub_required_field", "step_id")?;
        ok_if(nonempty(&s.tool), "msghub_required_field", "tool")?;
        if let Some(f) = &s.on_fail {
            ok_if(
                ["abort", "fallback", "retry", "ask_user"].contains(&f.as_str()),
                "msghub_step_on_fail",
                f,
            )?;
        }
        Ok(())
    }

    pub fn micro_verify(m: &MicroVerify) -> R {
        ok_if(nonempty(&m.after_step), "msghub_required_field", "after_step")?;
        if let Some(b) = m.budget_ms {
            ok_if(b >= 1, "msghub_required_field", "budget_ms must be >= 1")?;
        }
        Ok(())
    }

    pub fn skill(s: &CompiledSkill) -> R {
        ok_if(nonempty(&s.skill_id), "msghub_required_field", "skill_id")?;
        ok_if(nonempty(&s.name), "msghub_required_field", "name")?;
        ok_if(nonempty(&s.fallback_node), "msghub_required_field", "fallback_node")?;
        ok_if(
            s.token_cost == 0,
            "msghub_skill_token_cost",
            &format!("compiled skill token_cost must be 0, got {}", s.token_cost),
        )?;
        ok_if(!s.steps.is_empty(), "msghub_skill_steps", "steps must not be empty")?;
        ok_if(
            !s.micro_verify.is_empty(),
            "msghub_skill_micro_verify",
            "micro_verify must not be empty",
        )?;
        ok_if(
            s.deterministic != Some(false),
            "msghub_skill_deterministic",
            "deterministic must not be false",
        )?;
        for st in &s.steps {
            step(st)?;
        }
        for mv in &s.micro_verify {
            micro_verify(mv)?;
            ok_if(
                s.steps.iter().any(|st| st.step_id == mv.after_step),
                "msghub_skill_after_step",
                &format!("micro_verify.after_step {} not in steps", mv.after_step),
            )?;
        }
        if let Some(v) = s.version {
            ok_if(v >= 1, "msghub_required_field", "version must be >= 1")?;
        }
        ok_if(opt_nonempty(&s.source_record_id), "msghub_required_field", "source_record_id")?;
        Ok(())
    }

    pub fn actor(a: &ActorIdentity) -> R {
        ok_if(nonempty(&a.actor_id), "msghub_required_field", "actor_id")?;
        ok_if(nonempty(&a.display_name), "msghub_required_field", "display_name")?;
        ok_if(nonempty(&a.department_id), "msghub_required_field", "department_id")?;
        ok_if(
            ["human", "agent", "service"].contains(&a.kind.as_str()),
            "msghub_actor_kind",
            &a.kind,
        )?;
        ok_if(!a.roles.is_empty(), "msghub_required_field", "roles must not be empty")?;
        ok_if(
            a.roles.iter().all(|r| nonempty(r)),
            "msghub_required_field",
            "roles entries must not be empty",
        )?;
        ok_if(opt_nonempty(&a.tenant_id), "msghub_required_field", "tenant_id")?;
        Ok(())
    }

    pub fn envelope(e: &MsgHubEnvelope) -> R {
        ok_if(nonempty(&e.message_id), "msghub_required_field", "message_id")?;
        ok_if(
            nonempty(&e.correlation_id),
            "msghub_envelope_correlation",
            "correlation_id must not be empty",
        )?;
        ok_if(
            !e.rbac_scope.is_empty(),
            "msghub_envelope_rbac",
            "rbac_scope must not be empty",
        )?;
        ok_if(
            e.from_actor.actor_id != e.to_actor.actor_id,
            "msghub_envelope_self_send",
            "from_actor and to_actor must differ",
        )?;
        actor(&e.from_actor)?;
        actor(&e.to_actor)?;
        const KINDS: [&str; 6] = ["request", "reply", "event", "interrupt", "resume", "broadcast"];
        ok_if(KINDS.contains(&e.kind.as_str()), "msghub_envelope_kind", &e.kind)?;
        if e.kind == "reply" {
            ok_if(
                e.reply_to.as_deref().map(nonempty).unwrap_or(false),
                "msghub_envelope_reply_to",
                "kind=reply requires reply_to",
            )?;
        }
        if let Some(ttl) = e.ttl_ms {
            ok_if(ttl >= 1, "msghub_required_field", "ttl_ms must be >= 1")?;
        }
        ok_if(opt_nonempty(&e.reply_to), "msghub_envelope_reply_to", "reply_to")?;
        Ok(())
    }

    pub fn interrupt(i: &InterruptRequest) -> R {
        ok_if(nonempty(&i.interrupt_id), "msghub_required_field", "interrupt_id")?;
        ok_if(nonempty(&i.session_id), "msghub_required_field", "session_id")?;
        ok_if(nonempty(&i.turn_id), "msghub_required_field", "turn_id")?;
        ok_if(nonempty(&i.reason), "msghub_required_field", "reason")?;
        ok_if(nonempty(&i.requested_by), "msghub_required_field", "requested_by")?;
        if let Some(h) = &i.snapshot_ref {
            ok_if(hex64(h), "memory_snapshot_hex", h)?;
        }
        if i.durable {
            match &i.snapshot_ref {
                Some(h) if hex64(h) => {}
                _ => {
                    return Err(V::new(
                        "msghub_interrupt_durable_snapshot",
                        "durable interrupt requires a 64-hex snapshot_ref",
                    ))
                }
            }
        }
        if let Some(d) = i.deadline_ms {
            ok_if(d >= 1, "msghub_required_field", "deadline_ms must be >= 1")?;
        }
        Ok(())
    }

    pub fn resume(r: &InterruptResume) -> R {
        ok_if(nonempty(&r.interrupt_id), "msghub_required_field", "interrupt_id")?;
        ok_if(nonempty(&r.session_id), "msghub_required_field", "session_id")?;
        ok_if(nonempty(&r.turn_id), "msghub_required_field", "turn_id")?;
        ok_if(nonempty(&r.resumed_by), "msghub_required_field", "resumed_by")?;
        ok_if(
            r.state_persisted,
            "msghub_resume_state",
            "state_persisted must be true",
        )?;
        if let Some(h) = &r.snapshot_ref {
            ok_if(hex64(h), "memory_snapshot_hex", h)?;
        }
        if let (Some(s), Some(t)) = (r.suspended_at_ms, r.resumed_at_ms) {
            ok_if(
                t >= s,
                "msghub_resume_time_order",
                &format!("resumed_at_ms {t} < suspended_at_ms {s}"),
            )?;
        }
        ok_if(opt_nonempty(&r.inject_text), "msghub_required_field", "inject_text")?;
        Ok(())
    }
}

// --------------------------------------------------------------------------- live_session

pub mod live_session_rules {
    use super::*;
    use crate::generated::live_session::*;

    pub fn check(t: &str, p: &Value) -> R {
        match t {
            "LiveDescriptor" => descriptor(&decode(p)?),
            "BridgeHandshakeResponse" => handshake(&decode(p)?),
            "SessionContextResponse" => session_context(&decode(p)?),
            "LiveRecordRequest" => record(&decode(p)?),
            "LiveApprovalRequest" => approval(&decode(p)?),
            "LiveEventEnvelope" => event(&decode(p)?),
            "WindowRestoreRequest" => window_restore(&decode(p)?),
            "DesktopLeaseClaim" => lease(&decode(p)?),
            other => Err(V::new("unknown_type", other)),
        }
    }

    fn field(name: &str, value: &str) -> R {
        ok_if(nonempty(value), "live_session_required_field", name)
    }

    fn capabilities(caps: &[String]) -> R {
        ok_if(
            !caps.is_empty(),
            "live_session_capabilities",
            "capabilities must not be empty",
        )?;
        ok_if(
            caps.iter().all(|c| nonempty(c)),
            "live_session_capabilities",
            "capabilities entries must not be empty",
        )
    }

    pub fn descriptor(d: &LiveDescriptor) -> R {
        field("session_id", &d.session_id)?;
        ok_if(d.min_bridge_v >= 1, "live_session_versions", "min_bridge_v must be >= 1")?;
        ok_if(
            d.max_bridge_v >= d.min_bridge_v,
            "live_session_versions",
            "max_bridge_v must be >= min_bridge_v",
        )?;
        capabilities(&d.capabilities)?;
        field("hide_mode", &d.hide_mode)?;
        ok_if(
            opt_nonempty(&d.remote_relay_url),
            "live_session_required_field",
            "remote_relay_url",
        )
    }

    pub fn handshake(h: &BridgeHandshakeResponse) -> R {
        field("host_version", &h.host_version)?;
        capabilities(&h.capabilities)?;
        ok_if(
            h.negotiated_v >= 1,
            "live_session_versions",
            "negotiated_v must be >= 1",
        )
    }

    pub fn session_context(c: &SessionContextResponse) -> R {
        field("session_id", &c.session_id)?;
        field("workspace", &c.workspace)?;
        field("active_model", &c.active_model)
    }

    pub fn record(r: &LiveRecordRequest) -> R {
        field("session_id", &r.session_id)?;
        field("action_id", &r.action_id)?;
        field("status", &r.status)?;
        ok_if(
            ["verified", "uncertain", "blocked"].contains(&r.status.as_str()),
            "live_session_record_status",
            &r.status,
        )?;
        field("summary", &r.summary)
    }

    pub fn approval(a: &LiveApprovalRequest) -> R {
        field("session_id", &a.session_id)?;
        field("action_id", &a.action_id)?;
        field("approval_nonce", &a.approval_nonce)?;
        field("summary", &a.summary)
    }

    pub fn event(e: &LiveEventEnvelope) -> R {
        field("session_id", &e.session_id)?;
        field("event_type", &e.event_type)?;
        ok_if(e.seq >= 1, "live_session_event", "seq must be >= 1")?;
        ok_if(
            serde_json::from_str::<Value>(&e.payload_json).is_ok(),
            "live_session_event",
            "payload_json must be valid JSON",
        )
    }

    pub fn window_restore(w: &WindowRestoreRequest) -> R {
        field("session_id", &w.session_id)?;
        field("reason", &w.reason)
    }

    pub fn lease(l: &DesktopLeaseClaim) -> R {
        field("lease_id", &l.lease_id)?;
        field("session_id", &l.session_id)?;
        ok_if(l.holder_pid >= 1, "live_session_lease", "holder_pid must be >= 1")?;
        ok_if(l.fencing_token >= 1, "live_session_lease", "fencing_token must be >= 1")?;
        ok_if(l.ttl_ms >= 1000, "live_session_lease", "ttl_ms must be >= 1000")
    }
}

/// Negotiated version must fall inside the descriptor's advertised window when accepted.
pub fn validate_live_handshake(
    desc: &live_session::LiveDescriptor,
    hs: &live_session::BridgeHandshakeResponse,
) -> R {
    if !hs.accepted {
        return Ok(());
    }
    ok_if(
        hs.negotiated_v >= desc.min_bridge_v && hs.negotiated_v <= desc.max_bridge_v,
        "live_session_versions",
        &format!(
            "negotiated_v {} outside [{}, {}]",
            hs.negotiated_v, desc.min_bridge_v, desc.max_bridge_v
        ),
    )
}

/// Fencing tokens must strictly increase per lease_id.
pub fn validate_live_lease_sequence(claims: &[live_session::DesktopLeaseClaim]) -> R {
    let mut seen: Vec<(&str, u64)> = Vec::new();
    for c in claims {
        live_session_rules::lease(c)?;
        if let Some((_, prev)) = seen.iter().find(|(id, _)| *id == c.lease_id.as_str()) {
            ok_if(
                c.fencing_token > *prev,
                "live_session_lease",
                &format!(
                    "fencing_token {} not increasing for lease {}",
                    c.fencing_token, c.lease_id
                ),
            )?;
        }
        seen.push((c.lease_id.as_str(), c.fencing_token));
    }
    Ok(())
}

/// seq must increase monotonically per session_id.
pub fn validate_live_event_sequence(events: &[live_session::LiveEventEnvelope]) -> R {
    let mut seen: Vec<(&str, u64)> = Vec::new();
    for e in events {
        live_session_rules::event(e)?;
        if let Some((_, prev)) = seen.iter().find(|(id, _)| *id == e.session_id.as_str()) {
            ok_if(
                e.seq > *prev,
                "live_session_event",
                &format!(
                    "seq {} not monotonic after {} for session {}",
                    e.seq, prev, e.session_id
                ),
            )?;
        }
        seen.push((e.session_id.as_str(), e.seq));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn helper_predicates() {
        assert!(is_ref_id("@s12ab:e34"));
        assert!(!is_ref_id("@s12AB:e34"));
        assert!(!is_ref_id("@s:e1"));
        assert!(!is_ref_id("s12:e1"));
        assert!(hex64(&"a".repeat(64)));
        assert!(!hex64(&"A".repeat(64)));
        assert!(!hex64(&"a".repeat(63)));
        assert!(is_node_id("n_abcd"));
        assert!(!is_node_id("n_ab"));
        assert!(is_branch_id("b_ab"));
        assert!(is_tool_name("search_docs"));
        assert!(!is_tool_name("Search"));
        assert!(is_plugin_name("lyon-plug_1"));
        assert!(is_semver("1.2.3"));
        assert!(!is_semver("1.2"));
        assert!(is_file_uri("file:///tmp/x"));
        assert!(is_rfc3339("2026-01-02T03:04:05Z"));
        assert!(is_rfc3339("2026-01-02T03:04:05.123+08:00"));
        assert!(!is_rfc3339("2026-13-02T03:04:05Z"));
        assert!(!is_rfc3339("2026-01-02 03:04:05Z"));
    }

    #[test]
    fn sha256_checker_matches_bytes() {
        // sha256("") = e3b0c442...
        let empty = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        assert!(validate_bytes_sha256(b"", empty).is_ok());
        assert_eq!(validate_bytes_sha256(b"x", empty).unwrap_err().code, "plugins_sha256_mismatch");
        assert_eq!(validate_bytes_sha256(b"", "zz").unwrap_err().code, "plugins_sha256_hex");
    }

    #[test]
    fn stream_sequence_must_be_strictly_increasing() {
        let ev = |seq: u64| acp_jsonrpc::StreamEvent {
            stream_id: "s1".into(),
            seq,
            event: "delta".into(),
            data: None,
            ts_ms: None,
        };
        assert!(validate_stream_sequence(&[ev(1), ev(2), ev(3)]).is_ok());
        assert_eq!(
            validate_stream_sequence(&[ev(1), ev(1)]).unwrap_err().code,
            "acp_stream_seq"
        );
    }

    #[test]
    fn steering_priority_ordering_is_enforced() {
        let mk = |id: u64, prio: u32| {
            json!({
                "id": id, "text": "t", "priority": prio, "source": "terminal"
            })
        };
        let good = json!({"turn_id": "t1", "checkpoint": "cp2_tool_wave_skip", "delivered": [mk(2, 4), mk(1, 2)]});
        assert!(validate("steering", "SteeredEvent", &good).is_ok());
        let bad = json!({"turn_id": "t1", "checkpoint": "cp2_tool_wave_skip", "delivered": [mk(1, 2), mk(2, 4)]});
        assert_eq!(
            validate("steering", "SteeredEvent", &bad).unwrap_err().code,
            "steering_priority_ordering"
        );
    }

    #[test]
    fn unknown_contract_and_type_are_rejected() {
        assert_eq!(validate("nope", "X", &json!({})).unwrap_err().code, "unknown_contract");
        assert_eq!(validate("steering", "Nope", &json!({})).unwrap_err().code, "unknown_type");
        assert_eq!(
            validate("steering", "SteeringItem", &json!([])).unwrap_err().code,
            "payload_not_object"
        );
    }

    #[test]
    fn live_session_rules_and_sequences() {
        let desc = json!({
            "session_id": "s1", "min_bridge_v": 1, "max_bridge_v": 3,
            "capabilities": ["observe"], "execution_mode": "auto_act", "hide_mode": "tray"
        });
        validate("live_session", "LiveDescriptor", &desc).unwrap();
        let inverted = json!({
            "session_id": "s1", "min_bridge_v": 3, "max_bridge_v": 1,
            "capabilities": ["observe"], "execution_mode": "auto_act", "hide_mode": "tray"
        });
        assert_eq!(
            validate("live_session", "LiveDescriptor", &inverted).unwrap_err().code,
            "live_session_versions"
        );
        let ev = json!({"seq": 1, "session_id": "s1", "event_type": "tick", "payload_json": "{}"});
        validate("live_session", "LiveEventEnvelope", &ev).unwrap();
        let bad_ev = json!({"seq": 1, "session_id": "s1", "event_type": "tick", "payload_json": "{oops"});
        assert_eq!(
            validate("live_session", "LiveEventEnvelope", &bad_ev).unwrap_err().code,
            "live_session_event"
        );
                let short_ttl = json!({"lease_id": "l1", "session_id": "s1", "holder_pid": 7, "fencing_token": 2, "ttl_ms": 500});
        assert_eq!(
            validate("live_session", "DesktopLeaseClaim", &short_ttl).unwrap_err().code,
            "live_session_lease"
        );
                let lease = json!({"lease_id": "l1", "session_id": "s1", "holder_pid": 7, "fencing_token": 2, "ttl_ms": 1000});
        let first: live_session::DesktopLeaseClaim = decode(&lease).unwrap();
        let stale = live_session::DesktopLeaseClaim { fencing_token: 1, ..first.clone() };
        assert_eq!(
            validate_live_lease_sequence(&[first, stale]).unwrap_err().code,
            "live_session_lease"
        );
        let hs: live_session::BridgeHandshakeResponse = decode(&json!({
            "negotiated_v": 9, "host_version": "1.0", "capabilities": ["observe"], "accepted": true
        }))
        .unwrap();
        assert_eq!(
            validate_live_handshake(&decode(&desc).unwrap(), &hs).unwrap_err().code,
            "live_session_versions"
        );
        let events: Vec<live_session::LiveEventEnvelope> = vec![decode(&ev).unwrap(), decode(&ev).unwrap()];
        assert_eq!(
            validate_live_event_sequence(&events).unwrap_err().code,
            "live_session_event"
        );
    }

    #[test]
    fn desktop_w01_watch_and_act_and_error_codes() {
        validate("desktop", "WatchAndActSpec", &json!({"id": "w1", "timeout_ms": 50})).unwrap();
        validate("desktop", "WatchAndActSpec", &json!({"id": "w1", "timeout_ms": 15000})).unwrap();
        for (payload, code) in [
            (json!({"timeout_ms": 500}), "desktop_watch_id"),
            (json!({"id": "", "timeout_ms": 500}), "desktop_watch_id"),
            (json!({"id": "w1"}), "desktop_watch_timeout"),
            (json!({"id": "w1", "timeout_ms": 49}), "desktop_watch_timeout"),
            (json!({"id": "w1", "timeout_ms": 15001}), "desktop_watch_timeout"),
            (json!({"id": "w1", "timeout_ms": 500.5}), "desktop_watch_timeout"),
        ] {
            assert_eq!(validate("desktop", "WatchAndActSpec", &payload).unwrap_err().code, code);
        }
        // All 14 DesktopErrorCode values validate on a receipt; unknown ones are rejected.
        for code in [
            "STALE_REF", "STALE_FRAME", "SAFETY_BLOCKED", "APPROVAL_REQUIRED", "HUMAN_TAKEOVER",
            "VERIFY_MISMATCH", "S2_UNAVAILABLE", "UIPI_BLOCKED", "OVERLAY_UNSAFE", "LEASE_EXPIRED",
            "MODIFIER_CONFLICT", "COPILOT_MODE_READONLY", "TARGET_OCCLUDED", "DESKTOP_LOCKED_OR_UAC",
        ] {
            let receipt = json!({
                "action_id": "a1", "primitive": "click", "stealth_tier": "S1_semantic",
                "latency_ms": 1.0, "verified": false, "micro_verify_ms": 0.5, "stale_ref": false,
                "ok": false, "error": "failed", "error_code": code
            });
            validate("desktop", "ActionReceipt", &receipt).unwrap();
        }
        let bogus = json!({
            "action_id": "a1", "primitive": "click", "stealth_tier": "S1_semantic",
            "latency_ms": 1.0, "verified": false, "micro_verify_ms": 0.5, "stale_ref": false,
            "ok": false, "error": "failed", "error_code": "MADE_UP_CODE"
        });
        assert_eq!(validate("desktop", "ActionReceipt", &bogus).unwrap_err().code, "deserialize");
    }

    #[test]
    fn desktop_w01_signed_coords_and_execution_mode() {
        for payload in [
            json!({"primitive": "move", "x": -32768, "y": -400}),
            json!({"primitive": "click", "ref_id": "@s1:e10", "x": 32768, "y": -1920}),
            json!({"primitive": "down", "x": -1920, "point": {"x": -100, "y": 200}}),
            json!({"primitive": "scroll", "dx": -32768, "dy": 32768}),
            json!({
                "primitive": "drag_path", "ref_id": "@s1:e10",
                "path": [{"x": -32768, "y": -32768}, {"x": 32768, "y": 32768}],
                "execution_mode": "copilot_guide"
            }),
            json!({"primitive": "move", "x": -1920, "y": -400, "execution_mode": "auto_act", "monitor_id": 64}),
        ] {
            validate("desktop", "ActionSpec", &payload).unwrap();
        }
        for payload in [
            json!({"primitive": "move", "x": -32769, "y": 0}),
            json!({"primitive": "move", "x": 0, "y": 32769}),
            json!({"primitive": "release", "x": -40000, "y": 0}),
            json!({"primitive": "scroll", "dx": 40000, "dy": 0}),
            json!({"primitive": "drag_path", "ref_id": "@s1:e10",
                   "path": [{"x": -40000, "y": 0}, {"x": 0, "y": 0}]}),
        ] {
            assert_eq!(validate("desktop", "ActionSpec", &payload).unwrap_err().code, "desktop_coords");
        }
        let bad_mode = json!({"primitive": "click", "ref_id": "@s1:e10", "execution_mode": "ghost_mode"});
        assert_eq!(validate("desktop", "ActionSpec", &bad_mode).unwrap_err().code, "deserialize");
    }
}
