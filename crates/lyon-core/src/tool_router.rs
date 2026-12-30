//! Dynamic Tool Router over the 8 canonical `lyon_contracts::tool_router::ToolCluster`s.
//!
//! Personal edition: no profile layers, no RBAC. One intent string, a candidate list and a deny
//! list go in; a deterministic, contract-valid [`ToolRouteResponse`] comes out. Both the request
//! and the response are run through `lyon_contracts::validate("tool_router", ..)`.

use std::collections::{BTreeMap, BTreeSet};

use lyon_contracts::tool_router::{EffectRegistration, ToolCluster, ToolDescriptor, ToolRouteRequest, ToolRouteResponse};
use lyon_contracts::{validate, Violation, ACTIVE_TOOLS_MAX, ACTIVE_TOOLS_MIN, ACTIVE_TOOLS_TARGET_MIN};
use serde_json::Value;

pub const DEFAULT_ACTIVE_TOOLS_CAP: u32 = 12;

/// Core file/shell tools that are always worth keeping when they are candidates.
pub const CORE_BASELINE_TOOLS: &[&str] = &["read_file", "edit_file", "write_file", "apply_patch", "shell", "glob", "grep", "grep_search", "find_files", "list_dir", "update_tasks", "read_tasks", "read_tool_output", "remember"];
const SECONDARY_BASELINE_TOOLS: &[&str] = &["background_run", "manage_task", "verify_artifact", "view_image", "office_create", "web_fetch"];

/// Intent keywords that pull a cluster in. Checked as lowercase substring matches on the intent.
fn cluster_keywords(c: ToolCluster) -> &'static [&'static str] {
    match c {
        ToolCluster::Codeintel => &["code", "symbol", "definition", "reference", "diagnos", "lint", "type", "search", "grep", "find", "graph", "call", "import"],
        ToolCluster::Desktop => &["desktop", "screen", "window", "click", "snapshot", "screenshot", "mouse", "keyboard", "focus", "app"],
        ToolCluster::Browser => &["browser", "web", "page", "url", "navigate", "dom", "tab", "scrape", "http"],
        ToolCluster::SystemDocs => &["doc", "manual", "how do", "how to", "explain", "reference", "help", "usage", "man "],
        ToolCluster::SwarmCompiler => &["swarm", "agent", "delegate", "subagent", "parallel", "fan out", "worker", "orchestrat"],
        ToolCluster::AutomationMeeting => &["meeting", "calendar", "schedule", "remind", "note", "transcript", "email", "inbox", "message", "automat"],
        ToolCluster::Connectors => &["connect", "integration", "webhook", "api", "slack", "notion", "jira", "github", "plug"],
        ToolCluster::MemoryTimetravel => &["remember", "memory", "recall", "rewind", "history", "earlier", "before", "undo", "time"],
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteError {
    /// Input request failed the contract.
    InvalidRequest(Violation),
    /// Produced response failed the contract (a router bug).
    InvalidResponse(Violation),
    /// No candidates survived the deny list.
    NoCandidates,
}

impl std::fmt::Display for RouteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidRequest(v) => write!(f, "invalid ToolRouteRequest: {} ({})", v.detail, v.code),
            Self::InvalidResponse(v) => write!(f, "invalid ToolRouteResponse: {} ({})", v.detail, v.code),
            Self::NoCandidates => write!(f, "no candidate tools left after deny list"),
        }
    }
}

impl std::error::Error for RouteError {}

/// Score one tool for an intent: cluster keyword hits + core baseline membership.
pub fn score_tool(name: &str, cluster: Option<ToolCluster>, intent_lower: &str) -> u32 {
    let mut score = 0u32;
    if let Some(c) = cluster {
        if cluster_keywords(c).iter().any(|k| intent_lower.contains(k)) {
            score += 10;
        }
        // The tool's own name hints at its purpose ("code_search" for a code intent).
        let name_tokens: Vec<&str> = name.split('_').collect();
        if name_tokens.iter().any(|t| t.len() >= 3 && intent_lower.contains(t)) {
            score += 4;
        }
    }
    if name.starts_with("mcp__") || name == "load_mcp_tools" {
        score += 5;
    }
    if CORE_BASELINE_TOOLS.contains(&name) {
        score += 2;
    } else if SECONDARY_BASELINE_TOOLS.contains(&name) {
        score += 1;
    }
    score
}

/// Clamps a requested cap: invalid values fall back to the default; the result is always `1..=15`
/// and prefers the `8..=15` target band when enough candidates exist.
pub fn resolve_active_cap(requested: Option<u32>, candidates: usize) -> u32 {
    let mut cap = match requested {
        Some(c) if c >= 1 => c.min(ACTIVE_TOOLS_MAX as u32),
        _ => DEFAULT_ACTIVE_TOOLS_CAP,
    };
    if candidates >= ACTIVE_TOOLS_TARGET_MIN && cap < ACTIVE_TOOLS_TARGET_MIN as u32 {
        cap = ACTIVE_TOOLS_TARGET_MIN as u32;
    }
    let max_useful = candidates.clamp(1, ACTIVE_TOOLS_MAX) as u32;
    cap = cap.min(max_useful).max(1);
    if candidates >= ACTIVE_TOOLS_TARGET_MIN {
        cap = cap.max(ACTIVE_TOOLS_TARGET_MIN as u32);
    }
    cap.clamp(ACTIVE_TOOLS_MIN as u32, ACTIVE_TOOLS_MAX as u32)
}

/// Deterministic dynamic router.
#[derive(Debug, Clone)]
pub struct ToolRouter {
    descriptors: Vec<ToolDescriptor>,
    by_name: BTreeMap<String, ToolDescriptor>,
}

impl ToolRouter {
    pub fn new(descriptors: Vec<ToolDescriptor>) -> Self {
        let by_name = descriptors.iter().map(|d| (d.name.clone(), d.clone())).collect();
        Self { descriptors, by_name }
    }

    pub fn descriptors(&self) -> &[ToolDescriptor] {
        &self.descriptors
    }

    pub fn len(&self) -> usize {
        self.descriptors.len()
    }

    pub fn is_empty(&self) -> bool {
        self.descriptors.is_empty()
    }

    fn json<T: serde::Serialize>(v: &T) -> Value {
        serde_json::to_value(v).expect("tool_router type serializes")
    }

    /// Route a request. Fails closed on invalid input, on an empty post-deny candidate set, or
    /// if the produced response would violate the contract.
    pub fn route(&self, req: &ToolRouteRequest, deny: &[String]) -> Result<ToolRouteResponse, String> {
        validate("tool_router", "ToolRouteRequest", &Self::json(req)).map_err(|v| RouteError::InvalidRequest(v).to_string())?;
        if let Some(layers) = &req.profile_layers
            && layers.iter().any(|l| *l != lyon_contracts::tool_router::ProfileLayer::Personal)
        {
            return Err("enterprise profile layers are not available in Lyon Personal".into());
        }

        let deny_set: BTreeSet<&str> = deny.iter().map(String::as_str).collect();
        let intent_lower = req.intent.to_lowercase();

        // Score known candidates; unknown names are kept with score 0 so the router never drops
        // a tool merely because it is not registered locally. Repeated names collapse first so a
        // duplicated candidate list can never inflate the score pool or slip below the band.
        let mut scored: Vec<(u32, String, Option<ToolCluster>)> = Vec::with_capacity(req.candidate_tools.len());
        let mut seen: BTreeSet<&str> = BTreeSet::new();
        for name in &req.candidate_tools {
            if deny_set.contains(name.as_str()) || !seen.insert(name.as_str()) {
                continue;
            }
            let desc = self.by_name.get(name);
            let cluster = desc.map(|d| d.cluster);
            scored.push((score_tool(name, cluster, &intent_lower), name.clone(), cluster));
        }
        if scored.is_empty() {
            return Err(RouteError::NoCandidates.to_string());
        }

        let cap = resolve_active_cap(req.active_tools_cap, scored.len()) as usize;
        // Highest score first; ties broken by name so the output is a stable sort (KV-cache friendly).
        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        let active: Vec<String> = scored.iter().take(cap).map(|(_, n, _)| n.clone()).collect();
        // Active tools are emitted sorted by name: identical inputs give byte-identical prefixes.
        let mut active_sorted = active;
        active_sorted.sort();
        active_sorted.dedup();
        // Invariant: 8 <= active <= 15 whenever at least 8 distinct eligible candidates exist.
        if scored.len() >= ACTIVE_TOOLS_TARGET_MIN
            && !(ACTIVE_TOOLS_TARGET_MIN..=ACTIVE_TOOLS_MAX).contains(&active_sorted.len())
        {
            return Err(format!(
                "active tool band violated: {} active out of {} candidates",
                active_sorted.len(),
                scored.len()
            ));
        }

        let mut clusters: Vec<ToolCluster> = scored
            .iter()
            .take(cap)
            .filter_map(|(_, _, c)| *c)
            .chain(active_sorted.iter().filter_map(|n| self.by_name.get(n)).map(|d| d.cluster))
            .collect();
        clusters.sort_by_key(|c| c.as_str());
        clusters.dedup();

        let denied: Vec<String> = {
            let mut d: Vec<String> = req.candidate_tools.iter().filter(|n| deny_set.contains(n.as_str())).cloned().collect();
            d.extend(deny.iter().filter(|n| !req.candidate_tools.contains(n)).cloned());
            d.sort();
            d.dedup();
            d
        };

        let reason = format!(
            "cap={cap} candidates={} denied={} top={}",
            scored.len(),
            denied.len(),
            active_sorted.first().map(String::as_str).unwrap_or("")
        );
        let resp = ToolRouteResponse {
            turn_id: req.turn_id.clone(),
            active_tools: active_sorted,
            clusters,
            layers_applied: None,
            denied_tools: if denied.is_empty() { None } else { Some(denied) },
            route_reason: Some(reason),
        };
        validate("tool_router", "ToolRouteResponse", &Self::json(&resp)).map_err(|v| RouteError::InvalidResponse(v).to_string())?;
        Ok(resp)
    }
}

// --------------------------------------------------------------------------- effects

/// Verified cleanup callback executed during sealed unwinding.
pub type EffectCleanupFn = Box<dyn FnOnce() -> Result<String, String> + Send>;

struct OpenEffect {
    registration: EffectRegistration,
    cleanup: Option<EffectCleanupFn>,
}

/// Summary produced by [`EffectTracker::seal_and_unwind`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UnwindReport {
    pub released: Vec<String>,
    pub failed: Vec<(String, String)>,
}

impl UnwindReport {
    pub fn zero_residue(&self) -> bool {
        self.failed.is_empty()
    }
}

/// Tracks open effects for a turn with strict uniqueness, sealed unwinding, and verified cleanup.
#[derive(Default)]
pub struct EffectTracker {
    open: BTreeMap<String, OpenEffect>,
    order: Vec<String>,
    released: Vec<EffectRegistration>,
    sealed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EffectError {
    Unknown(String),
    Duplicate(String),
    Sealed,
    AlreadyReleased(String),
    Invalid(Violation),
    Residue(String),
}

impl std::fmt::Display for EffectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unknown(id) => write!(f, "unknown effect {id}"),
            Self::Duplicate(id) => write!(f, "duplicate effect {id}"),
            Self::Sealed => write!(f, "effect tracker is sealed; no new effects allowed"),
            Self::AlreadyReleased(id) => write!(f, "effect {id} already released"),
            Self::Invalid(v) => write!(f, "invalid EffectRegistration: {} ({})", v.detail, v.code),
            Self::Residue(msg) => write!(f, "effect left residue: {msg}"),
        }
    }
}

impl std::error::Error for EffectError {}

impl EffectTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_sealed(&self) -> bool {
        self.sealed
    }

    pub fn register_with_cleanup(
        &mut self,
        effect: EffectRegistration,
        cleanup: Option<EffectCleanupFn>,
    ) -> Result<(), EffectError> {
        if self.sealed {
            return Err(EffectError::Sealed);
        }
        validate(
            "tool_router",
            "EffectRegistration",
            &serde_json::to_value(&effect).expect("effect serializes"),
        )
        .map_err(EffectError::Invalid)?;
        if effect.released == Some(true) {
            return Err(EffectError::AlreadyReleased(effect.effect_id));
        }
        if self.open.contains_key(&effect.effect_id)
            || self.released.iter().any(|e| e.effect_id == effect.effect_id)
        {
            return Err(EffectError::Duplicate(effect.effect_id));
        }
        let id = effect.effect_id.clone();
        self.order.push(id.clone());
        self.open.insert(
            id,
            OpenEffect {
                registration: effect,
                cleanup,
            },
        );
        Ok(())
    }

    pub fn register(&mut self, effect: EffectRegistration) -> Result<(), EffectError> {
        self.register_with_cleanup(effect, None)
    }

    pub fn release_with_verifier(
        &mut self,
        id: &str,
        verifier: impl FnOnce() -> Result<String, String>,
    ) -> Result<EffectRegistration, EffectError> {
        if !self.open.contains_key(id) {
            return Err(if self.released.iter().any(|e| e.effect_id == id) {
                EffectError::AlreadyReleased(id.to_string())
            } else {
                EffectError::Unknown(id.to_string())
            });
        }
        let evidence = verifier().map_err(EffectError::Residue)?;
        if evidence.trim().is_empty() {
            return Err(EffectError::Residue("verifier returned empty residue evidence".into()));
        }
        let mut open_entry = self.open.remove(id).ok_or_else(|| EffectError::Unknown(id.to_string()))?;
        open_entry.registration.released = Some(true);
        open_entry.registration.residue_check = Some(evidence);
        if let Err(e) = validate(
            "tool_router",
            "EffectRegistration",
            &serde_json::to_value(&open_entry.registration).expect("effect serializes"),
        ) {
            open_entry.registration.released = Some(false);
            open_entry.registration.residue_check = None;
            self.open.insert(id.to_string(), open_entry);
            return Err(EffectError::Invalid(e));
        }
        self.released.push(open_entry.registration.clone());
        Ok(open_entry.registration)
    }

    pub fn release(&mut self, id: &str, residue_check: &str) -> Result<EffectRegistration, EffectError> {
        let check = residue_check.to_owned();
        self.release_with_verifier(id, move || {
            if check.trim().is_empty() {
                Err("residue_check must not be empty".to_owned())
            } else {
                Ok(check)
            }
        })
    }

    pub fn seal_and_unwind(&mut self) -> UnwindReport {
        self.sealed = true;
        let mut report = UnwindReport::default();
        let ids: Vec<String> = self.order.iter().rev().cloned().collect();
        for id in ids {
            let Some(mut entry) = self.open.remove(&id) else {
                continue;
            };
            let cleanup_res = match entry.cleanup.take() {
                Some(f) => f(),
                None => Err("no verified cleanup closure registered".to_owned()),
            };
            match cleanup_res {
                Ok(evidence) if !evidence.trim().is_empty() => {
                    entry.registration.released = Some(true);
                    entry.registration.residue_check = Some(evidence);
                    match validate(
                        "tool_router",
                        "EffectRegistration",
                        &serde_json::to_value(&entry.registration).expect("effect serializes"),
                    ) {
                        Ok(()) => {
                            self.released.push(entry.registration);
                            report.released.push(id);
                        }
                        Err(e) => {
                            entry.registration.released = Some(false);
                            entry.registration.residue_check = None;
                            self.open.insert(id.clone(), entry);
                            report.failed.push((id, e.to_string()));
                        }
                    }
                }
                Ok(_) => {
                    self.open.insert(id.clone(), entry);
                    report.failed.push((id, "cleanup returned empty evidence".to_owned()));
                }
                Err(err) => {
                    self.open.insert(id.clone(), entry);
                    report.failed.push((id, err));
                }
            }
        }
        report
    }

    pub fn open_count(&self) -> usize {
        self.open.len()
    }

    pub fn open_ids(&self) -> Vec<String> {
        self.order
            .iter()
            .filter(|id| self.open.contains_key(*id))
            .cloned()
            .collect()
    }

    pub fn all_released(&self) -> bool {
        self.open.is_empty()
    }

    pub fn released(&self) -> &[EffectRegistration] {
        &self.released
    }

    pub fn assert_zero_residue(&self) -> Result<(), EffectError> {
        if self.open.is_empty() {
            Ok(())
        } else {
            let ids: Vec<&str> = self.open.keys().map(String::as_str).collect();
            Err(EffectError::Residue(format!("unreleased effects: {}", ids.join(", "))))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn desc(name: &str, cluster: ToolCluster, plugin: Option<&str>) -> ToolDescriptor {
        ToolDescriptor {
            name: name.into(),
            cluster,
            description: Some(format!("{name} tool")),
            risk: lyon_contracts::desktop::RiskLevel::SafeRead,
            cost_ms: 10,
            input_schema: Some(serde_json::json!({"type": "object"})),
            requires_approval: None,
            plugin: plugin.map(str::to_string),
        }
    }

    fn catalog() -> Vec<ToolDescriptor> {
        vec![
            desc("code_search", ToolCluster::Codeintel, None),
            desc("code_diagnostics", ToolCluster::Codeintel, None),
            desc("doc_lookup", ToolCluster::SystemDocs, None),
            desc("desktop_click", ToolCluster::Desktop, None),
            desc("desktop_snapshot", ToolCluster::Desktop, None),
            desc("browser_nav", ToolCluster::Browser, None),
            desc("git_status", ToolCluster::Codeintel, None),
            desc("memory_recall", ToolCluster::MemoryTimetravel, None),
            desc("read_file", ToolCluster::Codeintel, None),
            desc("edit_file", ToolCluster::Codeintel, None),
            desc("shell", ToolCluster::Codeintel, None),
            desc("shell_exec", ToolCluster::Codeintel, None),
        ]
    }

    const ALL: [&str; 12] = [
        "code_search", "code_diagnostics", "doc_lookup", "desktop_click", "desktop_snapshot", "browser_nav", "git_status",
        "memory_recall", "read_file", "edit_file", "shell", "shell_exec",
    ];

    fn req(intent: &str, candidates: &[String], cap: Option<u32>) -> ToolRouteRequest {
        ToolRouteRequest {
            turn_id: "turn_6f3a".into(),
            intent: intent.into(),
            candidate_tools: candidates.to_vec(),
            profile_layers: None,
            active_tools_cap: cap,
        }
    }

    fn names(c: &[&str]) -> Vec<String> {
        c.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn route_is_contract_valid_on_both_sides() {
        let r = ToolRouter::new(catalog());
        let resp = r.route(&req("find the definition of foo", &names(&ALL), None), &[]).unwrap();
        for t in &["code_search", "code_diagnostics", "read_file", "edit_file"] {
            assert!(resp.active_tools.contains(&t.to_string()), "{t} should be active for a code intent");
        }
        assert!(resp.clusters.contains(&ToolCluster::Codeintel));
        assert!(resp.route_reason.as_deref().unwrap().contains("cap="));
        assert_eq!(resp.active_tools.len(), 12);
        assert!(resp.active_tools.windows(2).all(|w| w[0] < w[1]), "active tools sorted for KV-cache stability");
        validate("tool_router", "ToolRouteResponse", &serde_json::to_value(&resp).unwrap()).unwrap();
    }

    #[test]
    fn deny_list_is_exclusive_and_reported() {
        let r = ToolRouter::new(catalog());
        let resp = r.route(&req("open the browser", &names(&ALL), Some(10)), &names(&["shell", "shell_exec", "edit_file"])).unwrap();
        for d in ["shell", "shell_exec", "edit_file"] {
            assert!(!resp.active_tools.contains(&d.to_string()));
            assert!(resp.denied_tools.as_deref().unwrap().contains(&d.to_string()));
        }
        let denied: BTreeSet<&str> = resp.denied_tools.as_deref().unwrap().iter().map(String::as_str).collect();
        assert!(resp.active_tools.iter().all(|a| !denied.contains(a.as_str())), "zero overlap");
        assert_eq!(resp.active_tools.len(), 9, "one tool per non-denied candidate");
    }

    #[test]
    fn cap_is_clamped_and_targets_band() {
        assert_eq!(resolve_active_cap(None, 20), 12);
        assert_eq!(resolve_active_cap(Some(3), 20), 8, "below target band with >=8 candidates is raised to 8");
        assert_eq!(resolve_active_cap(Some(99), 20), 15);
        assert_eq!(resolve_active_cap(Some(0), 20), 12, "invalid cap falls back to default");
        assert_eq!(resolve_active_cap(Some(15), 9), 9, "cap never exceeds candidates");
        assert_eq!(resolve_active_cap(Some(15), 4), 4, "cannot exceed available candidates");
        assert_eq!(resolve_active_cap(None, 0), 1);
        assert_eq!(resolve_active_cap(Some(5), 3), 3);
        for cand in 0..=20usize {
            for cap in [None, Some(0), Some(1), Some(7), Some(8), Some(12), Some(15), Some(16), Some(1000)] {
                let c = resolve_active_cap(cap, cand);
                assert!((1..=15).contains(&c));
                assert!(cand >= 8 || (c as usize) <= cand.max(1));
            }
        }
        let r = ToolRouter::new(catalog());
        let resp = r.route(&req("x", &names(&ALL), Some(15)), &[]).unwrap();
        assert_eq!(resp.active_tools.len(), 12, "cap never exceeds candidates");
        let small = r.route(&req("browse", &names(&["browser_nav", "desktop_click"]), None), &[]).unwrap();
        assert_eq!(small.active_tools.len(), 2);
    }

    #[test]
    fn invalid_requests_fail_closed() {
        let r = ToolRouter::new(catalog());
        let mut bad = req("intent", &names(&ALL), None);
        bad.turn_id.clear();
        assert!(r.route(&bad, &[]).unwrap_err().contains("turn_id"));
        let mut bad = req("intent", &names(&ALL), None);
        bad.active_tools_cap = Some(16);
        assert!(r.route(&bad, &[]).unwrap_err().contains("active_tools_cap"));
        let mut bad = req("intent", &[], None);
        bad.candidate_tools.clear();
        assert!(r.route(&bad, &[]).unwrap_err().contains("candidate_tools"));
        let mut layered = req("intent", &names(&ALL), None);
        layered.profile_layers = Some(vec![lyon_contracts::tool_router::ProfileLayer::Enterprise]);
        assert!(r.route(&layered, &[]).unwrap_err().contains("Personal"));
        assert!(matches!(r.route(&req("x", &names(&ALL), None), &names(&ALL)), Err(e) if e.contains("no candidate")));
    }

    #[test]
    fn active_tools_stay_in_the_8_to_15_band() {
        let r = ToolRouter::new(catalog());
        for intent in [
            "summarise the repository",
            "debug rust code symbol definition and edit files",
            "desktop screenshot then click the window",
            "orchestrate delegate swarm agents in parallel",
        ] {
            for cap in [None, Some(1), Some(7), Some(8), Some(12), Some(15)] {
                let resp = r.route(&req(intent, &names(&ALL), cap), &[]).unwrap();
                let n = resp.active_tools.len();
                assert!((8..=15).contains(&n), "intent={intent} cap={cap:?} routed {n} tools");
                validate("tool_router", "ToolRouteResponse", &serde_json::to_value(&resp).unwrap()).unwrap();
            }
        }
        let resp = r.route(&req("desktop screenshot", &names(&ALL), Some(9)), &names(&["shell", "shell_exec"])).unwrap();
        assert_eq!(resp.active_tools.len(), 9, "denied tools are not backfilled into the band");
        let mut dup = names(&ALL);
        dup.extend(names(&ALL));
        assert!(r.route(&req("code symbol search", &dup, Some(15)), &[]).is_err(), "duplicate candidates fail closed per contract");
    }

    #[test]
    fn deterministic_across_shuffled_input() {
        let a = ToolRouter::new(catalog());
        let mut shuffled = catalog();
        shuffled.reverse();
        let b = ToolRouter::new(shuffled);
        let mut cands = names(&ALL);
        let r1 = a.route(&req("desktop screenshot", &cands, None), &names(&["shell"])).unwrap();
        cands.reverse();
        let r2 = b.route(&req("desktop screenshot", &cands, None), &names(&["shell"])).unwrap();
        assert_eq!(r1, r2);
        assert!(r1.active_tools.contains(&"desktop_snapshot".to_string()));
    }

    fn effect(id: &str, kind: &str) -> EffectRegistration {
        EffectRegistration {
            effect_id: id.into(),
            turn_id: "turn_1".into(),
            tool_name: Some("shell".into()),
            kind: kind.into(),
            release_fn: format!("release_{id}"),
            residue_check: None,
            released: None,
            opened_at_ms: Some(1),
        }
    }

    #[test]
    fn effect_tracker_enforces_zero_residue() {
        let mut t = EffectTracker::new();
        t.register(effect("eff_1", "process")).unwrap();
        t.register(effect("eff_2", "browser_tab")).unwrap();
        assert_eq!(t.open_ids(), vec!["eff_1".to_string(), "eff_2".to_string()]);
        assert!(!t.all_released());
        let released = t.release("eff_1", "pid 4242 gone; lsof shows nothing").unwrap();
        assert_eq!(released.residue_check.as_deref(), Some("pid 4242 gone; lsof shows nothing"));
        assert_eq!(released.released, Some(true));
        assert_eq!(t.open_ids(), vec!["eff_2".to_string()]);
        assert!(matches!(t.release("eff_1", "x"), Err(EffectError::AlreadyReleased(_))));
        assert!(matches!(t.release("nope", "x"), Err(EffectError::Unknown(_))));
        assert!(matches!(t.release("eff_2", "  "), Err(EffectError::Residue(_))), "empty residue proof is not a release");
        assert_eq!(t.open_ids(), vec!["eff_2".to_string()], "failed release keeps the effect open");
        let mut bad_kind = effect("eff_3", "banana");
        assert!(matches!(t.register(bad_kind.clone()), Err(EffectError::Invalid(_))));
        bad_kind.kind = "daemon".into();
        t.register(bad_kind).unwrap();
        t.release("eff_2", "tab closed").unwrap();
        t.release("eff_3", "daemon stopped").unwrap();
        assert!(t.all_released());
        assert_eq!(t.released().len(), 3);
        for e in t.released() {
            validate("tool_router", "EffectRegistration", &serde_json::to_value(e).unwrap()).unwrap();
        }
    }

    #[test]
    fn effect_tracker_rejects_duplicates_seals_and_retains_failed_cleanups() {
        let mut tracker = EffectTracker::new();
        let eff1 = EffectRegistration {
            effect_id: "eff_dup".into(),
            turn_id: "t1".into(),
            kind: "temp_file".into(),
            release_fn: "unlink".into(),
            tool_name: None,
            released: Some(false),
            residue_check: None,
            opened_at_ms: Some(1),
        };
        tracker.register_with_cleanup(eff1.clone(), Some(Box::new(|| Ok("unlinked verified".into())))).unwrap();
        assert!(matches!(tracker.register(eff1), Err(EffectError::Duplicate(_))));

        let eff2 = EffectRegistration {
            effect_id: "eff_fail".into(),
            turn_id: "t1".into(),
            kind: "process".into(),
            release_fn: "kill_pgid".into(),
            tool_name: None,
            released: Some(false),
            residue_check: None,
            opened_at_ms: Some(1),
        };
        tracker.register_with_cleanup(eff2, Some(Box::new(|| Err("EPERM".into())))).unwrap();

        let report = tracker.seal_and_unwind();
        assert!(tracker.is_sealed());
        assert!(!report.zero_residue());
        assert_eq!(report.released, vec!["eff_dup".to_owned()]);
        assert_eq!(report.failed.len(), 1);
        assert_eq!(report.failed[0].0, "eff_fail");
        assert_eq!(tracker.open_count(), 1);

        let late = EffectRegistration {
            effect_id: "eff_late".into(),
            turn_id: "t1".into(),
            kind: "temp_file".into(),
            release_fn: "unlink".into(),
            tool_name: None,
            released: Some(false),
            residue_check: None,
            opened_at_ms: Some(1),
        };
        assert!(matches!(tracker.register(late), Err(EffectError::Sealed)));

        tracker.release_with_verifier("eff_fail", || Ok("pid reaped".into())).unwrap();
        assert!(tracker.assert_zero_residue().is_ok());
    }
}
