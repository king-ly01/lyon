use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use lyon_contracts::msghub_reme::{CompiledSkill, MicroVerify, SkillStep};
use lyon_contracts::validate::msghub_rules as validate_mh;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordedToolCall {
    pub tool: String,
    pub input: Value,
    pub output: Value,
    #[serde(default)]
    pub verify_rule: Option<Value>,
    #[serde(default)]
    pub budget_ms: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrajectoryTrace {
    pub trace_id: String,
    pub name: String,
    pub success: bool,
    pub calls: Vec<RecordedToolCall>,
    #[serde(default)]
    pub source_record_id: Option<String>,
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Computes a canonical structural fingerprint of a trajectory's tool sequence so repeated
/// successful workflows can be grouped and compiled into deterministic 0-token skills.
pub fn trajectory_fingerprint(calls: &[RecordedToolCall]) -> String {
    let mut sig = String::new();
    for c in calls {
        sig.push_str(&c.tool);
        sig.push('|');
        if let Some(obj) = c.input.as_object() {
            let mut keys: Vec<&str> = obj.keys().map(String::as_str).collect();
            keys.sort_unstable();
            for k in keys {
                sig.push_str(k);
                sig.push(',');
            }
        }
        sig.push(';');
    }
    sha256_hex(sig.as_bytes())
}

/// Compiles repeated successful trajectories (`min_occurrences >= 2`) into a contract-validated
/// 0-Token deterministic `CompiledSkill` (`token_cost == 0`, `deterministic == Some(true)`,
/// non-empty `steps` & `micro_verify` referencing valid `step_id`s, and explicit `fallback_node`).
pub fn compile_skill(
    skill_name: &str,
    traces: &[TrajectoryTrace],
    min_occurrences: usize,
    fallback_node: &str,
) -> io::Result<CompiledSkill> {
    let required = min_occurrences.max(2);
    let mut groups: BTreeMap<String, Vec<&TrajectoryTrace>> = BTreeMap::new();
    for t in traces {
        if !t.success || t.calls.is_empty() {
            continue;
        }
        let fp = trajectory_fingerprint(&t.calls);
        groups.entry(fp).or_default().push(t);
    }

    let (best_fp, best_group) = groups
        .into_iter()
        .filter(|(_, g)| g.len() >= required)
        .max_by(|(fp_a, ga), (fp_b, gb)| ga.len().cmp(&gb.len()).then_with(|| fp_b.cmp(fp_a)))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "no repeated successful trajectory met min_occurrences={required} for skill {skill_name:?}"
                ),
            )
        })?;

    let exemplar = best_group[0];
    let mut steps = Vec::with_capacity(exemplar.calls.len());
    let mut micro_verify = Vec::with_capacity(exemplar.calls.len());

    for (idx, call) in exemplar.calls.iter().enumerate() {
        let step_id = format!("s{}", idx + 1);
        let verify_rule = call.verify_rule.clone().unwrap_or_else(|| {
            if let Some(s) = call.output.as_str() {
                let sample: String = s.chars().take(64).collect();
                if !sample.is_empty() {
                    return json!({ "op": "contains", "value": sample });
                }
            }
            json!({ "op": "non_empty" })
        });
        steps.push(SkillStep {
            step_id: step_id.clone(),
            tool: call.tool.clone(),
            input: call.input.clone(),
            verify: Some(verify_rule.clone()),
            on_fail: Some("fallback".into()),
        });
        micro_verify.push(MicroVerify {
            after_step: step_id,
            rule: verify_rule,
            budget_ms: Some(call.budget_ms.unwrap_or(100).max(1)),
        });
    }

    let skill_id = format!("sk_{}", &best_fp[..12]);
    let skill = CompiledSkill {
        skill_id,
        name: skill_name.to_owned(),
        steps,
        micro_verify,
        fallback_node: fallback_node.to_owned(),
        token_cost: 0,
        source_record_id: exemplar.source_record_id.clone(),
        version: Some(1),
        deterministic: Some(true),
    };
    validate_mh::skill(&skill)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    Ok(skill)
}

/// Local atomic JSON store for compiled 0-Token skills supporting hot-updates & version bumps.
#[derive(Debug, Clone)]
pub struct LocalSkillStore {
    dir: PathBuf,
}

impl LocalSkillStore {
    pub fn open(dir: impl Into<PathBuf>) -> io::Result<Self> {
        let dir = dir.into();
        std::fs::create_dir_all(&dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        }
        Ok(Self { dir })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn skill_path(&self, skill_id: &str) -> io::Result<PathBuf> {
        if skill_id.is_empty()
            || !skill_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid skill_id: {skill_id:?}"),
            ));
        }
        Ok(self.dir.join(format!("{skill_id}.json")))
    }

    /// Saves a contract-validated `CompiledSkill` atomically (`O_CREAT|O_EXCL` temp + rename).
    pub fn save(&self, skill: &CompiledSkill) -> io::Result<PathBuf> {
        validate_mh::skill(skill)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
        let dest = self.skill_path(&skill.skill_id)?;
        let bytes = serde_json::to_vec_pretty(skill)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let tmp = self.dir.join(format!(
            ".{}_{}.tmp",
            skill.skill_id,
            std::process::id()
        ));
        use std::io::Write;
        let _ = std::fs::remove_file(&tmp);
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        if let Err(e) = f.write_all(&bytes).and_then(|()| f.sync_all()) {
            drop(f);
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        drop(f);
        if let Err(e) = std::fs::rename(&tmp, &dest) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        Ok(dest)
    }

    /// Loads and re-validates a stored `CompiledSkill`.
    pub fn load(&self, skill_id: &str) -> io::Result<CompiledSkill> {
        let path = self.skill_path(skill_id)?;
        let bytes = std::fs::read(&path)?;
        let skill: CompiledSkill = serde_json::from_slice(&bytes)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        validate_mh::skill(&skill)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        Ok(skill)
    }

    pub fn list(&self) -> io::Result<Vec<CompiledSkill>> {
        let mut out = Vec::new();
        for entry in std::fs::read_dir(&self.dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            if let Ok(bytes) = std::fs::read(&path) {
                if let Ok(sk) = serde_json::from_slice::<CompiledSkill>(&bytes) {
                    if validate_mh::skill(&sk).is_ok() {
                        out.push(sk);
                    }
                }
            }
        }
        out.sort_by(|a, b| a.skill_id.cmp(&b.skill_id));
        Ok(out)
    }
}
