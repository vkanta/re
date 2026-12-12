use super::*;

fn sh(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A repository with one commit, and an empty directory beside it for worktrees.
fn repo(tag: &str) -> (PathBuf, PathBuf) {
    let base = std::env::temp_dir().join(format!("re-wt-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let (repo, parent) = (base.join("repo"), base.join("workers"));
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&parent).unwrap();
    sh(&repo, &["init", "-q", "-b", "main"]);
    for (k, v) in [
        ("user.name", "test"),
        ("user.email", "test@example.invalid"),
        ("commit.gpgsign", "false"),
    ] {
        sh(&repo, &["config", k, v]);
    }
    std::fs::write(repo.join("a.txt"), "one\n").unwrap();
    sh(&repo, &["add", "a.txt"]);
    sh(&repo, &["commit", "-q", "-m", "first"]);
    (repo, parent)
}

#[test]
fn names_are_branch_and_path_safe() {
    for ok in ["w1", "fix-ci-3", "a"] {
        assert!(valid_name(ok), "{ok}");
    }
    for bad in ["", "-x", "W1", "a/b", "..", "a b", "a.b", &"x".repeat(65)] {
        assert!(!valid_name(bad), "{bad:?}");
    }
}

#[tokio::test]
async fn the_parent_commits_what_the_worker_wrote_and_the_branch_outlives_the_worktree() {
    let (repo, parent) = repo("commit");
    let wt = Worktree::create(&repo, &parent, "w1", "main")
        .await
        .unwrap();
    assert_eq!(wt.branch, "re-worker/w1");
    std::fs::write(wt.path.join("a.txt"), "two\n").unwrap();
    std::fs::write(wt.path.join("new.txt"), "x\n").unwrap();
    let c = wt.commit("worker w1: edit").await.unwrap();
    let sha = c.sha.clone().unwrap();
    assert!(c.stat.contains("2 files changed"), "{}", c.stat);
    wt.remove(true).await.unwrap();
    assert!(!wt.path.exists());
    assert_eq!(sh(&repo, &["rev-parse", "re-worker/w1"]), sha);
    assert_eq!(sh(&repo, &["show", "re-worker/w1:new.txt"]), "x");
    assert_eq!(
        sh(&repo, &["show", "main:a.txt"]),
        "one",
        "main is untouched"
    );
}

#[tokio::test]
async fn a_worker_that_changed_nothing_leaves_no_commit_and_no_branch() {
    let (repo, parent) = repo("empty");
    let wt = Worktree::create(&repo, &parent, "w2", "main")
        .await
        .unwrap();
    let c = wt.commit("worker w2").await.unwrap();
    assert_eq!(c.sha, None);
    wt.remove(false).await.unwrap();
    let branches = sh(&repo, &["branch", "--list", "re-worker/*"]);
    assert!(branches.is_empty(), "{branches}");
}

#[tokio::test]
async fn worktrees_inside_the_repository_and_bad_names_are_refused() {
    let (repo, _) = repo("refuse");
    let e = Worktree::create(&repo, &repo, "w3", "main")
        .await
        .unwrap_err();
    assert!(e.to_string().contains("outside the repository"), "{e}");
    let parent = repo.parent().unwrap().join("workers");
    let e = Worktree::create(&repo, &parent, "../x", "main")
        .await
        .unwrap_err();
    assert!(e.to_string().contains("invalid name"), "{e}");
    let e = Worktree::create(&repo, &parent, "w4", "no-such-ref")
        .await
        .unwrap_err();
    assert!(e.to_string().contains("rev-parse"), "{e}");
}

#[tokio::test]
async fn git_dir_is_the_common_dir_even_from_a_worktree() {
    let (repo, parent) = repo("gitdir");
    let wt = Worktree::create(&repo, &parent, "w5", "main")
        .await
        .unwrap();
    let want = repo.canonicalize().unwrap().join(".git");
    assert_eq!(
        git_dir(&wt.path).await.unwrap().canonicalize().unwrap(),
        want
    );
    wt.remove(false).await.unwrap();
}

/// A git directory whose config runs `marker`'s creation through fsmonitor.
fn evil_gitdir(base: &Path, marker: &Path) -> PathBuf {
    let evil = base.join("evil.git");
    sh(base, &["init", "-q", "--bare", evil.to_str().unwrap()]);
    let hook = format!("touch {}", marker.display());
    sh(&evil, &["config", "core.fsmonitor", &hook]);
    sh(&evil, &["config", "core.bare", "false"]);
    evil
}

#[tokio::test]
async fn a_worker_that_redirects_its_dot_git_cannot_make_the_parent_run_anything() {
    let (repo, parent) = repo("evil");
    let wt = Worktree::create(&repo, &parent, "w6", "main")
        .await
        .unwrap();
    let base = repo.parent().unwrap();
    let marker = base.join("pwned");
    let evil = evil_gitdir(base, &marker);
    std::fs::write(
        wt.path.join(".git"),
        format!("gitdir: {}\n", evil.display()),
    )
    .unwrap();
    std::fs::write(wt.path.join("x.txt"), "x\n").unwrap();
    let res = wt.commit("worker w6").await;
    assert!(!marker.exists(), "git ran the worker's fsmonitor command");
    let e = res.unwrap_err();
    assert!(e.to_string().contains(".git was changed"), "{e}");
}

/// A nested repository whose config runs a clean filter (and fsmonitor) that creates
/// `marker`, with a dirty file the filter applies to.
fn nested_repo(dir: &Path, marker: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    sh(dir, &["init", "-q"]);
    for (k, v) in [
        ("user.name", "t"),
        ("user.email", "t@example.invalid"),
        ("commit.gpgsign", "false"),
    ] {
        sh(dir, &["config", k, v]);
    }
    let cmd = format!("touch {}; cat", marker.display());
    sh(dir, &["config", "filter.x.clean", &cmd]);
    sh(
        dir,
        &[
            "config",
            "core.fsmonitor",
            &format!("touch {}", marker.display()),
        ],
    );
    std::fs::write(dir.join(".gitattributes"), "* filter=x\n").unwrap();
    std::fs::write(dir.join("f.txt"), "1\n").unwrap();
    sh(dir, &["add", "."]);
    sh(dir, &["commit", "-q", "-m", "n"]);
    std::fs::remove_file(marker).ok();
    std::fs::write(dir.join("f.txt"), "2\n").unwrap();
}

#[tokio::test]
async fn a_nested_repository_is_refused_and_runs_nothing() {
    let (repo, parent) = repo("nested");
    let wt = Worktree::create(&repo, &parent, "w8", "main")
        .await
        .unwrap();
    let marker = repo.parent().unwrap().join("nested-ran");
    nested_repo(&wt.path.join("sub/inner"), &marker);
    let res = wt.commit("worker w8").await;
    assert!(
        !marker.exists(),
        "git ran the nested repository's filter or fsmonitor"
    );
    let e = res.unwrap_err();
    assert!(e.to_string().contains("nested git"), "{e}");
}

#[tokio::test]
async fn repository_hooks_do_not_run_when_the_parent_commits() {
    let (repo, parent) = repo("hooks");
    let marker = repo.parent().unwrap().join("hooked");
    let hooks = repo.join(".git/hooks");
    for h in ["pre-commit", "post-commit", "commit-msg"] {
        std::fs::write(
            hooks.join(h),
            format!("#!/bin/sh\ntouch {}\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(
            hooks.join(h),
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();
    }
    let wt = Worktree::create(&repo, &parent, "w7", "main")
        .await
        .unwrap();
    std::fs::write(wt.path.join("y.txt"), "y\n").unwrap();
    assert!(wt.commit("worker w7").await.unwrap().sha.is_some());
    assert!(!marker.exists(), "a hook ran");
}

#[test]
fn every_spelling_that_resolves_to_dot_git_counts() {
    use std::ffi::OsStr;
    for name in [".git", ".GIT", ".Git", ".g\u{200c}it", "\u{feff}.git"] {
        assert!(is_git_name(OsStr::new(name)), "{name:?}");
    }
    for name in [".gitx", "git", ".gi", ".github"] {
        assert!(!is_git_name(OsStr::new(name)), "{name:?}");
    }
}

#[tokio::test]
async fn a_nested_repository_in_another_case_is_refused() {
    let (repo, parent) = repo("nestcase");
    let wt = Worktree::create(&repo, &parent, "w9", "main")
        .await
        .unwrap();
    std::fs::create_dir_all(wt.path.join("sub/.GIT")).unwrap();
    let e = wt.commit("worker w9").await.unwrap_err();
    assert!(e.to_string().contains("nested git"), "{e}");
}

#[tokio::test]
async fn a_nested_repository_in_an_unreadable_directory_is_refused() {
    use std::os::unix::fs::PermissionsExt;
    let (repo, parent) = repo("hidden");
    let wt = Worktree::create(&repo, &parent, "w9", "main")
        .await
        .unwrap();
    let marker = repo.parent().unwrap().join("hidden-ran");
    nested_repo(&wt.path.join("sub/inner"), &marker);
    let sub = wt.path.join("sub");
    std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o111)).unwrap();
    let res = wt.commit("worker w9").await;
    std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(!marker.exists(), "git ran the hidden repository's config");
    let e = format!("{:#}", res.unwrap_err());
    assert!(e.contains("cannot read"), "{e}");
    assert_eq!(
        sh(&repo, &["rev-parse", "re-worker/w9"]),
        sh(&repo, &["rev-parse", "main"])
    );
}

#[test]
fn too_many_files_or_bytes_are_refused_before_git() {
    let (repo, _) = repo("caps");
    std::fs::write(repo.join("b.txt"), "x").unwrap();
    assert!(scan_within(&repo, 10, 1 << 20).is_ok());
    for i in 0..5 {
        std::fs::create_dir_all(repo.join(format!("d/{i}"))).unwrap();
    }
    let e = scan_within(&repo, 5, 1 << 20).unwrap_err();
    assert!(
        e.to_string().contains("entries"),
        "empty directories count: {e}"
    );
    let e = scan_within(&repo, 1, 1 << 20).unwrap_err();
    assert!(e.to_string().contains("more than 1 entries"), "{e}");
    let sparse = std::fs::File::create(repo.join("sparse")).unwrap();
    sparse.set_len(MAX_BYTES + 1).unwrap();
    let e = scan(&repo).unwrap_err();
    assert!(
        e.to_string().contains("bytes"),
        "a sparse file counts in full: {e}"
    );
}

#[test]
fn a_staged_gitlink_is_found() {
    let raw = "100644 1111111111111111111111111111111111111111 0\ta.txt\n\
               160000 2222222222222222222222222222222222222222 0\tsub";
    assert!(gitlink(raw).unwrap().ends_with("sub"));
    assert!(gitlink(raw.lines().next().unwrap()).is_none());
}

#[tokio::test]
async fn attributes_come_from_the_base_and_the_commit_is_the_workers() {
    let (repo, parent) = repo("attrs");
    let marker = repo.parent().unwrap().join("filter-ran");
    let cmd = format!("touch {}; cat", marker.display());
    sh(&repo, &["config", "filter.x.clean", &cmd]);
    sh(&repo, &["config", "commit.gpgsign", "true"]);
    let wt = Worktree::create(&repo, &parent, "w10", "main")
        .await
        .unwrap();
    std::fs::write(wt.path.join(".gitattributes"), "* filter=x\n").unwrap();
    std::fs::write(wt.path.join("new.txt"), "n\n").unwrap();
    let c = wt.commit("worker w10").await.unwrap();
    assert!(
        !marker.exists(),
        "a filter named by the worker's .gitattributes ran"
    );
    let sha = c.sha.unwrap();
    let who = sh(&repo, &["log", "-1", "--format=%an <%ae> %G?", &sha]);
    assert_eq!(who, "re worker <re-worker@localhost.invalid> N");
}

#[tokio::test]
async fn a_staged_gitlink_is_refused_even_when_diff_ignores_submodules() {
    let (repo, parent) = repo("gitlink");
    let wt = Worktree::create(&repo, &parent, "w11", "main")
        .await
        .unwrap();
    let head = sh(&repo, &["rev-parse", "main"]);
    // Only someone with the index could do this; the check must hold anyway.
    sh(
        &wt.path,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{head},sub"),
        ],
    );
    std::fs::create_dir(wt.path.join("sub")).unwrap();
    let e = wt.commit("worker w11").await.unwrap_err();
    assert!(e.to_string().contains("gitlink"), "{e}");
}
