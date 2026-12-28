use super::{GIT_TIMEOUT, at_main_worktree, config_is_safe, hardened_git};
use crate::Result;
use std::{
    path::{Path, PathBuf},
    hash::{BuildHasher, RandomState},
    time::SystemTime,
};

pub(crate) struct Tree {
    root: PathBuf,
    path: PathBuf,
    branch: String,
    base: String,
    checked_out: bool,
    keep: bool,
}

fn git(root: &Path, args: &[&str]) -> Result<String> {
    let run = hardened_git(root, args, false, Some(GIT_TIMEOUT))?;
    if !run.status.success() {
        return Err(format!("git {} failed", args[0]).into());
    }
    Ok(run.text())
}

/// A temporary worktree must not sit inside the workspace it serves. Both sides are
/// resolved here, so a workspace reached through a symlink or `..` is still recognised.
fn outside_workspace(root: &Path, temp: &Path) -> Result<()> {
    let root = root.canonicalize()?;
    let temp = temp.canonicalize()?;
    if temp.starts_with(&root) {
        return Err("temporary worktrees must be outside the workspace".into());
    }
    Ok(())
}

pub(crate) fn create(root: &Path, count: usize) -> Result<Vec<Tree>> {
    at_main_worktree(root)?;
    config_is_safe(root)?;
    if !git(root, &["status", "--porcelain", "--untracked-files=all"])?.is_empty() {
        return Err("writable delegation requires a clean Git repository".into());
    }
    let base = git(root, &["rev-parse", "--verify", "HEAD"])?;
    let temp = std::env::temp_dir().canonicalize()?;
    temp.to_str().ok_or("temporary directory must be UTF-8")?;
    outside_workspace(root, &temp)?;
    let run = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)?
        .as_nanos();
    let mut trees = Vec::new();
    let names = RandomState::new();
    for i in 1..=count {
        let branch = format!("lyon-{run}-{}", names.hash_one(i));
        let path = temp.join(&branch);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700)
            .create(&path)?;
        #[cfg(windows)]
        std::fs::create_dir(&path)?;
        if let Err(error) = git(root, &["branch", "--no-track", &branch, base.trim()]) {
            let _ = std::fs::remove_dir(&path);
            return Err(error);
        }
        let mut tree = Tree {
            root: root.to_owned(),
            path,
            branch,
            base: base.trim().to_owned(),
            checked_out: false,
            keep: false,
        };
        git(root, &["worktree", "add", tree.location(), &tree.branch])?;
        tree.checked_out = true;
        trees.push(tree);
    }
    Ok(trees)
}

impl Tree {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
    pub(crate) fn branch(&self) -> &str {
        &self.branch
    }
    fn location(&self) -> &str {
        self.path
            .to_str()
            .expect("validated UTF-8 temporary directory")
    }
    pub(crate) fn keep(mut self) {
        self.keep = true;
    }
    pub(crate) fn report(&self, text: &str, paths: &mut Vec<String>) -> Result<String> {
        git(&self.path, &["add", "--intent-to-add", "--all", "--", "."])?;
        let files = git(
            &self.path,
            &[
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--name-only",
                "-z",
                &self.base,
                "--",
            ],
        )?;
        let mut listing = String::new();
        for path in files.split_terminator('\0') {
            paths.push(path.to_owned());
            if path.chars().any(char::is_control) {
                listing.push_str(&format!("{path:?}"));
            } else {
                listing.push_str(path);
            }
            listing.push('\n');
        }
        let stat = git(
            &self.path,
            &[
                "-c",
                "core.quotePath=false",
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--stat",
                &self.base,
                "--",
            ],
        )?;
        Ok(format!(
            "branch: {}\nworktree: {}\nfiles:\n{listing}git diff --stat:\n{stat}\n{text}",
            self.branch,
            self.location()
        ))
    }
    pub(crate) fn is_confirmed_clean(&self) -> bool {
        let Ok(status) = git(&self.path, &["status", "--porcelain", "--untracked-files=all"])
        else {
            return false;
        };
        if !status.trim().is_empty() {
            return false;
        }
        let Ok(ahead) = git(&self.path, &["rev-list", "--count", "HEAD", "--not", &self.base])
        else {
            return false;
        };
        ahead.trim() == "0"
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        if !self.keep && (!self.checked_out || self.is_confirmed_clean()) {
            let _ = git(
                &self.root,
                &["worktree", "remove", "--force", "--force", self.location()],
            );
            let _ = std::fs::remove_dir_all(&self.path);
            let _ = git(&self.root, &["branch", "-D", "--", &self.branch]);
        }
    }
}

#[cfg(test)]
#[test]
fn report_includes_committed_and_pending_unicode_paths() -> Result<()> {
    use std::fs;
    let root = std::env::temp_dir().join(format!("lyon-report-{}", std::process::id()));
    fs::create_dir(&root)?;
    git(&root, &["init"])?;
    let commit = || {
        git(
            &root,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=test@example.org",
                "commit",
                "--allow-empty",
                "-m",
                "fixture",
            ],
        )
    };
    commit()?;
    let tree = Tree {
        root: root.clone(),
        path: root.clone(),
        branch: "fixture".into(),
        base: git(&root, &["rev-parse", "HEAD"])?.trim().to_owned(),
        checked_out: true,
        keep: true,
    };
    fs::write(root.join("提交.txt"), "one\n")?;
    git(&root, &["add", "提交.txt"])?;
    commit()?;
    fs::write(root.join("待处理 文件.txt"), "two\n")?;
    let mut paths = Vec::new();
    let report = tree.report("done", &mut paths);
    fs::remove_dir_all(root)?;
    let report = report?;
    paths.sort();
    assert_eq!(paths, ["待处理 文件.txt", "提交.txt"]);
    let (files, stat) = report.split_once("git diff --stat:").unwrap();
    for path in paths {
        assert!(files.lines().any(|line| line == path));
        assert!(stat.contains(&path));
    }
    Ok(())
}

#[cfg(test)]
#[cfg(unix)]
#[test]
fn workspace_reached_by_another_path_is_still_the_workspace() -> Result<()> {
    use std::fs;
    let scratch = std::env::temp_dir().join(format!("lyon-outside-{}", std::process::id()));
    fs::create_dir(&scratch)?;
    let root = scratch.join("project");
    fs::create_dir_all(root.join("nested/tmp"))?;
    let alias = scratch.join("alias");
    std::os::unix::fs::symlink(&root, &alias)?;
    let inside = root.join("nested/tmp");
    let elsewhere = scratch.join("elsewhere");
    fs::create_dir(&elsewhere)?;
    let refused = "temporary worktrees must be outside the workspace";
    let (symlinked, dotted, outside) = (
        outside_workspace(&alias, &inside),
        outside_workspace(&root.join("nested/.."), &inside),
        outside_workspace(&alias, &elsewhere),
    );
    fs::remove_dir_all(&scratch)?;
    for result in [symlinked, dotted] {
        assert_eq!(result.unwrap_err().to_string(), refused);
    }
    outside
}
