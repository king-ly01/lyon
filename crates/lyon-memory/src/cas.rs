use std::collections::{BTreeMap, BTreeSet};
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

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RewindJournal {
    workspace_root: String,
    target_snapshot_ref: String,
    rollback_snapshot_ref: String,
    created_at_ms: u64,
}

/// Hidden content-addressed snapshot store stored OUTSIDE the user's git working tree
/// (zero `git status` pollution), with handle-anchored workspace confinement and
/// two-phase journaled rollback for zero torn state on crash or mid-restore failure.
#[derive(Debug, Clone)]
pub struct CasStore {
    root: PathBuf,
}

impl CasStore {
    pub fn open(cas_root: impl Into<PathBuf>) -> io::Result<Self> {
        let root = cas_root.into();
        std::fs::create_dir_all(root.join("blobs"))?;
        std::fs::create_dir_all(root.join("manifests"))?;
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

    fn journal_path(&self) -> PathBuf {
        self.root.join("rewind_journal.json")
    }

    /// Writes a content-addressed blob atomically and returns its 64-hex SHA-256.
    pub fn put_blob(&self, bytes: &[u8]) -> io::Result<String> {
        let sha = sha256_hex(bytes);
        let dest = self.blob_path(&sha)?;
        if dest.is_file() {
            return Ok(sha);
        }
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        atomic_write_local(&dest, bytes)?;
        Ok(sha)
    }

    /// Reads and SHA-256 verifies a content-addressed blob (fails closed on tampering/corruption).
    pub fn get_blob(&self, sha: &str) -> io::Result<Vec<u8>> {
        let path = self.blob_path(sha)?;
        let bytes = std::fs::read(&path)?;
        let actual = sha256_hex(&bytes);
        if actual != sha {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("CAS blob integrity mismatch for {sha} (got {actual})"),
            ));
        }
        Ok(bytes)
    }

    /// Captures a workspace-confined snapshot of `rel_paths` (or all regular non-excluded files
    /// when `rel_paths` is `None`), storing blobs & manifest in the hidden CAS store.
    pub fn capture_snapshot(
        &self,
        workspace_root: &Path,
        rel_paths: Option<&[String]>,
    ) -> io::Result<CasSnapshot> {
        let canon_root = std::fs::canonicalize(workspace_root)?;
        let root_uri = path_to_file_uri(&canon_root)?;

        let paths: Vec<String> = match rel_paths {
            Some(list) => {
                let mut set = BTreeSet::new();
                for p in list {
                    let parts = validate_rel_path(p)?;
                    set.insert(parts.join("/"));
                }
                set.into_iter().collect()
            }
            None => {
                let mut found = Vec::new();
                collect_workspace_files(&canon_root, &canon_root, &mut found)?;
                found.sort();
                found
            }
        };

        let mut files = Vec::with_capacity(paths.len());
        let mut manifest_hasher = Sha256::new();
        manifest_hasher.update(root_uri.as_bytes());
        manifest_hasher.update(b"\n");

        for rel in paths {
            let (dir, fname, _) = ConfinedDir::open_parent_for(&canon_root, &rel)?;
            match dir.read_file_bytes(&fname, MAX_CAS_FILE_BYTES) {
                Ok((bytes, _mode)) => {
                    let sha = self.put_blob(&bytes)?;
                    let size = bytes.len() as u64;
                    manifest_hasher.update(rel.as_bytes());
                    manifest_hasher.update(b":");
                    manifest_hasher.update(sha.as_bytes());
                    manifest_hasher.update(b"\n");
                    files.push(CasFile {
                        path: rel,
                        sha256: sha,
                        size,
                        deleted: Some(false),
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    let empty_sha = self.put_blob(b"")?;
                    manifest_hasher.update(rel.as_bytes());
                    manifest_hasher.update(b":deleted\n");
                    files.push(CasFile {
                        path: rel,
                        sha256: empty_sha,
                        size: 0,
                        deleted: Some(true),
                    });
                }
                Err(e) => return Err(e),
            }
        }

        let digest = manifest_hasher.finalize();
        let mut snapshot_ref = String::with_capacity(64);
        for b in digest {
            use std::fmt::Write;
            let _ = write!(&mut snapshot_ref, "{b:02x}");
        }

        let snap = CasSnapshot {
            snapshot_ref: snapshot_ref.clone(),
            root_uri,
            files,
            created_at_ms: Some(now_ms()),
        };
        validate_md::cas(&snap)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;

        let mpath = self.manifest_path(&snapshot_ref)?;
        if !mpath.is_file() {
            let encoded = serde_json::to_vec_pretty(&snap)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            atomic_write_local(&mpath, &encoded)?;
        }
        Ok(snap)
    }

    pub fn load_snapshot(&self, snapshot_ref: &str) -> io::Result<CasSnapshot> {
        let mpath = self.manifest_path(snapshot_ref)?;
        let bytes = std::fs::read(&mpath)?;
        let snap: CasSnapshot = serde_json::from_slice(&bytes)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        if snap.snapshot_ref != snapshot_ref {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "CAS manifest snapshot_ref mismatch",
            ));
        }
        validate_md::cas(&snap)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        Ok(snap)
    }

    /// Pre-verifies that every non-deleted blob referenced by `snap` exists and matches its SHA-256.
    pub fn verify_snapshot_blobs(&self, snap: &CasSnapshot) -> io::Result<BTreeMap<String, Vec<u8>>> {
        let mut loaded = BTreeMap::new();
        for f in &snap.files {
            validate_rel_path(&f.path)?;
            if f.deleted == Some(true) {
                continue;
            }
            let bytes = self.get_blob(&f.sha256)?;
            if bytes.len() as u64 != f.size {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("CAS blob size mismatch for {}", f.path),
                ));
            }
            loaded.insert(f.path.clone(), bytes);
        }
        Ok(loaded)
    }

    /// Atomically restores `workspace_root` to `target_snapshot_ref` using a two-phase
    /// journaled restore with automatic rollback on any mid-flight failure (zero torn state!).
    /// Returns `(files_restored, rollback_snapshot_ref)`.
    pub fn restore_snapshot_atomic(
        &self,
        workspace_root: &Path,
        target_snapshot_ref: &str,
        fail_after_n: Option<usize>,
    ) -> io::Result<(u32, String)> {
        let canon_root = std::fs::canonicalize(workspace_root)?;
        let target_snap = self.load_snapshot(target_snapshot_ref)?;
        let target_blobs = self.verify_snapshot_blobs(&target_snap)?;

        // Union of current workspace files + target snapshot files so files created AFTER the
        // target snapshot are cleanly removed on rewind (and restored on rollback!).
        let mut all_paths: BTreeSet<String> = BTreeSet::new();
        for f in &target_snap.files {
            all_paths.insert(f.path.clone());
        }
        let mut current_files = Vec::new();
        collect_workspace_files(&canon_root, &canon_root, &mut current_files)?;
        for rel in current_files {
            all_paths.insert(rel);
        }

        let tracked_vec: Vec<String> = all_paths.iter().cloned().collect();
        let rollback_snap = self.capture_snapshot(&canon_root, Some(&tracked_vec))?;

        // Write durable WAL journal BEFORE modifying any file in the workspace!
        let journal = RewindJournal {
            workspace_root: canon_root.to_string_lossy().into_owned(),
            target_snapshot_ref: target_snapshot_ref.to_owned(),
            rollback_snapshot_ref: rollback_snap.snapshot_ref.clone(),
            created_at_ms: now_ms(),
        };
        let jbytes = serde_json::to_vec(&journal)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let jpath = self.journal_path();
        atomic_write_local(&jpath, &jbytes)?;

        // Phase 2: Apply target snapshot file-by-file via handle-confined operations.
        let apply_res = self.apply_snapshot_files(
            &canon_root,
            &target_snap,
            &target_blobs,
            &all_paths,
            fail_after_n,
        );
        match apply_res {
            Ok(count) => {
                let _ = std::fs::remove_file(&jpath);
                Ok((count, rollback_snap.snapshot_ref))
            }
            Err(apply_err) => {
                // Automatic rollback to pre-rewind snapshot so ZERO torn state survives!
                let rb_blobs = self.verify_snapshot_blobs(&rollback_snap)?;
                let rb_res = self.apply_snapshot_files(
                    &canon_root,
                    &rollback_snap,
                    &rb_blobs,
                    &all_paths,
                    None,
                );
                if rb_res.is_ok() {
                    let _ = std::fs::remove_file(&jpath);
                    Err(apply_err)
                } else {
                    Err(io::Error::new(
                        apply_err.kind(),
                        format!(
                            "{apply_err}; rollback also failed (journal retained for recovery): {:?}",
                            rb_res.err()
                        ),
                    ))
                }
            }
        }
    }

    /// Recovers from an interrupted rewind (e.g., hard process crash mid-rewind) by rolling
    /// back cleanly to the journal's `rollback_snapshot_ref`.
    pub fn recover_interrupted_rewind(&self, workspace_root: &Path) -> io::Result<bool> {
        let jpath = self.journal_path();
        if !jpath.is_file() {
            return Ok(false);
        }
        let journal: RewindJournal = serde_json::from_slice(&std::fs::read(&jpath)?)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let canon_root = std::fs::canonicalize(workspace_root)?;
        let rb_snap = self.load_snapshot(&journal.rollback_snapshot_ref)?;
        let rb_blobs = self.verify_snapshot_blobs(&rb_snap)?;
        let mut all_paths: BTreeSet<String> = rb_snap.files.iter().map(|f| f.path.clone()).collect();
        let mut current = Vec::new();
        collect_workspace_files(&canon_root, &canon_root, &mut current)?;
        for rel in current {
            all_paths.insert(rel);
        }
        self.apply_snapshot_files(&canon_root, &rb_snap, &rb_blobs, &all_paths, None)?;
        let _ = std::fs::remove_file(&jpath);
        Ok(true)
    }

    fn apply_snapshot_files(
        &self,
        canon_root: &Path,
        snap: &CasSnapshot,
        blobs: &BTreeMap<String, Vec<u8>>,
        all_paths: &BTreeSet<String>,
        fail_after_n: Option<usize>,
    ) -> io::Result<u32> {
        let target_map: BTreeMap<&str, &CasFile> =
            snap.files.iter().map(|f| (f.path.as_str(), f)).collect();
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
                        io::Error::new(io::ErrorKind::NotFound, format!("missing verified blob for {rel}"))
                    })?;
                    ConfinedDir::ensure_confined_dirs(canon_root, &parts[..parts.len() - 1])?;
                    let (dir, fname, _) = ConfinedDir::open_parent_for(canon_root, rel)?;
                    let seq = CAS_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
                    let tmp = format!(".lyon_cas_{}_{}.tmp", std::process::id(), seq);
                    match dir.atomic_write_file(&fname, bytes, 0o644, &tmp) {
                        Ok(()) => {}
                        Err(e) if e.kind() == io::ErrorKind::NotFound => {
                            dir.create_new_file(&fname, bytes, 0o644)?;
                        }
                        Err(e) => return Err(e),
                    }
                    changed += 1;
                    ops_done += 1;
                }
                _ => {
                    // File absent or marked deleted in target snapshot -> remove via handle-anchored unlink.
                    if let Ok((dir, fname, _)) = ConfinedDir::open_parent_for(canon_root, rel) {
                        if dir.read_file_bytes(&fname, 0).is_err() {
                            // Unlink if present (NotFound is a no-op inside unlink_regular_file).
                        }
                        dir.unlink_regular_file(&fname)?;
                        changed += 1;
                        ops_done += 1;
                    }
                }
            }
        }
        Ok(changed)
    }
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
