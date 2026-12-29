use super::*;

/// Up to [`IDENTIFIER_LIMIT`] test files under `root` that reference any of `names`,
/// searched within [`SCAN_BUDGET`] with [`SCAN_SKIP`] directories left out.
pub(crate) fn affected_tests(root: &std::path::Path, names: &[String]) -> Vec<String> {
    if names.is_empty() {
        return Vec::new();
    }
    let deadline = Instant::now() + SCAN_BUDGET;
    let mut found = Vec::new();
    let mut queue = vec![root.to_path_buf()];
    while let Some(dir) = queue.pop() {
        if Instant::now() > deadline {
            break;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten().take(4096) {
            if Instant::now() > deadline {
                break;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if kind.is_dir() {
                if !SCAN_SKIP.contains(&entry.file_name().to_string_lossy().as_ref()) {
                    queue.push(path);
                }
                continue;
            }
            let shown = display_rel(root, &path);
            if !looks_like_test_path(&shown) {
                continue;
            }
            let mut bytes = Vec::new();
            let Ok(mut file) = std::fs::File::open(&path) else {
                continue;
            };
            let mut head = std::io::Read::take(&mut file, 4 * 1024 * 1024);
            if std::io::Read::read_to_end(&mut head, &mut bytes).is_err() {
                continue;
            }
            let text = String::from_utf8_lossy(&bytes);
            if names.iter().any(|name| contains_word(&text, name)) {
                found.push(shown);
                if found.len() == IDENTIFIER_LIMIT {
                    return found;
                }
            }
        }
    }
    found.sort();
    found
}

/// Whether `text` contains the ASCII identifier `name` as a whole word.
pub(crate) fn contains_word(text: &str, name: &str) -> bool {
    let bytes = text.as_bytes();
    let identifier = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
    let mut from = 0;
    while let Some(offset) = text[from..].find(name) {
        let start = from + offset;
        let end = start + name.len();
        let glued = (start > 0 && identifier(bytes[start - 1]))
            || (end < bytes.len() && identifier(bytes[end]));
        if !glued {
            return true;
        }
        from = end;
    }
    false
}

/// `LYON_MAX_THINK_SECS`: seconds a response may stream reasoning with no body text
/// before the engine cancels it. `0` means unlimited.
pub(crate) fn max_think_secs() -> u64 {
    parse_max_think_secs(&std::env::var("LYON_MAX_THINK_SECS").unwrap_or_default())
}

pub(crate) fn parse_max_think_secs(raw: &str) -> u64 {
    raw.trim().parse().unwrap_or(DEFAULT_MAX_THINK_SECS)
}

/// Whether a step reasoned for longer than `limit` with nothing else to show for it.
pub(crate) fn think_too_long(
    limit: Duration,
    elapsed: Duration,
    reasoning_chars: usize,
    body_chars: usize,
) -> bool {
    !limit.is_zero() && elapsed >= limit && body_chars == 0 && reasoning_chars > 0
}

/// One level of reasoning effort lower; `Low` and `None` both end at `None`.
pub(crate) fn lower_effort(effort: crate::Effort) -> crate::Effort {
    use crate::Effort;
    match effort {
        Effort::Max | Effort::XHigh => Effort::High,
        Effort::High => Effort::Medium,
        Effort::Medium => Effort::Low,
        Effort::Minimal | Effort::Low | Effort::None => Effort::None,
    }
}

/// What a streaming response has produced so far; read by the think watchdog.
#[derive(Default)]
pub(crate) struct StreamTally {
    pub(crate) reasoning_chars: std::sync::atomic::AtomicUsize,
    pub(crate) body_chars: std::sync::atomic::AtomicUsize,
}

/// The live loop's pruner: once the history crosses 96 KiB, the 8 newest tool results stay
/// verbatim and older oversized ones (>2048B) are compacted into head+tail previews. The
/// compacted set only moves in whole groups of 8 tool results, so the pruned prefix stays
/// byte-identical for up to 8 consecutive tool steps and the upstream prompt cache keeps
/// hitting instead of expiring on every step.
pub(crate) fn prune_stale_tool_outputs_if_large(history: &[Value]) -> Option<Vec<Value>> {
    let total_bytes: usize = history
        .iter()
        .map(|m| m["content"].as_str().map_or(0, str::len))
        .sum();
    if total_bytes < 96 * 1024 {
        return None;
    }
    prune_stale_tool_outputs_with_keep(history, 8, true)
}

#[allow(dead_code)]
pub(crate) fn prune_stale_tool_outputs(history: &[Value]) -> Option<Vec<Value>> {
    prune_stale_tool_outputs_with_keep(history, 2, false)
}

/// Keeps the `keep_recent` newest tool messages verbatim and compacts the older ones. With
/// `quantize`, the compacted set is cut down to a whole number of 8 tool messages.
pub(crate) fn prune_stale_tool_outputs_with_keep(
    history: &[Value],
    keep_recent: usize,
    quantize: bool,
) -> Option<Vec<Value>> {
    const PRUNE_THRESHOLD: usize = 2048;
    const HEAD_BYTES: usize = 700;
    const TAIL_BYTES: usize = 300;
    let mut prunable = history.iter().filter(|m| m["role"] == "tool").count().checked_sub(keep_recent)?;
    if quantize {
        prunable -= prunable % 8;
    }
    if prunable == 0 {
        return None;
    }
    let cutoff = history
        .iter()
        .enumerate()
        .filter(|(_, m)| m["role"] == "tool")
        .map(|(i, _)| i)
        .nth(prunable - 1)?
        + 1;
    let needs_prune = history[..cutoff].iter().any(|m| {
        m["role"] == "tool"
            && m["content"]
                .as_str()
                .is_some_and(|s| s.len() > PRUNE_THRESHOLD)
    });
    if !needs_prune {
        return None;
    }
    let mut out = history.to_vec();
    for m in &mut out[..cutoff] {
        if m["role"] == "tool"
            && let Some(s) = m["content"].as_str()
            && s.len() > PRUNE_THRESHOLD
        {
            if let Some(short) = compact_shell_output(s, HEAD_BYTES + TAIL_BYTES) {
                m["content"] = json!(short);
                continue;
            }
            let mut h = HEAD_BYTES.min(s.len());
            while h > 0 && !s.is_char_boundary(h) {
                h -= 1;
            }
            let mut t = s.len().saturating_sub(TAIL_BYTES);
            while t < s.len() && !s.is_char_boundary(t) {
                t += 1;
            }
            if t > h {
                let omitted = t - h;
                m["content"] = json!(format!(
                    "{}\n...[pruned {omitted} bytes of older tool output; re-read if needed]...\n{}",
                    &s[..h],
                    &s[t..]
                ));
            }
        }
    }
    Some(out)
}

pub(crate) fn classify_tool_cluster(name: &str) -> lyon_contracts::tool_router::ToolCluster {
    use lyon_contracts::tool_router::ToolCluster;
    match name {
        "read_file" | "edit_file" | "write_file" | "apply_patch" | "list_dir" | "find_files"
        | "grep_search" | "glob" | "grep" | "code_definition" | "code_references"
        | "code_symbols" | "code_hover" | "code_diagnostics" | "repo_map" | "ast_edit" => ToolCluster::Codeintel,
        n if n.starts_with("desktop_") => ToolCluster::Desktop,
        "browser" | "web_search" | "web_fetch" => ToolCluster::Browser,
        "delegate" | "orchestrate" | "manage_task" | "swarm" | "message_agent" | "steer_agent" | "wait_agents" => ToolCluster::SwarmCompiler,
        "remember" | "recall_memory" => ToolCluster::MemoryTimetravel,
        n if n.starts_with("memory_") || n.starts_with("rewind") => ToolCluster::MemoryTimetravel,
        n if n.starts_with("meeting_") || n.starts_with("routine_") => ToolCluster::AutomationMeeting,
        n if n.starts_with("mcp_") || n.starts_with("load_mcp") => ToolCluster::Connectors,
        _ => ToolCluster::SystemDocs,
    }
}

/// Read-only fail-closed ladder: the fallback working set climbs this list in order, so even a
/// routing error still leaves a usable `>= 8` tool working set whenever the toolset offers one.
const SAFE_FALLBACK_LADDER: [&str; 15] = [
    "read_file",
    "list_dir",
    "find_files",
    "grep_search",
    "glob",
    "grep",
    "view_image",
    "load_skill",
    "read_tool_output",
    "read_tasks",
    "remember",
    "recall_memory",
    "code_symbols",
    "repo_map",
    "update_tasks",
];

/// Tools that change state or inject input: the fail-closed fallback never backfills them.
pub(crate) fn is_mutating_tool(name: &str) -> bool {
    matches!(
        name,
        "shell"
            | "shell_pool"
            | "desktop_act"
            | "desktop_reflex"
            | "background_run"
            | "write_file"
            | "edit_file"
            | "apply_patch"
            | "ast_edit"
            | "office_create"
            | "browser"
    )
}

/// The Wave 1A invariant: a routed working set is always `8 <= active <= 15` whenever at least 8
/// non-denied candidates exist. Denied tools are never backfilled; mutating tools are only
/// backfilled when the ladder itself cannot reach the floor.
pub(crate) fn enforce_active_band(
    mut active: Vec<Value>,
    by_name: &HashMap<String, Value>,
    deny_set: &HashSet<&str>,
    cap: usize,
) -> Vec<Value> {
    active.truncate(cap);
    if active.len() >= lyon_contracts::ACTIVE_TOOLS_TARGET_MIN {
        return active;
    }
    let mut present: HashSet<String> = active
        .iter()
        .filter_map(|d| d["function"]["name"].as_str().map(str::to_owned))
        .collect();
    let mut remaining: Vec<(&String, &Value)> = by_name
        .iter()
        .filter(|(n, _)| !deny_set.contains(n.as_str()) && !present.contains(n.as_str()))
        .collect();
    remaining.sort_by(|a, b| a.0.cmp(b.0));
    // Read-only candidates first; mutating ones only when the read-only pool cannot reach the floor.
    for tier in [false, true] {
        for (name, def) in remaining.iter().filter(|(n, _)| is_mutating_tool(n) == tier) {
            if active.len() >= lyon_contracts::ACTIVE_TOOLS_TARGET_MIN {
                return active;
            }
            if !present.insert((*name).clone()) {
                continue;
            }
            active.push((*def).clone());
        }
    }
    active
}

/// Read-only fallback set: the safe ladder first, then other non-denied read-only candidates,
/// deterministically capped at `cap`.
pub(crate) fn fallback_definitions(by_name: &HashMap<String, Value>, deny_set: &HashSet<&str>, cap: usize) -> Vec<Value> {
    let mut out: Vec<(&str, &Value)> = Vec::new();
    let mut taken: HashSet<&str> = HashSet::new();
    for name in SAFE_FALLBACK_LADDER {
        if deny_set.contains(name) || !taken.insert(name) {
            continue;
        }
        if let Some(def) = by_name.get(name) {
            out.push((name, def));
        }
    }
    if out.len() < cap {
        let mut rest: Vec<(&String, &Value)> = by_name
            .iter()
            .filter(|(n, _)| !deny_set.contains(n.as_str()) && !is_mutating_tool(n) && !taken.contains(n.as_str()))
            .collect();
        rest.sort_by(|a, b| a.0.cmp(b.0));
        out.extend(rest.into_iter().map(|(n, d)| (n.as_str(), d)));
    }
    out.truncate(cap);
    out.into_iter().map(|(_, d)| d.clone()).collect()
}

/// Dynamically routes toolsets (>15 schemas, or when `LYON_TOOL_ROUTER=1`) through
/// `lyon_core::tool_router::ToolRouter` down to a deterministic sorted `8..=15` schema band per
/// turn.
///
/// Fails closed: denied tools are stripped unconditionally before routing and on any fallback,
/// and routing errors NEVER return the unfiltered tool list or exceed the 15-schema ceiling.
pub(crate) fn route_tool_definitions_for_intent(
    definitions: &[Value],
    turn_id: &str,
    intent: &str,
    deny: &[String],
    cap: Option<u32>,
) -> (Vec<Value>, Option<lyon_contracts::tool_router::ToolRouteResponse>) {
    use lyon_contracts::desktop::RiskLevel;
    use lyon_contracts::tool_router::{ToolDescriptor, ToolRouteRequest};
    use lyon_core::tool_router::ToolRouter;

    let deny_set: HashSet<&str> = deny.iter().map(String::as_str).collect();
    let effective_cap = cap.unwrap_or(15).clamp(8, 15);
    let mut by_name: HashMap<String, Value> = HashMap::new();
    let mut descriptors = Vec::new();
    let mut candidates = Vec::new();
    for def in definitions {
        let Some(name) = def["function"]["name"].as_str() else {
            continue;
        };
        if deny_set.contains(name) || by_name.contains_key(name) {
            continue;
        }
        by_name.insert(name.to_owned(), def.clone());
        candidates.push(name.to_owned());
        descriptors.push(ToolDescriptor {
            name: name.to_owned(),
            cluster: classify_tool_cluster(name),
            description: def["function"]["description"].as_str().map(str::to_owned),
            risk: match name {
                "shell" | "desktop_act" => RiskLevel::IrreversibleCommit,
                "write_file" | "edit_file" | "apply_patch" | "office_create" | "ast_edit" => RiskLevel::ReversibleUi,
                _ => RiskLevel::SafeRead,
            },
            cost_ms: 10,
            input_schema: def["function"].get("parameters").cloned(),
            requires_approval: Some(matches!(name, "shell" | "desktop_act")),
            plugin: None,
        });
    }
    if candidates.is_empty() {
        return (Vec::new(), None);
    }
    let router = ToolRouter::new(descriptors);
    let req = ToolRouteRequest {
        turn_id: if turn_id.trim().is_empty() { "turn_1".to_owned() } else { turn_id.to_owned() },
        intent: if intent.trim().is_empty() { "general task".to_owned() } else { intent.to_owned() },
        candidate_tools: candidates.into_iter().take(64).collect(),
        profile_layers: None,
        active_tools_cap: Some(effective_cap),
    };
    let routed = match router.route(&req, deny) {
        Ok(resp) => {
            let mut active_defs = Vec::with_capacity(resp.active_tools.len().min(effective_cap as usize));
            for name in &resp.active_tools {
                if deny_set.contains(name.as_str()) {
                    continue;
                }
                if let Some(def) = by_name.get(name) {
                    active_defs.push(def.clone());
                    if active_defs.len() >= effective_cap as usize {
                        break;
                    }
                }
            }
            (active_defs, Some(resp))
        }
        Err(_) => (fallback_definitions(&by_name, &deny_set, effective_cap as usize), None),
    };
    let active = enforce_active_band(routed.0, &by_name, &deny_set, effective_cap as usize);
    (active, routed.1)
}

pub(crate) fn next_attempt() -> u64 {
    static ATTEMPT: AtomicU64 = AtomicU64::new(1);
    ATTEMPT.fetch_add(1, Ordering::Relaxed)
}

pub(crate) fn short_prefix_hash(text: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(text.as_bytes());
    let mut out = String::with_capacity(16);
    for b in &digest[..8] {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}
