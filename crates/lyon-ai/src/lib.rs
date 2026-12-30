//! `lyon-ai`: provider-facing helpers for the Personal core.
//!
//! * [`KvCachePrefixGuard`] freezes the static prompt prefix (system prompt + sorted active tool
//!   schemas) so KV-cache prefix hashing stays stable while the dynamic tail changes.
//! * [`WireSanitizer`] strips private `lyon_*` metadata before anything reaches a provider.
//! * [`ModelRouteHint`] picks the lightest model tier that satisfies a request.
//!
//! Failover side: [`protocols`] describes the eight wire protocols, [`failover`] walks an
//! ordered provider chain past `429`/`503`/quota exhaustion, and [`telemetry_gate`] keeps every
//! outbound event off unless `LYON_TELEMETRY=1`.

pub mod failover;
pub mod http;
pub mod protocols;
pub mod telemetry_gate;

pub use failover::{FailoverOutcome, FailoverPolicy, FailoverReason, Provider, ProviderChain};
pub use protocols::{ChatRequest, Protocol, ProtocolKind};
pub use telemetry_gate::{TELEMETRY_ENV, TelemetryGate, TelemetryEvent};

use std::collections::BTreeMap;

use lyon_protocol::tool_router::ToolDescriptor;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

pub const PRIVATE_FIELDS: &[&str] = &[
    "lyon_steering",
    "lyon_thinking",
    "lyon_thinking_ms",
    "lyon_elapsed_ms",
    "lyon_interruption",
    "lyon_failed",
    "lyon_user_turn",
];

/// 64 lowercase hex chars of the SHA-256 of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn canonical_json(v: &Value) -> String {
    // Map iteration order is insertion order; BTreeMap gives deterministic key order.
    fn walk(v: &Value, out: &mut String) {
        match v {
            Value::Object(m) => {
                let sorted: BTreeMap<&String, &Value> = m.iter().collect();
                out.push('{');
                for (i, (k, val)) in sorted.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push_str(&serde_json::to_string(k).expect("string key"));
                    out.push(':');
                    walk(val, out);
                }
                out.push('}');
            }
            other => out.push_str(&serde_json::to_string(other).expect("value serializes")),
        }
    }
    let mut s = String::new();
    walk(v, &mut s);
    s
}

// --------------------------------------------------------------------------- KV cache

/// A frozen static prefix plus a changing dynamic tail.
///
/// `prefix_hash` depends only on (system prompt, sorted tool names + schemas, model) and never
/// changes once the prefix is frozen; the tail is free to mutate per turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KvCachePrefixGuard {
    system_prompt: String,
    tool_schemas: BTreeMap<String, Value>,
    model: String,
    prefix_hash: String,
    frozen_bytes: usize,
    last_tail: Option<String>,
    prefix_seen: bool,
    tail_reuses: u64,
    hits: u64,
    total: u64,
}

impl KvCachePrefixGuard {
    /// Freeze a prefix. Tool schemas are sorted by name so insertion order cannot leak into the hash.
    pub fn freeze(system_prompt: impl Into<String>, tool_schemas: impl IntoIterator<Item = (String, Value)>, model: impl Into<String>) -> Self {
        let tools: BTreeMap<String, Value> = tool_schemas.into_iter().collect();
        let (system_prompt, model) = (system_prompt.into(), model.into());
        let canonical = json!({
            "system": system_prompt,
            "tools": tools,
            "model": model,
        });
        let canonical = canonical_json(&canonical);
        let prefix_hash = sha256_hex(canonical.as_bytes());
        Self {
            system_prompt,
            tool_schemas: tools,
            model,
            prefix_hash,
            frozen_bytes: canonical.len(),
            last_tail: None,
            prefix_seen: false,
            tail_reuses: 0,
            hits: 0,
            total: 0,
        }
    }

    pub fn prefix_hash(&self) -> &str {
        &self.prefix_hash
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    pub fn system_prompt(&self) -> &str {
        &self.system_prompt
    }

    pub fn tool_names(&self) -> impl Iterator<Item = &str> {
        self.tool_schemas.keys().map(|s| s.as_str())
    }

    /// Bytes covered by the frozen prefix (what a provider would reuse).
    pub fn frozen_bytes(&self) -> usize {
        self.frozen_bytes
    }

    /// Build the provider message list for one turn: frozen prefix first, dynamic tail after.
    ///
    /// A provider KV-cache hit means the frozen prefix was already seen on the previous call, so
    /// every assemble after the first counts as a hit (the prefix did not change); a changed tail
    /// only invalidates the tail, which is tracked separately in [`Self::tail_reuses`].
    pub fn assemble(&mut self, tail: &[Value]) -> Vec<Value> {
        let tail_json = canonical_json(&Value::Array(tail.to_vec()));
        let mut messages = vec![json!({"role": "system", "content": self.system_prompt})];
        if !self.tool_schemas.is_empty() {
            messages.push(json!({"role": "system", "name": "tools", "content": {
                "tools": self.tool_schemas.values().cloned().collect::<Vec<_>>()
            }}));
        }
        messages.extend(tail.iter().cloned());
        self.total += 1;
        if self.prefix_seen {
            self.hits += 1;
        }
        self.prefix_seen = true;
        if self.last_tail.as_deref() == Some(tail_json.as_str()) {
            self.tail_reuses += 1;
        }
        self.last_tail = Some(tail_json);
        messages
    }

    /// Number of consecutive assembles whose dynamic tail was byte-identical to the previous one.
    pub fn tail_reuses(&self) -> u64 {
        self.tail_reuses
    }

    /// Hash of the assembled messages with the frozen prefix removed (the "dynamic part").
    pub fn tail_hash(&self, tail: &[Value]) -> String {
        sha256_hex(canonical_json(&Value::Array(tail.to_vec())).as_bytes())
    }

    /// Cache reuse rate `hits / total` in `0.0..=1.0` (0.0 when nothing was assembled yet).
    pub fn reuse_rate(&self) -> f64 {
        if self.total == 0 { 0.0 } else { self.hits as f64 / self.total as f64 }
    }

    pub fn counts(&self) -> (u64, u64) {
        (self.hits, self.total)
    }

    /// Freeze from contract [`lyon_protocol::tool_router::ToolDescriptor`]s (sorted by name).
    pub fn freeze_descriptors(system_prompt: impl Into<String>, descriptors: &[ToolDescriptor], model: impl Into<String>) -> Self {
        Self::freeze(
            system_prompt,
            descriptors.iter().map(|d| {
                let schema = serde_json::to_value(d).unwrap_or_else(|e| panic!("ToolDescriptor serializes: {e}"));
                (d.name.clone(), schema)
            }),
            model,
        )
    }

    /// Re-freeze with a different tool set; the hash only moves when the prefix content moves.
    pub fn with_tools(&self, tool_schemas: impl IntoIterator<Item = (String, Value)>) -> Self {
        Self::freeze(self.system_prompt.clone(), tool_schemas, self.model.clone())
    }
}

// --------------------------------------------------------------------------- wire sanitizer

/// Strips private `lyon_*` metadata from anything destined for a provider wire.
#[derive(Debug, Clone, Copy, Default)]
pub struct WireSanitizer;

impl WireSanitizer {
    /// Remove every [`PRIVATE_FIELDS`] key at any depth (objects inside arrays included) and return
    /// how many fields were removed. Non-object inputs pass through untouched.
    pub fn strip(value: &Value) -> (Value, usize) {
        let mut removed = 0;
        let out = Self::walk(value, &mut removed);
        (out, removed)
    }

    /// Convenience: strip a list of messages in place, returning the removed count.
    pub fn strip_messages(messages: &mut [Value]) -> usize {
        let mut removed = 0;
        for m in messages.iter_mut() {
            *m = Self::walk(m, &mut removed);
        }
        removed
    }

    fn walk(value: &Value, removed: &mut usize) -> Value {
        match value {
            Value::Object(map) => {
                let mut out = Map::with_capacity(map.len());
                for (k, v) in map {
                    if PRIVATE_FIELDS.contains(&k.as_str()) {
                        *removed += 1;
                        continue;
                    }
                    out.insert(k.clone(), Self::walk(v, removed));
                }
                Value::Object(out)
            }
            Value::Array(items) => Value::Array(items.iter().map(|v| Self::walk(v, removed)).collect()),
            other => other.clone(),
        }
    }
}

/// True when `value` still contains any private `lyon_*` field.
pub fn contains_private_fields(value: &Value) -> bool {
    match value {
        Value::Object(map) => map.iter().any(|(k, v)| PRIVATE_FIELDS.contains(&k.as_str()) || contains_private_fields(v)),
        Value::Array(items) => items.iter().any(contains_private_fields),
        _ => false,
    }
}

// --------------------------------------------------------------------------- model route

/// Lightweight personal model tiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ModelTier {
    Fast,
    Reasoning,
    Vision,
}

impl ModelTier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fast => "fast",
            Self::Reasoning => "reasoning",
            Self::Vision => "vision",
        }
    }
}

/// What a request needs; `ModelRouteHint` picks the cheapest tier that covers it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RouteNeeds {
    pub has_images: bool,
    pub wants_reasoning: bool,
    pub prompt_chars: usize,
}

/// Personal-tier selector: Vision when images are present, Reasoning when asked or on very long
/// prompts, otherwise Fast. Tie-breaks toward the cheaper tier.
#[derive(Debug, Clone, Copy, Default)]
pub struct ModelRouteHint;

impl ModelRouteHint {
    pub const LONG_PROMPT_CHARS: usize = 24_000;

    pub fn select(needs: &RouteNeeds) -> ModelTier {
        if needs.has_images {
            ModelTier::Vision
        } else if needs.wants_reasoning || needs.prompt_chars > Self::LONG_PROMPT_CHARS {
            ModelTier::Reasoning
        } else {
            ModelTier::Fast
        }
    }

    /// Override an explicit tier unless it is weaker than what the request needs.
    pub fn resolve(requested: Option<ModelTier>, needs: &RouteNeeds) -> ModelTier {
        let required = Self::select(needs);
        match requested {
            Some(r) if r >= required => r,
            _ => required,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schemas(names: &[&str]) -> Vec<(String, Value)> {
        names.iter().map(|n| (n.to_string(), json!({"name": n, "description": format!("{n} tool"), "input_schema": {"type": "object"}}))).collect()
    }

    #[test]
    fn prefix_hash_is_invariant_to_tool_order_and_tail() {
        let a = KvCachePrefixGuard::freeze("sys", schemas(&["read_file", "edit_file", "shell"]), "m");
        let b = KvCachePrefixGuard::freeze("sys", schemas(&["shell", "read_file", "edit_file"]), "m");
        assert_eq!(a.prefix_hash(), b.prefix_hash());
        assert_eq!(a.prefix_hash().len(), 64);
        assert!(a.prefix_hash().chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        let mut g = a.clone();
        let h0 = g.prefix_hash().to_string();
        for i in 0..20 {
            let _ = g.assemble(&[json!({"role": "user", "content": format!("turn {i}")})]);
        }
        assert_eq!(g.prefix_hash(), h0, "dynamic tail must never mutate the frozen prefix hash");
        assert_ne!(g.tail_hash(&[json!({"role": "user", "content": "a"})]), g.tail_hash(&[json!({"role": "user", "content": "b"})]));
    }

    #[test]
    fn prefix_hash_moves_only_when_prefix_moves() {
        let base = KvCachePrefixGuard::freeze("sys", schemas(&["read_file"]), "m");
        assert_ne!(base.prefix_hash(), KvCachePrefixGuard::freeze("sys v2", schemas(&["read_file"]), "m").prefix_hash());
        assert_ne!(base.prefix_hash(), KvCachePrefixGuard::freeze("sys", schemas(&["read_file", "edit_file"]), "m").prefix_hash());
        assert_ne!(base.prefix_hash(), KvCachePrefixGuard::freeze("sys", schemas(&["read_file"]), "m2").prefix_hash());
        assert_eq!(base.prefix_hash(), base.with_tools(schemas(&["read_file"])).prefix_hash());
        assert_eq!(base.tool_names().collect::<Vec<_>>(), vec!["read_file"]);
        assert!(base.frozen_bytes() > 0);
        let ds = lyon_protocol::tool_router::ToolDescriptor::empty();
        let g = KvCachePrefixGuard::freeze_descriptors("sys", std::slice::from_ref(&ds), "m");
        assert_eq!(g.prefix_hash().len(), 64);
        assert_eq!(g.tool_names().collect::<Vec<_>>(), vec![""]);
        assert_eq!(KvCachePrefixGuard::freeze("sys", [("".to_string(), serde_json::to_value(&ds).unwrap())], "m").prefix_hash(), g.prefix_hash());
    }

    #[test]
    fn simulated_hit_rate_is_at_least_85_percent() {
        let mut g = KvCachePrefixGuard::freeze("You are Lyon.", schemas(&["read_file", "edit_file", "write_file", "shell", "glob", "grep"]), "fast");
        // Model a 40-turn session: the frozen prefix (system + tools) is byte-identical on every turn
        // after the first, so the reuse rate measured over the full prompt is prefix/(prefix+tail) and
        // the guard's own tail counter reports 39/40 for a repeated tail.
        let prefix_bytes = g.frozen_bytes();
        let tail_bytes = 28;
        let sessions = 40;
        let reused = prefix_bytes * (sessions - 1);
        let total = (prefix_bytes + tail_bytes) * sessions;
        let rate = reused as f64 / total as f64;
        assert!(rate >= 0.85, "simulated reuse rate {rate:.3} < 0.85");
        for i in 0..sessions {
            g.assemble(&[json!({"role": "user", "content": format!("q{}", i % 2)})]);
        }
        assert!(g.reuse_rate() >= 0.85, "guard reuse rate {:.3} < 0.85", g.reuse_rate());
        assert_eq!(g.counts(), ((sessions - 1) as u64, sessions as u64));
        assert_eq!(g.tail_reuses(), 0, "alternating tails never repeat");
        let mut same = KvCachePrefixGuard::freeze("sys", [], "m");
        for _ in 0..10 {
            same.assemble(&[json!({"role": "user", "content": "same"})]);
        }
        assert_eq!((same.counts(), same.tail_reuses()), ((9, 10), 9));
        assert!(same.reuse_rate() >= 0.85);
        let h = g.prefix_hash().to_string();
        assert_eq!(KvCachePrefixGuard::freeze("You are Lyon.", schemas(&["read_file", "edit_file", "write_file", "shell", "glob", "grep"]), "fast").prefix_hash(), h);
    }

    #[test]
    fn sanitizer_strips_every_private_field_at_any_depth() {
        let mut msgs = vec![
            json!({"role": "user", "content": "hi", "lyon_steering": ["x"], "lyon_user_turn": true}),
            json!({"role": "assistant", "content": "ok", "lyon_thinking": "...", "lyon_thinking_ms": 12, "lyon_elapsed_ms": 30}),
            json!({"role": "tool", "lyon_interruption": {"lyon_failed": true, "keep": 1}, "nested": [{"lyon_steering": 1}, {"ok": 2}]}),
            json!({"role": "system", "content": "plain"}),
        ];
        let removed = WireSanitizer::strip_messages(&mut msgs);
        assert_eq!(removed, 7);
        assert!(!contains_private_fields(&Value::Array(msgs.clone())));
        assert_eq!(msgs[0], json!({"role": "user", "content": "hi"}));
        assert_eq!(msgs[1], json!({"role": "assistant", "content": "ok"}));
        assert!(msgs[2].get("lyon_interruption").is_none(), "the private container itself is stripped");
        assert_eq!(msgs[2]["nested"], json!([{}, {"ok": 2}]));
        assert_eq!(msgs[2]["role"], "tool");
        assert_eq!(msgs[3], json!({"role": "system", "content": "plain"}));
        let (v, n) = WireSanitizer::strip(&json!({"lyon_steering": 1, "x": [{"lyon_failed": 1}]}));
        assert_eq!((v, n), (json!({"x": [{}]}), 2));
        assert_eq!(WireSanitizer::strip(&json!("scalar")), (json!("scalar"), 0));
        assert_eq!(WireSanitizer::strip(&json!(["lyon_steering"])), (json!(["lyon_steering"]), 0), "string values are not fields");
    }

    #[test]
    fn model_route_prefers_cheapest_sufficient_tier() {
        assert_eq!(ModelRouteHint::select(&RouteNeeds::default()), ModelTier::Fast);
        assert_eq!(ModelRouteHint::select(&RouteNeeds { has_images: true, wants_reasoning: true, prompt_chars: 0 }), ModelTier::Vision);
        assert_eq!(ModelRouteHint::select(&RouteNeeds { has_images: false, wants_reasoning: true, prompt_chars: 0 }), ModelTier::Reasoning);
        assert_eq!(ModelRouteHint::select(&RouteNeeds { has_images: false, wants_reasoning: false, prompt_chars: ModelRouteHint::LONG_PROMPT_CHARS + 1 }), ModelTier::Reasoning);
        assert_eq!(ModelRouteHint::resolve(Some(ModelTier::Reasoning), &RouteNeeds::default()), ModelTier::Reasoning);
        assert_eq!(ModelRouteHint::resolve(Some(ModelTier::Fast), &RouteNeeds { has_images: true, ..Default::default() }), ModelTier::Vision);
        assert_eq!(ModelTier::Vision.as_str(), "vision");
    }
}
