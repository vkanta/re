use super::*;

fn spec<'a>(wt: &'a Path, git: &'a Path) -> ProfileSpec<'a> {
    ProfileSpec {
        worktree: wt,
        git_dir: git,
        reads: vec![PathBuf::from("/opt/re/bin/re")],
        out: Path::new("/w/out1"),
        deny: vec![],
    }
}

#[test]
fn the_worktree_and_the_output_dir_are_the_only_write_grants_and_there_is_no_network() {
    let text = render(&spec(Path::new("/w/wt1"), Path::new("/w/main/.git"))).unwrap();
    assert!(
        text.contains("write: [\"/w/wt1\", \"/w/out1\", \"/dev/null\"]\n"),
        "{text}"
    );
    assert!(text.contains("read: [\"/opt/re/bin/re\"]\n"), "{text}");
    assert!(
        text.contains("\"~/Library/Keychains\", \"/w/main/.git\"]"),
        "{text}"
    );
    assert!(text.ends_with("network:\n  mode: none\n"), "{text}");
    assert!(
        !text.contains("allow"),
        "no network grant of any kind: {text}"
    );
    assert!(
        text.contains("read_if_present: [\"/usr\", \"/bin\", \"/sbin\", \"/lib\""),
        "{text}"
    );
    assert!(
        text.contains("deny_read: [\"~/.ssh\", \"~/.aws\""),
        "{text}"
    );
    assert_eq!(text.matches("write:").count(), 1);
}

#[test]
fn a_path_cannot_add_a_key_or_a_grant() {
    let evil = Path::new("/w/x\", \"/Users\"]\nwrite: [\"/");
    let text = render(&spec(evil, Path::new("/w/.git")))
        .unwrap_err()
        .to_string();
    assert!(text.contains("control character"), "{text}");
    let quoted = Path::new("/w/x\", \"/Users");
    let text = render(&spec(quoted, Path::new("/w/.git"))).unwrap();
    assert!(
        text.contains(r#"write: ["/w/x\", \"/Users", "/w/out1", "/dev/null"]"#),
        "{text}"
    );
}

#[test]
fn relative_and_non_utf8_paths_are_refused() {
    let e = render(&spec(Path::new("wt"), Path::new("/w/.git"))).unwrap_err();
    assert!(e.to_string().contains("not absolute"), "{e}");
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let bad = Path::new(std::ffi::OsStr::from_bytes(b"/w/\xff"));
        let e = render(&spec(bad, Path::new("/w/.git"))).unwrap_err();
        assert!(e.to_string().contains("not UTF-8"), "{e}");
    }
}

fn check_json(result: &str, refusal: &str, allowed: bool) -> Check {
    let refusal = if refusal.is_empty() {
        "null".into()
    } else {
        format!("\"{refusal}\"")
    };
    let json = format!(
        "{{\"schema\":\"zwinger-check/1\",\"result\":\"{result}\",\"exit\":0,\"refusal\":{refusal},\
         \"summary\":\"s\",\"requires\":[{{\"access\":\"write\",\"path\":\"/w\",\"allowed\":{allowed},\
         \"reason\":\"no grant\"}}]}}"
    );
    serde_json::from_str(&json).unwrap()
}

#[test]
fn the_check_passes_only_when_confined_and_every_require_is_granted() {
    assert!(check_json("ok", "", true).verdict().is_ok());
    let e = check_json("unmet", "", false)
        .verdict()
        .unwrap_err()
        .to_string();
    assert!(e.contains("write /w: no grant"), "{e}");
    let e = check_json("refused", "no seatbelt", true)
        .verdict()
        .unwrap_err()
        .to_string();
    assert!(e.contains("no seatbelt"), "{e}");
    let e = check_json("ok", "", false)
        .verdict()
        .unwrap_err()
        .to_string();
    assert!(
        e.contains("does not grant"),
        "an ok result with an unmet require is not ok: {e}"
    );
    let mut other = check_json("ok", "", true);
    other.schema = "zwinger-check/2".into();
    assert!(other.verdict().is_err(), "an unknown schema is not trusted");
}

#[test]
fn a_profile_file_is_never_overwritten() {
    let dir = std::env::temp_dir().join(format!("re-profile-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let p = write(&dir, "name: a\n").unwrap();
    assert!(write(&dir, "name: b\n").is_err());
    assert_eq!(std::fs::read_to_string(p).unwrap(), "name: a\n");
    std::fs::remove_dir_all(&dir).ok();
}

/// Against the real zwinger (macOS): `RE_TEST_ZWINGER=/path/to/zwinger cargo test -- --ignored`.
#[tokio::test]
#[ignore = "needs zwinger; set RE_TEST_ZWINGER"]
async fn zwinger_accepts_the_profile_and_grants_only_the_worktree() {
    let zw = PathBuf::from(std::env::var("RE_TEST_ZWINGER").expect("RE_TEST_ZWINGER"));
    let base = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("re-zw-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let (wt, git, prof) = (base.join("wt"), base.join("main/.git"), base.join("prof"));
    let out = base.join("out");
    for d in [&wt, &git, &prof, &out] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::write(git.join("config"), "[core]\n").unwrap();
    // zwinger refuses a grant on a path that does not exist, so the reads must be real.
    let mut s = spec(&wt, &git);
    s.reads = vec![prof.clone()];
    s.out = &out;
    let text = render(&s).unwrap();
    let path = write(&prof, &text).unwrap();
    let w = |p: &Path| format!("write:{}", p.display());
    let ok = check(&zw, &path, &[w(&wt), w(&out)]).await.unwrap();
    assert!(ok.verdict().is_ok(), "{ok:?}");
    let main = check(&zw, &path, &[w(&base.join("main"))]).await.unwrap();
    assert!(
        main.verdict().is_err(),
        "the main checkout must not be writable: {main:?}"
    );
    let ssh = check(&zw, &path, &["read:~/.ssh".to_string()])
        .await
        .unwrap();
    assert!(
        ssh.verdict().is_err(),
        "~/.ssh must not be readable: {ssh:?}"
    );
    let git_w = check(&zw, &path, &[w(&git)]).await.unwrap();
    assert!(
        git_w.verdict().is_err(),
        ".git must not be writable: {git_w:?}"
    );
    let git_r = check(
        &zw,
        &path,
        &[format!("read:{}", git.join("config").display())],
    )
    .await
    .unwrap();
    assert!(
        git_r.verdict().is_err(),
        ".git/config must not be readable: {git_r:?}"
    );
    std::fs::remove_dir_all(&base).ok();
}

#[test]
fn secrets_are_denied() {
    let mut s = spec(Path::new("/w/wt1"), Path::new("/w/main/.git"));
    s.deny = vec![PathBuf::from("/etc/re/token")];
    let text = render(&s).unwrap();
    let deny = text.lines().find(|l| l.starts_with("deny_read:")).unwrap();
    assert!(
        deny.ends_with("\"/w/main/.git\", \"/etc/re/token\"]"),
        "{deny}"
    );
}
