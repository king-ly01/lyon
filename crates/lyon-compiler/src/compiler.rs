use std::collections::BTreeMap;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use lyon_contracts::msghub_reme::{CompiledSkill, MicroVerify, SkillStep};
use lyon_contracts::validate::msghub_rules as validate_mh;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

static SKILL_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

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

/// Canonicalizes arbitrary JSON values with deterministically sorted object keys.
fn canonicalize_json(v: &Value) -> Value {
    match v {
        Value::Object(map) => {
            let mut sorted: BTreeMap<&str, Value> = BTreeMap::new();
            for (k, val) in map {
                sorted.insert(k.as_str(), canonicalize_json(val));
            }
            let mut out = serde_json::Map::with_capacity(sorted.len());
            for (k, val) in sorted {
                out.insert(k.to_owned(), val);
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(canonicalize_json).collect()),
        other => other.clone(),
    }
}

/// Computes a structural fingerprint of a trajectory's tool names + input key schema
/// (for analytics/grouping candidates). NOT used as executable identity!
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

/// Computes the exact executable identity covering every step's tool name AND full canonical
/// argument values (plus explicit verify rule if provided). Distinct arguments ALWAYS produce
/// distinct executable identities so unrelated operations NEVER collide on the same `skill_id`.
pub fn executable_identity(calls: &[RecordedToolCall]) -> io::Result<String> {
    let canonical_steps: Vec<Value> = calls
        .iter()
        .map(|c| {
            json!({
                "tool": c.tool,
                "input": canonicalize_json(&c.input),
                "verify_rule": c.verify_rule.as_ref().map(canonicalize_json),
            })
        })
        .collect();
    let encoded = serde_json::to_vec(&canonical_steps)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok(sha256_hex(&encoded))
}

/// Compiles repeated successful trajectories (`min_occurrences >= 2`) with IDENTICAL
/// `executable_identity` (exact tool sequence + canonical input values) into a contract-validated
/// 0-Token deterministic `CompiledSkill` (`token_cost == 0`, `deterministic == Some(true)`).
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
        let exec_id = executable_identity(&t.calls)?;
        groups.entry(exec_id).or_default().push(t);
    }

    let (best_exec_id, best_group) = groups
        .into_iter()
        .filter(|(_, g)| g.len() >= required)
        .max_by(|(id_a, ga), (id_b, gb)| ga.len().cmp(&gb.len()).then_with(|| id_b.cmp(id_a)))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "no repeated identical-args successful trajectory met min_occurrences={required} for skill {skill_name:?}"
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

    let skill_id = format!("sk_{}", &best_exec_id[..12]);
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

/// Local atomic JSON store for compiled 0-Token skills supporting per-skill exclusive locking,
/// optimistic version CAS (`save_cas`), unique temp files, and parent-dir `fsync`.
#[derive(Debug, Clone)]
pub struct LocalSkillStore {
    root: PathBuf,
}

impl LocalSkillStore {
    pub fn open(dir: impl Into<PathBuf>) -> io::Result<Self> {
        let root = dir.into();
        std::fs::create_dir_all(&root)?;
        std::fs::create_dir_all(root.join("locks"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700));
        }
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn skill_path(&self, skill_id: &str) -> io::Result<PathBuf> {
        if !skill_id.starts_with("sk_")
            || skill_id.len() > 64
            || !skill_id
                .bytes()
                .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid skill_id: {skill_id:?}"),
            ));
        }
        Ok(self.root.join(format!("{skill_id}.json")))
    }

    fn lock_skill(&self, skill_id: &str) -> io::Result<File> {
        let _ = self.skill_path(skill_id)?;
        let lock_path = self.root.join("locks").join(format!("{skill_id}.lock"));
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let f = opts.open(&lock_path)?;
        f.lock()?;
        Ok(f)
    }

    /// Saves a `CompiledSkill` atomically with optimistic version CAS under a per-skill exclusive lock.
    /// - If `expected_prev_version` is `Some(v)`, requires the on-disk skill to exist with `version == v`
    ///   and `skill.version > v` (failing closed with `AlreadyExists` on version conflict!).
    /// - If `expected_prev_version` is `None`, saves unconditionally under the exclusive lock.
    pub fn save_cas(
        &self,
        skill: &CompiledSkill,
        expected_prev_version: Option<u32>,
    ) -> io::Result<()> {
        validate_mh::skill(skill)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
        let dest = self.skill_path(&skill.skill_id)?;
        let _lock = self.lock_skill(&skill.skill_id)?;

        if let Some(expected_prev) = expected_prev_version {
            let current_ver = if dest.exists() {
                let raw = std::fs::read(&dest)?;
                let existing: CompiledSkill = serde_json::from_slice(&raw)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                existing.version.unwrap_or(1)
            } else {
                0
            };
            if current_ver != expected_prev {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!(
                        "skill {} CAS version conflict: expected prev v{}, found v{}",
                        skill.skill_id, expected_prev, current_ver
                    ),
                ));
            }
            let next_ver = skill.version.unwrap_or(1);
            if next_ver <= expected_prev {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "skill {} version must advance beyond v{} (got v{})",
                        skill.skill_id, expected_prev, next_ver
                    ),
                ));
            }
        }

        // Archive the version being replaced BEFORE the atomic swap so every CAS patch
        // (e.g. a self-healed selector) stays rollbackable.
        if let Some(prev) = expected_prev_version
            && dest.exists()
        {
            self.archive_current(&skill.skill_id, prev)?;
        }

        let bytes = serde_json::to_vec_pretty(skill)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let seq = SKILL_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = self
            .root
            .join(format!(".{}.{}.{}.tmp", skill.skill_id, std::process::id(), seq));
        {
            use std::io::Write;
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
        }
        if let Err(e) = std::fs::rename(&tmp, &dest) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        sync_dir(&self.root)?;
        Ok(())
    }

    fn versions_dir(&self, skill_id: &str) -> io::Result<PathBuf> {
        self.skill_path(skill_id)?;
        Ok(self.root.join("versions").join(skill_id))
    }

    fn archive_current(&self, skill_id: &str, ver: u32) -> io::Result<()> {
        let dir = self.versions_dir(skill_id)?;
        std::fs::create_dir_all(&dir)?;
        let archived = dir.join(format!("v{ver}.json"));
        if !archived.exists() {
            std::fs::copy(self.skill_path(skill_id)?, &archived)?;
            sync_dir(&dir)?;
        }
        Ok(())
    }

    /// Superseded (archived) versions of `skill_id`, ascending. Every CAS update archives the
    /// version it replaces, so self-healed selector patches are always rollbackable.
    pub fn list_versions(&self, skill_id: &str) -> io::Result<Vec<u32>> {
        let dir = self.versions_dir(skill_id)?;
        let mut out = Vec::new();
        if !dir.exists() {
            return Ok(out);
        }
        for entry in std::fs::read_dir(&dir)? {
            let name = entry?.file_name();
            let Some(name) = name.to_str() else { continue };
            let Some(rest) = name.strip_prefix('v').and_then(|s| s.strip_suffix(".json")) else {
                continue;
            };
            if let Ok(v) = rest.parse::<u32>() {
                out.push(v);
            }
        }
        out.sort_unstable();
        Ok(out)
    }

    /// Restores the most recently archived version of `skill_id` as a NEW version via CAS
    /// (history-preserving rollback: the current version is archived first, never destroyed).
    pub fn rollback(&self, skill_id: &str) -> io::Result<CompiledSkill> {
        let current = self.load(skill_id)?;
        let cur_ver = current.version.unwrap_or(1);
        let latest = self
            .list_versions(skill_id)?
            .pop()
            .filter(|v| *v < cur_ver)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("skill {skill_id} has no archived version to roll back to"),
                )
            })?;
        let archived: CompiledSkill = serde_json::from_slice(&std::fs::read(
            self.versions_dir(skill_id)?.join(format!("v{latest}.json")),
        )?)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        let mut restored = archived;
        restored.version = Some(cur_ver.saturating_add(1));
        self.save_cas(&restored, Some(cur_ver))?;
        self.load(skill_id)
    }

    pub fn save(&self, skill: &CompiledSkill) -> io::Result<()> {
        self.save_cas(skill, None)
    }

    pub fn load(&self, skill_id: &str) -> io::Result<CompiledSkill> {
        let path = self.skill_path(skill_id)?;
        let raw = std::fs::read(&path)?;
        let skill: CompiledSkill = serde_json::from_slice(&raw)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        validate_mh::skill(&skill)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        Ok(skill)
    }

    pub fn list(&self) -> io::Result<Vec<CompiledSkill>> {
        let mut out = Vec::new();
        for entry in std::fs::read_dir(&self.root)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            let raw = std::fs::read(&path)?;
            if let Ok(skill) = serde_json::from_slice::<CompiledSkill>(&raw)
                && validate_mh::skill(&skill).is_ok() {
                    out.push(skill);
                }
        }
        out.sort_by(|a, b| a.skill_id.cmp(&b.skill_id));
        Ok(out)
    }
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        let f = File::open(dir)?;
        f.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}
