//! Workspace-confined tools for headless runs (`re exec`).
//!
//! [`Registry::confined`] offers only the built-ins it is given (none when the list is
//! empty) and checks every `path` argument before the tool runs: it must resolve, after
//! following symlinks, to a location inside the workspace root, and a file must be regular
//! and at most `READ_FILE_CAP_BYTES`. An OS sandbox is the outer layer; this is
//! re's own. The interactive registry ([`Registry::new`]) is unchanged.

use std::path::{Path, PathBuf};

use serde_json::Value;

use super::{READ_FILE_CAP_BYTES, Registry, resolve};

impl Registry {
    /// Registry for headless runs: only the built-ins named in `allow`, none when it is
    /// empty (unlike [`Registry::new`], where empty means all), with every path argument
    /// confined to `root`.
    pub fn confined(root: PathBuf, allow: &[String]) -> Self {
        let mut r = Self::new(root, allow);
        if allow.is_empty() {
            r.builtin_specs.clear();
        }
        r.confined = true;
        r
    }
}

/// Refuse a `path` argument that does not resolve inside `root`, or a file that is not
/// regular or is over the size cap. A path that does not exist yet (a `write` target) is
/// judged by its parent directory. "Not found" and "outside" share one message, so a
/// refusal does not reveal what exists outside the workspace.
pub(super) fn check(root: &Path, args: &Value) -> Result<(), String> {
    let Some(p) = args.get("path").and_then(Value::as_str) else {
        return Ok(());
    };
    let refuse = || format!("path is not inside the workspace: {p}");
    let root = root
        .canonicalize()
        .map_err(|e| format!("workspace root: {e}"))?;
    let full = resolve(&root, p);
    let canon = match full.canonicalize() {
        Ok(c) => c,
        Err(_) => {
            let (Some(parent), Some(name)) = (full.parent(), full.file_name()) else {
                return Err(refuse());
            };
            parent.canonicalize().map_err(|_| refuse())?.join(name)
        }
    };
    if !canon.starts_with(&root) {
        return Err(refuse());
    }
    match std::fs::metadata(&canon) {
        Ok(m) if m.is_dir() => Ok(()),
        Ok(m) if !m.is_file() => Err(format!("not a regular file: {p}")),
        Ok(m) if m.len() > READ_FILE_CAP_BYTES => Err(format!(
            "file is larger than {READ_FILE_CAP_BYTES} bytes: {p}"
        )),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Dirs {
        base: PathBuf,
        root: PathBuf,
        outside: PathBuf,
    }

    impl Drop for Dirs {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }

    /// A workspace with `a.txt` and `sub/b.txt`, and a sibling directory outside it
    /// holding `secret.txt`.
    fn dirs(tag: &str) -> Dirs {
        let base = std::env::temp_dir().join(format!("re-confine-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (root, outside) = (base.join("ws"), base.join("outside"));
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(root.join("a.txt"), "inside\n").unwrap();
        std::fs::write(root.join("sub/b.txt"), "inside too\n").unwrap();
        std::fs::write(outside.join("secret.txt"), "secret\n").unwrap();
        Dirs {
            base,
            root,
            outside,
        }
    }

    fn at(p: &str) -> Value {
        json!({ "path": p })
    }

    #[test]
    fn paths_inside_the_workspace_pass() {
        let d = dirs("inside");
        for p in [
            "a.txt",
            "sub/b.txt",
            "sub/../a.txt",
            "./sub",
            ".",
            "new-file.txt",
            "sub/new.txt",
        ] {
            assert_eq!(check(&d.root, &at(p)), Ok(()), "{p}");
        }
        let abs = d.root.join("a.txt");
        assert_eq!(check(&d.root, &at(abs.to_str().unwrap())), Ok(()));
        assert_eq!(
            check(&d.root, &json!({ "pattern": "x" })),
            Ok(()),
            "no path argument"
        );
    }

    #[test]
    fn absolute_and_dotdot_paths_outside_are_refused() {
        let d = dirs("escape");
        let secret = d.outside.join("secret.txt");
        for p in [
            secret.to_str().unwrap(),
            "../outside/secret.txt",
            "sub/../../outside",
            "/",
            "..",
        ] {
            let e = check(&d.root, &at(p)).unwrap_err();
            assert!(
                e.starts_with("path is not inside the workspace"),
                "{p}: {e}"
            );
        }
    }

    #[test]
    fn missing_and_existing_outside_paths_get_the_same_refusal() {
        let d = dirs("probe");
        let exists = check(&d.root, &at("../outside/secret.txt")).unwrap_err();
        let missing = check(&d.root, &at("../outside/nope/x.txt")).unwrap_err();
        assert_eq!(
            exists.replace("secret.txt", "X"),
            missing.replace("nope/x.txt", "X"),
            "a refusal must not tell an existing outside path from a missing one"
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_judged_by_their_target() {
        let d = dirs("symlink");
        std::os::unix::fs::symlink(d.outside.join("secret.txt"), d.root.join("out-file")).unwrap();
        std::os::unix::fs::symlink(&d.outside, d.root.join("out-dir")).unwrap();
        std::os::unix::fs::symlink(d.root.join("a.txt"), d.root.join("in-file")).unwrap();
        assert!(check(&d.root, &at("out-file")).is_err());
        assert!(check(&d.root, &at("out-dir/secret.txt")).is_err());
        assert!(
            check(&d.root, &at("out-dir/new.txt")).is_err(),
            "write through an escaping dir"
        );
        assert_eq!(check(&d.root, &at("in-file")), Ok(()));
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_workspace_root_still_works() {
        let d = dirs("rootlink");
        let link = d.base.join("ws-link");
        std::os::unix::fs::symlink(&d.root, &link).unwrap();
        assert_eq!(check(&link, &at("a.txt")), Ok(()));
        assert!(check(&link, &at("../outside/secret.txt")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn non_regular_files_are_refused() {
        let d = dirs("fifo");
        let fifo = d.root.join("pipe");
        let made = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(made.success());
        assert_eq!(
            check(&d.root, &at("pipe")).unwrap_err(),
            "not a regular file: pipe"
        );
        assert!(
            check(&d.root, &at("/dev/zero")).is_err(),
            "device outside the workspace"
        );
    }

    #[test]
    fn files_over_the_cap_are_refused_and_at_the_cap_pass() {
        let d = dirs("size");
        let f = std::fs::File::create(d.root.join("big.log")).unwrap();
        f.set_len(READ_FILE_CAP_BYTES + 1).unwrap();
        let e = check(&d.root, &at("big.log")).unwrap_err();
        assert!(e.contains("larger than"), "{e}");
        f.set_len(READ_FILE_CAP_BYTES).unwrap();
        assert_eq!(check(&d.root, &at("big.log")), Ok(()));
    }

    #[test]
    fn an_empty_allow_list_offers_no_tools() {
        let d = dirs("empty");
        assert!(
            Registry::confined(d.root.clone(), &[])
                .builtin_names()
                .is_empty()
        );
        assert!(
            !Registry::new(d.root.clone(), &[])
                .builtin_names()
                .is_empty(),
            "interactive default unchanged"
        );
        let only: Vec<String> = vec!["read".into(), "search".into()];
        assert_eq!(
            Registry::confined(d.root.clone(), &only).builtin_names(),
            ["search", "read"]
        );
    }

    #[tokio::test]
    async fn the_confined_registry_refuses_before_the_tool_runs() {
        let d = dirs("dispatch");
        let reg = Registry::confined(d.root.clone(), &["read".into(), "search".into()]);
        let o = reg.run("read", &at("../outside/secret.txt")).await;
        assert!(!o.ok && !o.output.contains("secret\n"), "{}", o.output);
        assert!(
            o.output.contains("not inside the workspace"),
            "{}",
            o.output
        );
        let o = reg
            .run(
                "search",
                &json!({ "pattern": "secret", "path": d.outside.to_str().unwrap() }),
            )
            .await;
        assert!(!o.ok, "{}", o.output);
        let o = reg
            .run("bash", &json!({ "command": "cat ../outside/secret.txt" }))
            .await;
        assert!(!o.ok && o.output.contains("not enabled"), "{}", o.output);
        let o = reg.run("read", &at("a.txt")).await;
        assert!(o.ok && o.output.contains("inside"), "{}", o.output);
        let o = reg.run("search", &json!({ "pattern": "inside" })).await;
        assert!(o.ok && !o.output.contains("secret"), "{}", o.output);
    }
}
