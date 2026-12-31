//! Minimal Language Server Protocol client (JSON-RPC 2.0 over stdio, Content-Length framing).
//!
//! v1 scope: diagnostics only. When a file is written/edited by the agent, we notify the
//! appropriate language server (`textDocument/didOpen` or `didChange`) and collect any
//! `textDocument/publishDiagnostics` it pushes back. The sidebar shows which servers are
//! running and how many problems they currently report for the workspace.
//!
//! Auto-enabled by default: a built-in table maps common file extensions to well-known
//! language server commands; if the binary is on `$PATH`, the server starts lazily the first
//! time a matching file changes. Config can override commands or disable entirely.
//!
//! Layout: [`builtins`] (extension → command table), [`client`] (per-server state and the
//! JSON-RPC surface), [`diag`] (published diagnostics bookkeeping), [`manager`] (routing file
//! changes to servers), [`server`] (spawning + handshake) and [`protocol`] (the server→client
//! side: request answers, `$/progress`, publishDiagnostics).

mod builtins;
mod client;
mod diag;
mod manager;
mod protocol;
mod server;

pub use builtins::binary_on_path;
pub use diag::Diag;
pub use manager::{COLD_START_WINDOW, LspManager};
pub(crate) use protocol::{path_to_uri, uri_to_path};

use std::path::{Path, PathBuf};

use crate::config::LspConfig;

// ---------------------------------------------------------------------------
// Test surface for the integration tests in tests/test_lsp.rs (binary crate:
// integration tests can only use what is publicly reachable, so these thin
// re-exports exist solely under `cfg(test)`-adjacent usage — they are harmless
// in normal builds and keep the test file honest about the public API).
// ---------------------------------------------------------------------------

/// Resolve the server name for a path with the given config (None = no match).
#[allow(dead_code)] // integration-test surface (tests/test_lsp.rs)
pub fn resolve_for(path: PathBuf, cfg: &LspConfig) -> Option<String> {
    builtins::resolve_server(&path, cfg).map(|s| s.name)
}

/// Notify the manager that `path` changed (same call the write/edit tools make).
#[allow(dead_code)] // integration-test surface (tests/test_lsp.rs)
pub async fn file_changed(mgr: &LspManager, path: &Path) {
    mgr.file_changed(path).await;
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64};

    use serde_json::{Value, json};
    use tokio::sync::{Mutex, mpsc};

    use super::builtins::{candidates_for, resolve_server};
    use super::client::{Inner, Task, save_support_of};
    use super::diag::{Diag, store_diags};
    use super::manager::LspManager;
    use super::protocol::{answer_server_request, apply_progress, path_to_uri};

    use crate::config::LspConfig;

    #[test]
    fn builtin_resolution() {
        let cfg = LspConfig::default();
        assert!(resolve_server(Path::new("a.rs"), &cfg).is_some());
        assert_eq!(
            resolve_server(Path::new("a.rs"), &cfg).unwrap().name,
            "rust-analyzer"
        );
        assert!(resolve_server(Path::new("b.py"), &cfg).is_some());
        assert!(resolve_server(Path::new("c.ts"), &cfg).is_some());
        assert!(resolve_server(Path::new("d.txt"), &cfg).is_none());
    }

    #[test]
    fn requests_from_the_server_get_the_answer_the_protocol_expects() {
        let answer = |m: Value| answer_server_request(&m);

        // one null per requested configuration item, whatever type the id has
        let cfg = answer(json!({"id": "c1", "method": "workspace/configuration",
            "params": {"items": [{"section": "a"}, {"section": "b"}, {"section": "c"}]}}))
        .unwrap();
        assert_eq!(
            cfg,
            json!({"jsonrpc": "2.0", "id": "c1", "result": [null, null, null]})
        );
        let none =
            answer(json!({"id": 7, "method": "workspace/configuration", "params": {}})).unwrap();
        assert_eq!(none["result"], json!([]));

        for method in [
            "client/registerCapability",
            "window/workDoneProgress/create",
            "workspace/diagnostic/refresh",
        ] {
            let reply = answer(json!({"id": "ts1", "method": method, "params": {}})).unwrap();
            assert_eq!(
                reply,
                json!({"jsonrpc": "2.0", "id": "ts1", "result": null}),
                "{method}"
            );
        }

        // unknown: a "method not found" error, not silence
        let unknown =
            answer(json!({"id": 3, "method": "workspace/applyEdit", "params": {}})).unwrap();
        assert_eq!(unknown["id"], 3);
        assert_eq!(unknown["error"]["code"], -32601);

        // notifications and responses are not requests: nothing to answer
        assert_eq!(
            answer(json!({"method": "window/logMessage", "params": {}})),
            None
        );
        assert_eq!(answer(json!({"id": 1, "result": {}})), None);
        assert_eq!(
            answer(json!({"id": 1, "error": {"code": 1, "message": "x"}})),
            None
        );
    }

    #[test]
    fn python_has_three_candidates_py_analyzer_first() {
        // Regression: `.py` used to resolve to pyright only — a machine with just pylsp
        // (or neither) silently got no diagnostics. All are offered, best first: py-analyzer
        // (never-stale diagnostics, see ../py-analyzer), then the type checkers.
        let cfg = LspConfig::default();
        let cands = candidates_for(Path::new("x.py"), &cfg);
        let cmds: Vec<&str> = cands.iter().map(|s| s.command.as_str()).collect();
        assert_eq!(cmds, vec!["py-analyzer", "pyright-langserver", "pylsp"]);
        // Other extensions keep a single candidate.
        assert_eq!(candidates_for(Path::new("x.rs"), &cfg).len(), 1);
    }

    #[tokio::test]
    async fn missing_binary_records_sidebar_hint() {
        // A config override pointing at a definitely-absent binary must not start
        // anything, but must surface an actionable hint instead of failing silently.
        let mut cfg = LspConfig::default();
        cfg.commands.insert(
            "zz".into(),
            crate::config::LspServerCmd {
                command: "definitely-not-a-real-language-server-xyz".into(),
                args: vec![],
            },
        );
        let mgr = LspManager::new(cfg, PathBuf::from("/tmp"));
        let mut ui = mgr.subscribe();
        let dir = std::env::temp_dir().join("re-lsp-missing-test");
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("sample.zz");
        std::fs::write(&f, "x").unwrap();

        mgr.file_changed(&f).await;
        assert!(mgr.status().await.is_empty(), "nothing may start");
        // The hint must wake the UI immediately, not wait for the poll tick.
        assert!(
            ui.try_recv().is_ok(),
            "missing-binary hint must notify subscribers"
        );
        let hints = mgr.missing_hints();
        assert_eq!(hints.len(), 1);
        assert!(hints[0].contains("zz"), "{:?}", hints[0]);
        assert!(hints[0].contains("definitely-not-a-real-language-server-xyz"));

        // Idempotent: repeated edits do not duplicate the hint.
        mgr.file_changed(&f).await;
        assert_eq!(mgr.missing_hints().len(), 1);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn save_support_follows_the_servers_sync_capability() {
        assert_eq!(save_support_of(&json!({"save": true})), Some(false));
        assert_eq!(save_support_of(&json!({"save": {}})), Some(false));
        assert_eq!(
            save_support_of(&json!({"save": {"includeText": true}})),
            Some(true)
        );
        assert_eq!(save_support_of(&json!({"save": false})), None);
        assert_eq!(
            save_support_of(&json!({"change": 1})),
            None,
            "no save option, none asked"
        );
        assert_eq!(
            save_support_of(&json!(1)),
            None,
            "the bare number form carries no save option"
        );
    }

    #[test]
    fn a_task_label_keeps_the_title_across_reports() {
        let mut t = Task::default();
        t.update(&json!({"kind": "begin", "title": "cargo check", "percentage": 0}));
        assert_eq!(t.label(), "cargo check 0%");
        t.update(&json!({"kind": "report", "message": "3/10", "percentage": 30}));
        assert_eq!(
            t.label(),
            "cargo check 3/10 30%",
            "a report without a title keeps it"
        );
        let mut bare = Task::default();
        bare.update(&json!({"kind": "begin", "title": "Indexing"}));
        assert_eq!(bare.label(), "Indexing");
    }

    fn test_inner() -> Inner {
        let (tx, _rx) = mpsc::unbounded_channel();
        Inner {
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(0),
            alive: AtomicBool::new(true),
            diags: Mutex::new(HashMap::new()),
            diags_changed: tokio::sync::Notify::new(),
            diags_by_sev: std::sync::Mutex::new(Default::default()),
            progress: std::sync::Mutex::new(BTreeMap::new()),
            ui_subs: Arc::new(std::sync::Mutex::new(vec![tx])),
            server_caps: Mutex::new(Value::Null),
        }
    }

    fn note(kind: &str, extra: Value) -> Value {
        let mut v = json!({"kind": kind});
        for (k, x) in extra.as_object().unwrap() {
            v[k] = x.clone();
        }
        json!({"token": "t1", "value": v})
    }

    #[test]
    fn progress_begins_reports_and_ends() {
        let inner = test_inner();
        let now = |i: &Inner| i.progress.lock().unwrap().values().next().map(Task::label);
        apply_progress(&inner, &note("begin", json!({"title": "Indexing"})));
        assert_eq!(now(&inner).as_deref(), Some("Indexing"));
        apply_progress(&inner, &note("report", json!({"percentage": 40})));
        assert_eq!(now(&inner).as_deref(), Some("Indexing 40%"));
        apply_progress(&inner, &note("end", json!({})));
        assert_eq!(now(&inner), None, "an ended task is gone");
        // An end for a token we never saw is harmless.
        apply_progress(&inner, &note("end", json!({})));
        // Malformed notifications are ignored, not fatal.
        apply_progress(&inner, &json!({"value": {"kind": "begin"}}));
        apply_progress(&inner, &json!({"token": 1}));
        assert_eq!(now(&inner), None);
    }

    #[test]
    fn progress_wakes_the_ui_only_when_something_visible_changed() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut inner = test_inner();
        inner.ui_subs = Arc::new(std::sync::Mutex::new(vec![tx]));
        let woken = |rx: &mut mpsc::UnboundedReceiver<()>| {
            let mut n = 0;
            while rx.try_recv().is_ok() {
                n += 1;
            }
            n
        };
        apply_progress(&inner, &note("begin", json!({"title": "check"})));
        assert_eq!(woken(&mut rx), 1);
        apply_progress(&inner, &note("report", json!({})));
        assert_eq!(
            woken(&mut rx),
            0,
            "a report that changes nothing does not redraw"
        );
        apply_progress(&inner, &note("report", json!({"percentage": 5})));
        assert_eq!(woken(&mut rx), 1);
        apply_progress(&inner, &note("end", json!({})));
        assert_eq!(woken(&mut rx), 1);
        apply_progress(&inner, &note("end", json!({})));
        assert_eq!(woken(&mut rx), 0);
    }

    #[tokio::test]
    async fn the_diagnostic_totals_never_read_zero_because_a_lock_is_busy() {
        let inner = test_inner();
        let d = |sev: u64, m: &str| Diag {
            line: 1,
            col: 1,
            severity: sev,
            message: m.into(),
        };
        store_diags(&inner, "file:///a.rs", vec![d(1, "x"), d(2, "y")]).await;
        store_diags(&inner, "file:///b.rs", vec![d(1, "z")]).await;
        let counts = || crate::lock_unpoisoned(&inner.diags_by_sev).clone();
        assert_eq!(counts().get(&1), Some(&2), "two errors across files");
        assert_eq!(counts().get(&2), Some(&1), "one warning");
        // Hold the lock the old `try_lock` read needed: the totals are still there.
        let _held = inner.diags.lock().await;
        assert_eq!(counts().get(&1), Some(&2));
        drop(_held);
        store_diags(&inner, "file:///a.rs", vec![]).await;
        assert_eq!(
            counts().get(&1),
            Some(&1),
            "a cleared file drops out of the totals"
        );
        assert_eq!(counts().get(&2), None, "its warning goes with it");
    }

    #[test]
    fn config_override_wins() {
        let mut cfg = LspConfig::default();
        cfg.commands.insert(
            "rs".into(),
            crate::config::LspServerCmd {
                command: "my-rust-ls".into(),
                args: vec!["--fast".into()],
            },
        );
        let spec = resolve_server(Path::new("x.rs"), &cfg).unwrap();
        assert_eq!(spec.command, "my-rust-ls");
        assert_eq!(spec.args, vec!["--fast"]);
    }

    #[test]
    fn uri_format() {
        let u = path_to_uri(Path::new("/tmp/foo.rs"));
        assert!(u.starts_with("file:///"));
        assert!(u.ends_with("/tmp/foo.rs"));
    }
}

#[cfg(test)]
mod integration_tests {
    use std::collections::BTreeMap;

    use super::manager::LspManager;

    /// End-to-end against a tiny Python LSP stand-in (skipped when python3 is absent):
    /// file_changed lazily starts the server, hands it didOpen, and the published
    /// diagnostics show up in status().
    #[tokio::test]
    async fn lazy_start_and_diagnostics_round_trip() {
        let Some(py) = (["python3", "python"].iter().filter_map(|c| which(c))).next() else {
            eprintln!("no python3 — skipping");
            return;
        };
        let dir = std::env::temp_dir().join("re-lsp-it");
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("fake_ls.py");
        std::fs::write(
            &script,
            r#"
import json, sys
def read_msg():
    headers = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line or line in (b"\r\n", b"\n"): break
        k, _, v = line.decode().partition(":")
        headers[k.strip().lower()] = v.strip()
    return json.loads(sys.stdin.buffer.read(int(headers["content-length"])))
def send(msg):
    body = json.dumps(msg).encode()
    sys.stdout.buffer.write(b"Content-Length: %d\r\n\r\n" % len(body) + body)
    sys.stdout.buffer.flush()
while True:
    m = read_msg()
    if m.get("method") == "initialize":
        send({"jsonrpc":"2.0","id":m["id"],"result":{"capabilities":{}}})
    elif m.get("method") == "textDocument/didOpen":
        send({"jsonrpc":"2.0","method":"textDocument/publishDiagnostics",
              "params":{"uri":m["params"]["textDocument"]["uri"],
                        "diagnostics":[{"message":"x","severity":1,
                          "range":{"start":{"line":0,"character":0},"end":{"line":0,"character":1}}}]}})
    elif "id" in m:
        send({"jsonrpc":"2.0","id":m["id"],"result":None})
"#,
        )
        .unwrap();

        let mut cmds = BTreeMap::new();
        cmds.insert(
            "rs".to_string(),
            crate::config::LspServerCmd {
                command: py.to_str().unwrap_or("python3").to_string(),
                args: vec![script.to_string_lossy().into_owned()],
            },
        );
        let cfg = crate::config::LspConfig {
            enabled: true,
            commands: cmds,
        };
        let mgr = LspManager::new(cfg, dir.clone());
        let f = dir.join("sample.rs");
        std::fs::write(&f, "fn main() {}\n").unwrap();

        mgr.file_changed(&f).await;
        // give the server time to start, handshake and publish
        for _ in 0..50 {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            let st = mgr.status().await;
            if st
                .iter()
                .any(|(_, alive, errors, _warnings)| *alive && *errors == 1)
            {
                return; // success
            }
        }
        panic!("diagnostics never arrived: {:?}", mgr.status().await);
    }

    fn which(cmd: &str) -> Option<std::path::PathBuf> {
        std::env::var_os("PATH").and_then(|paths| {
            std::env::split_paths(&paths)
                .map(|d| d.join(cmd))
                .find(|p| p.is_file())
        })
    }
}
