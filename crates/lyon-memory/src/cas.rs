use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use lyon_codeintel::{path_to_file_uri, ConfinedDir};
use lyon_contracts::memory_dag::{CasFile, CasSnapshot};
use lyon_contracts::validate::memory_dag_rules as validate_md;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const MAX_CAS_FILE_BYTES: usize = 4 * 1024 * 1024;
const DEFAULT_FILE_MODE: u32 = 0o644;
static CAS_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Computes a stable 16-hex workspace identity from a workspace's canonical path.
pub fn workspace_id_for_root(workspace_root: &Path) -> io::Result<String> {
    let canon = std::fs::canonicalize(workspace_root)?;
    let full = sha256_hex(canon.to_string_lossy().as_bytes());
    Ok(full[..16].to_owned())
}

/// Validates that `candidate` does NOT resolve inside `workspace_root` BEFORE creating any
/// directories on disk, by canonicalizing the nearest existing ancestor of `candidate` and
/// projecting any non-existent trailing segments (rejecting `..` segments).
pub fn ensure_path_outside_workspace_before_create(
    candidate: &Path,
    workspace_root: &Path,
) -> io::Result<PathBuf> {
    let canon_ws = std::fs::canonicalize(workspace_root)?;
    let abs_cand = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        std::env::current_dir()?.join(candidate)
    };
    let mut missing_tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = abs_cand.as_path();
    while !cur.exists() {
        let name = cur.file_name().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("cannot resolve existing ancestor for {}", candidate.display()),
            )
        })?;
        if name == ".." {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "parent traversal forbidden in external state path",
            ));
        }
        missing_tail.push(name.to_os_string());
        cur = cur.parent().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("no existing ancestor for {}", candidate.display()),
            )
        })?;
    }
    let mut projected = std::fs::canonicalize(cur)?;
    for seg in missing_tail.into_iter().rev() {
        projected.push(seg);
    }
    if projected == canon_ws || projected.starts_with(&canon_ws) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "refusing state/CAS path inside workspace before create: path={} workspace={}",
                projected.display(),
                canon_ws.display()
            ),
        ));
    }
    Ok(canon_ws)
}

fn validate_rel_path(rel: &str) -> io::Result<Vec<String>> {
    if rel.is_empty() || rel.starts_with('/') || rel.starts_with('\\') || rel.contains('\0') {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("CAS relative path invalid: {rel:?}"),
        ));
    }
    let mut parts = Vec::new();
    for comp in Path::new(rel).components() {
        match comp {
            Component::Normal(s) => {
                let st = s.to_str().ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "non-UTF8 CAS path")
                })?;
                if st.is_empty()
                    || st == "."
                    || st == ".."
                    || st.contains('/')
                    || st.contains('\\')
                    || st.contains(':')
                    || st == ".git"
                {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("forbidden CAS path segment: {st:?}"),
                    ));
                }
                parts.push(st.to_owned());
            }
            Component::CurDir => {}
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("traversal or root prefix forbidden in CAS path: {rel:?}"),
                ));
            }
        }
    }
    if parts.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "empty CAS relative path",
        ));
    }
    Ok(parts)
}

fn validate_mode(mode: u32) -> io::Result<u32> {
    if mode > 0o777 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid CAS file permission mode: 0o{mode:o}"),
        ));
    }
    Ok(mode)
}

/// Computes the canonical SHA-256 manifest digest covering workspace identity (`root_uri`)
/// and every entry's `(path, deleted, mode, size_bytes, sha256)` in canonical sorted order.
pub fn compute_canonical_snapshot_ref(
    root_uri: &str,
    files: &[CasFile],
    file_modes: &BTreeMap<String, u32>,
) -> io::Result<String> {
    let mut entries: BTreeMap<&str, &CasFile> = BTreeMap::new();
    for f in files {
        if entries.insert(f.path.as_str(), f).is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("duplicate CAS entry path in manifest: {}", f.path),
            ));
        }
    }
    let mut hasher = Sha256::new();
    hasher.update(b"lyon-cas-v2\0");
    hasher.update(root_uri.as_bytes());
    hasher.update(b"\n");
    for (path, f) in entries {
        let deleted = f.deleted.unwrap_or(false);
        let mode = if deleted {
            0u32
        } else {
            validate_mode(file_modes.get(path).copied().unwrap_or(DEFAULT_FILE_MODE))?
        };
        hasher.update(path.as_bytes());
        hasher.update(b"\0");
        hasher.update(if deleted { b"D" } else { b"F" });
        hasher.update(b"\0");
        hasher.update(format!("{mode:04o}").as_bytes());
        hasher.update(b"\0");
        hasher.update(f.size.to_string().as_bytes());
        hasher.update(b"\0");
        hasher.update(f.sha256.as_bytes());
        hasher.update(b"\n");
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    Ok(out)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredManifest {
    pub snapshot: CasSnapshot,
    #[serde(default)]
    pub file_modes: BTreeMap<String, u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RewindJournal {
    pub tx_id: String,
    pub workspace_id: String,
    pub workspace_root: String,
    pub target_snapshot_ref: String,
    pub rollback_snapshot_ref: String,
    pub phase: String,
    pub created_at_ms: u64,
}

/// Cross-process exclusive lock guard for a single canonical workspace (`flock` on Unix,
/// `LockFileEx` on Windows via `std::fs::File::lock`).
#[derive(Debug)]
pub struct WorkspaceLock {
    _file: File,
    workspace_id: String,
}

impl WorkspaceLock {
    pub fn workspace_id(&self) -> &str {
        &self.workspace_id
    }
}

/// Two-phase File+SQLite rewind transaction handle. Holds the exclusive per-workspace lock
/// AND keeps the durable journal on disk until `commit()` is called AFTER SQLite commits `tx_id`.
#[derive(Debug)]
pub struct PreparedRewindTx {
    cas: CasStore,
    canon_root: PathBuf,
    tx_id: String,
    journal_path: PathBuf,
    rollback_snapshot_ref: String,
    files_restored: u32,
    _lock: WorkspaceLock,
    finished: bool,
}

impl PreparedRewindTx {
    pub fn tx_id(&self) -> &str {
        &self.tx_id
    }

    pub fn files_restored(&self) -> u32 {
        self.files_restored
    }

    pub fn rollback_snapshot_ref(&self) -> &str {
        &self.rollback_snapshot_ref
    }

    /// Completes the two-phase rewind ONLY AFTER SQLite has durably committed `tx_id`.
    /// Removes the durable journal file and releases the workspace lock.
    pub fn commit(mut self) -> io::Result<()> {
        match std::fs::remove_file(&self.journal_path) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        sync_parent_dir(&self.journal_path)?;
        self.finished = true;
        Ok(())
    }

    /// Rolls back workspace files to `rollback_snapshot_ref` if SQLite commit failed.
    /// ONLY removes the journal if rollback succeeds; if rollback fails, retains the journal
    /// on disk and propagates the error explicitly so subsequent recovery can finish it.
    pub fn abort_and_rollback(mut self) -> io::Result<()> {
        let rb_manifest = self
            .cas
            .load_verified_manifest(&self.rollback_snapshot_ref, &self.canon_root)?;
        let rb_blobs = self.cas.preload_manifest_blobs(&rb_manifest)?;
        let mut all_paths: BTreeSet<String> = rb_manifest
            .snapshot
            .files
            .iter()
            .map(|f| f.path.clone())
            .collect();
        let mut current = Vec::new();
        collect_workspace_files(&self.canon_root, &self.canon_root, &mut current)?;
        for rel in current {
            all_paths.insert(rel);
        }
        // If rollback fails, do NOT delete the journal!
        self.cas.apply_manifest_files(
            &self.canon_root,
            &rb_manifest,
            &rb_blobs,
            &all_paths,
            None,
        )?;
        match std::fs::remove_file(&self.journal_path) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        sync_parent_dir(&self.journal_path)?;
        self.finished = true;
        Ok(())
    }
}

/// Hidden content-addressed snapshot store stored OUTSIDE the user's git working tree
/// (zero `git status` pollution), with handle-anchored workspace confinement, canonical
/// manifest digest verification, per-workspace exclusive locking, and two-phase journaled
/// commit/rollback spanning files & SQLite.
#[derive(Debug, Clone)]
pub struct CasStore {
    root: PathBuf,
}

impl CasStore {
    /// Opens (creating if needed) a CAS store AFTER verifying `cas_root` lies strictly outside
    /// `workspace_root` — so rejected paths NEVER create directories inside the workspace!
    pub fn open_for_workspace(
        cas_root: impl Into<PathBuf>,
        workspace_root: &Path,
    ) -> io::Result<Self> {
        let root = cas_root.into();
        let _ = ensure_path_outside_workspace_before_create(&root, workspace_root)?;
        Self::open(root)
    }

    pub fn open(cas_root: impl Into<PathBuf>) -> io::Result<Self> {
        let root = cas_root.into();
        std::fs::create_dir_all(root.join("blobs"))?;
        std::fs::create_dir_all(root.join("manifests"))?;
        std::fs::create_dir_all(root.join("journals"))?;
        std::fs::create_dir_all(root.join("locks"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700));
        }
        let canon = std::fs::canonicalize(&root)?;
        Ok(Self { root: canon })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Fails closed if the CAS store directory lives inside `workspace_root`
    /// (preventing self-snapshot recursion and git working-tree pollution).
    pub fn ensure_outside_workspace(&self, workspace_root: &Path) -> io::Result<PathBuf> {
        let canon_ws = std::fs::canonicalize(workspace_root)?;
        let canon_cas = std::fs::canonicalize(&self.root)?;
        if canon_cas == canon_ws || canon_cas.starts_with(&canon_ws) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "refusing CAS root inside workspace: cas={} workspace={}",
                    canon_cas.display(),
                    canon_ws.display()
                ),
            ));
        }
        Ok(canon_ws)
    }

    /// Acquires a cross-process exclusive lock for `workspace_root`.
    pub fn lock_workspace(&self, workspace_root: &Path) -> io::Result<WorkspaceLock> {
        let _canon_ws = self.ensure_outside_workspace(workspace_root)?;
        let ws_id = workspace_id_for_root(workspace_root)?;
        let lock_path = self.root.join("locks").join(format!("{ws_id}.lock"));
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let file = opts.open(&lock_path)?;
        file.lock()?;
        Ok(WorkspaceLock {
            _file: file,
            workspace_id: ws_id,
        })
    }

    fn blob_path(&self, sha: &str) -> io::Result<PathBuf> {
        if sha.len() != 64 || !sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid 64-hex SHA-256 blob id: {sha}"),
            ));
        }
        Ok(self.root.join("blobs").join(&sha[..2]).join(sha))
    }

    fn manifest_path(&self, snapshot_ref: &str) -> io::Result<PathBuf> {
        if snapshot_ref.len() != 64
            || !snapshot_ref
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid 64-hex snapshot_ref: {snapshot_ref}"),
            ));
        }
        Ok(self.root.join("manifests").join(format!("{snapshot_ref}.json")))
    }

    pub fn journal_path_for_workspace(&self, workspace_root: &Path) -> io::Result<PathBuf> {
        let ws_id = workspace_id_for_root(workspace_root)?;
        Ok(self.root.join("journals").join(format!("{ws_id}.journal.json")))
    }

    /// Strictly read-only check for an interrupted rewind journal for `workspace_root`.
    /// Never mutates workspace files or journals.
    pub fn pending_journal_for_workspace(
        &self,
        workspace_root: &Path,
    ) -> io::Result<Option<RewindJournal>> {
        let _canon_ws = self.ensure_outside_workspace(workspace_root)?;
        let jpath = self.journal_path_for_workspace(workspace_root)?;
        if !jpath.exists() {
            return Ok(None);
        }
        let raw = std::fs::read(&jpath)?;
        let j: RewindJournal = serde_json::from_slice(&raw)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        Ok(Some(j))
    }

    /// Writes a content-addressed blob atomically and returns its 64-hex SHA-256.
    pub fn put_blob(&self, bytes: &[u8]) -> io::Result<String> {
        let sha = sha256_hex(bytes);
        let dest = self.blob_path(&sha)?;
        if dest.exists() {
            return Ok(sha);
        }
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        atomic_write_local(&dest, bytes)?;
        Ok(sha)
    }

    /// Reads a blob and verifies its SHA-256 matches `sha` (fail-closed corruption check).
    pub fn get_blob(&self, sha: &str) -> io::Result<Vec<u8>> {
        let path = self.blob_path(sha)?;
        let bytes = std::fs::read(&path)?;
        let actual = sha256_hex(&bytes);
        if actual != sha {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("CAS blob corruption: expected {sha}, got {actual}"),
            ));
        }
        Ok(bytes)
    }

    /// Captures a content-addressed snapshot of workspace files (default: all non-ignored
    /// regular files under `workspace_root`) along with exact Unix permission mode bits,
    /// without creating any files inside the workspace.
    pub fn capture_snapshot(
        &self,
        workspace_root: &Path,
        rel_paths: Option<&[String]>,
    ) -> io::Result<CasSnapshot> {
        let canon_root = self.ensure_outside_workspace(workspace_root)?;
        let root_uri = path_to_file_uri(&canon_root)?;

        let mut paths: BTreeSet<String> = BTreeSet::new();
        if let Some(list) = rel_paths {
            for p in list {
                let norm = p.replace('\\', "/");
                let _ = validate_rel_path(&norm)?;
                paths.insert(norm);
            }
        } else {
            let mut discovered = Vec::new();
            collect_workspace_files(&canon_root, &canon_root, &mut discovered)?;
            for p in discovered {
                paths.insert(p);
            }
        }

        let mut files = Vec::with_capacity(paths.len());
        let mut file_modes: BTreeMap<String, u32> = BTreeMap::new();

        for rel in paths {
            let (dir, fname, _) = match ConfinedDir::open_parent_for(&canon_root, &rel) {
                Ok(v) => v,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            let (bytes, raw_mode) = match dir.read_file_bytes(&fname, MAX_CAS_FILE_BYTES) {
                Ok(b) => b,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            let mode = raw_mode & 0o777;
            let sha = self.put_blob(&bytes)?;
            file_modes.insert(rel.clone(), mode);
            files.push(CasFile {
                path: rel,
                sha256: sha,
                size: bytes.len() as u64,
                deleted: Some(false),
            });
        }

        let snapshot_ref = compute_canonical_snapshot_ref(&root_uri, &files, &file_modes)?;
        let snapshot = CasSnapshot {
            snapshot_ref: snapshot_ref.clone(),
            root_uri,
            files,
            created_at_ms: Some(now_ms()),
        };
        validate_md::cas(&snapshot)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;

        let stored = StoredManifest {
            snapshot: snapshot.clone(),
            file_modes,
        };
        let manifest_path = self.manifest_path(&snapshot_ref)?;
        if !manifest_path.exists() {
            let json_bytes = serde_json::to_vec_pretty(&stored)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            atomic_write_local(&manifest_path, &json_bytes)?;
        }
        Ok(snapshot)
    }

    /// Saves a pre-constructed verified snapshot + file modes (used by 3-way branch merges).
    pub fn store_constructed_snapshot(
        &self,
        workspace_root: &Path,
        files: Vec<CasFile>,
        file_modes: BTreeMap<String, u32>,
    ) -> io::Result<CasSnapshot> {
        let canon_root = self.ensure_outside_workspace(workspace_root)?;
        let root_uri = path_to_file_uri(&canon_root)?;
        let mut sorted_files = files;
        sorted_files.sort_by(|a, b| a.path.cmp(&b.path));
        for f in &sorted_files {
            validate_rel_path(&f.path)?;
            if f.deleted != Some(true) {
                let _ = self.get_blob(&f.sha256)?;
                let mode = file_modes.get(&f.path).copied().unwrap_or(DEFAULT_FILE_MODE);
                validate_mode(mode)?;
            }
        }
        let snapshot_ref = compute_canonical_snapshot_ref(&root_uri, &sorted_files, &file_modes)?;
        let snapshot = CasSnapshot {
            snapshot_ref: snapshot_ref.clone(),
            root_uri,
            files: sorted_files,
            created_at_ms: Some(now_ms()),
        };
        validate_md::cas(&snapshot)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        let stored = StoredManifest {
            snapshot: snapshot.clone(),
            file_modes,
        };
        let manifest_path = self.manifest_path(&snapshot_ref)?;
        if !manifest_path.exists() {
            let json_bytes = serde_json::to_vec_pretty(&stored)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            atomic_write_local(&manifest_path, &json_bytes)?;
        }
        Ok(snapshot)
    }

    /// Loads a manifest by `snapshot_ref`, recomputes its canonical digest over
    /// `(root_uri, files, file_modes)`, and fails closed on any tamper/mismatch.
    pub fn load_manifest_verified_any(&self, snapshot_ref: &str) -> io::Result<StoredManifest> {
        let path = self.manifest_path(snapshot_ref)?;
        let raw = std::fs::read(&path)?;
        let stored: StoredManifest = serde_json::from_slice(&raw).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid CAS manifest JSON: {e}"),
            )
        })?;
        validate_md::cas(&stored.snapshot)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        if stored.snapshot.snapshot_ref != snapshot_ref {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "CAS manifest snapshot_ref header mismatch",
            ));
        }
        for f in &stored.snapshot.files {
            validate_rel_path(&f.path)?;
            if f.deleted != Some(true) {
                let mode = stored
                    .file_modes
                    .get(&f.path)
                    .copied()
                    .unwrap_or(DEFAULT_FILE_MODE);
                validate_mode(mode)?;
            }
        }
        let recomputed = compute_canonical_snapshot_ref(
            &stored.snapshot.root_uri,
            &stored.snapshot.files,
            &stored.file_modes,
        )?;
        if recomputed != snapshot_ref {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "CAS manifest digest mismatch (tampered): expected {snapshot_ref}, computed {recomputed}"
                ),
            ));
        }
        Ok(stored)
    }

    /// Loads a manifest AND enforces that its `root_uri` matches `expected_workspace_root`.
    /// Prevents cross-workspace snapshot replay/overwrite.
    pub fn load_verified_manifest(
        &self,
        snapshot_ref: &str,
        expected_workspace_root: &Path,
    ) -> io::Result<StoredManifest> {
        let canon_ws = self.ensure_outside_workspace(expected_workspace_root)?;
        let expected_uri = path_to_file_uri(&canon_ws)?;
        let stored = self.load_manifest_verified_any(snapshot_ref)?;
        if stored.snapshot.root_uri != expected_uri {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "cross-workspace CAS snapshot refused: manifest root_uri={} != workspace {}",
                    stored.snapshot.root_uri, expected_uri
                ),
            ));
        }
        Ok(stored)
    }

    /// Convenience loader returning the verified `CasSnapshot` (digest verified).
    pub fn load_snapshot(&self, snapshot_ref: &str) -> io::Result<CasSnapshot> {
        Ok(self.load_manifest_verified_any(snapshot_ref)?.snapshot)
    }

    fn preload_manifest_blobs(
        &self,
        manifest: &StoredManifest,
    ) -> io::Result<BTreeMap<String, Vec<u8>>> {
        let mut blobs = BTreeMap::new();
        for f in &manifest.snapshot.files {
            validate_rel_path(&f.path)?;
            if f.deleted == Some(true) {
                continue;
            }
            let data = self.get_blob(&f.sha256)?;
            if data.len() as u64 != f.size {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("CAS size mismatch for {}", f.path),
                ));
            }
            blobs.insert(f.path.clone(), data);
        }
        Ok(blobs)
    }

    /// Begins a two-phase File+SQLite rewind transaction, acquiring a per-workspace exclusive lock.
    pub fn begin_rewind_tx(
        &self,
        workspace_root: &Path,
        target_snapshot_ref: &str,
        tx_id: &str,
        fail_after_n: Option<usize>,
    ) -> io::Result<PreparedRewindTx> {
        let canon_root = self.ensure_outside_workspace(workspace_root)?;
        let lock = self.lock_workspace(&canon_root)?;
        self.begin_rewind_tx_with_lock(lock, &canon_root, target_snapshot_ref, tx_id, fail_after_n)
    }

    /// Begins a two-phase File+SQLite rewind transaction taking ownership of an ALREADY-HELD
    /// `WorkspaceLock` so recovery, snapshot capture, file restore, SQLite commit, and rollback
    /// execute under ONE continuous lock with zero unlocked gap.
    pub fn begin_rewind_tx_with_lock(
        &self,
        lock: WorkspaceLock,
        workspace_root: &Path,
        target_snapshot_ref: &str,
        tx_id: &str,
        fail_after_n: Option<usize>,
    ) -> io::Result<PreparedRewindTx> {
        let canon_root = self.ensure_outside_workspace(workspace_root)?;
        let expected_ws_id = workspace_id_for_root(&canon_root)?;
        if lock.workspace_id() != expected_ws_id {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "WorkspaceLock does not match target workspace",
            ));
        }
        let ws_id = expected_ws_id;
        let jpath = self.journal_path_for_workspace(&canon_root)?;

        // Fail closed if an unresolved journal already exists for this workspace.
        if jpath.exists() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "pending rewind journal exists for workspace {ws_id}; run recovery before starting a new rewind"
                ),
            ));
        }

        // 1. Verify target manifest digest, workspace ownership, and every referenced blob BEFORE touching workspace.
        let target_manifest = self.load_verified_manifest(target_snapshot_ref, &canon_root)?;
        let target_blobs = self.preload_manifest_blobs(&target_manifest)?;

        // 2. Capture pre-rewind rollback snapshot & verify its blobs too.
        let rollback_snap = self.capture_snapshot(&canon_root, None)?;
        let rollback_manifest =
            self.load_verified_manifest(&rollback_snap.snapshot_ref, &canon_root)?;
        let rollback_blobs = self.preload_manifest_blobs(&rollback_manifest)?;

        // 3. Persist durable per-workspace rewind journal BEFORE mutating any workspace file.
        let mut journal = RewindJournal {
            tx_id: tx_id.to_owned(),
            workspace_id: ws_id,
            workspace_root: canon_root.to_string_lossy().into_owned(),
            target_snapshot_ref: target_snapshot_ref.to_owned(),
            rollback_snapshot_ref: rollback_snap.snapshot_ref.clone(),
            phase: "applying".into(),
            created_at_ms: now_ms(),
        };
        let journal_bytes = serde_json::to_vec_pretty(&journal)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        atomic_write_local(&jpath, &journal_bytes)?;

        // 4. Compute union of current files and target snapshot files.
        let mut all_paths: BTreeSet<String> = target_manifest
            .snapshot
            .files
            .iter()
            .map(|f| f.path.clone())
            .collect();
        for f in &rollback_manifest.snapshot.files {
            all_paths.insert(f.path.clone());
        }

        // 5. Apply target snapshot files; on ANY error, roll back automatically.
        match self.apply_manifest_files(
            &canon_root,
            &target_manifest,
            &target_blobs,
            &all_paths,
            fail_after_n,
        ) {
            Ok(changed) => {
                // Advance journal phase to "files_applied" (keep journal until SQLite commit confirms!)
                journal.phase = "files_applied".into();
                let updated_bytes = serde_json::to_vec_pretty(&journal)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                atomic_write_local(&jpath, &updated_bytes)?;
                Ok(PreparedRewindTx {
                    cas: self.clone(),
                    canon_root,
                    tx_id: tx_id.to_owned(),
                    journal_path: jpath,
                    rollback_snapshot_ref: rollback_snap.snapshot_ref,
                    files_restored: changed,
                    _lock: lock,
                    finished: false,
                })
            }
            Err(apply_err) => {
                // Automatic rollback to pre-rewind snapshot!
                let rb_res = self.apply_manifest_files(
                    &canon_root,
                    &rollback_manifest,
                    &rollback_blobs,
                    &all_paths,
                    None,
                );
                match rb_res {
                    Ok(_) => {
                        let _ = std::fs::remove_file(&jpath);
                        let _ = sync_parent_dir(&jpath);
                        Err(apply_err)
                    }
                    Err(rb_err) => {
                        // Retain journal on disk and report BOTH errors fail-closed!
                        Err(io::Error::new(
                            io::ErrorKind::Other,
                            format!(
                                "rewind failed ({apply_err}) AND rollback failed ({rb_err}); journal retained at {}",
                                jpath.display()
                            ),
                        ))
                    }
                }
            }
        }
    }

    /// Standalone atomic file restore (for tests or non-SQLite CAS restores).
    pub fn restore_snapshot_atomic(
        &self,
        workspace_root: &Path,
        target_snapshot_ref: &str,
        fail_after_n: Option<usize>,
    ) -> io::Result<(u32, String)> {
        let tx_id = format!(
            "cas_{}_{}",
            now_ms(),
            CAS_TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let prepared =
            self.begin_rewind_tx(workspace_root, target_snapshot_ref, &tx_id, fail_after_n)?;
        let changed = prepared.files_restored();
        let rb = prepared.rollback_snapshot_ref().to_owned();
        prepared.commit()?;
        Ok((changed, rb))
    }

    /// Recovers an interrupted rewind journal for `workspace_root` under the exclusive workspace lock.
    /// Queries `is_tx_committed(tx_id)`:
    /// - If `true`: SQLite already committed `tx_id`, so rolls FORWARD to `target_snapshot_ref`.
    /// - If `false`: SQLite did NOT commit `tx_id`, so rolls BACK to `rollback_snapshot_ref`.
    /// Verifies `journal.workspace_root` and `journal.workspace_id` before touching ANY file.
    /// Retains the journal if recovery fails.
    pub fn recover_interrupted_rewind<F>(
        &self,
        workspace_root: &Path,
        is_tx_committed: F,
    ) -> io::Result<bool>
    where
        F: FnOnce(&str) -> io::Result<bool>,
    {
        let canon_root = self.ensure_outside_workspace(workspace_root)?;
        let lock = self.lock_workspace(&canon_root)?;
        self.recover_interrupted_rewind_with_lock(&lock, &canon_root, is_tx_committed)
    }

    /// Same as `recover_interrupted_rewind`, executing under an already-held continuous `WorkspaceLock`.
    pub fn recover_interrupted_rewind_with_lock<F>(
        &self,
        lock: &WorkspaceLock,
        workspace_root: &Path,
        is_tx_committed: F,
    ) -> io::Result<bool>
    where
        F: FnOnce(&str) -> io::Result<bool>,
    {
        let canon_root = self.ensure_outside_workspace(workspace_root)?;
        let expected_ws_id = workspace_id_for_root(&canon_root)?;
        if lock.workspace_id() != expected_ws_id {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "WorkspaceLock does not match recovery workspace",
            ));
        }
        let jpath = self.journal_path_for_workspace(&canon_root)?;
        if !jpath.exists() {
            return Ok(false);
        }
        let raw = std::fs::read(&jpath)?;
        let journal: RewindJournal = serde_json::from_slice(&raw)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

        let journal_canon = std::fs::canonicalize(&journal.workspace_root).map_err(|e| {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("cannot canonicalize journal workspace_root: {e}"),
            )
        })?;
        if journal_canon != canon_root || journal.workspace_id != expected_ws_id {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "cross-workspace rewind journal mismatch: journal={} ({}) != workspace={} ({})",
                    journal.workspace_root,
                    journal.workspace_id,
                    canon_root.display(),
                    expected_ws_id
                ),
            ));
        }

        let committed = is_tx_committed(&journal.tx_id)?;
        let desired_ref = if committed {
            &journal.target_snapshot_ref
        } else {
            &journal.rollback_snapshot_ref
        };
        let manifest = self.load_verified_manifest(desired_ref, &canon_root)?;
        let blobs = self.preload_manifest_blobs(&manifest)?;
        let mut all_paths: BTreeSet<String> = manifest
            .snapshot
            .files
            .iter()
            .map(|f| f.path.clone())
            .collect();
        let mut current = Vec::new();
        collect_workspace_files(&canon_root, &canon_root, &mut current)?;
        for rel in current {
            all_paths.insert(rel);
        }
        self.apply_manifest_files(&canon_root, &manifest, &blobs, &all_paths, None)?;
        std::fs::remove_file(&jpath)?;
        sync_parent_dir(&jpath)?;
        Ok(true)
    }

    fn apply_manifest_files(
        &self,
        canon_root: &Path,
        manifest: &StoredManifest,
        blobs: &BTreeMap<String, Vec<u8>>,
        all_paths: &BTreeSet<String>,
        fail_after_n: Option<usize>,
    ) -> io::Result<u32> {
        let target_map: BTreeMap<&str, &CasFile> = manifest
            .snapshot
            .files
            .iter()
            .map(|f| (f.path.as_str(), f))
            .collect();
        let mut changed = 0u32;
        let mut ops_done = 0usize;

        for rel in all_paths {
            if let Some(limit) = fail_after_n {
                if ops_done >= limit {
                    return Err(io::Error::new(
                        io::ErrorKind::Other,
                        format!("injected rewind failure after {ops_done} operations"),
                    ));
                }
            }
            let parts = validate_rel_path(rel)?;
            match target_map.get(rel.as_str()) {
                Some(cf) if cf.deleted != Some(true) => {
                    let bytes = blobs.get(rel).ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::NotFound,
                            format!("missing verified blob for {rel}"),
                        )
                    })?;
                    let mode = validate_mode(
                        manifest
                            .file_modes
                            .get(rel)
                            .copied()
                            .unwrap_or(DEFAULT_FILE_MODE),
                    )?;
                    ConfinedDir::ensure_confined_dirs(canon_root, &parts[..parts.len() - 1])?;
                    let (dir, fname, _) = ConfinedDir::open_parent_for(canon_root, rel)?;
                    let seq = CAS_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
                    let tmp = format!(".lyon_cas_{}_{}.tmp", std::process::id(), seq);
                    match dir.atomic_write_file(&fname, bytes, mode, &tmp) {
                        Ok(()) => {}
                        Err(e) if e.kind() == io::ErrorKind::NotFound => {
                            dir.create_new_file(&fname, bytes, mode)?;
                        }
                        Err(e) => return Err(e),
                    }
                    changed += 1;
                    ops_done += 1;
                }
                _ => {
                    // File absent or marked deleted in target snapshot -> remove via handle-anchored unlink.
                    // ONLY treat explicit NotFound on parent open as idempotent; propagate all other errors!
                    match ConfinedDir::open_parent_for(canon_root, rel) {
                        Ok((dir, fname, _)) => {
                            dir.unlink_regular_file(&fname)?;
                            changed += 1;
                            ops_done += 1;
                        }
                        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                        Err(e) => return Err(e),
                    }
                }
            }
        }
        Ok(changed)
    }
}

fn sync_parent_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        let d = File::open(parent)?;
        d.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn atomic_write_local(dest: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write;
    let parent = dest.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "CAS path missing parent")
    })?;
    let seq = CAS_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".lyon_cas_blob_{}_{}.tmp", std::process::id(), seq));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(&tmp)?;
    if let Err(e) = f.write_all(bytes).and_then(|()| f.sync_all()) {
        drop(f);
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    drop(f);
    if let Err(e) = std::fs::rename(&tmp, dest) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    sync_parent_dir(dest)?;
    Ok(())
}

fn collect_workspace_files(root: &Path, dir: &Path, out: &mut Vec<String>) -> io::Result<()> {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return Ok(()),
    };
    for entry in entries.flatten() {
        let ft = match entry.file_type() {
            Ok(ft) => ft,
            Err(_) => continue,
        };
        if ft.is_symlink() {
            continue;
        }
        let name = entry.file_name();
        let name_s = name.to_string_lossy();
        if matches!(
            name_s.as_ref(),
            ".git" | "target" | "node_modules" | ".venv" | "__pycache__" | ".lyon-cas"
        ) || name_s.starts_with(".lyon_cas_")
        {
            continue;
        }
        let path = entry.path();
        if ft.is_dir() {
            collect_workspace_files(root, &path, out)?;
        } else if ft.is_file() {
            if let Ok(rel) = path.strip_prefix(root) {
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    Ok(())
}
