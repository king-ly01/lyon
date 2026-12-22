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

pub(crate) fn create(root: &Path, count: usize) -> Result<Vec<Tree>> {
    at_main_worktree(root)?;
    config_is_safe(root)?;
    if !git(root, &["status", "--porcelain", "--untracked-files=all"])?.is_empty() {
        return Err("writable delegation requires a clean Git repository".into());
    }
    let base = git(root, &["rev-parse", "--verify", "HEAD"])?;
    let temp = std::env::temp_dir().canonicalize()?;
    temp.to_str().ok_or("temporary directory must be UTF-8")?;
    if temp.starts_with(root) {
        return Err("temporary worktrees must be outside the workspace".into());
    }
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
                "HEAD",
                "--",
            ],
        )?;
        paths.extend(files.lines().map(str::to_owned));
        let stat = git(
            &self.path,
            &[
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--stat",
                "HEAD",
                "--",
            ],
        )?;
        Ok(format!(
            "branch: {}\nworktree: {}\nfiles:\n{files}git diff --stat:\n{stat}\n{text}",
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
