use super::{Tools, WRITE_LIMIT, read_up_to};
use crate::{
    Result,
    platform::{self, Dir, Refusal, Staged},
};
use std::{
    collections::{BTreeMap, HashSet},
    ffi::OsStr,
    fs::Permissions,
};

struct Change<'a> {
    path: &'a str,
    before: Option<(Vec<u8>, Permissions)>,
    after: Option<String>,
}

fn snapshot(dir: &Dir, name: &str) -> Result<Option<(Vec<u8>, Permissions)>> {
    let Some((file, mode)) = dir.open_file(name)? else {
        return Ok(None);
    };
    #[cfg(windows)]
    if mode.readonly() {
        return Err("cannot patch a read-only file".into());
    }
    let (bytes, over) = read_up_to(&file, WRITE_LIMIT)?;
    if over {
        return Err("file exceeds edit limit".into());
    }
    Ok(Some((bytes, mode)))
}

// Match each hunk against the untouched tail, never against an earlier replacement.
fn update(source: &str, mut lines: &[&str]) -> Result<String> {
    if lines.is_empty() {
        return Err("missing @@ hunk".into());
    }
    let newline = if source.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let original = source.lines().collect::<Vec<_>>();
    let mut rest = original.as_slice();
    let mut result = Vec::new();
    while let Some((&header, body)) = lines.split_first() {
        if header != "@@" && !header.starts_with("@@ ") {
            return Err("expected @@ hunk".into());
        }
        let end = body
            .iter()
            .position(|s| s.starts_with("@@"))
            .unwrap_or(body.len());
        let hunk;
        (hunk, lines) = body.split_at(end);
        let mut old = Vec::new();
        let mut new = Vec::new();
        for line in hunk {
            if let Some(text) = line.strip_prefix(' ') {
                old.push(text);
                new.push(text);
            } else if let Some(text) = line.strip_prefix('-') {
                old.push(text);
            } else if let Some(text) = line.strip_prefix('+') {
                new.push(text);
            } else {
                return Err("expected space, - or + in hunk".into());
            }
        }
        if old == new {
            return Err("empty or unchanged hunk".into());
        }
        let start = if old.is_empty() {
            if !rest.is_empty() {
                return Err("insertion requires context".into());
            }
            0
        } else {
            let mut matches = rest
                .windows(old.len())
                .enumerate()
                .filter(|(_, window)| *window == old);
            let (start, _) = matches.next().ok_or("hunk context not found")?;
            if matches.next().is_some() {
                return Err("ambiguous hunk context".into());
            }
            start
        };
        result.extend_from_slice(&rest[..start]);
        result.extend(new);
        rest = &rest[start + old.len()..];
    }
    result.extend_from_slice(rest);
    let mut text = result.join(newline);
    if !result.is_empty() && (source.is_empty() || source.ends_with('\n')) {
        text.push_str(newline);
    }
    Ok(text)
}

impl Tools {
    fn plan_patch<'a>(&self, patch: &'a str) -> Result<Vec<Change<'a>>> {
        if patch.len() > WRITE_LIMIT || patch.contains('\0') {
            return Err("invalid or oversized patch".into());
        }
        let lines = patch.lines().collect::<Vec<_>>();
        let ["*** Begin Patch", body @ .., "*** End Patch"] = lines.as_slice() else {
            return Err("expected *** Begin Patch and *** End Patch".into());
        };
        let mut body = body;
        let mut changes = Vec::new();
        let mut seen = HashSet::new();
        let mut total = 0;
        while let Some((&header, tail)) = body.split_first() {
            let (kind, path) = header.split_once(": ").ok_or("invalid file header")?;
            if path.starts_with('@')
                || path.contains(['\\', ':'])
                || path.split('/').any(|s| matches!(s, "" | "." | ".."))
                || !seen.insert(path)
            {
                return Err(format!("invalid or duplicate patch path: {path}").into());
            }
            let end = tail
                .iter()
                .position(|s| s.starts_with("*** "))
                .unwrap_or(tail.len());
            let lines;
            (lines, body) = tail.split_at(end);
            let before = match self.parent(path, false, false) {
                Ok((dir, name)) => snapshot(&dir, &name)?,
                Err(e) if platform::refusal(e.as_ref()) == Some(Refusal::Missing) => None,
                Err(e) => return Err(e),
            };
            let after = match (kind, &before) {
                ("*** Add File", None) => {
                    let mut text = String::new();
                    for line in lines {
                        text.push_str(line.strip_prefix('+').ok_or("expected + in Add File")?);
                        text.push('\n');
                    }
                    Some(text)
                }
                ("*** Update File", Some((bytes, _))) => Some(
                    update(std::str::from_utf8(bytes)?, lines)
                        .map_err(|e| format!("{path}: {e}"))?,
                ),
                ("*** Delete File", Some(_)) if lines.is_empty() => None,
                _ => {
                    return Err(
                        format!("invalid operation or unexpected file state: {header}").into(),
                    );
                }
            };
            total +=
                before.as_ref().map_or(0, |(b, _)| b.len()) + after.as_ref().map_or(0, String::len);
            if total > 16 * WRITE_LIMIT
                || after.as_ref().is_some_and(|text| text.len() > WRITE_LIMIT)
            {
                return Err("patch exceeds write limit".into());
            }
            changes.push(Change {
                path,
                before,
                after,
            });
        }
        if changes.is_empty() {
            return Err("empty patch".into());
        }
        for change in &changes {
            if change
                .path
                .match_indices('/')
                .any(|(i, _)| seen.contains(&change.path[..i]))
            {
                return Err("patch path is also a directory".into());
            }
        }
        Ok(changes)
    }

    #[cfg(test)]
    pub(super) fn apply_patch(&self, patch: &str) -> Result<String> {
        self.apply_patch_recording(patch).map(|(msg, _)| msg)
    }

    pub(super) fn apply_patch_recording(&self, patch: &str) -> Result<(String, Vec<super::FileChange>)> {
        let changes = self.plan_patch(patch)?;
        let mut created = Vec::new();
        let result = self.install(&changes, &mut created);
        if let Err(error) = result {
            let mut message = error.to_string();
            for (dir, name) in created.into_iter().rev() {
                if let Err(e) = dir.rmdir(name) {
                    message.push_str(&format!("; rollback directory {name}: {e}"));
                }
            }
            return Err(message.into());
        }
        let mut recorded = Vec::with_capacity(changes.len());
        for change in changes {
            let path = self.normalize_path(change.path)?;
            recorded.push(super::FileChange {
                path,
                before: change.before.map(|(bytes, _)| bytes),
                after: change.after.map(String::into_bytes),
            });
        }
        Ok((format!("Patch applied to {} file(s).", recorded.len()), recorded))
    }

    fn install<'a>(&self, changes: &[Change<'a>], created: &mut Vec<(Dir, &'a str)>) -> Result<()> {
        let mut targets = Vec::new();
        let mut dirs = BTreeMap::new();
        for change in changes {
            let (mut dir, mut parts, _) = self.locate(change.path, false)?;
            let name = parts.pop().ok_or("missing file name")?;
            for part in parts {
                dir = match dir.child(part) {
                    Ok(child) => child,
                    Err(e)
                        if change.before.is_none()
                            && platform::refusal(e.as_ref()) == Some(Refusal::Missing) =>
                    {
                        let parent = dir.reopen()?;
                        dir.mkdir(part)?;
                        created.push((parent, part));
                        dir.child(part)?
                    }
                    Err(e) => return Err(e),
                };
            }
            let key = dir.lock_key()?;
            dirs.entry(key).or_insert(dir);
            targets.push((key, name, change));
        }
        let _locks = dirs.values().map(Dir::lock).collect::<Result<Vec<_>>>()?;
        let mut batch = Vec::new();
        for (key, name, change) in targets {
            let dir = &dirs[&key];
            let mode = change.before.as_ref().map(|(_, mode)| mode.clone());
            let backup = change
                .before
                .as_ref()
                .map(|(bytes, _)| dir.stage(bytes, mode.clone()))
                .transpose()?;
            let replacement = change
                .after
                .as_ref()
                .map(|s| dir.stage(s.as_bytes(), mode))
                .transpose()?;
            batch.push(Entry {
                dir,
                name,
                change,
                backup,
                replacement,
            });
        }
        commit(&mut batch)
    }
}

struct Entry<'a> {
    dir: &'a Dir,
    name: &'a str,
    change: &'a Change<'a>,
    backup: Option<Staged<'a>>,
    replacement: Option<Staged<'a>>,
}

impl Entry<'_> {
    fn publish(&mut self) -> Result<()> {
        if snapshot(self.dir, self.name)? != self.change.before {
            return Err("file changed during patch".into());
        }
        match &mut self.replacement {
            Some(file) => file.publish(OsStr::new(self.name), self.backup.is_some()),
            None => self.dir.remove(self.name),
        }
    }

    fn restore(&mut self) -> Result<()> {
        let current = snapshot(self.dir, self.name)?;
        if current.as_ref().map(|(b, _)| b.as_slice())
            != self.change.after.as_deref().map(str::as_bytes)
        {
            return Err("file changed during rollback".into());
        }
        match &mut self.backup {
            Some(file) => file.publish(OsStr::new(self.name), self.replacement.is_some()),
            None => self.dir.remove(self.name),
        }
    }
}

fn commit(batch: &mut [Entry<'_>]) -> Result<()> {
    for index in 0..batch.len() {
        if let Err(error) = batch[index].publish() {
            let mut message = format!("{}: {error}", batch[index].change.path);
            for entry in batch[..index].iter_mut().rev() {
                if let Err(e) = entry.restore() {
                    message.push_str(&format!("; rollback failed for {}: {e}", entry.change.path));
                    if let Some(backup) = entry.backup.take() {
                        message.push_str(&format!("; backup retained as {}", backup.keep()));
                    }
                }
            }
            return Err(message.into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::PathBuf};

    struct Root(PathBuf);

    impl Root {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "lyon-patch-{}-{}",
                std::process::id(),
                platform::serial()
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
        fn tools(&self) -> Tools {
            Tools::new(&self.0, true, false).unwrap()
        }
    }
    impl Drop for Root {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const PATCH: &str = "*** Begin Patch\n*** Add File: nested/new\n+hello\n+world\n*** Update File: a\n@@\n first\n-old\n+new\n@@\n-last\n+end\n*** Delete File: b\n*** End Patch\n";

    #[test]
    fn multiple_files_hunks_and_line_endings() {
        let root = Root::new();
        fs::write(root.0.join("a"), "first\r\nold\r\ngap\r\nlast").unwrap();
        fs::write(root.0.join("b"), "obsolete").unwrap();
        root.tools().apply_patch(PATCH).unwrap();
        assert_eq!(
            fs::read(root.0.join("nested/new")).unwrap(),
            b"hello\nworld\n"
        );
        assert_eq!(
            fs::read(root.0.join("a")).unwrap(),
            b"first\r\nnew\r\ngap\r\nend"
        );
        assert!(!root.0.join("b").exists());
    }

    #[test]
    fn validation_leaves_no_files_or_directories() {
        let root = Root::new();
        fs::write(root.0.join("a"), "same\nsame\n").unwrap();
        let tools = root.tools();
        for bad in [
            "*** Delete File: missing",
            "*** Add File: a\n+overwrite",
            "*** Update File: a\n@@\n-same\n+x",
            "*** Update File: a\n@@\n-other\n+x",
            "*** Add File: bad\nmissing plus",
            "*** Delete File: a\n*** Delete File: a",
            "*** Add File: ../x",
            "*** Add File: @extra/x",
            "*** Delete File: /x",
            "*** Add File: C:/x",
            "*** Add File: ..\\x",
            "*** Add File: sub",
        ] {
            let patch = format!("*** Begin Patch\n*** Add File: sub/new\n+x\n{bad}\n*** End Patch");
            assert!(tools.apply_patch(&patch).is_err(), "{patch}");
            assert_eq!(fs::read(root.0.join("a")).unwrap(), b"same\nsame\n");
            assert_eq!(fs::read_dir(&root.0).unwrap().count(), 1);
        }
    }

    #[test]
    fn late_conflict_rolls_back_add_update_and_delete() {
        let root = Root::new();
        let tools = root.tools();
        fs::write(root.0.join("a"), "first\nold\nlast\n").unwrap();
        fs::write(root.0.join("b"), "obsolete").unwrap();
        fs::create_dir(root.0.join("nested")).unwrap();
        let patch = PATCH.replace(
            "*** End Patch",
            "*** Add File: conflict\n+ours\n*** End Patch",
        );
        let changes = tools.plan_patch(&patch).unwrap();
        fs::write(root.0.join("conflict"), "theirs").unwrap();
        let error = tools.install(&changes, &mut Vec::new()).unwrap_err();
        assert!(error.to_string().contains("file changed during patch"));
        assert_eq!(fs::read(root.0.join("a")).unwrap(), b"first\nold\nlast\n");
        assert_eq!(fs::read(root.0.join("b")).unwrap(), b"obsolete");
        assert_eq!(fs::read(root.0.join("conflict")).unwrap(), b"theirs");
        assert_eq!(fs::read_dir(root.0.join("nested")).unwrap().count(), 0);
        assert_eq!(fs::read_dir(&root.0).unwrap().count(), 4);
    }

    #[test]
    fn rejects_links() {
        let root = Root::new();
        let outside = Root::new();
        let file = outside.0.join("data");
        fs::write(&file, "secret").unwrap();
        fs::hard_link(&file, root.0.join("hard")).unwrap();
        let tools = root.tools();
        assert!(
            tools
                .apply_patch("*** Begin Patch\n*** Delete File: hard\n*** End Patch")
                .is_err()
        );
        assert!(root.0.join("hard").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(&outside.0, root.0.join("link")).unwrap();
            symlink(&file, root.0.join("soft")).unwrap();
            assert!(
                tools
                    .apply_patch("*** Begin Patch\n*** Delete File: soft\n*** End Patch")
                    .is_err()
            );
            assert!(
                tools
                    .apply_patch("*** Begin Patch\n*** Add File: link/new\n+x\n*** End Patch")
                    .is_err()
            );
            assert!(!outside.0.join("new").exists());
        }
        assert_eq!(fs::read(file).unwrap(), b"secret");
    }
}
