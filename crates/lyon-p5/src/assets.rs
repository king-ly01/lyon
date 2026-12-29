//! Local Personal Asset Store: activity timeline + named library assets.
//!
//! - Everything lives strictly OUTSIDE `workspace_root`
//!   (`ensure_path_outside_workspace_before_create`), mode `0o700`/`0o600`, per-workspace lock.
//! - `activity`: append-only JSONL (`{ws}.activity.jsonl`), bounded to the newest
//!   `MAX_ACTIVITY_EVENTS` events (oldest lines dropped on compaction).
//! - `library`: content-addressed-by-hash named assets under `library/{kind}/{name}` plus a JSON
//!   index (`{ws}.library.json`). Names are validated to `[A-Za-z0-9._-]{1,64}` so no traversal.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use lyon_memory::{ensure_path_outside_workspace_before_create, sha256_hex, workspace_id_for_root};
use serde::{Deserialize, Serialize};

use crate::routines::atomic_write_private;

pub const MAX_ACTIVITY_EVENTS: usize = 512;
pub const MAX_LIBRARY_ASSETS: usize = 256;
pub const MAX_ASSET_BYTES: usize = 512 * 1024;
pub const MAX_ACTIVITY_DETAIL_BYTES: usize = 1024;
pub const ACTIVITY_KINDS: [&str; 5] = ["routine", "bot", "meeting", "command", "note"];
pub const ASSET_KINDS: [&str; 5] = ["note", "snippet", "prompt", "meeting", "doc"];

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityEvent {
    pub kind: String,
    pub detail: String,
    pub at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetEntry {
    pub name: String,
    pub kind: String,
    pub bytes: usize,
    pub sha256: String,
    pub created_at_ms: u64,
}

pub fn validate_activity_kind(kind: &str) -> io::Result<()> {
    if ACTIVITY_KINDS.contains(&kind) {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("unknown activity kind `{kind}` (expected one of {})", ACTIVITY_KINDS.join("/")),
        ))
    }
}

pub fn validate_asset_name(name: &str) -> io::Result<()> {
    let ok = (1..=64).contains(&name.len())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        && !name.starts_with('.')
        && !name.contains("..");
    if ok {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid asset name `{name}` (must match [A-Za-z0-9][A-Za-z0-9._-]{{0,63}})"),
        ))
    }
}

pub fn validate_asset_kind(kind: &str) -> io::Result<()> {
    if ASSET_KINDS.contains(&kind) {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("unknown asset kind `{kind}` (expected one of {})", ASSET_KINDS.join("/")),
        ))
    }
}

/// Workspace-isolated local asset store living strictly OUTSIDE `workspace_root`.
#[derive(Debug, Clone)]
pub struct LocalAssetStore {
    root: PathBuf,
    workspace_id: String,
}

impl LocalAssetStore {
    pub fn open_for_workspace(
        store_root: impl Into<PathBuf>,
        workspace_root: &Path,
    ) -> io::Result<Self> {
        let root = store_root.into();
        let canon_ws = ensure_path_outside_workspace_before_create(&root, workspace_root)?;
        let ws_id = workspace_id_for_root(&canon_ws)?;
        std::fs::create_dir_all(root.join("locks"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700));
        }
        Ok(Self {
            root: std::fs::canonicalize(&root)?,
            workspace_id: ws_id,
        })
    }

    fn activity_path(&self) -> PathBuf {
        self.root.join(format!("{}.activity.jsonl", self.workspace_id))
    }

    fn activity_path_for(store_root: &Path, ws_id: &str) -> PathBuf {
        store_root.join(format!("{ws_id}.activity.jsonl"))
    }

    fn index_path(&self) -> PathBuf {
        self.root.join(format!("{}.library.json", self.workspace_id))
    }

    fn lock(&self) -> io::Result<File> {
        let lock_path = self.root.join("locks").join(format!("{}.lock", self.workspace_id));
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

    fn read_events_file(path: &Path) -> io::Result<Vec<ActivityEvent>> {
        if !path.exists() {
            return Ok(Vec::new());
        }
        let raw = std::fs::read_to_string(path)?;
        let mut events = Vec::new();
        for line in raw.lines() {
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<ActivityEvent>(line) {
                Ok(ev) => events.push(ev),
                Err(_) => continue,
            }
        }
        Ok(events)
    }

    /// Pure read-only timeline (newest last), never creates files or directories.
    pub fn list_activity_read_only(
        store_root: &Path,
        workspace_root: &Path,
        limit: usize,
    ) -> io::Result<Vec<ActivityEvent>> {
        let canon_ws = ensure_path_outside_workspace_before_create(store_root, workspace_root)?;
        let ws_id = workspace_id_for_root(&canon_ws)?;
        let events = Self::read_events_file(&Self::activity_path_for(store_root, &ws_id))?;
        let skip = events.len().saturating_sub(limit);
        Ok(events.into_iter().skip(skip).collect())
    }

    pub fn record_activity(&self, kind: &str, detail: &str) -> io::Result<ActivityEvent> {
        validate_activity_kind(kind)?;
        let _guard = self.lock()?;
        let path = self.activity_path();
        let mut events = Self::read_events_file(&path)?;
        let mut detail = detail.trim().to_owned();
        if detail.len() > MAX_ACTIVITY_DETAIL_BYTES {
            let mut cut = MAX_ACTIVITY_DETAIL_BYTES;
            while cut > 0 && !detail.is_char_boundary(cut) {
                cut -= 1;
            }
            detail.truncate(cut);
        }
        events.push(ActivityEvent {
            kind: kind.to_owned(),
            detail,
            at_ms: now_ms(),
        });
        let skip = events.len().saturating_sub(MAX_ACTIVITY_EVENTS);
        let events: Vec<ActivityEvent> = events.into_iter().skip(skip).collect();
        let mut body = String::new();
        for ev in &events {
            body.push_str(&serde_json::to_string(ev).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?);
            body.push('\n');
        }
        atomic_write_private(&self.root, &path, &format!("{}.activity", self.workspace_id), body.as_bytes())?;
        Ok(events.last().cloned().unwrap_or(ActivityEvent {
            kind: String::new(),
            detail: String::new(),
            at_ms: 0,
        }))
    }

    pub fn activity(&self, limit: usize) -> io::Result<Vec<ActivityEvent>> {
        let events = Self::read_events_file(&self.activity_path())?;
        let skip = events.len().saturating_sub(limit);
        Ok(events.into_iter().skip(skip).collect())
    }

    fn load_index(&self) -> io::Result<Vec<AssetEntry>> {
        let p = self.index_path();
        if !p.exists() {
            return Ok(Vec::new());
        }
        let raw = std::fs::read(&p)?;
        serde_json::from_slice(&raw).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    fn save_index(&self, entries: &[AssetEntry]) -> io::Result<()> {
        let bytes = serde_json::to_vec_pretty(entries)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        atomic_write_private(
            &self.root,
            &self.index_path(),
            &format!("{}.library", self.workspace_id),
            &bytes,
        )
    }

    pub fn list_assets_read_only(store_root: &Path, workspace_root: &Path) -> io::Result<Vec<AssetEntry>> {
        let canon_ws = ensure_path_outside_workspace_before_create(store_root, workspace_root)?;
        let ws_id = workspace_id_for_root(&canon_ws)?;
        let p = store_root.join(format!("{ws_id}.library.json"));
        if !p.exists() {
            return Ok(Vec::new());
        }
        let raw = std::fs::read(&p)?;
        serde_json::from_slice(&raw).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    pub fn list_assets(&self) -> io::Result<Vec<AssetEntry>> {
        self.load_index()
    }

    fn asset_path(&self, kind: &str, name: &str) -> PathBuf {
        self.root.join("library").join(kind).join(name)
    }

    pub fn put_asset(&self, kind: &str, name: &str, body: &str) -> io::Result<AssetEntry> {
        validate_asset_kind(kind)?;
        validate_asset_name(name)?;
        if body.len() > MAX_ASSET_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("asset body too large ({} > {MAX_ASSET_BYTES} bytes)", body.len()),
            ));
        }
        let _guard = self.lock()?;
        let mut entries = self.load_index()?;
        if !entries.iter().any(|e| e.name == name) && entries.len() >= MAX_LIBRARY_ASSETS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("library full ({MAX_LIBRARY_ASSETS} assets)"),
            ));
        }
        let dir = self.root.join("library").join(kind);
        std::fs::create_dir_all(&dir)?;
        let dest = self.asset_path(kind, name);
        atomic_write_private(&dir, &dest, &format!("asset.{}", std::process::id()), body.as_bytes())?;
        let entry = AssetEntry {
            name: name.to_owned(),
            kind: kind.to_owned(),
            bytes: body.len(),
            sha256: sha256_hex(body.as_bytes()),
            created_at_ms: now_ms(),
        };
        entries.retain(|e| e.name != name);
        entries.push(entry.clone());
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        self.save_index(&entries)?;
        Ok(entry)
    }

    pub fn read_asset_read_only(
        store_root: &Path,
        workspace_root: &Path,
        name: &str,
    ) -> io::Result<Option<(AssetEntry, String)>> {
        let canon_ws = ensure_path_outside_workspace_before_create(store_root, workspace_root)?;
        let ws_id = workspace_id_for_root(&canon_ws)?;
        validate_asset_name(name)?;
        let p = store_root.join(format!("{ws_id}.library.json"));
        if !p.exists() {
            return Ok(None);
        }
        let raw = std::fs::read(&p)?;
        let entries: Vec<AssetEntry> =
            serde_json::from_slice(&raw).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let Some(entry) = entries.into_iter().find(|e| e.name == name) else {
            return Ok(None);
        };
        validate_asset_kind(&entry.kind)?;
        let path = store_root.join("library").join(&entry.kind).join(name);
        if !path.exists() {
            return Ok(None);
        }
        let body = std::fs::read_to_string(&path)?;
        Ok(Some((entry, body)))
    }

    pub fn remove_asset(&self, name: &str) -> io::Result<bool> {
        validate_asset_name(name)?;
        let _guard = self.lock()?;
        let mut entries = self.load_index()?;
        let Some(pos) = entries.iter().position(|e| e.name == name) else {
            return Ok(false);
        };
        let entry = entries.remove(pos);
        self.save_index(&entries)?;
        let path = self.asset_path(&entry.kind, name);
        if path.exists() {
            let _ = std::fs::remove_file(&path);
        }
        Ok(true)
    }
}
