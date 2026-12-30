//! Deterministic local UI-skill glue for `/run-skill`: snapshot-backed UI steps plus the
//! snapshot provider consumed by the compiler's anchor self-healer.

use std::io;
use std::path::{Path, PathBuf};

use lyon_contracts::desktop::UiSnapshot;
use serde_json::{Value, json};

/// UI tools replayed against the workspace UI snapshot.
pub const UI_TOOLS: &[&str] = &["ui_observe", "ui_click", "ui_act", "desktop_click"];
/// Workspace-relative default location of the live UI snapshot.
pub const DEFAULT_SNAPSHOT: &str = ".lyon/ui/snapshot.json";

pub fn is_ui_tool(tool: &str) -> bool {
    UI_TOOLS.contains(&tool)
}

/// Read-only observation tool (never mutates the desktop).
pub fn is_read_only_ui_tool(tool: &str) -> bool {
    tool == "ui_observe"
}

fn snapshot_path(cwd: &Path, input: &Value) -> io::Result<PathBuf> {
    let raw = input
        .get("snapshot")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(DEFAULT_SNAPSHOT);
    let root = std::fs::canonicalize(cwd)?;
    let joined = if Path::new(raw).is_absolute() {
        PathBuf::from(raw)
    } else {
        root.join(raw)
    };
    let canon = std::fs::canonicalize(&joined).map_err(|e| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("UI snapshot `{raw}` unavailable: {e}"),
        )
    })?;
    if !canon.starts_with(&root) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("UI snapshot path escapes workspace: {raw}"),
        ));
    }
    Ok(canon)
}

/// Loads the workspace UI snapshot fresh on every call (never cached) and fails closed on a
/// snapshot the desktop side flagged `stale`.
pub fn load_ui_snapshot(cwd: &Path, input: &Value) -> io::Result<UiSnapshot> {
    let path = snapshot_path(cwd, input)?;
    let raw = std::fs::read(&path)?;
    let snapshot: UiSnapshot = serde_json::from_slice(&raw)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if snapshot.stale == Some(true) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("UI snapshot `{}` is stale", snapshot.snapshot_id),
        ));
    }
    Ok(snapshot)
}

/// Replays one UI step against the live snapshot: `ui_observe` returns the tree, action tools
/// resolve the recorded `selector` (or its anchor) and report whether the node still exists.
pub fn execute_ui_tool(cwd: &Path, tool: &str, input: &Value) -> io::Result<Value> {
    let snapshot = load_ui_snapshot(cwd, input)?;
    if tool == "ui_observe" {
        return serde_json::to_value(&snapshot)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e));
    }
    let selector = input.get("selector").cloned().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("ui step `{tool}` requires a `selector`"),
        )
    })?;
    Ok(match lyon_compiler::ui_anchor::resolve_selector(&snapshot, &selector) {
        Some(node) => json!({
            "exists": true,
            "role": node.role,
            "name": node.name,
            "ref_id": node.ref_id,
            "snapshot_id": snapshot.snapshot_id,
        }),
        None => json!({
            "exists": false,
            "selector": selector,
            "snapshot_id": snapshot.snapshot_id,
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_ws(tag: &str) -> PathBuf {
        let ws = std::env::temp_dir().join(format!("lyon_ui_skill_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&ws);
        std::fs::create_dir_all(ws.join(".lyon/ui")).unwrap();
        ws
    }

    fn write_snapshot(ws: &Path, stale: bool) {
        let snap = json!({
            "snapshot_id": "snap_9",
            "surface_id": "main",
            "mode": "skeleton",
            "captured_at_ms": 9,
            "stale": stale,
            "root": {
                "ref_id": "n_root",
                "role": "window",
                "name": "Editor",
                "children": [
                    { "ref_id": "n_ok", "role": "button", "name": "OK" }
                ]
            }
        });
        std::fs::write(ws.join(DEFAULT_SNAPSHOT), serde_json::to_vec(&snap).unwrap()).unwrap();
    }

    #[test]
    fn ui_tools_resolve_against_live_snapshot_and_fail_closed_when_stale() {
        let ws = temp_ws("live");
        write_snapshot(&ws, false);
        let hit = execute_ui_tool(&ws, "ui_click", &json!({ "selector": "n_ok" })).unwrap();
        assert_eq!(hit["exists"], json!(true));
        assert_eq!(hit["role"], json!("button"));
        let miss = execute_ui_tool(&ws, "ui_click", &json!({ "selector": "n_gone" })).unwrap();
        assert_eq!(miss["exists"], json!(false));
        let observed = execute_ui_tool(&ws, "ui_observe", &json!({})).unwrap();
        assert_eq!(observed["snapshot_id"], json!("snap_9"));
        // Selector escaping the workspace is refused, never read.
        assert!(
            execute_ui_tool(&ws, "ui_click", &json!({ "snapshot": "../../etc/hosts", "selector": "n_ok" }))
                .is_err()
        );
        // A stale snapshot fails closed instead of driving a blind click.
        write_snapshot(&ws, true);
        assert!(execute_ui_tool(&ws, "ui_click", &json!({ "selector": "n_ok" })).is_err());
        let _ = std::fs::remove_dir_all(&ws);
    }

    /// `/run-skill` on a UI skill repairs the drifted selector by anchor scoring on the UPDATED
    /// snapshot, CAS-persists it as a rollbackable version and still replays every step.
    #[test]
    fn run_skill_ui_anchor_repair_is_single_step_and_rollbackable() {
        use crate::p4_runtime::{handle_slash_command_with_store, resolve_p4_workspace_state_dir};
        use lyon_compiler::LocalSkillStore;
        use lyon_contracts::msghub_reme::{CompiledSkill, MicroVerify, SkillStep};
        use std::path::Path;

        fn mv(after: &str, rule: Value) -> MicroVerify {
            MicroVerify {
                after_step: after.into(),
                rule,
                budget_ms: Some(1_000),
            }
        }
        fn step(id: &str, tool: &str, input: Value, on_fail: Option<&str>) -> SkillStep {
            SkillStep {
                step_id: id.into(),
                tool: tool.into(),
                input,
                verify: None,
                on_fail: on_fail.map(str::to_owned),
            }
        }

        let ws = temp_ws("e2e");
        std::fs::write(ws.join("note.txt"), "note-body\n").unwrap();
        std::fs::write(ws.join("after.txt"), "after-body\n").unwrap();
        let rect = |y: f64| json!({ "x": 100.0, "y": y, "w": 88.0, "h": 28.0, "scale": 1.0 });
        let snap = json!({
            "snapshot_id": "snap_42", "surface_id": "main", "mode": "skeleton", "captured_at_ms": 42,
            "root": { "ref_id": "n_root", "role": "window", "name": "Editor", "children": [
                { "ref_id": "n_export_new", "role": "button", "name": "Export", "rect": rect(560.0) },
                { "ref_id": "n_export_hint", "role": "text", "name": "Export", "rect": rect(200.0) },
                { "ref_id": "n_export_all", "role": "button", "name": "Export All", "rect": rect(600.0) }
            ] }
        });
        std::fs::write(ws.join(DEFAULT_SNAPSHOT), serde_json::to_vec(&snap).unwrap()).unwrap();

        let (_ws_id, state) = resolve_p4_workspace_state_dir(&ws).unwrap();
        let store = LocalSkillStore::open(state.join("skills")).unwrap();
        store
            .save(&CompiledSkill {
                skill_id: "sk_ui_export".into(),
                name: "ui_export".into(),
                version: Some(1),
                token_cost: 0,
                fallback_node: "n_fallback".into(),
                steps: vec![
                    step("s1", "read_file", json!({ "path": "note.txt" }), None),
                    step(
                        "s2",
                        "ui_click",
                        json!({
                            "selector": "n_export_old",
                            "anchor": { "role": "button", "name": "Export", "text": "Export",
                                        "bounds": { "x": 100.0, "y": 200.0, "w": 88.0, "h": 28.0 } }
                        }),
                        Some("fallback"),
                    ),
                    step("s3", "read_file", json!({ "path": "after.txt" }), None),
                ],
                micro_verify: vec![
                    mv("s1", json!({ "op": "contains", "value": "note-body" })),
                    mv("s2", json!({ "op": "node_exists", "role": "button" })),
                    mv("s3", json!({ "op": "contains", "value": "after-body" })),
                ],
                source_record_id: None,
                deterministic: None,
            })
            .unwrap();

        // Read-only mode refuses the UI action instead of clicking blindly.
        assert!(
            handle_slash_command_with_store("/run-skill", "sk_ui_export", &ws, None, false, None)
                .is_err()
        );
        let out =
            handle_slash_command_with_store("/run-skill", "sk_ui_export", &ws, None, true, None)
                .unwrap();
        assert!(
            out.contains("steps=3") && out.contains("self_healed=1") && out.contains("hot_updated=true"),
            "{out}"
        );

        let persisted = store.load("sk_ui_export").unwrap();
        assert_eq!(persisted.version, Some(2));
        assert_eq!(persisted.steps[1].input["selector"], json!("n_export_new"));
        assert_eq!(persisted.steps[1].input["anchor"]["bounds"]["y"], json!(560.0));
        assert_eq!(persisted.steps[0].input["path"], json!("note.txt"));
        assert_eq!(persisted.steps[2].input["path"], json!("after.txt"));

        // Every CAS patch archives the version it replaced: the repair is rollbackable.
        assert_eq!(store.list_versions("sk_ui_export").unwrap(), vec![1]);
        let restored = store.rollback("sk_ui_export").unwrap();
        assert_eq!(restored.version, Some(3));
        assert_eq!(restored.steps[1].input["selector"], json!("n_export_old"));
        assert!(Path::new(&ws).join(DEFAULT_SNAPSHOT).exists());
        let _ = std::fs::remove_dir_all(&ws);
    }
}
