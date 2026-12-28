use std::collections::BTreeSet;
use std::io;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use lyon_compiler::{
    compile_skill, run_compiled_skill, LocalSkillStore, NoopSelfHeal, RecordedToolCall,
    SelfHealHandler, StepExecutor, TrajectoryTrace,
};
use lyon_contracts::msghub_reme::{
    ActorIdentity, CompiledSkill, InterruptRequest, InterruptResume, MicroVerify, MsgHubEnvelope,
    RemeRecord, SkillStep,
};
use lyon_contracts::validate::msghub_rules as validate_mh;
use serde_json::{json, Value};

fn golden_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .join("apex-shared/lyon-contracts/golden")
}

fn validate_msghub_reme_payload(ty: &str, payload: Value) -> Result<(), String> {
    match ty {
        "RemeRecord" => {
            let v: RemeRecord = serde_json::from_value(payload).map_err(|e| e.to_string())?;
            validate_mh::reme(&v).map_err(|e| e.code.to_string())
        }
        "CompiledSkill" => {
            let v: CompiledSkill = serde_json::from_value(payload).map_err(|e| e.to_string())?;
            validate_mh::skill(&v).map_err(|e| e.code.to_string())
        }
        "SkillStep" => {
            let v: SkillStep = serde_json::from_value(payload).map_err(|e| e.to_string())?;
            validate_mh::step(&v).map_err(|e| e.code.to_string())
        }
        "MicroVerify" => {
            let v: MicroVerify = serde_json::from_value(payload).map_err(|e| e.to_string())?;
            validate_mh::micro_verify(&v).map_err(|e| e.code.to_string())
        }
        "ActorIdentity" => {
            let v: ActorIdentity = serde_json::from_value(payload).map_err(|e| e.to_string())?;
            validate_mh::actor(&v).map_err(|e| e.code.to_string())
        }
        "MsgHubEnvelope" => {
            let v: MsgHubEnvelope = serde_json::from_value(payload).map_err(|e| e.to_string())?;
            validate_mh::envelope(&v).map_err(|e| e.code.to_string())
        }
        "InterruptRequest" => {
            let v: InterruptRequest =
                serde_json::from_value(payload).map_err(|e| e.to_string())?;
            validate_mh::interrupt(&v).map_err(|e| e.code.to_string())
        }
        "InterruptResume" => {
            let v: InterruptResume =
                serde_json::from_value(payload).map_err(|e| e.to_string())?;
            validate_mh::resume(&v).map_err(|e| e.code.to_string())
        }
        other => Err(format!("unexpected msghub_reme type: {other}")),
    }
}

#[test]
fn p4_msghub_reme_exact_24_fixture_golden_manifest() {
    let gdir = golden_dir();
    let expected_valid: BTreeSet<&str> = [
        "msghub_reme_ActorIdentity_human.json",
        "msghub_reme_CompiledSkill_zero_token.json",
        "msghub_reme_InterruptRequest_durable.json",
        "msghub_reme_InterruptResume_resumed.json",
        "msghub_reme_MicroVerify_node_exists.json",
        "msghub_reme_MsgHubEnvelope_reply.json",
        "msghub_reme_MsgHubEnvelope_request.json",
        "msghub_reme_RemeRecord_department.json",
        "msghub_reme_RemeRecord_personal_dirty.json",
        "msghub_reme_SkillStep_with_fallback.json",
    ]
    .into_iter()
    .collect();

    let expected_invalid: BTreeSet<&str> = [
        "msghub_reme_CompiledSkill_empty_steps.json",
        "msghub_reme_CompiledSkill_micro_verify_unknown_step.json",
        "msghub_reme_CompiledSkill_nondeterministic.json",
        "msghub_reme_CompiledSkill_token_cost_nonzero.json",
        "msghub_reme_InterruptRequest_durable_without_snapshot.json",
        "msghub_reme_InterruptResume_state_not_persisted.json",
        "msghub_reme_InterruptResume_time_reversed.json",
        "msghub_reme_MsgHubEnvelope_empty_correlation.json",
        "msghub_reme_MsgHubEnvelope_empty_rbac_scope.json",
        "msghub_reme_MsgHubEnvelope_reply_without_reply_to.json",
        "msghub_reme_MsgHubEnvelope_self_send.json",
        "msghub_reme_RemeRecord_bad_expires_at.json",
        "msghub_reme_RemeRecord_confidence_over_one.json",
        "msghub_reme_RemeRecord_no_source_files.json",
    ]
    .into_iter()
    .collect();

    let mut actual_valid = BTreeSet::new();
    for entry in std::fs::read_dir(gdir.join("valid")).unwrap() {
        let p = entry.unwrap().path();
        let name = p.file_name().unwrap().to_str().unwrap().to_owned();
        if !name.starts_with("msghub_reme_") {
            continue;
        }
        actual_valid.insert(name.clone());
        let doc: Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        let res = validate_msghub_reme_payload(doc["type"].as_str().unwrap(), doc["payload"].clone());
        assert!(res.is_ok(), "valid fixture {name} failed: {res:?}");
    }
    assert_eq!(
        actual_valid.iter().map(String::as_str).collect::<BTreeSet<_>>(),
        expected_valid
    );

    let mut actual_invalid = BTreeSet::new();
    for entry in std::fs::read_dir(gdir.join("invalid")).unwrap() {
        let p = entry.unwrap().path();
        let name = p.file_name().unwrap().to_str().unwrap().to_owned();
        if !name.starts_with("msghub_reme_") {
            continue;
        }
        actual_invalid.insert(name.clone());
        let doc: Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        let exp = doc["expected_error"].as_str().unwrap();
        let err =
            validate_msghub_reme_payload(doc["type"].as_str().unwrap(), doc["payload"].clone())
                .expect_err(&format!("invalid fixture {name} unexpectedly passed"));
        assert_eq!(err, exp, "invalid fixture {name} wrong error code");
    }
    assert_eq!(
        actual_invalid.iter().map(String::as_str).collect::<BTreeSet<_>>(),
        expected_invalid
    );
}

struct MockLocalExecutor {
    drifted: bool,
}

impl StepExecutor for MockLocalExecutor {
    fn execute(&mut self, tool: &str, input: &Value) -> io::Result<Value> {
        match tool {
            "read_file" => Ok(json!({"ok": true, "path": input["path"], "text": "version=1"})),
            "check_ui" => {
                let target = input["selector"].as_str().unwrap_or("");
                if self.drifted && target == "#old_submit_btn" {
                    Ok(json!({"exists": false, "role": "none"}))
                } else {
                    Ok(json!({"exists": true, "role": "button", "selector": target}))
                }
            }
            "write_report" => Ok(json!({"written": true, "file": input["out"]})),
            other => Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("unknown local tool: {other}"),
            )),
        }
    }
}

struct MockLocalizedHealer;
impl SelfHealHandler for MockLocalizedHealer {
    fn heal_step(
        &mut self,
        _skill: &CompiledSkill,
        failed_step: &SkillStep,
        _failed_reason: &str,
    ) -> io::Result<(SkillStep, Option<Value>, Value)> {
        let mut repaired = failed_step.clone();
        repaired.input = json!({"selector": "#new_submit_btn"});
        let healed_output = json!({"exists": true, "role": "button", "selector": "#new_submit_btn"});
        Ok((repaired, None, healed_output))
    }
}

#[test]
fn p4_compile_skill_zero_token_speedup_over_100x_and_localized_self_heal_hot_update() {
    let dir = PathBuf::from(format!(
        "/home/linyang/lyon-local/run/.test_xdg_apex_rs/p4_compiler_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let store = LocalSkillStore::open(&dir).unwrap();

    let calls = vec![
        RecordedToolCall {
            tool: "read_file".into(),
            input: json!({"path": "config.toml"}),
            output: json!({"ok": true, "path": "config.toml", "text": "version=1"}),
            verify_rule: Some(json!({"op": "json_field", "field": "ok", "value": true})),
            budget_ms: Some(50),
        },
        RecordedToolCall {
            tool: "check_ui".into(),
            input: json!({"selector": "#old_submit_btn"}),
            output: json!({"exists": true, "role": "button"}),
            verify_rule: Some(json!({"op": "node_exists", "role": "button"})),
            budget_ms: Some(50),
        },
        RecordedToolCall {
            tool: "write_report".into(),
            input: json!({"out": "daily.md"}),
            output: json!({"written": true, "file": "daily.md"}),
            verify_rule: Some(json!({"op": "json_field", "field": "written", "value": true})),
            budget_ms: Some(50),
        },
    ];

    let traces = vec![
        TrajectoryTrace {
            trace_id: "t1".into(),
            name: "daily_report".into(),
            success: true,
            calls: calls.clone(),
            source_record_id: Some("reme_personal_1".into()),
        },
        TrajectoryTrace {
            trace_id: "t2".into(),
            name: "daily_report".into(),
            success: true,
            calls,
            source_record_id: Some("reme_personal_1".into()),
        },
    ];

    // 1. Compile repeated trajectory -> validated 0-Token CompiledSkill & persist
    let mut skill = compile_skill("daily_report", &traces, 2, "n_fallback01").unwrap();
    assert_eq!(skill.token_cost, 0);
    assert_eq!(skill.deterministic, Some(true));
    assert_eq!(skill.version, Some(1));
    store.save(&skill).unwrap();
    let loaded = store.load(&skill.skill_id).unwrap();
    assert_eq!(loaded, skill);

    // 2. 0-Token deterministic replay benchmark vs simulated 3-turn LLM baseline (3 * 50ms = 150ms)
    let llm_baseline_t0 = Instant::now();
    std::thread::sleep(Duration::from_millis(150));
    let llm_baseline_us = llm_baseline_t0.elapsed().as_micros() as u64;

    let mut exec = MockLocalExecutor { drifted: false };
    let mut noop = NoopSelfHeal;
    let report = run_compiled_skill(&mut skill, &mut exec, &mut noop, Some(&store)).unwrap();
    assert!(report.ok);
    assert_eq!(report.tokens_used, 0);
    assert_eq!(report.steps_executed, 3);
    assert!(report.self_healed_steps.is_empty());
    let speedup = (llm_baseline_us as f64) / (report.elapsed_us.max(1) as f64);
    println!(
        "P4 COMPILED SKILL 0-TOKEN REPLAY: {}us vs LLM baseline {}us -> speedup={:.1}x",
        report.elapsed_us, llm_baseline_us, speedup
    );
    assert!(
        speedup >= 100.0,
        "expected >=100x speedup over LLM baseline, got {speedup:.1}x"
    );

    // 3. Inject UI drift on step s2 (`#old_submit_btn` disappears) -> localized self-heal & hot-update v2!
    exec.drifted = true;
    // Without healer, fails closed!
    assert!(run_compiled_skill(&mut skill, &mut exec, &mut noop, Some(&store)).is_err());

    let mut healer = MockLocalizedHealer;
    let healed_report =
        run_compiled_skill(&mut skill, &mut exec, &mut healer, Some(&store)).unwrap();
    assert!(healed_report.ok);
    assert_eq!(healed_report.self_healed_steps, vec!["s2".to_owned()]);
    assert!(healed_report.hot_updated);
    assert_eq!(healed_report.version, 2);

    // 4. Reload hot-updated v2 from disk -> replays cleanly with 0 tokens & 0 self-heal needed!
    let mut reloaded = store.load(&skill.skill_id).unwrap();
    assert_eq!(reloaded.version, Some(2));
    assert_eq!(reloaded.steps[1].input["selector"], "#new_submit_btn");
    let post_heal = run_compiled_skill(&mut reloaded, &mut exec, &mut noop, Some(&store)).unwrap();
    assert!(post_heal.ok);
    assert_eq!(post_heal.tokens_used, 0);
    assert!(post_heal.self_healed_steps.is_empty());

    let _ = std::fs::remove_dir_all(&dir);
}
