use std::cell::RefCell;
use std::io;
use std::rc::Rc;
use std::time::Instant;

use lyon_contracts::msghub_reme::{CompiledSkill, MicroVerify, SkillStep};
use lyon_contracts::validate::msghub_rules as validate_mh;
use serde_json::Value;

use crate::compiler::LocalSkillStore;
use crate::ui_anchor;

/// Deterministic step executor used by 0-Token skill replay (e.g., local tool/desktopd dispatch).
pub trait StepExecutor {
    fn execute(&mut self, tool: &str, input: &Value) -> io::Result<Value>;
}

impl<E: StepExecutor + ?Sized> StepExecutor for &mut E {
    fn execute(&mut self, tool: &str, input: &Value) -> io::Result<Value> {
        (**self).execute(tool, input)
    }
}

/// Localized self-heal handler invoked ONLY when a single step's `MicroVerify` fails
/// (never re-runs earlier verified steps). Returns `(patched_step, optional_new_verify_rule, healed_output)`.
pub trait SelfHealHandler {
    fn heal_step(
        &mut self,
        skill: &CompiledSkill,
        failed_step: &SkillStep,
        reason: &str,
    ) -> io::Result<(SkillStep, Option<Value>, Value)>;
}

/// No-op self-healer for pure 0-Token deterministic runs (fails if any micro_verify drifts).
pub struct NoopSelfHeal;

impl SelfHealHandler for NoopSelfHeal {
    fn heal_step(
        &mut self,
        _skill: &CompiledSkill,
        failed_step: &SkillStep,
        reason: &str,
    ) -> io::Result<(SkillStep, Option<Value>, Value)> {
        Err(io::Error::other(
            format!("no self-healer configured for step {}: {reason}", failed_step.step_id),
        ))
    }
}

#[derive(Debug, Clone)]
pub struct SkillRunReport {
    pub skill_id: String,
    pub version: u32,
    pub ok: bool,
    pub tokens_used: u32,
    pub steps_executed: usize,
    pub self_healed_steps: Vec<String>,
    pub hot_updated: bool,
    pub elapsed_us: u64,
    pub outputs: Vec<Value>,
}

/// Evaluates a `MicroVerify.rule` fail-closed against a step's output JSON.
/// Requires an explicit non-empty `op` string (NEVER defaults missing `op` to `non_empty`).
pub fn evaluate_micro_verify(rule: &Value, output: &Value) -> Result<(), String> {
    let op = rule
        .get("op")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "micro_verify rule missing required non-empty `op` field".to_owned())?;
    match op {
        "non_empty" => {
            let empty = match output {
                Value::Null => true,
                Value::String(s) => s.trim().is_empty(),
                Value::Array(a) => a.is_empty(),
                Value::Object(o) => o.is_empty(),
                _ => false,
            };
            if empty {
                Err("micro_verify(non_empty) failed: output was empty".into())
            } else {
                Ok(())
            }
        }
        "equals" => {
            let expected = rule
                .get("value")
                .ok_or_else(|| "micro_verify(equals) missing `value`".to_owned())?;
            if let Some(path) = rule.get("path").and_then(|v| v.as_str()) {
                let actual = output.pointer(path);
                if actual == Some(expected) {
                    Ok(())
                } else {
                    Err(format!(
                        "micro_verify(equals) at {path} mismatch: got {actual:?}, expected {expected:?}"
                    ))
                }
            } else if output == expected {
                Ok(())
            } else {
                Err(format!(
                    "micro_verify(equals) mismatch: got {output:?}, expected {expected:?}"
                ))
            }
        }
        "contains" => {
            let needle = rule
                .get("value")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "micro_verify(contains) missing string `value`".to_owned())?;
            let hay = if let Some(s) = output.as_str() {
                s.to_owned()
            } else {
                output.to_string()
            };
            if hay.contains(needle) {
                Ok(())
            } else {
                Err(format!(
                    "micro_verify(contains) failed: {needle:?} not found in output"
                ))
            }
        }
        "json_field" => {
            let field = rule
                .get("field")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "micro_verify(json_field) missing `field`".to_owned())?;
            let actual = output
                .get(field)
                .ok_or_else(|| format!("micro_verify(json_field) missing field `{field}`"))?;
            if let Some(exp) = rule.get("value")
                && actual != exp {
                    return Err(format!(
                        "micro_verify(json_field) `{field}`={actual}, expected {exp}"
                    ));
                }
            Ok(())
        }
        "field_true" => {
            let field = rule
                .get("field")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "micro_verify(field_true) missing `field`".to_owned())?;
            if output.get(field).and_then(|v| v.as_bool()) == Some(true) {
                Ok(())
            } else {
                Err(format!("micro_verify(field_true) failed for field `{field}`"))
            }
        }
        "node_exists" => {
            // Fail-closed: `exists` MUST be explicitly `true`, regardless of `role`!
            if output.get("exists").and_then(|v| v.as_bool()) != Some(true) {
                return Err("micro_verify(node_exists) failed: output.exists is not true".into());
            }
            if let Some(expected_role) = rule.get("role").and_then(|v| v.as_str()) {
                let actual_role = output.get("role").and_then(|v| v.as_str());
                if actual_role != Some(expected_role) {
                    return Err(format!(
                        "micro_verify(node_exists) role mismatch: expected {expected_role:?}, got {actual_role:?}"
                    ));
                }
            }
            Ok(())
        }
        other => Err(format!("unsupported micro_verify op: {other}")),
    }
}

/// Runs a `CompiledSkill` deterministically with **0 LLM tokens** (`token_cost == 0`).
/// If a `MicroVerify` fails and `step.on_fail == Some("fallback")`, invokes `healer` ONLY
/// for that drifted step, builds + validates + CAS-persists the patched `CompiledSkill` on a
/// CLONED candidate BEFORE publishing `*skill = candidate` (100% atomic self-heal!).
pub fn run_compiled_skill<E: StepExecutor, H: SelfHealHandler>(
    skill: &mut CompiledSkill,
    executor: &mut E,
    healer: &mut H,
    store: Option<&LocalSkillStore>,
) -> io::Result<SkillRunReport> {
    validate_mh::skill(skill)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;

    let started = Instant::now();
    let mut outputs = Vec::with_capacity(skill.steps.len());
    let mut self_healed_steps = Vec::new();
    let mut hot_updated = false;

    for idx in 0..skill.steps.len() {
        let step = skill.steps[idx].clone();
        let verifiers: Vec<MicroVerify> = skill
            .micro_verify
            .iter()
            .filter(|mv| mv.after_step == step.step_id)
            .cloned()
            .collect();

        let step_out = executor.execute(&step.tool, &step.input);
        let mut failure_reason: Option<String> = None;
        let mut final_out = Value::Null;

        match step_out {
            Ok(out) => {
                final_out = out;
                for mv in &verifiers {
                    let mv_start = Instant::now();
                    if let Err(reason) = evaluate_micro_verify(&mv.rule, &final_out) {
                        failure_reason = Some(reason);
                        break;
                    }
                    if let Some(budget_ms) = mv.budget_ms
                        && mv_start.elapsed().as_millis() > u128::from(budget_ms) {
                            failure_reason = Some(format!(
                                "micro_verify exceeded budget_ms={budget_ms}"
                            ));
                            break;
                        }
                }
            }
            Err(e) => {
                failure_reason = Some(e.to_string());
            }
        }

        if let Some(reason) = failure_reason {
            let policy = step.on_fail.as_deref().unwrap_or("abort");
            if policy == "fallback" {
                // Build & validate on a CLONED candidate so live `skill` is NEVER mutated on failure!
                let (mut patched_step, patched_rule, healed_out) =
                    healer.heal_step(skill, &step, &reason)?;
                patched_step.step_id = step.step_id.clone();

                let mut candidate = skill.clone();
                if let Some(new_rule) = patched_rule {
                    patched_step.verify = Some(new_rule.clone());
                    for mv in &mut candidate.micro_verify {
                        if mv.after_step == step.step_id {
                            mv.rule = new_rule.clone();
                        }
                    }
                }
                for mv in candidate
                    .micro_verify
                    .iter()
                    .filter(|mv| mv.after_step == step.step_id)
                {
                    evaluate_micro_verify(&mv.rule, &healed_out).map_err(|e| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!(
                                "self-healed step `{}` still failed micro_verify: {e}",
                                step.step_id
                            ),
                        )
                    })?;
                }
                let prev_ver = candidate.version.unwrap_or(1);
                candidate.steps[idx] = patched_step;
                candidate.version = Some(prev_ver.saturating_add(1));
                validate_mh::skill(&candidate)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;

                // Persist with optimistic version CAS BEFORE publishing `*skill = candidate`!
                if let Some(st) = store {
                    st.save_cas(&candidate, Some(prev_ver))?;
                }
                *skill = candidate;
                self_healed_steps.push(step.step_id.clone());
                hot_updated = true;
                final_out = healed_out;
            } else {
                return Err(io::Error::other(
                    format!(
                        "compiled skill step `{}` failed ({policy}): {reason}",
                        step.step_id
                    ),
                ));
            }
        }

        outputs.push(final_out);
    }

    Ok(SkillRunReport {
        skill_id: skill.skill_id.clone(),
        version: skill.version.unwrap_or(1),
        ok: true,
        tokens_used: skill.token_cost,
        steps_executed: skill.steps.len(),
        self_healed_steps,
        hot_updated,
        elapsed_us: started.elapsed().as_micros() as u64,
        outputs,
    })
}

/// Selector repair callback: `(skill, failed_step, reason) -> patched step input`.
/// Invoked for the drifted step `k` ONLY (single-step, UI-change local self-heal).
pub type SelectorRepair<'a> =
    dyn FnMut(&CompiledSkill, &SkillStep, &str) -> io::Result<Value> + 'a;

struct SharedExecutor<E>(Rc<RefCell<E>>);

impl<E: StepExecutor> StepExecutor for SharedExecutor<E> {
    fn execute(&mut self, tool: &str, input: &Value) -> io::Result<Value> {
        self.0.borrow_mut().execute(tool, input)
    }
}

/// Real single-step self-healer. On micro-verify failure of step `k` it asks `repair` for a new
/// `input` selector for that step ONLY, re-executes that single step with the patched selector to
/// produce the healed output (0-Token), and leaves re-verification, version bump, CAS persistence
/// and the resume of the replay at `k+1` to `run_compiled_skill`.
pub struct SelectorSelfHeal<'a, E, F: ?Sized> {
    exec: Rc<RefCell<&'a mut E>>,
    repair: &'a mut F,
}

impl<E: StepExecutor, F: FnMut(&CompiledSkill, &SkillStep, &str) -> io::Result<Value> + ?Sized>
    SelfHealHandler for SelectorSelfHeal<'_, E, F>
{
    fn heal_step(
        &mut self,
        skill: &CompiledSkill,
        failed_step: &SkillStep,
        reason: &str,
    ) -> io::Result<(SkillStep, Option<Value>, Value)> {
        let patched_input = (self.repair)(skill, failed_step, reason)?;
        let mut patched_step = failed_step.clone();
        patched_step.input = patched_input;
        let healed_out = self
            .exec
            .borrow_mut()
            .execute(&patched_step.tool, &patched_step.input)?;
        Ok((patched_step, None, healed_out))
    }
}

/// Captures the UPDATED UI snapshot for a drifted step (`k` only, never the whole skill).
pub type UiSnapshotProvider<'a> =
    dyn FnMut(&SkillStep) -> io::Result<lyon_contracts::desktop::UiSnapshot> + 'a;

/// UI-tree anchor self-healer: on a micro-verify failure of step `k` it captures the updated UI
/// snapshot, re-scores candidate nodes (role / accessible name / text label / bounds proximity)
/// and patches ONLY step `k`'s selector. Re-verification, version bump, CAS persistence and the
/// 0-Token resume at `k+1` are done by [`run_compiled_skill`].
pub struct UiAnchorSelfHeal<'a, E> {
    exec: Rc<RefCell<&'a mut E>>,
    snapshot: &'a mut UiSnapshotProvider<'a>,
}

impl<E: StepExecutor> SelfHealHandler for UiAnchorSelfHeal<'_, E> {
    fn heal_step(
        &mut self,
        _skill: &CompiledSkill,
        failed_step: &SkillStep,
        reason: &str,
    ) -> io::Result<(SkillStep, Option<Value>, Value)> {
        let snapshot = (self.snapshot)(failed_step)?;
        let patched_input = ui_anchor::repair_ui_input(&snapshot, &failed_step.input)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!(
                        "ui anchor repair failed for step `{}`: no node in snapshot `{}` matches the anchor (verify drift: {reason})",
                        failed_step.step_id, snapshot.snapshot_id
                    ),
                )
            })?;
        let mut patched_step = failed_step.clone();
        patched_step.input = patched_input;
        let healed_out = self
            .exec
            .borrow_mut()
            .execute(&patched_step.tool, &patched_step.input)?;
        Ok((patched_step, None, healed_out))
    }
}

/// Loads `skill_id` from `store` and replays it deterministically with **0 LLM tokens**
/// (no self-heal: any micro-verify drift aborts fail-closed).
pub fn run_skill<E: StepExecutor>(
    skill_id: &str,
    store: &LocalSkillStore,
    executor: &mut E,
) -> io::Result<SkillRunReport> {
    let mut skill = store.load(skill_id)?;
    run_compiled_skill(&mut skill, executor, &mut NoopSelfHeal, Some(store))
}

/// `run_skill` + single-step self-heal: on step `k` micro-verify failure (policy `fallback`),
/// the patched selector is verified, persisted as a new version via CAS and the 0-Token replay
/// resumes at `k+1`. Earlier verified steps are never re-executed.
pub fn run_skill_with_heal<E: StepExecutor>(
    skill_id: &str,
    store: &LocalSkillStore,
    executor: &mut E,
    repair: &mut SelectorRepair<'_>,
) -> io::Result<SkillRunReport> {
    let mut skill = store.load(skill_id)?;
    let shared = Rc::new(RefCell::new(executor));
    let mut healer = SelectorSelfHeal {
        exec: Rc::clone(&shared),
        repair,
    };
    run_compiled_skill(
        &mut skill,
        &mut SharedExecutor(shared),
        &mut healer,
        Some(store),
    )
}

/// `run_skill_with_heal` for UI-tree steps: drifted selectors are repaired by anchor scoring
/// against the freshly captured snapshot, then re-verified, CAS-persisted and resumed at `k+1`.
pub fn run_skill_with_ui_heal<E: StepExecutor>(
    skill_id: &str,
    store: &LocalSkillStore,
    executor: &mut E,
    snapshot: &mut UiSnapshotProvider<'_>,
) -> io::Result<SkillRunReport> {
    let mut skill = store.load(skill_id)?;
    let shared = Rc::new(RefCell::new(executor));
    let mut healer = UiAnchorSelfHeal {
        exec: Rc::clone(&shared),
        snapshot,
    };
    run_compiled_skill(
        &mut skill,
        &mut SharedExecutor(shared),
        &mut healer,
        Some(store),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;

    use crate::compiler::LocalSkillStore;

    /// Executor whose first `tool` call with the original selector returns empty (drift), and
    /// every later call returns `{"ok": true, "input": <input>}`; records call counts per tool.
    #[derive(Default)]
    struct DriftOnceExecutor {
        drift_on: HashMap<String, usize>,
        calls: HashMap<String, usize>,
        total: RefCell<usize>,
    }

    impl StepExecutor for DriftOnceExecutor {
        fn execute(&mut self, tool: &str, input: &Value) -> io::Result<Value> {
            *self.total.borrow_mut() += 1;
            let n = self.calls.entry(tool.to_owned()).or_insert(0);
            *n += 1;
            if self.drift_on.get(tool).is_some_and(|k| *k >= *n) {
                return Ok(Value::String(String::new()));
            }
            Ok(serde_json::json!({ "ok": true, "input": input }))
        }
    }

    fn mv(after: &str, field: &str) -> MicroVerify {
        MicroVerify {
            after_step: after.to_owned(),
            rule: serde_json::json!({ "op": "json_field", "field": field }),
            budget_ms: Some(1_000),
        }
    }

    fn three_step_skill() -> CompiledSkill {
        CompiledSkill {
            skill_id: "sk_heal".to_owned(),
            name: "heal".to_owned(),
            version: Some(3),
            fallback_node: "n_fallback".to_owned(),
            source_record_id: None,
            deterministic: None,
            token_cost: 0,
            steps: ["s1", "s2", "s3"]
                .iter()
                .enumerate()
                .map(|(i, id)| SkillStep {
                    step_id: (*id).to_owned(),
                    tool: format!("t{}", i + 1),
                    input: serde_json::json!({ "selector": format!("#old{}", i + 1) }),
                    on_fail: Some("fallback".to_owned()),
                    verify: None,
                })
                .collect(),
            micro_verify: vec![
                mv("s1", "ok"),
                mv("s2", "ok"),
                mv("s3", "ok"),
            ],
        }
    }

    fn temp_store(tag: &str) -> LocalSkillStore {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!(
            "lyon_runner_{}_{tag}_{}",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let store = LocalSkillStore::open(dir).unwrap();
        store.save(&three_step_skill()).unwrap();
        store
    }

    #[test]
    fn run_skill_replays_zero_token_without_heal() {
        let store = temp_store("plain");
        let mut exec = DriftOnceExecutor::default();
        let rep = run_skill("sk_heal", &store, &mut exec).unwrap();
        assert!(rep.ok);
        assert_eq!(rep.tokens_used, 0);
        assert_eq!(rep.steps_executed, 3);
        assert!(rep.self_healed_steps.is_empty());
        assert!(!rep.hot_updated);
        assert_eq!(store.load("sk_heal").unwrap().version, Some(3));
    }

    #[test]
    fn run_skill_with_heal_patches_single_step_cas_persists_and_resumes_at_k_plus_1() {
        let store = temp_store("heal");
        let mut exec = DriftOnceExecutor {
            drift_on: HashMap::from([("t2".to_owned(), 1)]),
            ..Default::default()
        };
        let healed_for = RefCell::new(Vec::new());
        let mut repair = |skill: &CompiledSkill, step: &SkillStep, reason: &str| {
            healed_for.borrow_mut().push((step.step_id.clone(), reason.to_owned()));
            assert_eq!(skill.version, Some(3), "live skill must be unpatched while healing");
            Ok(serde_json::json!({ "selector": "#new2" }))
        };

        let rep = run_skill_with_heal("sk_heal", &store, &mut exec, &mut repair).unwrap();

        assert_eq!(rep.self_healed_steps, vec!["s2".to_owned()]);
        assert!(rep.hot_updated);
        assert_eq!(rep.steps_executed, 3);
        assert_eq!(rep.outputs.len(), 3);
        assert_eq!(rep.outputs[1]["input"]["selector"], "#new2");
        assert_eq!(*exec.total.borrow(), 4, "only step k is re-executed once");
        assert_eq!(exec.calls["t1"], 1, "verified step k-1 never re-runs");
        assert_eq!(exec.calls["t3"], 1);
        let healed = healed_for.borrow();
        assert_eq!(healed.len(), 1, "single-step heal");
        assert_eq!(healed[0].0, "s2");
        assert!(healed[0].1.contains("json_field"), "{}", healed[0].1);

        let persisted = store.load("sk_heal").unwrap();
        assert_eq!(persisted.version, Some(4), "versioned patch via CAS");
        assert_eq!(persisted.steps[1].input["selector"], "#new2");
        assert_eq!(persisted.steps[0].input["selector"], "#old1");
        assert_eq!(store.list_versions("sk_heal").unwrap(), vec![3]);
        let rolled = store.rollback("sk_heal").unwrap();
        assert_eq!(rolled.version, Some(5));
        assert_eq!(rolled.steps[1].input["selector"], "#old2");
    }

    #[test]
    fn run_skill_with_heal_is_atomic_when_patched_output_still_fails_verify() {
        let store = temp_store("atomic");
        let mut exec = DriftOnceExecutor {
            drift_on: HashMap::from([("t2".to_owned(), 2)]),
            ..Default::default()
        };
        let mut repair = |_s: &CompiledSkill, _step: &SkillStep, _r: &str| {
            Ok(serde_json::json!({ "selector": "#new2" }))
        };
        let err = run_skill_with_heal("sk_heal", &store, &mut exec, &mut repair).unwrap_err();
        assert!(err.to_string().contains("still failed micro_verify"), "{err}");
        assert_eq!(exec.calls.get("t3").copied().unwrap_or(0), 0, "replay never resumes after a failed heal");
        let persisted = store.load("sk_heal").unwrap();
        assert_eq!(persisted.version, Some(3));
        assert_eq!(persisted.steps[1].input["selector"], "#old2");
        assert!(store.list_versions("sk_heal").unwrap().is_empty());
    }
}
