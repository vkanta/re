//! A worker's git worktree: created by the parent, written by the worker, committed and
//! removed by the parent. The worker never runs git; its profile denies it the
//! repository's `.git`, so every git command here runs in the parent.
//!
//! The parent's git must trust nothing the worker wrote. A `.git` file the worker pointed
//! elsewhere would bring a config with `core.fsmonitor` or hooks that git runs
//! unconfined. So every command in the worktree names its git directory and work tree
//! explicitly, runs only while the `.git` file still reads as `git worktree add` wrote
//! it, and has fsmonitor, hooks and external diff turned off.
//! zwinger cannot protect that file: it refuses a deny inside a write grant, because the
//! worker could rename a directory above it.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use tokio::process::Command;

/// One worker's worktree and the branch it sits on.
#[derive(Debug)]
pub struct Worktree {
    pub repo: PathBuf,
    pub path: PathBuf,
    pub branch: String,
    pub base: String,
    /// The worktree's own git directory, as git created it.
    admin: PathBuf,
    /// The `.git` file's content as `git worktree add` wrote it.
    dotgit: String,
}

/// What the parent committed for a worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Committed {
    /// The new commit, or `None` when the worker changed nothing.
    pub sha: Option<String>,
    /// `git diff --stat` of that commit; empty when nothing changed.
    pub stat: String,
}

/// A worker name is part of a branch and a path: lowercase letters, digits and `-` only.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Config that keeps git from running anything on its own.
const HARDEN: &[&str] = &[
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "diff.external=",
    "-c",
    "diff.ignoreSubmodules=all",
    "-c",
    "status.submoduleSummary=false",
    "-c",
    "submodule.recurse=false",
    "-c",
    "protocol.file.allow=never",
];

/// The most entries (files, directories, links) the parent commits for one worker.
pub const MAX_FILES: u64 = 20_000;
/// The most bytes (apparent size, so a sparse file counts in full) the parent commits.
pub const MAX_BYTES: u64 = 256 * 1024 * 1024;
/// The longest one git command in the parent may take.
pub const GIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// Walk the worktree, without following symlinks, before git looks at it. Refused:
/// - a `.git` below `root` other than root's own: a nested repository carries a config the
///   worker wrote, and git would read it when it looks at that directory;
/// - a directory or entry the parent cannot read: what it holds cannot be checked;
/// - more than [`MAX_FILES`] entries or [`MAX_BYTES`] bytes.
fn scan(root: &Path) -> Result<()> {
    scan_within(root, MAX_FILES, MAX_BYTES)
}

fn scan_within(root: &Path, max_files: u64, max_bytes: u64) -> Result<()> {
    let (mut files, mut bytes) = (0u64, 0u64);
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let unreadable = || format!("worker: cannot read {} in the worktree", dir.display());
        for e in std::fs::read_dir(&dir).with_context(unreadable)? {
            let e = e.with_context(unreadable)?;
            let path = e.path();
            let own = dir == root && e.file_name() == ".git";
            if !own && is_git_name(&e.file_name()) {
                bail!("worker: nested git repository at {}", path.display());
            }
            let meta = std::fs::symlink_metadata(&path)
                .with_context(|| format!("worker: cannot read {}", path.display()))?;
            if own {
                continue;
            }
            // Every entry counts, directories too, so a tree of empty directories is bounded.
            files += 1;
            bytes = bytes.saturating_add(if meta.is_dir() { 0 } else { meta.len() });
            if files > max_files || bytes > max_bytes {
                bail!(
                    "worker: the worktree holds more than {max_files} entries or {max_bytes} bytes"
                );
            }
            if meta.is_dir() {
                stack.push(path);
            }
        }
    }
    Ok(())
}

/// The first line of `git ls-files -s` output that is a gitlink (mode 160000). The index is
/// read directly: `git diff` honours diff.ignoreSubmodules, which the hardening sets to all.
fn gitlink(staged: &str) -> Option<&str> {
    staged.lines().find(|l| l.starts_with("160000 "))
}

/// True for any name a case-insensitive file system, or HFS+ (which also drops some
/// invisible code points), would resolve to `.git`.
fn is_git_name(name: &std::ffi::OsStr) -> bool {
    const IGNORED: &[char] = &[
        '\u{200b}', '\u{200c}', '\u{200d}', '\u{200e}', '\u{200f}', '\u{202a}', '\u{202b}',
        '\u{202c}', '\u{202d}', '\u{202e}', '\u{206a}', '\u{206b}', '\u{206c}', '\u{206d}',
        '\u{206e}', '\u{206f}', '\u{feff}',
    ];
    let s: String = name
        .to_string_lossy()
        .chars()
        .filter(|c| !IGNORED.contains(c))
        .collect();
    s.eq_ignore_ascii_case(".git")
}

async fn git(dir: &Path, args: &[&str]) -> Result<String> {
    run_git(dir, &[], args).await
}

/// git with no user or system config (only the repository's own), the hardening above, and
/// [`GIT_TIMEOUT`]; killed when it runs over.
async fn run_git(dir: &Path, pre: &[&str], args: &[&str]) -> Result<String> {
    let run = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(HARDEN)
        .args(pre)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(GIT_TIMEOUT, run)
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "worker: git {} took longer than {} s",
                args.first().copied().unwrap_or(""),
                GIT_TIMEOUT.as_secs()
            )
        })?
        .context("worker: cannot run git")?;
    if !out.status.success() {
        bail!(
            "worker: git {} failed: {}",
            args.first().copied().unwrap_or(""),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// The repository's common `.git` directory (shared by all its worktrees), absolute.
pub async fn git_dir(repo: &Path) -> Result<PathBuf> {
    let d = git(
        repo,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .await?;
    Ok(PathBuf::from(d))
}

impl Worktree {
    /// Add a worktree for `name` at `parent/name` on a new branch `re-worker/<name>` from
    /// `base`. `parent` must lie outside the repository.
    pub async fn create(repo: &Path, parent: &Path, name: &str, base: &str) -> Result<Self> {
        if !valid_name(name) {
            bail!("worker: invalid name {name:?}");
        }
        let repo = repo.canonicalize().context("worker: repository")?;
        let parent = parent.canonicalize().context("worker: worktree parent")?;
        if parent.starts_with(&repo) {
            bail!("worker: worktrees must live outside the repository");
        }
        let base = git(
            &repo,
            &["rev-parse", "--verify", &format!("{base}^{{commit}}")],
        )
        .await?;
        let path = parent.join(name);
        let branch = format!("re-worker/{name}");
        let p = path.to_str().context("worker: path is not UTF-8")?;
        git(&repo, &["worktree", "add", "-q", "-b", &branch, p, &base]).await?;
        let dotgit = std::fs::read_to_string(path.join(".git")).context("worker: .git file")?;
        let admin = git(&path, &["rev-parse", "--absolute-git-dir"]).await?;
        Ok(Self {
            repo,
            path,
            branch,
            base,
            admin: PathBuf::from(admin),
            dotgit,
        })
    }

    /// git in the worktree, with its git directory and work tree named explicitly, and
    /// only while the `.git` file is still the one git wrote.
    async fn wt_git(&self, args: &[&str]) -> Result<String> {
        let dotgit = self.path.join(".git");
        let is_file = std::fs::symlink_metadata(&dotgit).is_ok_and(|m| m.is_file());
        if !is_file || std::fs::read_to_string(&dotgit).ok().as_ref() != Some(&self.dotgit) {
            bail!("worker: the worktree's .git was changed; refusing to run git in it");
        }
        let root = self.path.clone();
        let scanned = tokio::time::timeout(
            GIT_TIMEOUT,
            tokio::task::spawn_blocking(move || scan(&root)),
        )
        .await;
        let why = match scanned {
            Ok(Ok(Ok(()))) => None,
            Ok(Ok(Err(e))) => Some(format!("{e:#}")),
            Ok(Err(e)) => Some(format!("worker: the worktree scan failed: {e}")),
            Err(_) => Some("worker: the worktree scan took too long".into()),
        };
        if let Some(why) = why {
            bail!("{why}; refusing to run git in the worktree");
        }
        let dir = format!("--git-dir={}", self.admin.display());
        let tree = format!("--work-tree={}", self.path.display());
        // Attributes come from the base commit, so a .gitattributes the worker wrote cannot
        // name a filter driver.
        let attrs = format!("--attr-source={}", self.base);
        run_git(&self.path, &[&dir, &tree, &attrs], args).await
    }

    /// Commit everything the worker left in the worktree, as the parent. The commit carries
    /// a fixed worker identity and no signature: it is the worker's content, and nobody
    /// vouches for it until it is reviewed.
    pub async fn commit(&self, message: &str) -> Result<Committed> {
        self.wt_git(&["add", "-A"]).await?;
        // A gitlink (mode 160000) is a nested repository by another route; never commit one.
        let index = self.wt_git(&["ls-files", "-s"]).await?;
        if let Some(line) = gitlink(&index) {
            bail!("worker: refusing to commit a gitlink: {line}");
        }
        let staged = self.wt_git(&["diff", "--cached", "--name-only"]).await?;
        if staged.is_empty() {
            return Ok(Committed {
                sha: None,
                stat: String::new(),
            });
        }
        self.wt_git(&[
            "-c",
            "user.name=re worker",
            "-c",
            "user.email=re-worker@localhost.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "--no-verify",
            "-m",
            message,
        ])
        .await?;
        let sha = self.wt_git(&["rev-parse", "HEAD"]).await?;
        let stat = git(
            &self.repo,
            &[
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--stat",
                &self.base,
                &sha,
            ],
        )
        .await?;
        Ok(Committed {
            sha: Some(sha),
            stat,
        })
    }

    /// Remove the worktree. The branch stays when it holds a commit; a branch with no
    /// commit of its own is deleted too.
    pub async fn remove(&self, keep_branch: bool) -> Result<()> {
        let p = self.path.to_str().context("worker: path is not UTF-8")?;
        git(&self.repo, &["worktree", "remove", "--force", p]).await?;
        if !keep_branch {
            git(&self.repo, &["branch", "-q", "-D", &self.branch]).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "worktree_tests.rs"]
mod tests;
