//! Lossless `v0.38.x` → Apex v2 configuration migration.
//!
//! Every v0.38 artifact (profiles, permissions/trust, sessions) is copied into
//! `backup-v0.38/` with a SHA-256 manifest that is re-read and re-hashed before the
//! migration is reported as verified. Apex v2 state then lands in `apex-v2/`:
//!
//! * `profiles.json` keeps the original v0.38 document verbatim under `source` plus a
//!   normalized index keyed by profile name that names one of the eight
//!   [`lyon_ai::Protocol`] wire protocols.
//! * `permissions.json` keeps `permissions.json` and `trusted.json` verbatim, with an
//!   explicit `present` map so "file was absent" survives a round trip.
//! * `sessions.db` is copied byte for byte and re-exported to `sessions.jsonl`;
//!   `sessions/*.json` files are copied verbatim.
//!
//! `dry_run` computes the identical plan and writes nothing at all.

use serde_json::{Map, Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) const SOURCE_SCHEMA: &str = "v0.38.x";
pub(crate) const V2_DIR: &str = "apex-v2";
pub(crate) const BACKUP_DIR: &str = "backup-v0.38";
pub(crate) const PROFILES_SCHEMA: &str = "lyon.profiles.apex/v2";
pub(crate) const PERMISSIONS_SCHEMA: &str = "lyon.permissions.apex/v2";
pub(crate) const MANIFEST_SCHEMA: &str = "lyon.migration.apex/v2";
const MANIFEST_FILE: &str = "manifest.json";
const PROFILES_FILE: &str = "profiles.json";
const PERMISSIONS_FILE: &str = "permissions.json";
const TRUSTED_FILE: &str = "trusted.json";
const SESSIONS_DB: &str = "sessions.db";
const SESSIONS_DIR: &str = "sessions";
const MAX_BYTES: u64 = 64 * 1024 * 1024;

/// One artifact moved from `v0.38.x` into the Apex v2 layout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Action {
    pub source: String,
    pub target: String,
    pub kind: &'static str,
    pub bytes: u64,
    pub records: u64,
    pub sha256: String,
    pub note: String,
}

impl Action {
    fn json(&self) -> Value {
        json!({
            "source": self.source,
            "target": format!("{V2_DIR}/{}", self.target),
            "kind": self.kind,
            "bytes": self.bytes,
            "records": self.records,
            "sha256": self.sha256,
            "note": self.note,
        })
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct MigrationReport {
    pub config_dir: PathBuf,
    pub dry_run: bool,
    pub already_migrated: bool,
    pub source_version: String,
    pub actions: Vec<Action>,
    pub backup_dir: Option<PathBuf>,
    pub backup_verified: bool,
    pub lossless_verified: bool,
    pub notes: Vec<String>,
}

impl MigrationReport {
    pub(crate) fn to_json(&self) -> Value {
        json!({
            "schema": MANIFEST_SCHEMA,
            "config_dir": self.config_dir.display().to_string(),
            "from": self.source_version,
            "dry_run": self.dry_run,
            "already_migrated": self.already_migrated,
            "backup_dir": self.backup_dir.as_ref().map(|p| p.display().to_string()),
            "backup_verified": self.backup_verified,
            "lossless_verified": self.lossless_verified,
            "actions": self.actions.iter().map(Action::json).collect::<Vec<_>>(),
            "notes": self.notes,
        })
    }

    pub(crate) fn text(&self) -> String {
        let mut out = String::new();
        let verb = if self.dry_run { "would migrate" } else { "migrated" };
        out.push_str(&format!(
            "v0.38 迁移{}: {} ({} 项, dry_run={})\n",
            if self.dry_run { "预览" } else { "完成" },
            self.config_dir.display(),
            self.actions.len(),
            self.dry_run
        ));
        if self.already_migrated {
            out.push_str("已经迁移过，未改动任何文件。\n");
        }
        for a in &self.actions {
            out.push_str(&format!(
                "  {verb} {} -> {V2_DIR}/{} [{} {} 字节, {} 条记录, sha256 {}]\n",
                a.source,
                a.target,
                a.kind,
                a.bytes,
                a.records,
                &a.sha256[..12.min(a.sha256.len())]
            ));
        }
        for note in &self.notes {
            out.push_str(&format!("  提示: {note}\n"));
        }
        match &self.backup_dir {
            Some(dir) => out.push_str(&format!(
                "  备份: {} (verified={})\n",
                dir.display(),
                self.backup_verified
            )),
            None if self.dry_run => out.push_str("  dry-run: 未创建备份，未写入任何文件\n"),
            None => (),
        }
        if !self.dry_run && !self.already_migrated {
            out.push_str(&format!("  无损校验: {}\n", self.lossless_verified));
        }
        out
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Verify {
    pub ok: bool,
    pub checked: Vec<String>,
    pub problems: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Readiness {
    pub has_v038: bool,
    pub already_migrated: bool,
    pub backup_present: bool,
    pub pending: Vec<String>,
}

struct Plan {
    profiles: Option<Value>,
    permissions: Option<Value>,
    sessions_db: Option<Vec<u8>>,
    session_files: Vec<(String, Vec<u8>)>,
    /// Every v0.38 path that is copied into the backup, with its digest.
    sources: Vec<(String, String)>,
    actions: Vec<Action>,
    notes: Vec<String>,
}

/// Migrates `config_dir` in place from the `v0.38.x` layout into `apex-v2/`.
/// With `dry_run` the plan is computed and reported but zero files are touched.
pub(crate) fn migrate_v038(config_dir: &Path, dry_run: bool) -> Result<MigrationReport, String> {
    let meta = fs::symlink_metadata(config_dir)
        .map_err(|e| format!("{}: {e}", config_dir.display()))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(format!(
            "{} 不是普通目录（拒绝跟随符号链接）",
            config_dir.display()
        ));
    }
    let config_dir = config_dir.to_path_buf();
    let plan = plan(&config_dir)?;
    let mut report = MigrationReport {
        config_dir: config_dir.clone(),
        dry_run,
        source_version: SOURCE_SCHEMA.to_owned(),
        actions: plan.actions.clone(),
        notes: plan.notes.clone(),
        ..MigrationReport::default()
    };
    if plan.actions.is_empty() {
        report.source_version = "none".to_owned();
        report
            .notes
            .push("没有发现 v0.38.x 配置（profiles/permissions/sessions）".to_owned());
        return Ok(report);
    }
    if dry_run {
        return Ok(report);
    }
    let v2_dir = config_dir.join(V2_DIR);
    if let Some(manifest) = existing_manifest(&config_dir)? {
        let recorded = manifest_sources(&manifest);
        let current: Vec<(String, String)> = plan.sources.clone();
        if recorded == current {
            report.already_migrated = true;
            report.backup_dir = Some(config_dir.join(BACKUP_DIR));
            report.backup_verified = !verify_v038(&config_dir)?.problems.iter().any(|p| p.starts_with("backup"));
            report.lossless_verified = true;
            return Ok(report);
        }
        return Err(format!(
            "{} 已存在一次内容不同的迁移清单；请先移走 {} 再重试",
            v2_dir.display(),
            V2_DIR
        ));
    }
    let backup_dir = config_dir.join(BACKUP_DIR);
    write_backup(&config_dir, &backup_dir, &plan)?;
    report.backup_dir = Some(backup_dir.clone());
    report.backup_verified = true;
    write_v2(&v2_dir, &plan)?;
    write_private(
        &config_dir,
        &format!("{V2_DIR}/{MANIFEST_FILE}"),
        &manifest_json(&config_dir, &plan).to_string().into_bytes(),
    )?;
    let verify = verify_v038(&config_dir)?;
    if !verify.ok {
        return Err(format!("无损校验失败: {}", verify.problems.join("; ")));
    }
    report.lossless_verified = true;
    Ok(report)
}

/// Re-checks backup digests and the Apex v2 documents against the backup copies.
pub(crate) fn verify_v038(config_dir: &Path) -> Result<Verify, String> {
    let mut verify = Verify::default();
    let backup_dir = config_dir.join(BACKUP_DIR);
    let v2_dir = config_dir.join(V2_DIR);
    let manifest_path = backup_dir.join(MANIFEST_FILE);
    let manifest = match fs::read(&manifest_path) {
        Ok(bytes) => serde_json::from_slice::<Value>(&bytes)
            .map_err(|e| format!("{}: {e}", manifest_path.display()))?,
        Err(e) => {
            verify.problems.push(format!("backup manifest unreadable: {e}"));
            return Ok(verify);
        }
    };
    let mut sources = Vec::new();
    for entry in manifest["files"].as_array().cloned().unwrap_or_default() {
        let rel = entry["path"].as_str().unwrap_or_default().to_owned();
        let want = entry["sha256"].as_str().unwrap_or_default().to_owned();
        let copy = backup_dir.join(&rel);
        match fs::read(&copy) {
            Ok(bytes) => {
                if lyon_ai::sha256_hex(&bytes) != want {
                    verify.problems.push(format!("backup digest drifted: {rel}"));
                }
                verify.checked.push(format!("backup:{rel}"));
            }
            Err(e) => verify.problems.push(format!("backup missing {rel}: {e}")),
        }
        let live = config_dir.join(&rel);
        if live.exists() && fs::read(&live).map(|b| lyon_ai::sha256_hex(&b)).ok().as_deref() != Some(want.as_str()) {
            verify.problems.push(format!("v0.38 original changed after backup: {rel}"));
        }
        sources.push((rel, want));
    }
    check_profiles(&backup_dir, &v2_dir, &mut verify);
    check_permissions(&backup_dir, &v2_dir, &mut verify);
    check_sessions(&backup_dir, &v2_dir, &mut verify);
    verify.ok = verify.problems.is_empty() && !verify.checked.is_empty();
    let _ = sources;
    Ok(verify)
}

/// Rebuilds the `v0.38.x` documents out of the Apex v2 state, for round-trip proofs.
#[cfg(test)]
fn round_trip_v038(config_dir: &Path) -> Result<Value, String> {
    let v2_dir = config_dir.join(V2_DIR);
    let profiles = read_json(&v2_dir.join(PROFILES_FILE))?;
    let permissions = read_json(&v2_dir.join(PERMISSIONS_FILE))?;
    let present = &permissions["present"];
    let rules = present["rules"].as_bool().unwrap_or(false);
    let trusted = present["trusted"].as_bool().unwrap_or(false);
    let db = v2_dir.join(SESSIONS_DB);
    let db_sha = if db.exists() { Some(lyon_ai::sha256_hex(&fs::read(&db).map_err(|e| e.to_string())?)) } else { None };
    Ok(json!({
        "profiles": profiles["source"],
        "permissions": if rules { permissions["rules"].clone() } else { Value::Null },
        "trusted": if trusted { permissions["trusted"].clone() } else { Value::Null },
        "sessions_db_sha256": db_sha,
    }))
}

/// Reports whether `config_dir` still holds un-migrated `v0.38.x` state.
pub(crate) fn readiness(config_dir: &Path) -> Readiness {
    let mut out = Readiness::default();
    let v2 = config_dir.join(V2_DIR);
    for (source, target) in [
        (PROFILES_FILE, PROFILES_FILE),
        (PERMISSIONS_FILE, PERMISSIONS_FILE),
        (TRUSTED_FILE, PERMISSIONS_FILE),
        (SESSIONS_DB, SESSIONS_DB),
        (SESSIONS_DIR, SESSIONS_DIR),
    ] {
        if config_dir.join(source).exists() && !v2.join(target).exists() {
            out.pending.push(source.to_owned());
        }
    }
    out.has_v038 = !out.pending.is_empty();
    out.already_migrated = config_dir.join(V2_DIR).join(MANIFEST_FILE).exists();
    out.backup_present = config_dir.join(BACKUP_DIR).join(MANIFEST_FILE).exists();
    out
}

/// CLI entry for `--migrate-v038 [--dry-run] [--json]`.
pub(crate) fn cli(dry_run: bool, json: bool) -> crate::Result<()> {
    let config_dir = crate::platform::config_root()?;
    print!("{}", render(&config_dir, dry_run, json)?);
    Ok(())
}

/// Runs the migration against `config_dir` and renders the report as text or JSON.
pub(crate) fn render(config_dir: &Path, dry_run: bool, json: bool) -> Result<String, String> {
    let report = migrate_v038(config_dir, dry_run)?;
    Ok(if json { report.to_json().to_string() } else { report.text() })
}

fn plan(config_dir: &Path) -> Result<Plan, String> {
    let mut plan = Plan {
        profiles: None,
        permissions: None,
        sessions_db: None,
        session_files: Vec::new(),
        sources: Vec::new(),
        actions: Vec::new(),
        notes: Vec::new(),
    };
    let profiles_path = config_dir.join(PROFILES_FILE);
    if profiles_path.exists() {
        let bytes = read_bounded(&profiles_path)?;
        let doc: Value = serde_json::from_slice(&bytes)
            .map_err(|e| format!("{}: {e}", profiles_path.display()))?;
        let sha = lyon_ai::sha256_hex(&bytes);
        let (v2, records) = profiles_v2(&doc, &sha)?;
        plan.sources.push((PROFILES_FILE.to_owned(), sha.clone()));
        plan.actions.push(Action {
            source: PROFILES_FILE.to_owned(),
            target: PROFILES_FILE.to_owned(),
            kind: "profiles",
            bytes: bytes.len() as u64,
            records,
            sha256: sha,
            note: "v0.38 原文保留在 source，索引使用 8 协议 id".to_owned(),
        });
        plan.profiles = Some(v2);
    }
    let rules_path = config_dir.join(PERMISSIONS_FILE);
    let trusted_path = config_dir.join(TRUSTED_FILE);
    let rules = rules_doc(&rules_path)?;
    let trusted = rules_doc(&trusted_path)?;
    if rules.is_some() || trusted.is_some() {
        let (v2, bytes, records) = permissions_v2(&rules, &trusted)?;
        for name in [PERMISSIONS_FILE, TRUSTED_FILE] {
            let path = config_dir.join(name);
            if path.exists() {
                plan.sources.push((name.to_owned(), lyon_ai::sha256_hex(&read_bounded(&path)?)));
            }
        }
        plan.actions.push(Action {
            source: [PERMISSIONS_FILE, TRUSTED_FILE]
                .into_iter()
                .filter(|n| config_dir.join(n).exists())
                .collect::<Vec<_>>()
                .join("+"),
            target: PERMISSIONS_FILE.to_owned(),
            kind: "permissions",
            bytes,
            records,
            sha256: lyon_ai::sha256_hex(&serde_json::to_vec(&v2).map_err(|e| e.to_string())?),
            note: "rules/trusted 逐字保留，present 记录文件是否存在".to_owned(),
        });
        plan.permissions = Some(v2);
    }
    let db_path = config_dir.join(SESSIONS_DB);
    if db_path.exists() {
        let bytes = read_bounded(&db_path)?;
        let sha = lyon_ai::sha256_hex(&bytes);
        let (jsonl, tables, rows) = match export_sessions(&db_path) {
            Ok(export) => export,
            Err(error) => {
                plan.notes.push(format!("sessions.db 解析失败，仅做字节级迁移: {error}"));
                (Vec::new(), Vec::new(), 0)
            }
        };
        let jsonl_sha = lyon_ai::sha256_hex(&jsonl);
        plan.sources.push((SESSIONS_DB.to_owned(), sha.clone()));
        plan.actions.push(Action {
            source: SESSIONS_DB.to_owned(),
            target: SESSIONS_DB.to_owned(),
            kind: "sessions",
            bytes: bytes.len() as u64,
            records: rows,
            sha256: sha,
            note: "字节级复制，原文 sha256 不变".to_owned(),
        });
        plan.actions.push(Action {
            source: SESSIONS_DB.to_owned(),
            target: "sessions.jsonl".to_owned(),
            kind: "sessions-index",
            bytes: jsonl.len() as u64,
            records: rows,
            sha256: jsonl_sha,
            note: format!("表: {}", tables.join(",")),
        });
        plan.session_files.push(("__jsonl__".to_owned(), jsonl));
        plan.sessions_db = Some(bytes);
    }
    let sessions_dir = config_dir.join(SESSIONS_DIR);
    if sessions_dir.is_dir() {
        let mut names = Vec::new();
        for entry in fs::read_dir(&sessions_dir).map_err(|e| format!("{}: {e}", sessions_dir.display()))? {
            let entry = entry.map_err(|e| e.to_string())?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if entry.file_type().map(|t| t.is_file()).unwrap_or(false) && name.ends_with(".json") {
                names.push(name);
            }
        }
        names.sort();
        for name in names {
            let rel = format!("{SESSIONS_DIR}/{name}");
            let bytes = read_bounded(&config_dir.join(&rel))?;
            let sha = lyon_ai::sha256_hex(&bytes);
            let records = serde_json::from_slice::<Value>(&bytes)
                .ok()
                .and_then(|doc| doc.get("messages").and_then(|m| m.as_array()).map(|m| m.len() as u64))
                .unwrap_or(1);
            plan.sources.push((rel.clone(), sha.clone()));
            plan.actions.push(Action {
                source: rel.clone(),
                target: rel.clone(),
                kind: "sessions",
                bytes: bytes.len() as u64,
                records,
                sha256: sha,
                note: "会话文件逐字复制".to_owned(),
            });
            plan.session_files.push((name, bytes));
        }
    }
    if config_dir.join("keys").is_dir() {
        plan.notes
            .push("keys/ 目录未迁移（密钥材料保持原样，请用 lyon --profile 重新登记）".to_owned());
    }
    Ok(plan)
}

fn profiles_v2(doc: &Value, sha: &str) -> Result<(Value, u64), String> {
    let table = doc
        .get("profiles")
        .and_then(Value::as_object)
        .ok_or("profiles.json 缺少 profiles 对象")?;
    let mut index = Map::new();
    for (name, profile) in table {
        let profile = profile.as_object().ok_or_else(|| format!("profile {name} 不是对象"))?;
        let protocol = protocol_for(profile, name);
        let mut keys: Vec<&str> = profile.keys().map(String::as_str).collect();
        keys.sort_unstable();
        let credential = if let Some(env) = profile.get("key_env").and_then(Value::as_str) {
            json!({"kind": "env", "ref": env})
        } else if let Some(file) = profile.get("key_file").and_then(Value::as_str) {
            json!({"kind": "file", "ref": file})
        } else if let Some(auth) = profile.get("auth").and_then(Value::as_str) {
            json!({"kind": "auth", "ref": auth})
        } else {
            Value::Null
        };
        index.insert(
            name.clone(),
            json!({
                "protocol": protocol,
                "provider": provider_for(profile, name),
                "model": profile.get("model").cloned().unwrap_or(Value::Null),
                "base_url": profile.get("base_url").cloned().unwrap_or(Value::Null),
                "credential": credential,
                "fallbacks": fallbacks(profile),
                "fields": keys,
            }),
        );
    }
    let default = doc.get("default").and_then(Value::as_str).map(str::to_owned);
    Ok((
        json!({
            "schema": PROFILES_SCHEMA,
            "source_schema": SOURCE_SCHEMA,
            "source_sha256": sha,
            "default": default,
            "profiles": Value::Object(index),
            "source": doc,
        }),
        table.len() as u64,
    ))
}

/// Maps a v0.38 profile onto one of the eight Apex v2 wire protocol ids.
pub(crate) fn protocol_for(profile: &Map<String, Value>, name: &str) -> &'static str {
    let api = profile.get("api").and_then(Value::as_str).unwrap_or_default().to_ascii_lowercase();
    let base = profile.get("base_url").and_then(Value::as_str).unwrap_or_default().to_ascii_lowercase();
    let model = profile.get("model").and_then(Value::as_str).unwrap_or_default().to_ascii_lowercase();
    let hint = format!("{api} {base} {name} {model}");
    let id = if hint.contains("realtime") || hint.contains("bidigeneratecontent") {
        if hint.contains("qwen") || hint.contains("dashscope") {
            "qwen_omni_realtime"
        } else if hint.contains("gemini") || hint.contains("googleapis") {
            "gemini_live"
        } else {
            "openai_realtime"
        }
    } else if hint.contains("anthropic") || hint.contains("bedrock") || hint.contains("claude") {
        "anthropic_messages"
    } else if api == "azure-responses" || hint.contains("responses") {
        "openai_responses"
    } else if api == "gemini" || hint.contains("gemini") || hint.contains("googleapis") {
        "gemini"
    } else if api == "ollama" || (api.is_empty() && hint.contains("11434")) {
        "ollama"
    } else {
        "openai_chat"
    };
    lyon_ai::Protocol::by_id(id).map(|p| p.id()).unwrap_or("openai_chat")
}

fn provider_for(profile: &Map<String, Value>, name: &str) -> String {
    if let Some(provider) = profile.get("provider").and_then(Value::as_str) {
        return provider.to_owned();
    }
    let base = profile.get("base_url").and_then(Value::as_str).unwrap_or_default();
    for (needle, provider) in [
        ("api.openai.com", "openai"),
        ("api.anthropic.com", "anthropic"),
        ("generativelanguage", "gemini"),
        ("deepseek", "deepseek"),
        ("volces.com", "volcengine-ark"),
        ("bigmodel.cn", "zhipu"),
        ("openrouter.ai", "openrouter"),
        ("11434", "ollama"),
    ] {
        if base.contains(needle) {
            return provider.to_owned();
        }
    }
    name.to_owned()
}

fn fallbacks(profile: &Map<String, Value>) -> Vec<String> {
    match profile.get("fallback") {
        Some(Value::String(one)) => vec![one.clone()],
        Some(Value::Array(list)) => list.iter().filter_map(Value::as_str).map(str::to_owned).collect(),
        _ => Vec::new(),
    }
}

fn rules_doc(path: &Path) -> Result<Option<Value>, String> {
    if !path.exists() {
        return Ok(None);
    }
    let bytes = read_bounded(path)?;
    let doc: Value = serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(Some(doc))
}

fn permissions_v2(
    rules: &Option<Value>,
    trusted: &Option<Value>,
) -> Result<(Value, u64, u64), String> {
    let rules_doc = rules.clone().unwrap_or_else(|| json!({}));
    let mut derived = Map::new();
    if let Some(table) = rules_doc.as_object() {
        derived.insert("mode".to_owned(), table.get("mode").cloned().unwrap_or(Value::Null));
        derived.insert("sandbox".to_owned(), table.get("sandbox").cloned().unwrap_or(Value::Null));
        let mut keys: Vec<&str> = table.keys().map(String::as_str).collect();
        keys.sort_unstable();
        derived.insert("keys".to_owned(), json!(keys));
    }
    let trusted_roots = trusted
        .as_ref()
        .map(|doc| match doc {
            Value::Array(list) => list.len() as u64,
            Value::Object(table) => table.get("roots").and_then(Value::as_array).map(|r| r.len() as u64).unwrap_or(table.len() as u64),
            _ => 0,
        })
        .unwrap_or(0);
    let doc = json!({
        "schema": PERMISSIONS_SCHEMA,
        "source_schema": SOURCE_SCHEMA,
        "present": {"rules": rules.is_some(), "trusted": trusted.is_some()},
        "derived": Value::Object(derived),
        "rules": rules.clone().unwrap_or(Value::Null),
        "trusted": trusted.clone().unwrap_or(Value::Null),
    });
    let bytes = serde_json::to_vec(&doc).map_err(|e| e.to_string())?.len() as u64;
    let records = rules.as_ref().map(|_| 1).unwrap_or(0) + trusted_roots;
    Ok((doc, bytes, records))
}

fn export_sessions(db: &Path) -> Result<(Vec<u8>, Vec<String>, u64), String> {
    use rusqlite::{Connection, OpenFlags, types::ValueRef};
    let conn = Connection::open_with_flags(
        db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("{e}"))?;
    let mut tables = Vec::new();
    {
        let mut stmt = conn
            .prepare("SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name")
            .map_err(|e| format!("{e}"))?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0)).map_err(|e| format!("{e}"))?;
        for row in rows {
            tables.push(row.map_err(|e| format!("{e}"))?);
        }
    }
    let mut out = Vec::new();
    let mut total = 0u64;
    for table in &tables {
        let quoted = table.replace('"', "\"\"");
        let mut stmt = conn
            .prepare(&format!("SELECT * FROM \"{quoted}\""))
            .map_err(|e| format!("{table}: {e}"))?;
        let names: Vec<String> = stmt.column_names().iter().map(|n| (*n).to_owned()).collect();
        let mut rows = stmt.query([]).map_err(|e| format!("{table}: {e}"))?;
        while let Some(row) = rows.next().map_err(|e| format!("{table}: {e}"))? {
            let mut object = Map::new();
            for (i, name) in names.iter().enumerate() {
                let value = match row.get_ref(i).map_err(|e| format!("{table}: {e}"))? {
                    ValueRef::Null => Value::Null,
                    ValueRef::Integer(n) => json!(n),
                    ValueRef::Real(f) => json!(f),
                    ValueRef::Text(text) => Value::String(String::from_utf8_lossy(text).into_owned()),
                    ValueRef::Blob(blob) => Value::String(format!("hex:{}", hex(blob))),
                };
                object.insert(name.clone(), value);
            }
            let mut record = Map::new();
            record.insert("table".to_owned(), Value::String(table.clone()));
            record.insert("row".to_owned(), Value::Object(object));
            out.extend_from_slice(Value::Object(record).to_string().as_bytes());
            out.push(b'\n');
            total += 1;
        }
    }
    Ok((out, tables, total))
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(DIGITS[usize::from(byte >> 4)] as char);
        out.push(DIGITS[usize::from(byte & 0x0f)] as char);
    }
    out
}

fn write_backup(config_dir: &Path, backup_dir: &Path, plan: &Plan) -> Result<(), String> {
    let mut files = Vec::new();
    for (rel, sha) in &plan.sources {
        let bytes = fs::read(config_dir.join(rel)).map_err(|e| format!("{rel}: {e}"))?;
        if lyon_ai::sha256_hex(&bytes) != *sha {
            return Err(format!("{rel} 在备份期间发生变化"));
        }
        write_private(config_dir, &format!("{BACKUP_DIR}/{rel}"), &bytes)?;
        let copy = fs::read(backup_dir.join(rel)).map_err(|e| format!("backup {rel}: {e}"))?;
        let got = lyon_ai::sha256_hex(&copy);
        if got != *sha {
            return Err(format!("backup {rel} 校验失败: {got} != {sha}"));
        }
        files.push(json!({"path": rel, "sha256": sha, "bytes": bytes.len()}));
    }
    let manifest = json!({
        "schema": "lyon.backup.v038/v1",
        "from": SOURCE_SCHEMA,
        "source_dir": config_dir.display().to_string(),
        "verified": true,
        "files": files,
    });
    write_private(
        config_dir,
        &format!("{BACKUP_DIR}/{MANIFEST_FILE}"),
        &manifest.to_string().into_bytes(),
    )
}

fn write_v2(v2_dir: &Path, plan: &Plan) -> Result<(), String> {
    let root = v2_dir.parent().ok_or("v2 dir has no parent")?;
    if let Some(doc) = &plan.profiles {
        write_private(root, &format!("{V2_DIR}/{PROFILES_FILE}"), &pretty(doc)?.into_bytes())?;
    }
    if let Some(doc) = &plan.permissions {
        write_private(root, &format!("{V2_DIR}/{PERMISSIONS_FILE}"), &pretty(doc)?.into_bytes())?;
    }
    if let Some(bytes) = &plan.sessions_db {
        write_private(root, &format!("{V2_DIR}/{SESSIONS_DB}"), bytes)?;
    }
    for (name, bytes) in &plan.session_files {
        let rel = if name == "__jsonl__" {
            format!("{V2_DIR}/sessions.jsonl")
        } else {
            format!("{V2_DIR}/{SESSIONS_DIR}/{name}")
        };
        write_private(root, &rel, bytes)?;
    }
    Ok(())
}

fn manifest_json(config_dir: &Path, plan: &Plan) -> Value {
    json!({
        "schema": MANIFEST_SCHEMA,
        "from": SOURCE_SCHEMA,
        "config_dir": config_dir.display().to_string(),
        "created_unix": SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0),
        "backup": BACKUP_DIR,
        "lossless": true,
        "sources": plan.sources.iter().map(|(rel, sha)| json!({"path": rel, "sha256": sha})).collect::<Vec<_>>(),
        "actions": plan.actions.iter().map(Action::json).collect::<Vec<_>>(),
        "notes": plan.notes,
    })
}

fn existing_manifest(config_dir: &Path) -> Result<Option<Value>, String> {
    let path = config_dir.join(V2_DIR).join(MANIFEST_FILE);
    if !path.exists() {
        return Ok(None);
    }
    let bytes = fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let doc: Value = serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(Some(doc))
}

fn manifest_sources(manifest: &Value) -> Vec<(String, String)> {
    manifest["sources"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|entry| {
            (
                entry["path"].as_str().unwrap_or_default().to_owned(),
                entry["sha256"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect()
}

fn check_profiles(backup_dir: &Path, v2_dir: &Path, verify: &mut Verify) {
    let source = backup_dir.join(PROFILES_FILE);
    if !source.exists() {
        return;
    }
    let original = match read_json(&source) {
        Ok(doc) => doc,
        Err(error) => {
            verify.problems.push(error);
            return;
        }
    };
    let v2 = match read_json(&v2_dir.join(PROFILES_FILE)) {
        Ok(doc) => doc,
        Err(error) => {
            verify.problems.push(error);
            return;
        }
    };
    if v2["schema"] != json!(PROFILES_SCHEMA) {
        verify.problems.push("profiles.json 的 schema 不是 apex/v2".to_owned());
    }
    if !equal(&v2["source"], &original) {
        verify.problems.push("profiles.json 的 source 与备份不一致".to_owned());
    }
    let index = v2["profiles"].as_object().cloned().unwrap_or_default();
    let table = original["profiles"].as_object().cloned().unwrap_or_default();
    if index.len() != table.len() {
        verify.problems.push(format!(
            "profiles 索引条目 {} != 原文 {}",
            index.len(),
            table.len()
        ));
    }
    for (name, profile) in &table {
        let Some(entry) = index.get(name) else {
            verify.problems.push(format!("profiles 索引缺少 {name}"));
            continue;
        };
        if entry["model"] != profile["model"] || entry["base_url"] != profile["base_url"] {
            verify.problems.push(format!("profile {name} 的 model/base_url 出现漂移"));
        }
        let id = entry["protocol"].as_str().unwrap_or_default();
        if lyon_ai::Protocol::by_id(id).is_none() {
            verify.problems.push(format!("profile {name} 的协议 {id} 不在 8 协议之内"));
        }
    }
    verify.checked.push("profiles".to_owned());
}

fn check_permissions(backup_dir: &Path, v2_dir: &Path, verify: &mut Verify) {
    let rules = backup_dir.join(PERMISSIONS_FILE);
    let trusted = backup_dir.join(TRUSTED_FILE);
    if !rules.exists() && !trusted.exists() {
        return;
    }
    let v2 = match read_json(&v2_dir.join(PERMISSIONS_FILE)) {
        Ok(doc) => doc,
        Err(error) => {
            verify.problems.push(error);
            return;
        }
    };
    if v2["schema"] != json!(PERMISSIONS_SCHEMA) {
        verify.problems.push("permissions.json 的 schema 不是 apex/v2".to_owned());
    }
    for (key, path) in [("rules", &rules), ("trusted", &trusted)] {
        let present = v2["present"][key].as_bool().unwrap_or(false);
        if present != path.exists() {
            verify.problems.push(format!("permissions {key} 的存在标记与备份不一致"));
            continue;
        }
        if path.exists() {
            match read_json(path) {
                Ok(original) if equal(&v2[key], &original) => (),
                Ok(_) => verify.problems.push(format!("permissions {key} 与备份不一致")),
                Err(error) => verify.problems.push(error),
            }
        }
    }
    verify.checked.push("permissions".to_owned());
}

fn check_sessions(backup_dir: &Path, v2_dir: &Path, verify: &mut Verify) {
    let db = backup_dir.join(SESSIONS_DB);
    if db.exists() {
        match (fs::read(&db), fs::read(v2_dir.join(SESSIONS_DB))) {
            (Ok(original), Ok(copy)) if original == copy => {
                verify.checked.push("sessions.db".to_owned());
            }
            (Ok(_), Ok(_)) => verify.problems.push("sessions.db 副本与备份字节不一致".to_owned()),
            (_, Err(error)) => verify.problems.push(format!("apex-v2/sessions.db: {error}")),
            (Err(error), _) => verify.problems.push(format!("backup sessions.db: {error}")),
        }
    }
    let dir = backup_dir.join(SESSIONS_DIR);
    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let rel = format!("{SESSIONS_DIR}/{name}");
            match (fs::read(entry.path()), fs::read(v2_dir.join(&rel))) {
                (Ok(original), Ok(copy)) if original == copy => verify.checked.push(rel),
                _ => verify.problems.push(format!("会话文件 {rel} 未无损迁移")),
            }
        }
    }
}

fn equal(a: &Value, b: &Value) -> bool {
    a == b
}

fn read_json(path: &Path) -> Result<Value, String> {
    let bytes = fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display()))
}

fn pretty(value: &Value) -> Result<String, String> {
    let mut text = serde_json::to_string_pretty(value).map_err(|e| e.to_string())?;
    text.push('\n');
    Ok(text)
}

fn read_bounded(path: &Path) -> Result<Vec<u8>, String> {
    let meta = fs::symlink_metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!("{}: 拒绝读取符号链接", path.display()));
    }
    if !meta.is_file() {
        return Err(format!("{}: 不是普通文件", path.display()));
    }
    if meta.len() > MAX_BYTES {
        return Err(format!("{}: 超过 {} 字节上限", path.display(), MAX_BYTES));
    }
    fs::read(path).map_err(|e| format!("{}: {e}", path.display()))
}

fn write_private(root: &Path, rel: &str, data: &[u8]) -> Result<(), String> {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(parent, fs::Permissions::from_mode(0o700))
                .map_err(|e| format!("{}: {e}", parent.display()))?;
        }
    }
    crate::platform::atomic_config(&path, data).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "lyon-mig-v038-{}-{}-{tag}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn snapshot(dir: &Path) -> Vec<(String, u64, String)> {
        fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, u64, String)>) {
            for entry in fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                let rel = path.strip_prefix(root).unwrap().to_string_lossy().into_owned();
                if path.is_dir() {
                    walk(root, &path, out);
                } else {
                    let bytes = fs::read(&path).unwrap();
                    out.push((rel, bytes.len() as u64, lyon_ai::sha256_hex(&bytes)));
                }
            }
        }
        let mut out = Vec::new();
        walk(dir, dir, &mut out);
        out.sort();
        out
    }

    fn fixture(tag: &str) -> PathBuf {
        let dir = scratch(tag);
        fs::write(
            dir.join("profiles.json"),
            serde_json::to_vec_pretty(&json!({
                "default": "openai",
                "last_profile": "openai",
                "profiles": {
                    "openai": {
                        "base_url": "https://api.openai.com/v1",
                        "model": "gpt-5",
                        "key_env": "OPENAI_API_KEY",
                        "fallback": ["deepseek"],
                    },
                    "anthropic": {
                        "api": "anthropic",
                        "base_url": "https://api.anthropic.com/v1",
                        "model": "claude-sonnet-4",
                        "key_file": "anthropic.key",
                        "effort": "high",
                    },
                    "ollama-local": {
                        "api": "ollama",
                        "base_url": "http://127.0.0.1:11434",
                        "model": "qwen3:8b",
                        "num_ctx": 32768,
                    },
                },
                "tmpdir": "/tmp",
            }))
            .unwrap(),
        )
        .unwrap();
        fs::write(
            dir.join("permissions.json"),
            serde_json::to_vec_pretty(&json!({"mode": "auto", "shell": "ask", "write": "ask"}))
                .unwrap(),
        )
        .unwrap();
        fs::write(
            dir.join("trusted.json"),
            serde_json::to_vec_pretty(&json!(["~/src/a", "~/src/b"])).unwrap(),
        )
        .unwrap();
        let conn = rusqlite::Connection::open(dir.join("sessions.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE sessions (id TEXT PRIMARY KEY, title TEXT, updated_at INTEGER);
             INSERT INTO sessions VALUES ('s1', 'first', 10), ('s2', '第二', 20);",
        )
        .unwrap();
        drop(conn);
        fs::create_dir_all(dir.join("sessions")).unwrap();
        fs::write(
            dir.join("sessions/s9.json"),
            serde_json::to_vec(&json!({"id": "s9", "messages": [{"role": "user"}, {"role": "assistant"}]})).unwrap(),
        )
        .unwrap();
        dir
    }

    #[test]
    fn migrate_v038_dry_run_previews_and_mutates_zero_files() {
        let dir = fixture("dryrun");
        let before = snapshot(&dir);
        let report = migrate_v038(&dir, true).unwrap();
        assert!(report.dry_run);
        assert!(!report.actions.is_empty());
        assert!(report.backup_dir.is_none());
        assert!(!report.lossless_verified);
        assert_eq!(before, snapshot(&dir), "dry-run must not write anything");
        assert!(!dir.join(BACKUP_DIR).exists());
        assert!(!dir.join(V2_DIR).exists());
        assert!(report.text().contains("dry_run=true"));
        assert_eq!(report.to_json()["actions"].as_array().unwrap().len(), report.actions.len());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn migrate_v038_cli_json_flag_emits_parseable_report() {
        let dir = fixture("cli-json");
        let before = snapshot(&dir);
        let dry = render(&dir, true, true).unwrap();
        assert!(dry.starts_with('{') && dry.ends_with('}'), "--json must print one object");
        let doc: Value = serde_json::from_str(&dry).unwrap();
        assert_eq!(doc["schema"], json!(MANIFEST_SCHEMA));
        assert_eq!(doc["from"], json!(SOURCE_SCHEMA));
        assert_eq!(doc["dry_run"], json!(true));
        assert_eq!(doc["backup_dir"], Value::Null);
        assert!(!doc["actions"].as_array().unwrap().is_empty());
        assert_eq!(before, snapshot(&dir), "--json --dry-run must not write anything");
        let real = render(&dir, false, true).unwrap();
        let doc: Value = serde_json::from_str(&real).unwrap();
        assert_eq!(doc["dry_run"], json!(false));
        assert_eq!(doc["backup_verified"], json!(true));
        assert_eq!(doc["lossless_verified"], json!(true));
        assert!(dir.join(BACKUP_DIR).join("manifest.json").exists());
        assert!(dir.join(V2_DIR).join("profiles.json").exists());
        let text = render(&dir, true, false).unwrap();
        assert!(text.contains("dry_run=true") && !text.starts_with('{'));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn migrate_v038_writes_verified_backup_then_lossless_v2_state() {
        let dir = fixture("real");
        let originals = snapshot(&dir);
        let report = migrate_v038(&dir, false).unwrap();
        assert!(report.backup_verified && report.lossless_verified && !report.already_migrated);
        assert_eq!(report.backup_dir.as_deref(), Some(dir.join(BACKUP_DIR).as_path()));
        let backup_manifest: Value =
            read_json(&dir.join(BACKUP_DIR).join(MANIFEST_FILE)).unwrap();
        assert_eq!(backup_manifest["verified"], json!(true));
        assert_eq!(backup_manifest["files"].as_array().unwrap().len(), 5);
        for (rel, _, sha) in &originals {
            let copy = fs::read(dir.join(BACKUP_DIR).join(rel)).unwrap();
            assert_eq!(lyon_ai::sha256_hex(&copy), *sha, "backup of {rel}");
        }
        let v2 = read_json(&dir.join(V2_DIR).join(PROFILES_FILE)).unwrap();
        assert_eq!(v2["schema"], json!(PROFILES_SCHEMA));
        assert_eq!(v2["profiles"]["openai"]["protocol"], json!("openai_chat"));
        assert_eq!(v2["profiles"]["anthropic"]["protocol"], json!("anthropic_messages"));
        assert_eq!(v2["profiles"]["ollama-local"]["protocol"], json!("ollama"));
        assert_eq!(v2["profiles"]["anthropic"]["credential"], json!({"kind": "file", "ref": "anthropic.key"}));
        assert_eq!(v2["profiles"]["openai"]["fallbacks"], json!(["deepseek"]));
        assert_eq!(v2["default"], json!("openai"));
        let export = fs::read_to_string(dir.join(V2_DIR).join("sessions.jsonl")).unwrap();
        assert_eq!(export.lines().count(), 2);
        assert!(export.contains("第二"));
        assert!(verify_v038(&dir).unwrap().ok);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn migrate_v038_round_trip_reconstructs_every_v038_document() {
        let dir = fixture("roundtrip");
        let originals = snapshot(&dir);
        let original = |name: &str| {
            let rel = originals.iter().find(|(r, _, _)| r == name).unwrap();
            (rel.2.clone(), rel.1)
        };
        migrate_v038(&dir, false).unwrap();
        let rebuilt = round_trip_v038(&dir).unwrap();
        let backup_root = dir.join(BACKUP_DIR);
        assert_eq!(rebuilt["profiles"], read_json(&backup_root.join("profiles.json")).unwrap());
        assert_eq!(rebuilt["permissions"], read_json(&backup_root.join("permissions.json")).unwrap());
        assert_eq!(rebuilt["trusted"], read_json(&backup_root.join("trusted.json")).unwrap());
        assert_eq!(rebuilt["sessions_db_sha256"], json!(original("sessions.db").0));
        assert_eq!(
            fs::read(dir.join(V2_DIR).join("sessions/s9.json")).unwrap(),
            fs::read(dir.join("sessions/s9.json")).unwrap()
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn migrate_v038_is_idempotent_and_detects_drift() {
        let dir = fixture("idem");
        let first = migrate_v038(&dir, false).unwrap();
        let after_first = snapshot(&dir.join(V2_DIR));
        let second = migrate_v038(&dir, false).unwrap();
        assert!(second.already_migrated && second.backup_verified);
        assert_eq!(after_first, snapshot(&dir.join(V2_DIR)), "second run must not rewrite v2");
        assert_eq!(first.actions, second.actions);
        fs::write(dir.join(V2_DIR).join("profiles.json"), b"{\"schema\":\"tampered\"}").unwrap();
        let verify = verify_v038(&dir).unwrap();
        assert!(!verify.ok, "tampering must fail lossless verification");
        fs::write(dir.join("profiles.json"), b"{\"profiles\":{}}").unwrap();
        assert!(migrate_v038(&dir, false).is_err(), "changed source rejects re-migration");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn migrate_v038_refuses_symlinked_config_and_empty_dirs_are_noops() {
        let dir = scratch("symlink");
        let real = dir.join("real");
        fs::create_dir_all(&real).unwrap();
        #[cfg(unix)]
        {
            let link = dir.join("link");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            assert!(migrate_v038(&link, false).is_err());
        }
        let report = migrate_v038(&real, false).unwrap();
        assert_eq!(report.source_version, "none");
        assert!(report.actions.is_empty());
        assert!(!real.join(BACKUP_DIR).exists());
        let state = readiness(&real);
        assert!(!state.has_v038 && !state.already_migrated);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn protocol_mapping_covers_realtime_gemini_and_azure_profiles() {
        let of = |value: Value| {
            let map = value.as_object().unwrap().clone();
            protocol_for(&map, "p")
        };
        assert_eq!(of(json!({"base_url": "https://api.openai.com/v1"})), "openai_chat");
        assert_eq!(of(json!({"api": "azure-responses"})), "openai_responses");
        assert_eq!(of(json!({"api": "gemini"})), "gemini");
        assert_eq!(of(json!({"base_url": "wss://dashscope.aliyuncs.com/api/v1/realtime"})), "qwen_omni_realtime");
        assert_eq!(of(json!({"base_url": "wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent"})), "gemini_live");
        assert_eq!(of(json!({"base_url": "wss://api.openai.com/v1/realtime"})), "openai_realtime");
        assert_eq!(of(json!({"base_url": "https://bedrock-runtime.us-east-1.amazonaws.com"})), "anthropic_messages");
        for protocol in lyon_ai::protocols::ALL {
            assert!(lyon_ai::Protocol::by_id(protocol.id()).is_some());
        }
    }
}
