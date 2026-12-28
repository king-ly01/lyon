use std::io;
use std::time::Instant;

use lyon_contracts::msghub_reme::{CompiledSkill, MicroVerify, SkillStep};
use lyon_contracts::validate::msghub_rules as validate_mh;
use serde_json::Value;

use crate::compiler::LocalSkillStore;

/// Deterministic step executor used by 0-Token skill replay (e.g., local tool/desktopd dispatch).
pub trait StepExecutor {
    fn execute(&mut self, tool: &str, input: &Value) -> io::Result<Value>;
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
        Err(io::Error::new(
            io::ErrorKind::Other,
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
            if let Some(exp) = rule.get("value") {
                if actual != exp {
                    return Err(format!(
                        "micro_verify(json_field) `{field}`={actual}, expected {exp}"
                    ));
                }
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
                    if let Some(budget_ms) = mv.budget_ms {
                        if mv_start.elapsed().as_millis() > u128::from(budget_ms) {
                            failure_reason = Some(format!(
                                "micro_verify exceeded budget_ms={budget_ms}"
                            ));
                            break;
                        }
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
                return Err(io::Error::new(
                    io::ErrorKind::Other,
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
