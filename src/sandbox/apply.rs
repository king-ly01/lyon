use crate::{
    Result,
    permissions::{Level, Permissions, rules},
    platform::{self, Dir},
    tools::Tools,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::HashSet, io::Read, path::Path};

pub(super) const READY: &[u8; 18] = b"snapshot ready v4\n";
const MANIFEST: usize = 1 << 20;
const FILE: usize = 8 << 20;
const TOTAL: usize = 32 << 20;
const OUTPUT: usize = 65536;
pub(super) const FRAME_LIMIT: u64 = (12 + MANIFEST + TOTAL + OUTPUT) as u64;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: u32,
    ops: Vec<Op>,
}

#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Create,
    Modify,
    Delete,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Op {
    op: Kind,
    path: String,
    base_sha256: Option<String>,
    new_sha256: Option<String>,
    size: usize,
}

struct Change<'a> {
    op: Op,
    blob: &'a [u8],
}
struct Frame<'a> {
    code: u32,
    changes: Vec<Change<'a>>,
    output: &'a [u8],
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn safe_segment(part: &str) -> bool {
    let lower = part.to_lowercase();
    let stem = lower.split('.').next().unwrap().trim_end_matches(' ');
    !part.is_empty()
        && !part.ends_with([' ', '.'])
        && !part.contains([':', '\\', '<', '>', '"', '|', '?', '*', '~'])
        && !super::boundary::is_short_segment(part)
        && !part.chars().any(char::is_control)
        && !matches!(stem, "con" | "prn" | "aux" | "nul" | "conin$" | "conout$")
        && !stem
            .strip_prefix("com")
            .or_else(|| stem.strip_prefix("lpt"))
            .is_some_and(|n| {
                matches!(
                    n,
                    "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
            })
        && !lower.starts_with(".env")
        && !matches!(
            lower.as_str(),
            ".git"
                | ".lyon"
                | ".codex"
                | ".config"
                | ".kube"
                | ".gnupg-private-keys-v1.d"
                | ".lyonex"
                | ".lyonex-tmp"
                | ".ssh"
                | ".gnupg"
                | ".aws"
                | ".azure"
                | ".docker"
                | ".netrc"
                | "_netrc"
                | ".npmrc"
                | ".pypirc"
                | ".htpasswd"
                | ".pgpass"
                | ".git-credentials"
                | "credentials"
                | "credentials.json"
                | "credentials.xml"
                | "auth.json"
                | "service-account.json"
                | "service-account-key.json"
                | "application_default_credentials.json"
                | "id_rsa"
                | "id_dsa"
                | "id_ecdsa"
                | "id_ecdsa_sk"
                | "id_ed25519"
                | "id_ed25519_sk"
        )
        && ![
            ".pem",
            ".key",
            ".p12",
            ".pfx",
            ".pkcs12",
            ".jks",
            ".keystore",
            ".kdbx",
            ".ppk",
            ".keytab",
        ]
        .iter()
        .any(|suffix| lower.ends_with(suffix))
}

fn take<'a>(input: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
    Ok(input.split_off(..n).ok_or("truncated apply frame")?)
}
fn word(input: &mut &[u8]) -> Result<u32> {
    Ok(u32::from_le_bytes(take(input, 4)?.try_into()?))
}

fn parse(mut input: &[u8]) -> Result<Frame<'_>> {
    if input.len() as u64 > FRAME_LIMIT {
        return Err("oversized apply frame".into());
    }
    let code = word(&mut input)?;
    let len = word(&mut input)? as usize;
    if len > MANIFEST {
        return Err("oversized manifest".into());
    }
    let manifest: Manifest = if code != 0 {
        if len != 0 {
            return Err("unexpected manifest on failed apply".into());
        }
        Manifest {
            version: 4,
            ops: Vec::new(),
        }
    } else {
        serde_json::from_slice(take(&mut input, len)?).map_err(|_| "invalid apply manifest")?
    };
    if manifest.version != 4 || manifest.ops.len() > 64 {
        return Err("invalid apply version or count".into());
    }
    let mut seen = HashSet::new();
    let mut ancestors = HashSet::new();
    let mut total = 0;
    let mut changes = Vec::new();
    for op in manifest.ops {
        if op.size > FILE || op.size > TOTAL - total {
            return Err("apply payload too large".into());
        }
        total += op.size;
        if op.path.starts_with('@')
            || op.path.split('/').count() > 64
            || !op.path.split('/').all(safe_segment)
            || !seen.insert(op.path.to_lowercase())
        {
            return Err("unsafe or duplicate apply path".into());
        }
        for (end, _) in op.path.match_indices('/') {
            ancestors.insert(op.path[..end].to_lowercase());
        }
        let base = op.base_sha256.as_deref().unwrap_or_default();
        let new = op.new_sha256.as_deref().unwrap_or_default();
        let blob = take(&mut input, op.size)?;
        let valid_base = match op.op {
            Kind::Create => base.is_empty(),
            _ => base.len() == 64 && base.bytes().all(|b| b.is_ascii_hexdigit()),
        };
        let valid_new = match op.op {
            Kind::Delete => op.size == 0 && new.is_empty(),
            _ => digest(blob).eq_ignore_ascii_case(new),
        };
        if !valid_base || !valid_new {
            return Err("invalid apply hashes or size".into());
        }
        changes.push(Change { op, blob });
    }
    if !seen.is_disjoint(&ancestors) {
        return Err("apply conflict: file path is also a directory".into());
    }
    let len = word(&mut input)? as usize;
    if len > OUTPUT || len != input.len() {
        return Err("invalid apply output length".into());
    }
    Ok(Frame {
        code,
        changes,
        output: input,
    })
}

pub(super) fn require_write(policy: Permissions) -> Result<()> {
    if policy.effective_sandbox() != super::SandboxPolicy::WorkspaceWrite
        || policy.write != Level::Allow
    {
        return Err("apply requires workspace-write and write allow".into());
    }
    Ok(())
}

struct Target<'a> {
    dir: Dir,
    missing: Vec<&'a str>,
    name: &'a str,
    change: &'a Change<'a>,
    #[cfg(windows)]
    path: std::path::PathBuf,
    #[cfg(windows)]
    _pins: Vec<std::fs::File>,
    #[cfg(windows)]
    descent: Vec<std::fs::File>,
}

/// A directory made for a change: the handle to its parent it was made through, and on
/// Windows its full path, which tells what pins hold it and its ancestors in place.
struct Created<'a> {
    parent: Dir,
    name: &'a str,
    #[cfg(windows)]
    path: std::path::PathBuf,
}

impl<'a> Target<'a> {
    fn open(root: &Path, tools: &Tools, change: &'a Change<'a>) -> Result<Self> {
        let path = &change.op.path;
        let args = json!({"path":path}).to_string();
        let call = rules::Call::for_tools(
            "write_file",
            &args,
            rules::target("write_file", &args),
            Some(tools),
        );
        if rules::protected(tools, path)
            || matches!(call.resolve(Some(root))?, Some(Level::Deny | Level::Ask))
        {
            return Err("apply denied by file policy".into());
        }
        let mut parts = path.split('/');
        let name = parts.next_back().unwrap();
        #[cfg(windows)]
        let mut dir_path = root.to_path_buf();
        #[cfg(windows)]
        let mut pins = super::trial::pin_workspace(root)?;
        let mut dir = platform::open_absolute_dir(root)?;
        let mut missing = Vec::new();
        while let Some(part) = parts.next() {
            match dir.child(part) {
                Ok(child) => dir = child,
                Err(error)
                    if change.op.op == Kind::Create
                        && platform::refusal(error.as_ref())
                            == Some(platform::Refusal::Missing) =>
                {
                    missing.push(part);
                    missing.extend(parts);
                    break;
                }
                Err(error) if platform::refusal(error.as_ref()).is_some() => {
                    return Err("apply conflict: expected a plain parent directory".into());
                }
                Err(error) => return Err(error),
            }
            #[cfg(windows)]
            {
                dir_path.push(part);
                pins = super::trial::pin_workspace(&dir_path)?;
            }
        }
        Ok(Self {
            dir,
            missing,
            name,
            change,
            #[cfg(windows)]
            path: dir_path,
            #[cfg(windows)]
            _pins: pins,
            #[cfg(windows)]
            descent: Vec::new(),
        })
    }

    fn create_missing(targets: &mut [Self], created: &mut Vec<Created<'a>>) -> Result<()> {
        let mut steps = Vec::new();
        for (index, target) in targets.iter_mut().enumerate() {
            let depth = target.change.op.path.matches('/').count() - target.missing.len();
            for (offset, segment) in target.missing.drain(..).enumerate() {
                steps.push((depth + offset, index, segment));
            }
        }
        steps.sort_by_key(|step| step.0);
        for (_, index, segment) in steps {
            let target = &mut targets[index];
            target.dir = match target.dir.child(segment) {
                Ok(dir) => dir,
                Err(error)
                    if platform::refusal(error.as_ref()) == Some(platform::Refusal::Missing) =>
                {
                    let parent = target.dir.reopen()?;
                    target.dir.mkdir(segment)?;
                    #[cfg(windows)]
                    let path = target.path.join(segment);
                    created.push(Created { parent, name: segment, #[cfg(windows)] path });
                    target.dir.child(segment)?
                }
                Err(error) => return Err(error),
            };
            #[cfg(windows)]
            {
                target.path.push(segment);
                target.descent = super::trial::pin_workspace(&target.path)?;
            }
        }
        Ok(())
    }

    fn baseline(&self) -> Result<Option<(std::fs::File, std::fs::Permissions)>> {
        use std::io::Seek;
        match (
            self.change.op.op == Kind::Create,
            self.dir.open_file(self.name)?,
        ) {
            (true, None) => return Ok(None),
            (false, Some((mut file, mode))) => {
                #[cfg(windows)]
                if mode.readonly() {
                    return Err("read-only apply target".into());
                }
                let mut hash = Sha256::new();
                std::io::copy(&mut file, &mut hash)?;
                if self.matches_base(hash) {
                    file.rewind()?;
                    return Ok(Some((file, mode)));
                }
            }
            _ => (),
        }
        Err("apply conflict: workspace changed".into())
    }

    fn matches_base(&self, hash: Sha256) -> bool {
        format!("{:x}", hash.finalize())
            .eq_ignore_ascii_case(self.change.op.base_sha256.as_deref().unwrap_or_default())
    }

    fn backup(
        &self,
        mut source: std::fs::File,
        mode: std::fs::Permissions,
    ) -> Result<platform::Staged<'_>> {
        use std::io::Write;
        self.dir.stage_with(Some(mode), |file| {
            let mut hash = Sha256::new();
            let mut buf = [0; 65536];
            loop {
                let n = source.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                hash.update(&buf[..n]);
                file.write_all(&buf[..n])?;
            }
            if !self.matches_base(hash) {
                return Err("apply conflict during backup".into());
            }
            Ok(())
        })
    }
}

fn commit(
    targets: &[Target<'_>],
    originals: Vec<Option<(std::fs::File, std::fs::Permissions)>>,
) -> Result<()> {
    let mut staged = Vec::new();
    for (target, original) in targets.iter().zip(originals) {
        let mode = original.as_ref().map(|(_, mode)| mode.clone());
        let backup = original
            .map(|(file, mode)| target.backup(file, mode))
            .transpose()?;
        let next = (target.change.op.op != Kind::Delete)
            .then(|| target.dir.stage(target.change.blob, mode))
            .transpose()?;
        staged.push((backup, next));
    }
    for (i, target) in targets.iter().enumerate() {
        let result = (|| {
            drop(target.baseline()?);
            match &mut staged[i].1 {
                Some(file) => {
                    file.publish(target.name.as_ref(), target.change.op.op == Kind::Modify)
                }
                None => target.dir.remove(target.name),
            }
        })();
        if let Err(error) = result {
            let mut failed = false;
            for (prev, (backup, _)) in targets[..i].iter().zip(&mut staged[..i]).rev() {
                let mut restore = || -> Result<()> {
                    let current = prev.dir.open_file(prev.name)?;
                    if prev.change.op.op == Kind::Delete {
                        if current.is_some() {
                            return Err("rollback conflict".into());
                        }
                    } else {
                        let (file, _) = current.ok_or("rollback conflict")?;
                        let mut bytes = Vec::new();
                        file.take(FILE as u64 + 1).read_to_end(&mut bytes)?;
                        if bytes != prev.change.blob {
                            return Err("rollback conflict".into());
                        }
                    }
                    match backup {
                        Some(file) => {
                            file.publish(prev.name.as_ref(), prev.change.op.op == Kind::Modify)
                        }
                        None => prev.dir.remove(prev.name),
                    }
                };
                failed |= restore().is_err();
            }
            if failed {
                return Err("incomplete rollback; verify workspace manually".into());
            }
            return Err(error);
        }
    }
    Ok(())
}

/// Takes the directories made for a change back out, deepest first, through the handles
/// they were made from, and returns what could not be removed. On Windows a directory's
/// own pin goes just before its removal while every ancestor's stays until then: the
/// parent is still held against being replaced under the handle the removal goes
/// through, so a junction put in its place cannot send the removal outside the workspace.
fn take_back(created: &[Created<'_>], targets: &mut [Target<'_>]) -> String {
    #[cfg(not(windows))]
    let _ = targets;
    let mut detail = String::new();
    for created in created.iter().rev() {
        #[cfg(windows)]
        {
            let above = created.path.ancestors().count().saturating_sub(1);
            for target in targets.iter_mut() {
                if target.path.starts_with(&created.path) {
                    target.descent.truncate(above);
                }
            }
        }
        if let Err(e) = created.parent.rmdir(created.name) {
            detail.push_str(&format!("; rollback directory {}: {e}", created.name));
        }
    }
    detail
}

pub(super) fn run<'a>(
    bytes: &'a [u8],
    root: &Path,
    tools: &Tools,
    policy: Permissions,
    audit: impl Fn(Value) -> Result<()>,
) -> Result<(u32, &'a [u8])> {
    let frame = parse(bytes)?;
    if frame.code != 0 {
        return Ok((frame.code, frame.output));
    }
    require_write(policy)?;
    // The workspace root reaches every containment check below in long form only: a
    // device, verbatim or UNC spelling, or an unresolved 8.3 segment, is refused here so
    // no later `starts_with` compares against a root that is not what it claims.
    let root = &super::boundary::trusted(root)?;
    let mut targets = Vec::new();
    let mut originals = Vec::new();
    let mut hashes = Vec::new();
    for change in &frame.changes {
        let target = Target::open(root, tools, change)?;
        let original = if target.missing.is_empty() {
            target.baseline()?
        } else {
            None
        };
        originals.push(original);
        targets.push(target);
        hashes.push(digest(change.op.path.as_bytes()));
    }
    let record = |outcome: &str| {
        audit(
            json!({"tool":"appcontainer_apply","stage":"export","outcome":outcome,"count":hashes.len(),"path_hashes":hashes}),
        )
    };
    record("applying")?;
    let mut created = Vec::new();
    let prepared = Target::create_missing(&mut targets, &mut created);
    let result = prepared.and_then(|()| commit(&targets, originals));
    if let Err(error) = result {
        let detail = take_back(&created, &mut targets);
        let error = if detail.is_empty() {
            error
        } else {
            format!("{error}{detail}").into()
        };
        record("rolled_back")
            .map_err(|_| format!("{error}; rollback audit failed; verify manually"))?;
        return Err(error);
    }
    record("applied")
        .map_err(|_| "changes applied but audit failed; verify manually before retrying")?;
    Ok((frame.code, frame.output))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::RefCell,
        fs,
        path::PathBuf,
        sync::atomic::{AtomicUsize, Ordering},
    };

    struct Workspace(PathBuf);
    impl Workspace {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let root = std::env::temp_dir().join(format!(
                "lyon-apply-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&root).unwrap();
            let root = fs::canonicalize(&root).unwrap();
            fs::write(root.join("old"), b"original").unwrap();
            fs::write(root.join("remove"), b"deleted").unwrap();
            Self(root)
        }
        fn apply<'a>(
            &self,
            bytes: &'a [u8],
            audit: impl Fn(Value) -> Result<()>,
        ) -> Result<(u32, &'a [u8])> {
            let tools = Tools::from_absolute(self.0.clone(), true, false)?;
            run(
                bytes,
                &self.0,
                &tools,
                Permissions {
                    write: Level::Allow,
                    ..Default::default()
                },
                audit,
            )
        }
        fn unchanged(&self) {
            assert_eq!(fs::read(self.0.join("old")).unwrap(), b"original");
            assert_eq!(fs::read(self.0.join("remove")).unwrap(), b"deleted");
            assert!(!self.0.join("fresh").exists());
        }
    }
    impl Drop for Workspace {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn ops() -> Vec<Value> {
        vec![
            json!({"op":"create","path":"fresh","new_sha256":digest(b"secret"),"size":6}),
            json!({"op":"modify","path":"old","base_sha256":digest(b"original"),"new_sha256":digest(b"updated"),"size":7}),
            json!({"op":"delete","path":"remove","base_sha256":digest(b"deleted"),"size":0}),
        ]
    }
    fn frame(code: u32, ops: Vec<Value>, payload: &[u8]) -> Vec<u8> {
        let manifest = serde_json::to_vec(&json!({"version":4,"ops":ops})).unwrap();
        [
            &code.to_le_bytes()[..],
            &(manifest.len() as u32).to_le_bytes(),
            &manifest,
            payload,
            &2u32.to_le_bytes(),
            b"ok",
        ]
        .concat()
    }
    fn batch() -> Vec<u8> {
        frame(0, ops(), b"secretupdated")
    }

    fn creates(paths: &[&str]) -> Vec<u8> {
        let entries = paths.iter().map(|path| {
            json!({"op":"create","path":path,"size":path.len(),"new_sha256":digest(path.as_bytes())})
        }).collect();
        frame(0, entries, paths.concat().as_bytes())
    }

    #[test]
    fn creates_missing_parents() -> Result<()> {
        let ws = Workspace::new();
        let paths = ["deep/a/b.txt", "sub/a.txt", "deep/a/c.txt"];
        ws.apply(&creates(&paths), |event| {
            if event["outcome"] == "applying" {
                assert!(!ws.0.join("deep").exists());
                assert!(!ws.0.join("sub").exists());
            }
            Ok(())
        })?;
        for path in paths {
            assert_eq!(fs::read(ws.0.join(path))?, path.as_bytes());
        }
        Ok(())
    }

    #[test]
    fn rolls_back_missing_parents() -> Result<()> {
        let ws = Workspace::new();
        fs::create_dir(ws.0.join("keep"))?;
        let bytes = creates(&["keep/new/deep/file", "late"]);
        let log = RefCell::new(Vec::new());
        let result = ws.apply(&bytes, |event| {
            if event["outcome"] == "applying" {
                fs::write(ws.0.join("late"), b"external")?;
            }
            log.borrow_mut().push(event["outcome"].clone());
            Ok(())
        });
        assert!(result.is_err());
        assert_eq!(log.into_inner(), ["applying", "rolled_back"]);
        assert_eq!(fs::read_dir(ws.0.join("keep"))?.count(), 0);
        assert_eq!(fs::read(ws.0.join("late"))?, b"external");
        Ok(())
    }

    #[test]
    fn missing_parent_does_not_hide_a_missing_baseline() -> Result<()> {
        let ws = Workspace::new();
        let mut entries = ops();
        entries[0]["path"] = json!("new/file");
        entries[1]["path"] = json!("new/old");
        let bytes = frame(0, entries, b"secretupdated");
        assert!(ws.apply(&bytes, |_| panic!()).is_err());
        assert!(!ws.0.join("new").exists());
        ws.unchanged();
        Ok(())
    }

    #[test]
    fn parent_conflict_during_apply_preserves_external_entries() -> Result<()> {
        let ws = Workspace::new();
        let bytes = creates(&["added/file", "external/blocked/file"]);
        let result = ws.apply(&bytes, |event| {
            if event["outcome"] == "applying" {
                fs::create_dir(ws.0.join("external"))?;
                fs::write(ws.0.join("external/blocked"), b"host")?;
            }
            Ok(())
        });
        assert!(result.is_err());
        assert!(!ws.0.join("added").exists());
        assert_eq!(fs::read(ws.0.join("external/blocked"))?, b"host");
        Ok(())
    }

    /// `keep`, `keep/new` and `keep/new/deep` as `create_missing` would have recorded them.
    fn made(base: &Path) -> Result<Vec<Created<'static>>> {
        let root = platform::open_absolute_dir(base)?;
        let keep = root.child("keep")?;
        let new = keep.child("new")?;
        Ok(vec![
            Created { parent: root, name: "keep", #[cfg(windows)] path: base.join("keep") },
            Created { parent: keep, name: "new", #[cfg(windows)] path: base.join("keep/new") },
            Created { parent: new, name: "deep", #[cfg(windows)] path: base.join("keep/new/deep") },
        ])
    }

    #[test]
    fn take_back_removes_made_directories_deepest_first_and_reports_what_stays() -> Result<()> {
        let ws = Workspace::new();
        fs::create_dir_all(ws.0.join("keep/new/deep"))?;
        let mut targets = Vec::new();
        // Something left inside `deep` keeps it, and with it everything above it.
        fs::write(ws.0.join("keep/new/deep/left"), b"external")?;
        let detail = take_back(&made(&ws.0)?, &mut targets);
        for name in ["deep", "new", "keep"] {
            assert!(detail.contains(&format!("; rollback directory {name}: ")), "{detail}");
        }
        assert_eq!(fs::read(ws.0.join("keep/new/deep/left"))?, b"external");
        // With it gone, the same rollback takes all three back out: deepest first, since
        // any other order would leave `keep` behind with `new` still inside it.
        fs::remove_file(ws.0.join("keep/new/deep/left"))?;
        assert_eq!(take_back(&made(&ws.0)?, &mut targets), "");
        assert!(!ws.0.join("keep").exists());
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn a_directory_is_held_by_its_own_pin_not_by_the_pins_on_its_ancestors() -> Result<()> {
        // What `take_back` relies on: letting go of a directory's pin alone, under the pins
        // on everything above it, allows exactly that directory to go.
        let ws = Workspace::new();
        fs::create_dir_all(ws.0.join("a/b"))?;
        let mut pins = super::super::trial::pin_workspace(&ws.0.join("a/b"))?;
        assert!(fs::remove_dir(ws.0.join("a/b")).is_err());
        pins.truncate(pins.len() - 1);
        fs::remove_dir(ws.0.join("a/b"))?;
        assert!(fs::remove_dir(ws.0.join("a")).is_err());
        pins.truncate(pins.len() - 1);
        fs::remove_dir(ws.0.join("a"))?;
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn rejects_parent_link_inserted_after_validation() -> Result<()> {
        let ws = Workspace::new();
        let outside = Workspace::new();
        let bytes = creates(&["sub/nested/file"]);
        let result = ws.apply(&bytes, |event| {
            if event["outcome"] == "applying" {
                std::os::unix::fs::symlink(&outside.0, ws.0.join("sub"))?;
            }
            Ok(())
        });
        assert!(result.is_err());
        assert!(ws.0.join("sub").is_symlink());
        assert!(!outside.0.join("nested").exists());
        Ok(())
    }

    #[test]
    fn rejects_manifest_prefix_collisions() {
        for paths in [["a", "a/b"], ["DIR", "dir/x.txt"], ["a/b/c", "a/b"]] {
            assert!(parse(&creates(&paths)).is_err(), "{paths:?}");
        }
    }

    #[test]
    fn rejects_host_prefix_collisions() -> Result<()> {
        let ws = Workspace::new();
        let sub = ws.0.join("sub");
        fs::write(&sub, b"host")?;
        assert!(ws.apply(&creates(&["sub/a.txt"]), |_| panic!()).is_err());
        assert_eq!(fs::read(&sub)?, b"host");
        fs::remove_file(&sub)?;
        fs::create_dir(&sub)?;
        assert!(ws.apply(&creates(&["sub"]), |_| panic!()).is_err());
        assert!(sub.is_dir());
        Ok(())
    }

    #[test]
    fn applies_all_and_audits_only_hashes() -> Result<()> {
        assert_eq!(READY, b"snapshot ready v4\n");
        let ws = Workspace::new();
        let log = RefCell::new(Vec::new());
        assert_eq!(
            ws.apply(&batch(), |e| {
                log.borrow_mut().push(e);
                Ok(())
            })?,
            (0, &b"ok"[..])
        );
        assert_eq!(fs::read(ws.0.join("fresh"))?, b"secret");
        assert_eq!(fs::read(ws.0.join("old"))?, b"updated");
        assert!(!ws.0.join("remove").exists());
        assert_eq!(fs::read_dir(&ws.0)?.count(), 2);
        let records = log.into_inner();
        assert_eq!(records.len(), 2);
        for (event, outcome) in records.iter().zip(["applying", "applied"]) {
            assert_eq!(event["outcome"], outcome);
            assert_eq!(event["stage"], "export");
            assert_eq!(event["path_hashes"][0], digest(b"fresh"));
            for text in [
                "secret", "updated", "fresh", "original", "remove", "deleted",
            ] {
                assert!(!event.to_string().contains(text));
            }
        }
        Ok(())
    }
    #[test]
    fn go_v4_binary_vector() -> Result<()> {
        let manifest = br#"{"version":4,"ops":[{"op":"create","path":"dir.txt","new_sha256":"06eb7d6a69ee19e5fbdf749018d3d2abfa04bcbd1365db312eb86dc7169389b8","size":2},{"op":"modify","path":"dir/m","base_sha256":"ca978112ca1bbdcafac231b39a23dc4da786eff8147c4e72b9807785afee48bb","new_sha256":"3e23e8160039594a33894f6564e1b1348bbd7a0088d42c4acb73eeaed59c009d","size":1},{"op":"delete","path":"z","base_sha256":"cba06b5736faf67e54b07b561eae94395e774c517a7d910a54369e1263ccfbd4","size":0}]}"#;
        let bytes = [
            &[0u8; 4][..],
            &(manifest.len() as u32).to_le_bytes(),
            manifest,
            b"\x00\xffb\x02\0\0\0ok",
        ]
        .concat();
        let ws = Workspace::new();
        fs::create_dir(ws.0.join("dir"))?;
        fs::write(ws.0.join("dir/m"), b"a")?;
        fs::write(ws.0.join("z"), b"old")?;
        assert_eq!(ws.apply(&bytes, |_| Ok(()))?, (0, &b"ok"[..]));
        assert_eq!(fs::read(ws.0.join("dir.txt"))?, [0, 255]);
        assert_eq!(fs::read(ws.0.join("dir/m"))?, b"b");
        assert!(!ws.0.join("z").exists());
        Ok(())
    }
    #[test]
    fn output_and_total_limits() {
        let mut bytes = b"\x07\0\0\0\0\0\0\0\x01\0\x01\0".to_vec();
        bytes.resize(12 + OUTPUT + 1, 0);
        assert!(parse(&bytes).is_err());
        let payload = vec![0; TOTAL + 1];
        let hash = digest(&payload[..FILE]);
        let mut entries: Vec<_> = (0..4)
            .map(|i| json!({"op":"create","path":i.to_string(),"size":FILE,"new_sha256":hash}))
            .collect();
        entries.push(json!({"op":"create","path":"last","size":1,"new_sha256":digest(&[0])}));
        assert!(parse(&frame(0, entries, &payload)).is_err());
    }
    #[test]
    fn nonzero_returns_output_without_writes() -> Result<()> {
        let ws = Workspace::new();
        assert_eq!(
            ws.apply(b"\x07\0\0\0\0\0\0\0\x03\0\0\0err", |_| panic!())?,
            (7, &b"err"[..])
        );
        ws.unchanged();
        Ok(())
    }
    #[test]
    fn every_baseline_conflict_blocks_the_batch() -> Result<()> {
        for name in ["fresh", "old", "remove"] {
            let ws = Workspace::new();
            let path = ws.0.join(name);
            fs::write(&path, b"external")?;
            assert!(ws.apply(&batch(), |_| panic!()).is_err());
            assert_eq!(fs::read(&path)?, b"external");
            if name != "fresh" {
                fs::remove_file(&path)?;
                assert!(ws.apply(&batch(), |_| panic!()).is_err());
                assert!(!ws.0.join("fresh").exists());
            }
            if name != "old" {
                assert_eq!(fs::read(ws.0.join("old"))?, b"original");
            }
            if name != "remove" {
                assert_eq!(fs::read(ws.0.join("remove"))?, b"deleted");
            }
        }
        Ok(())
    }
    #[test]
    fn restrictions_block_whole_batch() -> Result<()> {
        assert!(require_write(Permissions::default()).is_err());
        assert!(
            require_write(Permissions {
                sandbox: crate::sandbox::SandboxPolicy::Off,
                write: Level::Allow,
                ..Default::default()
            })
            .is_err()
        );
        for level in ["ask", "deny"] {
            let ws = Workspace::new();
            fs::create_dir(ws.0.join(".lyon"))?;
            fs::write(
                rules::path(Some(&ws.0))?,
                json!({(level):["edit_file(remove)"]}).to_string(),
            )?;
            let err = ws.apply(&batch(), |_| panic!()).unwrap_err();
            assert!(err.to_string().contains("file policy"), "{err}");
            ws.unchanged();
        }
        Ok(())
    }
    #[test]
    fn rejects_unsafe_or_repeated_paths_and_bad_frames() {
        use std::ops::Add;
        for path in [
            "..",
            "a/./b",
            "../b",
            "a//b",
            "a/",
            "/a",
            "C:/a",
            "a\\b",
            "AUX.js",
            "com1",
            "lpt9.txt",
            "x:ads",
            "a. ",
            "a.",
            "a\n",
            ".lyonex-tmp/a",
            "x/.Env.local",
            "x/.GiT/y",
            "id_rsa",
            "secret.PEM",
            "OLD",
            &"a/".repeat(64).add("b"),
        ] {
            let mut entries = ops();
            entries[0]["path"] = json!(path);
            assert!(
                parse(&frame(0, entries, b"secretupdated")).is_err(),
                "{path}"
            );
        }
        let mut many = Vec::new();
        for n in 0..65 {
            many.push(
                json!({"op":"create","path":n.to_string(),"size":0,"new_sha256":digest(b"")}),
            );
        }
        assert!(parse(&frame(0, many, b"")).is_err());
        let mut big = ops();
        big[0]["size"] = json!(FILE + 1);
        assert!(parse(&frame(0, big, &vec![0; FILE + 1])).is_err());
        assert!(parse(&frame(0, ops(), b"wrong!updated")).is_err());
        let mut bytes = batch();
        for n in 0..bytes.len() {
            assert!(parse(&bytes[..n]).is_err());
        }
        bytes.push(0);
        assert!(parse(&bytes).is_err());
    }
    #[test]
    fn hardlinks_and_symlinks_refused() -> Result<()> {
        let ws = Workspace::new();
        fs::hard_link(ws.0.join("old"), ws.0.join("alias"))?;
        assert!(ws.apply(&batch(), |_| panic!()).is_err());
        fs::remove_file(ws.0.join("alias"))?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(&ws.0, ws.0.join("link"))?;
        #[cfg(windows)]
        if let Err(err) = std::os::windows::fs::symlink_dir(&ws.0, ws.0.join("link")) {
            if err.raw_os_error() == Some(1314) {
                return Ok(());
            }
            return Err(err.into());
        }
        let mut entries = ops();
        entries[0]["path"] = json!("link/fresh");
        assert!(
            ws.apply(&frame(0, entries, b"secretupdated"), |_| panic!())
                .is_err()
        );
        ws.unchanged();
        Ok(())
    }
    #[test]
    fn late_conflict_restores_modified_deleted_and_created_files() -> Result<()> {
        let ws = Workspace::new();
        let mut entries = ops();
        entries.push(json!({"op":"create","path":"late","size":0,"new_sha256":digest(b"")}));
        let log = RefCell::new(Vec::new());
        let bytes = frame(0, entries, b"secretupdated");
        let result = ws.apply(&bytes, |e| {
            if e["outcome"] == "applying" {
                fs::write(ws.0.join("late"), b"external")?;
            }
            log.borrow_mut().push(e["outcome"].clone());
            Ok(())
        });
        assert!(result.is_err());
        assert_eq!(log.into_inner(), [json!("applying"), json!("rolled_back")]);
        ws.unchanged();
        assert_eq!(fs::read(ws.0.join("late"))?, b"external");
        assert_eq!(fs::read_dir(&ws.0)?.count(), 3);
        Ok(())
    }
    #[test]
    fn failed_audit_distinguishes_pre_and_post_commit() -> Result<()> {
        let ws = Workspace::new();
        assert!(ws.apply(&batch(), |_| Err("no audit".into())).is_err());
        ws.unchanged();
        let err = ws
            .apply(&batch(), |e| {
                if e["outcome"] == "applied" {
                    Err("no audit".into())
                } else {
                    Ok(())
                }
            })
            .unwrap_err();
        assert!(err.to_string().contains("verify manually"));
        assert_eq!(fs::read(ws.0.join("fresh"))?, b"secret");
        Ok(())
    }
}
