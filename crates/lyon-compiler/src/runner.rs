use std::io;
use std::time::Instant;

use lyon_contracts::msghub_reme::{CompiledSkill, MicroVerify, SkillStep};
use lyon_contracts::validate::msghub_rules as validate_mh;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::compiler::LocalSkillStore;

/// Executes a single deterministic local tool step (0 LLM calls).
pub trait StepExecutor {
    fn execute(&mut self, tool: &str, input: &Value) -> io::Result<Value>;
}

/// Optional localized self-heal callback invoked ONLY for a drifted step whose `MicroVerify` failed.
/// Returns a repaired `(patched_step, repaired_verify_rule, repaired_output)` so the skill can be
/// hot-updated in place without re-running the entire workflow through an LLM!
pub trait SelfHealHandler {
    fn heal_step(
        &mut self,
        skill: &CompiledSkill,
        failed_step: &SkillStep,
        failed_reason: &str,
    ) -> io::Result<(SkillStep, Option<Value>, Value)>;
}

/// Default fail-closed self-heal handler when no localized healer is attached.
pub struct NoopSelfHeal;
impl SelfHealHandler for NoopSelfHeal {
    fn heal_step(
        &mut self,
        _skill: &CompiledSkill,
        failed_step: &SkillStep,
        failed_reason: &str,
    ) -> io::Result<(SkillStep, Option<Value>, Value)> {
        Err(io::Error::new(
            io::ErrorKind::Other,
            format!(
                "step `{}` failed micro_verify ({failed_reason}) and no self-heal handler is attached",
                failed_step.step_id
            ),
        ))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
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

/// Evaluates a `MicroVerify.rule` JSON predicate against `output`.
pub fn evaluate_micro_verify(rule: &Value, output: &Value) -> Result<(), String> {
    let op = rule.get("op").and_then(Value::as_str).unwrap_or("non_empty");
    match op {
        "non_empty" => {
            let empty = match output {
                Value::Null => true,
                Value::String(s) => s.trim().is_empty(),
                Value::Array(a) => a.is_empty(),
                Value::Object(m) => m.is_empty(),
                _ => false,
            };
            if empty {
                Err("output was empty".into())
            } else {
                Ok(())
            }
        }
        "contains" => {
            let needle = rule
                .get("value")
                .and_then(Value::as_str)
                .ok_or_else(|| "contains rule missing string `value`".to_owned())?;
            let hay = output
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| output.to_string());
            if hay.contains(needle) {
                Ok(())
            } else {
                Err(format!("output did not contain {needle:?}"))
            }
        }
        "equals" => {
            let expected = rule
                .get("value")
                .ok_or_else(|| "equals rule missing `value`".to_owned())?;
            if output == expected {
                Ok(())
            } else {
                Err(format!("output {output} != expected {expected}"))
            }
        }
        "json_field" => {
            let field = rule
                .get("field")
                .and_then(Value::as_str)
                .ok_or_else(|| "json_field rule missing `field`".to_owned())?;
            let actual = output
                .get(field)
                .ok_or_else(|| format!("output missing json field {field:?}"))?;
            if let Some(exp) = rule.get("value") {
                if actual != exp {
                    return Err(format!("field {field:?} = {actual}, expected {exp}"));
                }
            }
            Ok(())
        }
        "node_exists" => {
            let role = rule.get("role").and_then(Value::as_str);
            let exists = output.get("exists").and_then(Value::as_bool).unwrap_or(false)
                || role.is_some_and(|r| output.get("role").and_then(Value::as_str) == Some(r));
            if exists {
                Ok(())
            } else {
                Err("node_exists assertion failed".into())
            }
        }
        other => Err(format!("unsupported micro_verify op: {other}")),
    }
}

/// Runs a `CompiledSkill` deterministically with **0 LLM tokens** (`token_cost == 0`).
/// If a `MicroVerify` fails and `step.on_fail == Some("fallback")`, invokes `healer` ONLY
/// for that drifted step, patches & hot-updates the `CompiledSkill` (bumping `version += 1`),
/// persists it to `store` if provided, and continues execution.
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
                // Localized self-heal ONLY on this drifted step + hot-update skill version!
                let (mut patched_step, patched_rule, healed_out) =
                    healer.heal_step(skill, &step, &reason)?;
                patched_step.step_id = step.step_id.clone();
                if let Some(new_rule) = patched_rule {
                    patched_step.verify = Some(new_rule.clone());
                    for mv in &mut skill.micro_verify {
                        if mv.after_step == step.step_id {
                            mv.rule = new_rule.clone();
                        }
                    }
                }
                // Re-verify healed output against the updated micro_verify rules!
                for mv in skill
                    .micro_verify
                    .iter()
                    .filter(|mv| mv.after_step == step.step_id)
                {
                    evaluate_micro_verify(&mv.rule, &healed_out).map_err(|e| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("self-healed step `{}` still failed micro_verify: {e}", step.step_id),
                        )
                    })?;
                }
                skill.steps[idx] = patched_step;
                skill.version = Some(skill.version.unwrap_or(1).saturating_add(1));
                validate_mh::skill(skill)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
                if let Some(st) = store {
                    st.save(skill)?;
                }
                self_healed_steps.push(step.step_id.clone());
                hot_updated = true;
                final_out = healed_out;
            } else {
                return Err(io::Error::new(
                    io::ErrorKind::Other,
                    format!("compiled skill step `{}` failed ({policy}): {reason}", step.step_id),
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
