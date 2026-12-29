//! UI-tree anchor matching for single-step selector repair.
//!
//! A recorded UI step carries a `selector` (the node `ref_id` at record time) plus an `anchor`
//! describing the node semantically: `role`, accessible `name`, `text` label and `bounds`.
//! When the UI changes and the recorded `ref_id` disappears, the repair re-scores every node of
//! the UPDATED snapshot against the anchor and patches ONLY that step's selector.

use lyon_contracts::desktop::{Rect, UiNode, UiSnapshot};
use serde_json::{Map, Value, json};

/// Minimum anchor score for a candidate node to be accepted as the repaired selector.
pub const MIN_REPAIR_SCORE: i64 = 60;

/// Roles that are containers, never actionable targets.
const CONTAINER_ROLES: &[&str] = &["window", "application", "root"];

/// Semantic descriptor of a UI node, persisted next to the recorded `ref_id`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct UiAnchor {
    pub role: Option<String>,
    pub name: Option<String>,
    pub text: Option<String>,
    pub bounds: Option<Bounds>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bounds {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Bounds {
    fn center(&self) -> (f64, f64) {
        (self.x + self.w / 2.0, self.y + self.h / 2.0)
    }

    fn from_rect(r: &Rect) -> Self {
        Self {
            x: r.x,
            y: r.y,
            w: r.w,
            h: r.h,
        }
    }

    fn from_value(v: &Value) -> Option<Self> {
        let num = |k: &str| v.get(k).and_then(Value::as_f64);
        let (x, y, w, h) = (num("x")?, num("y")?, num("w")?, num("h")?);
        Some(Self { x, y, w, h })
    }

    fn to_value(self) -> Value {
        json!({ "x": self.x, "y": self.y, "w": self.w, "h": self.h })
    }
}

fn non_empty_str(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn normalized(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Extracts the anchor of a step input: an explicit `anchor` object wins, otherwise the
/// `selector` object itself (legacy recorded form) is used.
pub fn anchor_from_input(input: &Value) -> Option<UiAnchor> {
    let src: &Map<String, Value> = input
        .get("anchor")
        .and_then(Value::as_object)
        .or_else(|| input.get("selector").and_then(Value::as_object))?;
    let field = |key: &str| non_empty_str(src.get(key).or_else(|| input.get(key)));
    let bounds = src
        .get("bounds")
        .or_else(|| src.get("rect"))
        .and_then(Bounds::from_value)
        .or_else(|| Bounds::from_value(&Value::Object(src.clone())));
    let anchor = UiAnchor {
        role: field("role"),
        name: field("name"),
        text: field("text").or_else(|| field("label")),
        bounds,
    };
    let empty = anchor.role.is_none()
        && anchor.name.is_none()
        && anchor.text.is_none()
        && anchor.bounds.is_none();
    (!empty).then_some(anchor)
}

/// Builds the persisted anchor of a matched node so later repairs compare against fresh facts.
pub fn anchor_of_node(node: &UiNode) -> Value {
    let mut obj = Map::new();
    obj.insert("role".into(), json!(node.role));
    obj.insert("name".into(), json!(node.name));
    if let Some(text) = node
        .value
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .or(Some(node.name.as_str()))
        .filter(|s| !s.trim().is_empty())
    {
        obj.insert("text".into(), json!(text));
    }
    if let Some(rect) = &node.rect {
        obj.insert("bounds".into(), Bounds::from_rect(rect).to_value());
    }
    Value::Object(obj)
}

fn role_penalty(anchor: &UiAnchor, node: &UiNode) -> i64 {
    match &anchor.role {
        Some(role) if role == &node.role => 50,
        Some(_) => -80,
        None => 0,
    }
}

fn name_score(anchor: &UiAnchor, node: &UiNode) -> i64 {
    let Some(name) = &anchor.name else { return 0 };
    let (an, nn) = (normalized(name), normalized(&node.name));
    if an.is_empty() {
        0
    } else if an == nn {
        60
    } else if !nn.is_empty() && (nn.contains(&an) || an.contains(&nn)) {
        25
    } else {
        -10
    }
}

fn text_score(anchor: &UiAnchor, node: &UiNode) -> i64 {
    let Some(text) = &anchor.text else { return 0 };
    let at = normalized(text);
    if at.is_empty() {
        return 0;
    }
    let hay = [node.name.as_str(), node.value.as_deref().unwrap_or("")];
    if hay.iter().any(|h| normalized(h) == at) {
        35
    } else if hay.iter().any(|h| normalized(h).contains(&at)) {
        15
    } else {
        -10
    }
}

fn bounds_score(anchor: &UiAnchor, node: &UiNode) -> i64 {
    let (Some(ab), Some(rect)) = (anchor.bounds, node.rect.as_ref()) else {
        return 0;
    };
    let nb = Bounds::from_rect(rect);
    let (ax, ay) = ab.center();
    let (nx, ny) = nb.center();
    let dist = ((ax - nx).powi(2) + (ay - ny).powi(2)).sqrt();
    (40.0 - dist / 8.0).round().clamp(-20.0, 40.0) as i64
}

/// Additive anchor score: role + accessible name + text label + bounds proximity.
pub fn score_node(anchor: &UiAnchor, node: &UiNode) -> i64 {
    role_penalty(anchor, node) + name_score(anchor, node) + text_score(anchor, node) + bounds_score(anchor, node)
}

fn flatten<'a>(node: &'a UiNode, out: &mut Vec<&'a UiNode>) {
    if !node.ref_id.is_empty() && !CONTAINER_ROLES.contains(&node.role.as_str()) {
        out.push(node);
    }
    if let Some(children) = &node.children {
        for child in children {
            flatten(child, out);
        }
    }
}

/// Fail-closed gate: when the anchor names the node, proximity alone can never select a node
/// with a different accessible name.
fn name_compatible(anchor: &UiAnchor, node: &UiNode) -> bool {
    let Some(name) = &anchor.name else { return true };
    let (an, nn) = (normalized(name), normalized(&node.name));
    an.is_empty() || an == nn || (!nn.is_empty() && (nn.contains(&an) || an.contains(&nn)))
}

/// Highest-scoring candidate node at or above [`MIN_REPAIR_SCORE`], tie-broken by bounds distance
/// then `ref_id` so repairs are fully deterministic.
pub fn best_match<'a>(root: &'a UiNode, anchor: &UiAnchor) -> Option<(&'a UiNode, i64)> {
    let mut nodes = Vec::new();
    flatten(root, &mut nodes);
    let distance = |node: &UiNode| -> f64 {
        match (anchor.bounds, node.rect.as_ref()) {
            (Some(ab), Some(rect)) => {
                let (ax, ay) = ab.center();
                let (nx, ny) = Bounds::from_rect(rect).center();
                ((ax - nx).powi(2) + (ay - ny).powi(2)).sqrt()
            }
            _ => f64::MAX,
        }
    };
    nodes
        .into_iter()
        .filter(|node| name_compatible(anchor, node))
        .map(|node| (node, score_node(anchor, node)))
        .filter(|(_, score)| *score >= MIN_REPAIR_SCORE)
        .min_by(|(a, sa), (b, sb)| {
            sb.cmp(sa)
                .then(distance(a).total_cmp(&distance(b)))
                .then(a.ref_id.cmp(&b.ref_id))
        })
}

/// Resolves a `selector` (`ref_id` string or anchor object) against a snapshot.
pub fn resolve_selector<'a>(snapshot: &'a UiSnapshot, selector: &Value) -> Option<&'a UiNode> {
    if let Some(ref_id) = selector.as_str() {
        let mut nodes = Vec::new();
        flatten(&snapshot.root, &mut nodes);
        return nodes.into_iter().find(|n| n.ref_id == ref_id);
    }
    match selector {
        Value::Object(_) => {
            let mut input = Map::new();
            input.insert("selector".into(), selector.clone());
            let anchor = anchor_from_input(&Value::Object(input))?;
            best_match(&snapshot.root, &anchor).map(|(node, _)| node)
        }
        _ => None,
    }
}

/// Single-step UI selector repair: re-scores the anchor of `input` against the UPDATED snapshot
/// and returns the patched input (new `selector` `ref_id` + refreshed `anchor`).
pub fn repair_ui_input(snapshot: &UiSnapshot, input: &Value) -> Option<Value> {
    let anchor = anchor_from_input(input)?;
    let (node, _) = best_match(&snapshot.root, &anchor)?;
    let mut patched = input.clone();
    patched["selector"] = json!(node.ref_id);
    patched["anchor"] = anchor_of_node(node);
    patched["repaired_snapshot_id"] = json!(snapshot.snapshot_id);
    Some(patched)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: f64, y: f64) -> Option<Rect> {
        Some(Rect {
            x,
            y,
            w: 88.0,
            h: 28.0,
            scale: 1.0,
            ..Rect::empty()
        })
    }

    fn node(ref_id: &str, role: &str, name: &str, x: f64, y: f64) -> UiNode {
        UiNode {
            ref_id: ref_id.into(),
            role: role.into(),
            name: name.into(),
            rect: rect(x, y),
            ..UiNode::empty()
        }
    }

    fn snapshot(children: Vec<UiNode>) -> UiSnapshot {
        UiSnapshot {
            snapshot_id: "snap_v2".into(),
            surface_id: "main".into(),
            mode: "skeleton".into(),
            captured_at_ms: 2,
            root: UiNode {
                ref_id: "n_root".into(),
                role: "window".into(),
                name: "Editor".into(),
                children: Some(children),
                ..UiNode::empty()
            },
            ..UiSnapshot::empty()
        }
    }

    fn drifted_input() -> Value {
        json!({
            "selector": "n_export_old",
            "anchor": {
                "role": "button",
                "name": "Export",
                "text": "Export",
                "bounds": { "x": 100.0, "y": 200.0, "w": 88.0, "h": 28.0 }
            }
        })
    }

    #[test]
    fn anchor_repair_prefers_role_name_and_proximity_over_decoys() {
        let snap = snapshot(vec![
            node("n_export_new", "button", "Export", 100.0, 560.0),
            node("n_export_hint", "text", "Export", 100.0, 200.0),
            node("n_export_all", "button", "Export All", 100.0, 600.0),
        ]);
        let patched = repair_ui_input(&snap, &drifted_input()).unwrap();
        assert_eq!(patched["selector"], json!("n_export_new"));
        assert_eq!(patched["anchor"]["bounds"]["y"], json!(560.0));
        assert_eq!(patched["repaired_snapshot_id"], json!("snap_v2"));
        // Persisted path/input keys survive the repair untouched.
        let mut with_path = drifted_input();
        with_path["path"] = json!("stay.txt");
        assert_eq!(
            repair_ui_input(&snap, &with_path).unwrap()["path"],
            json!("stay.txt")
        );
    }

    #[test]
    fn anchor_repair_fails_closed_when_no_candidate_scores_high_enough() {
        let snap = snapshot(vec![
            node("n_other", "button", "Delete", 100.0, 200.0),
            node("n_export_hint", "text", "Export", 100.0, 200.0),
        ]);
        assert!(repair_ui_input(&snap, &drifted_input()).is_none());
        // A selector without any anchor cannot be repaired by scoring.
        assert!(repair_ui_input(&snap, &json!({ "selector": "n_gone" })).is_none());
    }

    #[test]
    fn resolve_selector_handles_ref_id_strings_and_anchor_objects() {
        let snap = snapshot(vec![node("n_export_new", "button", "Export", 100.0, 560.0)]);
        let by_ref = resolve_selector(&snap, &json!("n_export_new")).unwrap();
        assert_eq!(by_ref.ref_id, "n_export_new");
        assert!(resolve_selector(&snap, &json!("n_missing")).is_none());
        let by_anchor = resolve_selector(&snap, &drifted_input()["anchor"]).unwrap();
        assert_eq!(by_anchor.ref_id, "n_export_new");
    }
}
