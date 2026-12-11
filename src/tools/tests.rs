//! Tests for the built-in tools (dispatch, file ops, bash, web_fetch guards, LSP sync).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;

use super::lsp_report::{LSP_REPORT_MAX, format_lsp_errors, snapshot_mtimes};
use super::*;

    #[test]
    fn manifests_and_sources_are_watched_for_bash_edits() {
        for f in ["go.mod", "go.sum", "Cargo.toml", "pyproject.toml", "tsconfig.json", "a/b.go", "x.py", "y.ts"] {
            assert!(super::lsp_report::is_lsp_watched(std::path::Path::new(f)), "{f}");
        }
        for f in ["notes.txt", "README.md", "image.png"] {
            assert!(!super::lsp_report::is_lsp_watched(std::path::Path::new(f)), "{f}");
        }
    }

    /// Unique temp directory that removes itself on drop (no `tempfile` dependency).
    fn tmpdir(tag: &str) -> ManualDir {
        let d = std::env::temp_dir().join(format!(
            "re-tests-{tag}-{:?}-{}",
            std::time::SystemTime::now(),
            std::process::id()
        ));
        std::fs::create_dir_all(&d).unwrap();
        ManualDir { path: d }
    }

    struct ManualDir {
        path: PathBuf,
    }
    impl Drop for ManualDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[tokio::test]
    async fn write_then_edit_with_diff() {
        let dir = tmpdir("we");
        let reg = Registry::new(
            dir.path.clone(),
            &[
                "search".into(),
                "read".into(),
                "write".into(),
                "edit".into(),
            ],
        );

        let o = reg
            .run(
                "write",
                &json!({"path":"a.txt","content":"one\ntwo\nthree\n"}),
            )
            .await;
        assert!(o.ok, "{:?}", o.output);

        // unique fragment edit → diff with -two +TWO
        let o = reg
            .run(
                "edit",
                &json!({"path":"a.txt","old_string":"one\ntwo\n","new_string":"one\nTWO\n"}),
            )
            .await;
        assert!(o.ok, "{:?}", o.output);
        let d = o.diff.unwrap();
        assert!(d.contains("-two") && d.contains("+TWO"), "{d}");

        // non-unique without replace_all → error with count
        let o = reg
            .run("write", &json!({"path":"b.txt","content":"x\ny\nx\n"}))
            .await;
        assert!(o.ok);
        let o = reg
            .run(
                "edit",
                &json!({"path":"b.txt","old_string":"x","new_string":"z"}),
            )
            .await;
        assert!(!o.ok, "expected error: {}", o.output);
        assert!(o.output.contains("2 times"), "{}", o.output);

        // replace_all works
        let o = reg
            .run(
                "edit",
                &json!({"path":"b.txt","old_string":"x","new_string":"z","replace_all":true}),
            )
            .await;
        assert!(o.ok, "{}", o.output);

        // missing file → error mentions read
        let o = reg
            .run(
                "edit",
                &json!({"path":"nope.txt","old_string":"a","new_string":"b"}),
            )
            .await;
        assert!(!o.ok && o.output.contains("cannot read"), "{}", o.output);
    }

    #[tokio::test]
    async fn search_finds_and_respects_max() {
        let dir = tmpdir("se");
        std::fs::write(
            dir.path.join("src.rs"),
            "fn alpha() {}\nlet beta = 1;\n// gamma comment\n",
        )
        .unwrap();
        let reg = Registry::new(dir.path.clone(), &["search".into()]);
        let o = reg.run("search", &json!({"pattern":"(alpha|beta)"})).await;
        assert!(o.ok, "{}", o.output);
        assert!(
            o.output.contains("src.rs:1:") && o.output.contains("src.rs:2:"),
            "{}",
            o.output
        );
        let o = reg
            .run("search", &json!({"pattern":"[a-z]+","max_results":1}))
            .await;
        assert!(o.ok);
        assert!(o.output.contains("more matches not shown"), "{}", o.output);
        // invalid regex is a clean error
        let o = reg.run("search", &json!({"pattern":"("})).await;
        assert!(!o.ok && o.output.contains("invalid regex"), "{}", o.output);
    }

    #[tokio::test]
    async fn read_range_and_binary() {
        let dir = tmpdir("rd");
        std::fs::write(
            dir.path.join("f.txt"),
            (1..=10).map(|i| format!("line{i}\n")).collect::<String>(),
        )
        .unwrap();
        std::fs::write(dir.path.join("bin.dat"), [0u8, 1, 2, 3]).unwrap();
        let reg = Registry::new(dir.path.clone(), &["read".into()]);

        let o = reg
            .run("read", &json!({"path":"f.txt","start_line":4,"end_line":6}))
            .await;
        assert!(o.ok, "{}", o.output);
        for i in 4..=6 {
            assert!(
                o.output.contains(&format!("{:>6}  line{i}", i)),
                "{}",
                o.output
            );
        }
        assert!(!o.output.contains("line7"), "{}", o.output);
        assert!(
            o.output.contains("[showing lines 4-6 of 10]"),
            "{}",
            o.output
        );

        let o = reg.run("read", &json!({"path":"bin.dat"})).await;
        assert!(
            !o.ok && o.output.contains("not a text file"),
            "{}",
            o.output
        );

        let o = reg.run("read", &json!({"path":"missing.txt"})).await;
        assert!(!o.ok, "expected error for missing file");
    }

    #[tokio::test]
    async fn bash_runs_and_reports_exit_codes() {
        let dir = tmpdir("sh");
        std::fs::write(dir.path.join("marker.txt"), "m\n").unwrap();
        let reg = Registry::new(dir.path.clone(), &["bash".into()]);

        // success: exit code, stdout captured; cwd is the workspace root
        let o = reg
            .run("bash", &json!({"command":"echo hello && cat marker.txt"}))
            .await;
        assert!(o.ok, "{}", o.output);
        assert!(
            o.output.contains("exit code: 0")
                && o.output.contains("hello")
                && o.output.contains('m'),
            "{}",
            o.output
        );

        // non-zero exit is reported with stderr and marked failed
        let o = reg
            .run("bash", &json!({"command":"echo boom >&2; exit 3"}))
            .await;
        assert!(!o.ok, "{}", o.output);
        assert!(
            o.output.contains("exit code: 3") && o.output.contains("boom"),
            "{}",
            o.output
        );

        // missing argument → clean error
        let o = reg.run("bash", &json!({})).await;
        assert!(!o.ok && o.output.contains("command"), "{}", o.output);
    }

    #[tokio::test]
    async fn bash_timeout_kills_and_allowlist_enforced() {
        let dir = tmpdir("sh2");
        let reg = Registry::new(dir.path.clone(), &["bash".into()]);

        // timeout kills the child well before `sleep 5` finishes
        let t0 = std::time::Instant::now();
        let o = reg
            .run("bash", &json!({"command":"sleep 5","timeout":1}))
            .await;
        assert!(
            t0.elapsed().as_secs() < 4,
            "timeout did not kill the process"
        );
        assert!(!o.ok && o.output.contains("timed out"), "{}", o.output);

        // a tool that exists but is not in allow_tools is refused at dispatch
        let reg2 = Registry::new(dir.path.clone(), &["read".into()]);
        let o = reg2.run("bash", &json!({"command":"echo hi"})).await;
        assert!(!o.ok && o.output.contains("not enabled"), "{}", o.output);
    }

    #[test]
    fn allow_list_accepts_the_old_web_search_name_and_reports_unknowns() {
        let dir = tmpdir("alias");
        let allow: Vec<String> = ["read", "web_search", "bogus"].map(String::from).to_vec();
        let reg = Registry::new(dir.path.clone(), &allow);
        assert_eq!(reg.builtin_names(), ["read", "web_fetch"], "old name enables the renamed tool");
        assert_eq!(Registry::unknown_allowed(&allow), ["bogus"]);
        assert!(Registry::unknown_allowed(&["web_fetch".into(), "bash".into()]).is_empty());
    }

    /// `re init --upgrade` migration: renamed entries are canonicalized, duplicates that only
    /// collapse after a rename are dropped, built-ins added since the file was generated (e.g.
    /// `task`) are appended, and an already-current list yields no changes at all.
    #[test]
    fn upgrade_allow_tools_migrates_old_configs_and_is_idempotent() {
        let old: Vec<String> = ["search", "web_search", "read"].map(String::from).to_vec();
        let (new, changes) = super::upgrade_allow_tools(&old);
        assert!(changes.iter().any(|c| c.contains("renamed `web_search`")), "{changes:?}");
        assert!(changes.iter().any(|c| c == "added `task`"), "{changes:?}");
        assert_eq!(&new[..3], ["search", "web_fetch", "read"], "order preserved, rename in place");
        for builtin in Registry::new(std::env::temp_dir(), &[]).builtin_names() {
            assert!(new.contains(&builtin), "`{builtin}` must be present after upgrade");
        }

        // Idempotent: a second pass changes nothing.
        let (again, changes2) = super::upgrade_allow_tools(&new);
        assert_eq!(again, new);
        assert!(changes2.is_empty(), "{changes2:?}");

        // A rename that collides with an entry already listed drops the duplicate.
        let dup: Vec<String> = ["web_search", "web_fetch"].map(String::from).to_vec();
        let (new, changes) = super::upgrade_allow_tools(&dup);
        assert_eq!(new.iter().filter(|t| *t == "web_fetch").count(), 1);
        assert!(changes.iter().any(|c| c.contains("dropped duplicate")), "{changes:?}");
    }

    #[tokio::test]
    async fn web_fetch_refused_when_not_allowed() {
        let dir = tmpdir("ws");
        let reg = Registry::new(dir.path.clone(), &["read".into()]);
        let o = reg.run("web_fetch", &json!({"query":"rust"})).await;
        assert!(!o.ok && o.output.contains("not enabled"), "{}", o.output);
    }

    #[tokio::test]
    async fn web_fetch_empty_query_rejected() {
        let dir = tmpdir("wse");
        let reg = Registry::new(dir.path.clone(), &["web_fetch".into()]);
        let o = reg.run("web_fetch", &json!({"query":"  "})).await;
        assert!(!o.ok && o.output.contains("empty"), "{}", o.output);
    }

    #[tokio::test]
    async fn web_fetch_url_refuses_local_and_both_args() {
        let dir = tmpdir("wsu");
        let reg = Registry::new(dir.path.clone(), &["web_fetch".into()]);
        let o = reg.run("web_fetch", &json!({"url":"http://127.0.0.1:1/"})).await;
        assert!(!o.ok && o.output.contains("non-public"), "{}", o.output);
        let o = reg.run("web_fetch", &json!({"url":"http://localhost/"})).await;
        assert!(!o.ok && o.output.contains("non-public"), "{}", o.output);
        let o = reg.run("web_fetch", &json!({"url":"ftp://x/"})).await;
        assert!(!o.ok && o.output.contains("only http"), "{}", o.output);
        let o = reg.run("web_fetch", &json!({"url":"https://a.com","query":"x"})).await;
        assert!(!o.ok && o.output.contains("exactly one"), "{}", o.output);
    }

    #[tokio::test]
    async fn curl_get_reports_http_error_status() {
        let dir = tmpdir("wsc");
        let reg = Registry::new(dir.path.clone(), &["web_fetch".into()]);
        // 404 from httpbin's canonical error endpoint; must surface as an HTTP error, not a body
        let e = reg.curl_get("https://httpbingo.org/status/404").await.unwrap_err();
        assert!(e.to_string().contains("HTTP 404"), "{e:#}");
    }

    #[tokio::test]
    async fn curl_get_unreachable_host_errors() {
        let dir = tmpdir("wsu");
        let reg = Registry::new(dir.path.clone(), &["web_fetch".into()]);
        let e = reg.curl_get("http://127.0.0.1:9/").await.unwrap_err(); // port 9 (discard), refused
        assert!(e.to_string().contains("curl exit"), "{e:#}");
    }

    #[tokio::test]
    #[ignore = "live network — run with `cargo test -- --ignored`"]
    async fn web_fetch_live_returns_results() {
        let dir = tmpdir("wsl");
        let reg = Registry::new(dir.path.clone(), &["web_fetch".into()]);
        let o = reg
            .run("web_fetch", &json!({"query":"rust programming language"}))
            .await;
        assert!(o.ok, "{}", o.output);
        assert!(o.output.contains("http"), "{}", o.output);
        eprintln!("---- live output ----\n{}", o.output);
    }

    #[test]
    fn snapshot_mtimes_captures_source_files_and_skips_heavy_dirs() {
        let dir = std::env::temp_dir().join("re-test-snapshot-mtimes");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::create_dir_all(dir.join("target")).unwrap();
        std::fs::create_dir_all(dir.join("vendor/x")).unwrap();
        std::fs::write(dir.join("vendor/x/v.go"), "package x").unwrap();
        std::fs::write(dir.join("src/a.rs"), "fn main() {}").unwrap();
        std::fs::write(dir.join("notes.txt"), "ignored").unwrap();
        std::fs::write(dir.join("target/b.rs"), "not scanned").unwrap();

        let snap = snapshot_mtimes(&dir);
        assert!(snap.contains_key(&dir.join("src/a.rs")), "rs file captured");
        assert!(!snap.contains_key(&dir.join("notes.txt")), "non-source skipped");
        assert!(
            !snap.keys().any(|p| p.starts_with(dir.join("target"))),
            "target/ skipped"
        );
        assert!(!snap.contains_key(&dir.join("vendor/x/v.go")), "vendor/ skipped");

        // Modify the file: a fresh snapshot must differ (mtime changed or file replaced).
        std::fs::write(dir.join("src/a.rs"), "fn main() { let x = 1; }").unwrap();
        let snap2 = snapshot_mtimes(&dir);
        assert_ne!(
            snap.get(&dir.join("src/a.rs")),
            snap2.get(&dir.join("src/a.rs")),
            "mtime change detected"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn bash_edits_reach_the_language_server() {
        // Regression for the sed/edit-outside-tools gap: a bash command that rewrites a .rs
        // file must notify the LSP manager even though no write/edit tool ran. Uses the same
        // fake python server as tests/test_lsp.rs (pushes one diagnostic per didOpen).
        let py = std::env::var_os("PATH")
            .and_then(|paths| {
                ["python3", "python"]
                    .iter()
                    .flat_map(|name| std::env::split_paths(&paths).map(move |d| d.join(name)))
                    .find(|p| p.is_file())
            });
        let Some(py) = py else {
            eprintln!("skipping bash_edits_reach_the_language_server: no python3");
            return;
        };

        let dir = std::env::temp_dir().join("re-test-bash-lsp");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Fake server: answers initialize, pushes one diagnostic per didOpen. The frame
        // separators are built from chr() so no escape sequences can be mangled by tooling.
        let script = dir.join("fake_ls.py");
        std::fs::write(
            &script,
            r#"
import json, sys
CRLF = bytes([13, 10])

def read_msg():
    h = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line or line.strip() == b"":
            break
        k, _, v = line.decode().partition(":")
        h[k.strip().lower()] = v.strip()
    n = int(h.get("content-length", "0"))
    return json.loads(sys.stdin.buffer.read(n)) if n else None

def send(m):
    b = json.dumps(m).encode()
    sys.stdout.buffer.write(b"Content-Length: " + str(len(b)).encode() + CRLF + CRLF + b)
    sys.stdout.buffer.flush()

while True:
    m = read_msg()
    if m is None:
        break
    if m.get("method") == "initialize":
        send({"jsonrpc": "2.0", "id": m["id"], "result": {"capabilities": {}}})
    elif m.get("method") == "textDocument/didOpen":
        uri = m["params"]["textDocument"]["uri"]
        send({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics",
              "params": {"uri": uri, "diagnostics": [{"message": "x", "severity": 1,
                "range": {"start": {"line": 0, "character": 0},
                          "end": {"line": 0, "character": 1}}}]}})
    elif "id" in m:
        send({"jsonrpc": "2.0", "id": m["id"], "result": None})
"#,
        )
        .unwrap();

        let mut cmds = std::collections::BTreeMap::new();
        cmds.insert(
            "rs".to_string(),
            crate::config::LspServerCmd {
                command: py.to_str().unwrap().to_string(),
                args: vec![script.to_string_lossy().into_owned()],
            },
        );
        let cfg = crate::config::LspConfig { enabled: true, commands: cmds };
        let mgr = std::sync::Arc::new(crate::lsp::LspManager::new(cfg, dir.clone()));

        // Registry wired to the manager (same construction the TUI uses).
        let mut reg = crate::tools::Registry::new(dir.clone(), &[]);
        reg.set_lsp(Some(mgr.clone()));

        // First touch via write tool: starts the server and gives it a document to track.
        let f = dir.join("sample.rs");
        let w = reg
            .run(
                "write",
                &serde_json::json!({ "path": f.to_str().unwrap(), "content": "fn main() {}
" }),
            )
            .await;
        assert!(w.ok, "write tool failed: {}", w.output);

        // Wait for the fake server to come up and publish its first diagnostic.
        let mut started = false;
        for _ in 0..50 {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            if mgr.status().await.iter().any(|(_n, alive, e, _w)| *alive && (*e + _w) >= 1) {
                started = true;
                break;
            }
        }
        assert!(started, "fake server never reported after write tool: {:?}", mgr.status().await);

        // Now edit the SAME file via bash (redirect) with DIFFERENT content — no write/edit
        // tool involved. Size changes too, so the stamp comparison is unambiguous.
        let before = snapshot_mtimes(&dir);
        let out = reg
            .run(
                "bash",
                &serde_json::json!({ "command": format!("echo 'fn main() {{ println!(\"via bash\"); }}' > {}", f.display()) }),
            )
            .await;
        assert!(out.ok, "bash call failed: {}", out.output);

        // The bash path must have detected the mtime change and notified the manager.
        let after = snapshot_mtimes(&dir);
        let changed: Vec<(&std::path::PathBuf, &(u64, u64))> = after
            .iter()
            .filter(|(p, m)| match before.get(p.as_path()) {
                Some(b) => *b != **m, // filter yields &&(K,V): deref both sides
                None => true,
            })
            .collect();
        assert!(
            !changed.is_empty(),
            "bash edit of a source file must be detected by the mtime snapshot"
        );

        // The bash edit must have re-synced the file: confirm the server is still alive and
        // reporting (a regression here means notify_lsp_bash_edits never fired).
        for _ in 0..50 {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            let st = mgr.status().await;
            if st.iter().any(|(_n, alive, e, _w)| *alive && (*e + _w) >= 1) {
                let _ = std::fs::remove_dir_all(&dir);
                return;
            }
        }
        panic!("bash-edited file never reached the language server");
    }

    #[tokio::test]
    async fn deleted_files_clear_language_server_diagnostics() {
        // Regression for the sed/edit-outside-tools gap: a bash command that rewrites a .rs
        // file must notify the LSP manager even though no write/edit tool ran. Uses the same
        // fake python server as tests/test_lsp.rs (pushes one diagnostic per didOpen).
        let py = std::env::var_os("PATH")
            .and_then(|paths| {
                ["python3", "python"]
                    .iter()
                    .flat_map(|name| std::env::split_paths(&paths).map(move |d| d.join(name)))
                    .find(|p| p.is_file())
            });
        let Some(py) = py else {
            eprintln!("skipping deleted_files_clear_language_server_diagnostics: no python3");
            return;
        };

        let dir = std::env::temp_dir().join("re-test-delete-lsp");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Fake server: answers initialize, pushes one diagnostic per didOpen. The frame
        // separators are built from chr() so no escape sequences can be mangled by tooling.
        let script = dir.join("fake_ls.py");
        std::fs::write(
            &script,
            r#"
import json, sys
CRLF = bytes([13, 10])

def read_msg():
    h = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line or line.strip() == b"":
            break
        k, _, v = line.decode().partition(":")
        h[k.strip().lower()] = v.strip()
    n = int(h.get("content-length", "0"))
    return json.loads(sys.stdin.buffer.read(n)) if n else None

def send(m):
    b = json.dumps(m).encode()
    sys.stdout.buffer.write(b"Content-Length: " + str(len(b)).encode() + CRLF + CRLF + b)
    sys.stdout.buffer.flush()

while True:
    m = read_msg()
    if m is None:
        break
    if m.get("method") == "initialize":
        send({"jsonrpc": "2.0", "id": m["id"], "result": {"capabilities": {}}})
    elif m.get("method") == "textDocument/didOpen":
        uri = m["params"]["textDocument"]["uri"]
        send({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics",
              "params": {"uri": uri, "diagnostics": [{"message": "x", "severity": 1,
                "range": {"start": {"line": 0, "character": 0},
                          "end": {"line": 0, "character": 1}}}]}})
    elif "id" in m:
        send({"jsonrpc": "2.0", "id": m["id"], "result": None})
"#,
        )
        .unwrap();

        let mut cmds = std::collections::BTreeMap::new();
        cmds.insert(
            "rs".to_string(),
            crate::config::LspServerCmd {
                command: py.to_str().unwrap().to_string(),
                args: vec![script.to_string_lossy().into_owned()],
            },
        );
        let cfg = crate::config::LspConfig { enabled: true, commands: cmds };
        let mgr = std::sync::Arc::new(crate::lsp::LspManager::new(cfg, dir.clone()));

        // Registry wired to the manager (same construction the TUI uses).
        let mut reg = crate::tools::Registry::new(dir.clone(), &[]);
        reg.set_lsp(Some(mgr.clone()));

        // First touch via write tool: starts the server and gives it a document to track.
        let f = dir.join("sample.rs");
        let w = reg
            .run(
                "write",
                &serde_json::json!({ "path": f.to_str().unwrap(), "content": "fn main() {}
" }),
            )
            .await;
        assert!(w.ok, "write tool failed: {}", w.output);

        // Wait for the fake server to come up and publish its first diagnostic.
        let mut started = false;
        for _ in 0..50 {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            if mgr.status().await.iter().any(|(_n, alive, e, _w)| *alive && (*e + _w) >= 1) {
                started = true;
                break;
            }
        }
        assert!(started, "fake server never reported after write tool: {:?}", mgr.status().await);

        // Delete the file via bash: its diagnostics must leave the sidebar counts.
        let out = reg
            .run("bash", &serde_json::json!({ "command": format!("rm {}", f.display()) }))
            .await;
        assert!(out.ok, "bash call failed: {}", out.output);
        for _ in 0..50 {
            let st = mgr.status().await;
            if st.iter().all(|(_n, alive, e, w)| *alive && *e + *w == 0) && !st.is_empty() {
                let _ = std::fs::remove_dir_all(&dir);
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        panic!("deleted file still counted: {:?}", mgr.status().await);
    }

    /// The mtime walk is synchronous file I/O. On the current-thread runtime it must run on the
    /// blocking pool, or a bash call freezes key handling for as long as the walk takes.
    #[tokio::test(flavor = "current_thread")]
    async fn snapshot_blocking_leaves_the_runtime_free() {
        let dir = std::env::temp_dir().join("re-test-snapshot-blocking");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.rs"), "fn main() {}").unwrap();
        let reg = Registry::new(dir.clone(), &[]);

        // A task on the same thread keeps ticking while the snapshot is awaited.
        let ticks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let t = ticks.clone();
        let ticker = tokio::spawn(async move {
            loop {
                t.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                tokio::task::yield_now().await;
            }
        });
        let snap = reg.snapshot_blocking().await;
        ticker.abort();
        assert!(snap.contains_key(&dir.join("a.rs")), "snapshot sees the source file");
        assert!(ticks.load(std::sync::atomic::Ordering::Relaxed) > 0, "the runtime kept running");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Without a language server nothing consumes the snapshot, so bash does not take one.
    #[tokio::test]
    async fn bash_takes_no_snapshot_without_a_language_server() {
        let dir = std::env::temp_dir().join("re-test-bash-nolsp");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let reg = Registry::new(dir.clone(), &[]);
        let out = reg.run("bash", &serde_json::json!({ "command": "echo hi" })).await;
        assert!(out.ok, "bash failed: {}", out.output);
        assert!(out.lsp_before.is_none(), "no snapshot without an LSP manager");
        std::fs::remove_dir_all(&dir).ok();
    }

    fn diag(line: u64, col: u64, message: &str) -> crate::lsp::Diag {
        crate::lsp::Diag { line, col, severity: 1, message: message.to_string() }
    }

    #[test]
    fn lsp_errors_are_listed_one_per_line_and_capped() {
        assert_eq!(format_lsp_errors("a.go", &[]), None);

        let one = format_lsp_errors("a.go", &[diag(268, 9, "no new variables\nsecond line")]).unwrap();
        assert_eq!(one, "language server: 1 error(s) in a.go\n  a.go:268:9: no new variables");

        let many: Vec<_> = (1..=13).map(|n| diag(n, 1, "boom")).collect();
        let text = format_lsp_errors("a.go", &many).unwrap();
        assert!(text.starts_with("language server: 13 error(s) in a.go"), "{text}");
        assert_eq!(text.matches("a.go:").count(), LSP_REPORT_MAX, "{text}");
        assert!(text.ends_with("… and 3 more"), "{text}");
    }

    /// Writes a fake language server that, on every didOpen/didChange, publishes an error
    /// while the text contains `BAD` and always a warning, and returns a registry wired to it.
    fn registry_with_fake_server(
        tag: &str,
        silent: bool,
    ) -> Option<(Registry, std::sync::Arc<crate::lsp::LspManager>, PathBuf)> {
        let py = std::env::var_os("PATH").and_then(|paths| {
            ["python3", "python"]
                .iter()
                .flat_map(|name| std::env::split_paths(&paths).map(move |d| d.join(name)))
                .find(|p| p.is_file())
        })?;
        let dir = std::env::temp_dir().join(format!("re-test-lsp-report-{tag}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("fake_ls.py");
        let publish = if silent { "pass" } else { "publish(m)" };
        std::fs::write(
            &script,
            format!(
                r#"
import json, sys
CRLF = bytes([13, 10])

def read_msg():
    h = {{}}
    while True:
        line = sys.stdin.buffer.readline()
        if not line or line.strip() == b"":
            break
        k, _, v = line.decode().partition(":")
        h[k.strip().lower()] = v.strip()
    n = int(h.get("content-length", "0"))
    return json.loads(sys.stdin.buffer.read(n)) if n else None

def send(m):
    b = json.dumps(m).encode()
    sys.stdout.buffer.write(b"Content-Length: " + str(len(b)).encode() + CRLF + CRLF + b)
    sys.stdout.buffer.flush()

def rng(line, ch):
    return {{"start": {{"line": line, "character": ch}}, "end": {{"line": line, "character": ch + 1}}}}

def publish(m):
    td = m["params"]["textDocument"]
    text = td.get("text")
    if text is None:
        text = m["params"]["contentChanges"][0]["text"]
    items = [{{"message": "just a warning", "severity": 2, "range": rng(0, 0)}}]
    for i, l in enumerate(text.split(chr(10))):
        if "BAD" in l:
            items.append({{"message": "bad thing\nmore detail", "severity": 1, "range": rng(i, l.index("BAD"))}})
    send({{"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics",
          "params": {{"uri": td["uri"], "diagnostics": items}}}})

while True:
    m = read_msg()
    if m is None:
        break
    if m.get("method") == "initialize":
        send({{"jsonrpc": "2.0", "id": m["id"], "result": {{"capabilities": {{}}}}}})
    elif m.get("method") in ("textDocument/didOpen", "textDocument/didChange"):
        {publish}
    elif "id" in m:
        send({{"jsonrpc": "2.0", "id": m["id"], "result": None}})
"#
            ),
        )
        .unwrap();
        let mut cmds = std::collections::BTreeMap::new();
        cmds.insert(
            "rs".to_string(),
            crate::config::LspServerCmd {
                command: py.to_str().unwrap().to_string(),
                args: vec![script.to_string_lossy().into_owned()],
            },
        );
        let cfg = crate::config::LspConfig { enabled: true, commands: cmds };
        let mgr = std::sync::Arc::new(crate::lsp::LspManager::new(cfg, dir.clone()));
        let mut reg = Registry::new(dir.clone(), &[]);
        reg.set_lsp(Some(mgr.clone()));
        Some((reg, mgr, dir))
    }

    #[tokio::test]
    async fn write_and_edit_return_the_errors_the_language_server_reports() {
        let Some((reg, _mgr, dir)) = registry_with_fake_server("errors", false) else {
            eprintln!("skipping: no python3");
            return;
        };
        let f = dir.join("sample.rs");
        let path = f.to_str().unwrap();

        // A write with a mistake: the model is told, with line and column, in the same result.
        let w = reg
            .run("write", &json!({ "path": path, "content": "fn main() {}\nlet x = BAD;\n" }))
            .await;
        assert!(w.ok, "{}", w.output);
        assert!(w.output.contains("language server: 1 error(s)"), "{}", w.output);
        assert!(w.output.contains(&format!("{path}:2:9: bad thing")), "{}", w.output);
        assert!(!w.output.contains("just a warning"), "warnings are not reported: {}", w.output);
        assert!(!w.output.contains("more detail"), "one line per error: {}", w.output);

        // An edit that fixes it: the next result carries no error, not the stale one.
        let e = reg
            .run("edit", &json!({ "path": path, "old_string": "BAD", "new_string": "1" }))
            .await;
        assert!(e.ok, "{}", e.output);
        assert!(!e.output.contains("language server"), "stale error after the fix: {}", e.output);

        // An edit that breaks it again.
        let e = reg
            .run("edit", &json!({ "path": path, "old_string": "fn main() {}", "new_string": "BAD() {}" }))
            .await;
        assert!(e.output.contains(&format!("{path}:1:1: bad thing")), "{}", e.output);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn a_failed_edit_and_a_file_without_a_server_get_no_report() {
        let Some((reg, _mgr, dir)) = registry_with_fake_server("quiet", false) else {
            eprintln!("skipping: no python3");
            return;
        };
        let f = dir.join("sample.rs");
        std::fs::write(&f, "fn main() {}\n").unwrap();

        // old_string not found: the tool's own error stands, with nothing appended.
        let e = reg
            .run("edit", &json!({ "path": f.to_str().unwrap(), "old_string": "BAD", "new_string": "x" }))
            .await;
        assert!(!e.ok);
        assert!(!e.output.contains("language server"), "{}", e.output);

        // .txt has no configured server: output is exactly what it was before this feature.
        let t = dir.join("notes.txt");
        let w = reg
            .run("write", &json!({ "path": t.to_str().unwrap(), "content": "BAD\n" }))
            .await;
        assert!(w.ok);
        assert!(!w.output.contains("language server"), "{}", w.output);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn a_server_that_never_answers_does_not_hold_the_edit_past_the_wait() {
        let Some((_reg, mgr, dir)) = registry_with_fake_server("silent", true) else {
            eprintln!("skipping: no python3");
            return;
        };
        let f = dir.join("sample.rs");
        std::fs::write(&f, "let x = BAD;\n").unwrap();

        let started = std::time::Instant::now();
        let errors = mgr.file_changed_report(&f, Duration::from_millis(400)).await;
        let took = started.elapsed();
        assert!(errors.is_empty(), "{errors:?}");
        assert!(took >= Duration::from_millis(400), "returned before the wait: {took:?}");
        assert!(took < Duration::from_secs(3), "waited far past the limit: {took:?}");
        std::fs::remove_dir_all(&dir).ok();
    }
