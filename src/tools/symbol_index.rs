//! Worktree-keyed incremental symbol index for `grep_search(symbol: true)`.
//!
//! The index is keyed by the root directory's volume identity, refreshed with a
//! descriptor-safe metadata walk (`statat` without following links), and only opens
//! files whose metadata changed. Its size is bounded; when the bound is reached the
//! result is explicitly marked partial rather than silently falling back to a scan.

use super::*;

#[cfg(unix)]
mod imp {
    use super::*;
    use crate::platform::{dir_flags, file_flags, is_link_or_gone};
    use rustix::fs::{AtFlags, Mode, openat, statat};
    use rustix::io::Errno;
    use std::collections::{HashMap, HashSet};
    use std::os::unix::fs::MetadataExt;

    const MAX_INDEX_BYTES: usize = 16 * 1024 * 1024;
    pub(super) const MAX_INDEX_FILES: usize = 20_000;
    const MAX_INDEX_ROOTS: usize = 16;
    #[cfg(test)]
    pub(super) static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    #[cfg(test)]
    pub(super) static READ_COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    #[cfg(test)]
    pub(super) static FILE_LIMIT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(MAX_INDEX_FILES);

    #[derive(Clone, Copy, PartialEq, Eq)]
    struct Fingerprint {
        dev: u64,
        ino: u64,
        size: u64,
        mtime: i64,
        mtime_nsec: i64,
        ctime: i64,
        ctime_nsec: i64,
    }

    struct IndexedFile {
        fp: Fingerprint,
        lines: Vec<(usize, String)>,
        bytes: usize,
        unindexed: bool,
    }

    #[derive(Default)]
    struct RootIndex {
        files: HashMap<String, IndexedFile>,
        bytes: usize,
        partial: bool,
    }

    fn fingerprint(meta: &std::fs::Metadata) -> Fingerprint {
        Fingerprint {
            dev: meta.dev(),
            ino: meta.ino(),
            size: meta.size(),
            mtime: meta.mtime(),
            mtime_nsec: meta.mtime_nsec(),
            ctime: meta.ctime(),
            ctime_nsec: meta.ctime_nsec(),
        }
    }

    fn stat_fingerprint(dir: &Dir, name: &str) -> Option<(Fingerprint, bool)> {
        let stat = statat(dir.file(), name, AtFlags::SYMLINK_NOFOLLOW).ok()?;
        let regular = (stat.st_mode & 0o170000) == 0o100000;
        let single = stat.st_nlink == 1;
        Some((
            Fingerprint {
                dev: stat.st_dev as u64,
                ino: stat.st_ino as u64,
                size: stat.st_size as u64,
                mtime: stat.st_mtime as i64,
                mtime_nsec: stat.st_mtime_nsec as i64,
                ctime: stat.st_ctime as i64,
                ctime_nsec: stat.st_ctime_nsec as i64,
            },
            regular && single,
        ))
    }

    struct Sync<'a> {
        index: &'a mut RootIndex,
        seen: HashSet<String>,
        budget: Budget,
        skipped: usize,
        complete: bool,
    }

    impl<'a> Sync<'a> {
        fn visit(&mut self, dir: &Dir, prefix: &str, depth: usize) -> crate::Result<()> {
            if depth > DEPTH_LIMIT {
                return Err("search exceeds depth limit".into());
            }
            let names = match dir.entry_names() {
                Err(error) if depth > 0 && error.kind() == io::ErrorKind::PermissionDenied => {
                    self.budget.could_not_read(prefix);
                    return Ok(());
                }
                result => result?,
            };
            for name in names {
                if self.budget.stopped {
                    self.complete = false;
                    return Ok(());
                }
                let Some(name) = name.to_str() else { continue };
                if SKIPPED_NAMES.contains(&name) {
                    continue;
                }
                self.budget.entries += 1;
                if self.budget.entries > SCAN_LIMIT {
                    self.budget.stopped = true;
                    self.complete = false;
                    return Ok(());
                }
                let relative = format!("{prefix}{name}");
                match openat(dir.file(), name, dir_flags(), Mode::empty()) {
                    Ok(fd) => self.visit(&Dir::from(fd), &format!("{relative}/"), depth + 1)?,
                    Err(error) if error == Errno::NOTDIR => {
                        let Some((fp, safe)) = stat_fingerprint(dir, name) else {
                            continue;
                        };
                        if !safe {
                            continue;
                        }
                        self.file(dir, name, &relative, fp)?;
                    }
                    Err(error) if is_link_or_gone(&error) => (),
                    Err(error) if inaccessible(&error) => self.budget.could_not_read(&relative),
                    Err(error) => return Err(error.into()),
                }
            }
            Ok(())
        }

        fn file(&mut self, dir: &Dir, name: &str, relative: &str, fp: Fingerprint) -> crate::Result<()> {
            self.seen.insert(relative.to_owned());
            if let Some(existing) = self.index.files.get(relative) {
                if existing.fp == fp {
                    // Warm hit: no file descriptor opened, no contents rescanned.
                    return Ok(());
                }
            }
            #[cfg(test)]
            READ_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let fd = match openat(dir.file(), name, file_flags(), Mode::empty()) {
                Ok(fd) => fd,
                Err(error) if is_link_or_gone(&error) => return Ok(()),
                Err(error) if inaccessible(&error) => {
                    self.budget.could_not_read(relative);
                    return Ok(());
                }
                Err(error) => return Err(error.into()),
            };
            let file = File::from(fd);
            let meta = file.metadata()?;
            if fingerprint(&meta) != fp || !meta.is_file() || meta.nlink() != 1 {
                return Ok(());
            }
            let (bytes, over) = read_up_to(&file, WRITE_LIMIT)?;
            let mut lines = Vec::new();
            let mut bytes_used = 0usize;
            let mut unindexed = false;
            if over {
                self.skipped += 1;
            } else if !bytes.contains(&0) {
                if let Ok(text) = std::str::from_utf8(&bytes) {
                    for (number, line) in text.lines().enumerate() {
                        if line.is_empty()
                            || !line.chars().any(|c| c == '_' || c.is_alphanumeric())
                        {
                            continue;
                        }
                        bytes_used += line.len();
                        lines.push((number + 1, line.to_owned()));
                    }
                }
            }
            if let Some(old) = self.index.files.remove(relative) {
                self.index.bytes = self.index.bytes.saturating_sub(old.bytes);
            }
            if bytes_used > 0
                && (self.index.bytes + bytes_used > MAX_INDEX_BYTES
                    || self.index.files.len() >= {
                        #[cfg(test)]
                        { FILE_LIMIT.load(std::sync::atomic::Ordering::Relaxed) }
                        #[cfg(not(test))]
                        { MAX_INDEX_FILES }
                    })
            {
                self.index.partial = true;
                unindexed = true;
                lines.clear();
                bytes_used = 0;
            }
            self.index.bytes += bytes_used;
            self.index.files.insert(
                relative.to_owned(),
                IndexedFile { fp, lines, bytes: bytes_used, unindexed },
            );
            Ok(())
        }
    }

    static CACHE: std::sync::OnceLock<std::sync::Mutex<HashMap<(u64, u64), RootIndex>>> =
        std::sync::OnceLock::new();

    pub(super) fn search(
        tools: &Tools,
        query: &str,
        case_insensitive: bool,
    ) -> crate::Result<Option<String>> {
        let name = regex::escape(query);
        let pattern = format!(r"\b{name}\b");
        let decl = format!(
            r"^\s*(?:(?:pub(?:\([^)]*\))?|async|unsafe|export|default|static|abstract)\s+)*(?:fn|def|func(?:\s+\([^)]*\))?|class|struct|trait|interface|enum|type|function|const|let|var|mod)\s+{pattern}"
        );
        let decl = regex::RegexBuilder::new(&decl).case_insensitive(case_insensitive).build()?;
        let matcher = Matcher::new(&pattern, true, case_insensitive);
        let key = platform::file_key(tools.root.file())?;
        let mut cache = CACHE
            .get_or_init(|| std::sync::Mutex::new(HashMap::new()))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !cache.contains_key(&key) && cache.len() >= MAX_INDEX_ROOTS {
            if let Some(evict) = cache.keys().next().copied() {
                cache.remove(&evict);
            }
        }
        let index = cache.entry(key).or_default();
        index.partial = false;
        let mut sync = Sync {
            index,
            seen: HashSet::new(),
            budget: Budget::default(),
            skipped: 0,
            complete: true,
        };
        sync.visit(&tools.root, "", 0)?;
        if sync.complete {
            let seen = &sync.seen;
            let index = &mut *sync.index;
            index.files.retain(|path, _| seen.contains(path));
            index.bytes = index.files.values().map(|f| f.bytes).sum();
        }
        let index = &*sync.index;
        let partial = !sync.complete || index.partial || index.files.values().any(|f| f.unindexed);
        let mut paths: Vec<&String> = index.files.keys().collect();
        paths.sort();
        let mut declarations = Vec::new();
        let mut references = Vec::new();
        let mut omitted = 0usize;
        let mut budget = Budget { entries: sync.budget.entries, stopped: sync.budget.stopped, ..Budget::default() };
        budget.unreadable = sync.budget.unreadable;
        budget.examples = sync.budget.examples.clone();
        let spill = tools.spill_capture;
        let mut bytes_full = false;
        for path in paths {
            let entry = &index.files[path];
            for (number, line) in &entry.lines {
                if !matcher.is_match(line) {
                    continue;
                }
                let is_decl = decl.is_match(line);
                let hits = if is_decl { &mut declarations } else { &mut references };
                if bytes_full || (!spill && hits.len() == 40) {
                    omitted += 1;
                    continue;
                }
                let end = if spill { line.len() } else { line.floor_char_boundary(line.len().min(320)) };
                let excerpt = &line[..end];
                let suffix = if end < line.len() { "…" } else { "" };
                let hit = format!("{path}:{number}: {excerpt}{suffix}");
                if !spill && budget.bytes + hit.len() + 1 > OUTPUT_LIMIT - GREP_FOOTER_RESERVE {
                    omitted += 1;
                    continue;
                }
                budget.bytes += hit.len() + 1;
                bytes_full |= spill && budget.bytes > SPILL_LIMIT;
                hits.push(hit);
            }
        }
        let mut output = String::new();
        for (label, mut hits) in [("Likely declarations", declarations), ("References", references)] {
            if !hits.is_empty() {
                hits.sort();
                output.push_str(&format!("{label}:\n{}\n", hits.join("\n")));
            }
        }
        if omitted > 0 {
            output.push_str(&format!("[{omitted} more matches; narrow path]\n"));
        }
        if partial {
            output.push_str("[symbol index partial: worktree index bound or interrupted walk; narrow path]\n");
        }
        if sync.skipped > 0 {
            output.push_str(&format!(
                "[skipped {} files larger than {} MiB]\n",
                sync.skipped,
                WRITE_LIMIT / (1024 * 1024)
            ));
        }
        output.push_str(&budget.notes("pass \"path\" to search one directory"));
        Ok(Some(if output.is_empty() {
            "No matches.".to_owned()
        } else if spill {
            output
        } else {
            fit_output(output)
        }))
    }
}

#[cfg(not(unix))]
pub(super) fn search(
    _tools: &Tools,
    _query: &str,
    _case_insensitive: bool,
) -> crate::Result<Option<String>> {
    Ok(None)
}

#[cfg(unix)]
pub(super) fn search(
    tools: &Tools,
    query: &str,
    case_insensitive: bool,
) -> crate::Result<Option<String>> {
    imp::search(tools, query, case_insensitive)
}


#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    fn symbol(tools: &Tools, query: &str) -> String {
        tools.grep_search(query, None, false, false, true, false).unwrap()
    }

    #[tokio::test]
    async fn warm_symbol_queries_do_not_reopen_unchanged_files() {
        let _guard = imp::TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let dir = std::env::temp_dir().join(format!("lyon-symbol-index-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let tools = Tools::new(&dir, false, false).unwrap();
        let file = dir.join("lib.rs");
        std::fs::write(&file, "fn alpha() {}\nfn beta() { alpha(); }\n").unwrap();
        imp::READ_COUNT.store(0, Ordering::Relaxed);
        let first = symbol(&tools, "alpha");
        assert!(first.contains("Likely declarations:\nlib.rs:1: fn alpha() {}"), "{first}");
        let after_first = imp::READ_COUNT.load(Ordering::Relaxed);
        assert_eq!(after_first, 1);
        let second = symbol(&tools, "beta");
        assert!(second.contains("Likely declarations:\nlib.rs:2: fn beta()"), "{second}");
        assert_eq!(imp::READ_COUNT.load(Ordering::Relaxed), after_first, "warm query reopened file");

        // Same-size content change must invalidate the cached file.
        std::fs::write(&file, "fn gamma() {}\nfn beta() { gamma(); }\n").unwrap();
        let changed = symbol(&tools, "gamma");
        assert!(changed.contains("fn gamma() {}"), "{changed}");
        assert_eq!(imp::READ_COUNT.load(Ordering::Relaxed), after_first + 1);

        // Rename and delete invalidate old entries.
        std::fs::rename(file, dir.join("renamed.rs")).unwrap();
        let moved = symbol(&tools, "gamma");
        assert!(moved.contains("renamed.rs:1: fn gamma() {}"), "{moved}");
        assert!(!moved.contains("lib.rs:"), "{moved}");
        std::fs::remove_file(dir.join("renamed.rs")).unwrap();
        assert_eq!(symbol(&tools, "gamma"), "No matches.");

        // Symlinked files are skipped like the normal search walk.
        let outside = std::env::temp_dir().join(format!("lyon-symbol-outside-{}", std::process::id()));
        std::fs::create_dir_all(&outside).unwrap();
        let target = outside.join("other.rs");
        std::fs::write(&target, "fn hidden_symbol() {}\n").unwrap();
        std::os::unix::fs::symlink(&target, dir.join("link.rs")).unwrap();
        assert_eq!(symbol(&tools, "hidden_symbol"), "No matches.");

        // Ignored trees and multiply-linked files stay out of the index.
        std::fs::create_dir_all(dir.join("target")).unwrap();
        std::fs::write(dir.join("target/generated.rs"), "fn ignored_symbol() {}\n").unwrap();
        assert_eq!(symbol(&tools, "ignored_symbol"), "No matches.");
        std::fs::hard_link(&target, dir.join("copy.rs")).unwrap();
        assert_eq!(symbol(&tools, "hidden_symbol"), "No matches.");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[tokio::test]
    async fn symbol_index_reports_partial_results_at_bound() {
        let _guard = imp::TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let dir = std::env::temp_dir().join(format!("lyon-symbol-partial-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.rs"), "fn alpha() {}\n").unwrap();
        std::fs::write(dir.join("b.rs"), "fn alpha() {}\n").unwrap();
        let tools = Tools::new(&dir, false, false).unwrap();
        imp::FILE_LIMIT.store(1, Ordering::Relaxed);
        let out = symbol(&tools, "alpha");
        imp::FILE_LIMIT.store(imp::MAX_INDEX_FILES, Ordering::Relaxed);
        assert!(out.contains("symbol index partial"), "{out}");
        assert!(out.contains("Likely declarations:"), "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
