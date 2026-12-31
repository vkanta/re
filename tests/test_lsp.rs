//! Integration tests for the LSP client (`src/lsp.rs`).
//!
//! These run against a tiny Python stand-in language server (no real toolchain needed):
//! it answers `initialize` and publishes one diagnostic per opened file, which is enough
//! to verify the full round trip — lazy start → handshake → didOpen → diagnostics.

use std::collections::BTreeMap;
use std::path::PathBuf;

/// A fake LSP server in Python: speaks Content-Length framed JSON-RPC on stdio, answers
/// `initialize`, and pushes one diagnostic for every `textDocument/didOpen` it receives.
const FAKE_SERVER: &str = r#"
import json, sys

def read_msg():
    headers = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line or line in (b"\r\n", b"\n"):
            break
        k, _, v = line.decode().partition(":")
        headers[k.strip().lower()] = v.strip()
    n = int(headers.get("content-length", "0"))
    return json.loads(sys.stdin.buffer.read(n)) if n else None

def send(msg):
    body = json.dumps(msg).encode()
    sys.stdout.buffer.write(b"Content-Length: %d\r\n\r\n" % len(body) + body)
    sys.stdout.buffer.flush()

while True:
    m = read_msg()
    if m is None:
        break
    method = m.get("method")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": m["id"], "result": {"capabilities": {"diagnosticProvider": {"identifier": "fake"}}}})
    elif method == "textDocument/diagnostic":
        uri = m["params"]["textDocument"]["uri"]
        send({"jsonrpc": "2.0", "id": m["id"], "result": {"kind": "full", "items": [
            {"message": "pulled diagnostic", "severity": 1,
             "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 5}}}
        ]}})
    elif method == "textDocument/didOpen":
        uri = m["params"]["textDocument"]["uri"]
        send({
            "jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics",
            "params": {
                "uri": uri,
                "diagnostics": [{
                    "message": "fake diagnostic",
                    "severity": 1,
                    "range": {"start": {"line": 0, "character": 0},
                              "end": {"line": 0, "character": 5}},
                }],
            },
        })
    elif "id" in m:
        send({"jsonrpc": "2.0", "id": m["id"], "result": None})
"#;

/// Fake LSP server #2: advertises `diagnosticProvider`, answers `textDocument/diagnostic`
/// pulls, and never pushes on its own — the shape real servers like rust-analyzer have when
/// the client fails to declare diagnostic support. Regression test for the empty-sidebar bug.
const FAKE_PULL_ONLY_SERVER: &str = r#"
import json, sys

def read_msg():
    headers = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line or line in (b"\r\n", b"\n"):
            break
        k, _, v = line.decode().partition(":")
        headers[k.strip().lower()] = v.strip()
    n = int(headers.get("content-length", "0"))
    return json.loads(sys.stdin.buffer.read(n)) if n else None

def send(msg):
    body = json.dumps(msg).encode()
    sys.stdout.buffer.write(b"Content-Length: %d\r\n\r\n" % len(body) + body)
    sys.stdout.buffer.flush()

while True:
    m = read_msg()
    if m is None:
        break
    method = m.get("method")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": m["id"], "result": {"capabilities": {"diagnosticProvider": {"identifier": "fake"}}}})
    elif method == "textDocument/diagnostic":
        uri = m["params"]["textDocument"]["uri"]
        send({"jsonrpc": "2.0", "id": m["id"], "result": {"kind": "full", "items": [
            {"message": "pulled only", "severity": 2,
             "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 3}}}
        ]}})
    elif "id" in m:
        send({"jsonrpc": "2.0", "id": m["id"], "result": None})
"#;

/// Locate a python interpreter; None skips the test (CI without python).
fn python() -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|paths| {
        ["python3", "python"]
            .iter()
            .flat_map(|name| {
                std::env::split_paths(&paths)
                    .map(|dir| dir.join(name))
                    .collect::<Vec<_>>()
            })
            .find(|p| p.is_file())
    })
}

/// hello_lsp: the end-to-end smoke test. Points re's LSP manager at the fake server via
/// a `[lsp.commands]` override, "edits" a Rust file, and asserts the server starts,
/// receives the document and its diagnostic shows up in the status snapshot.
#[test]
fn hello_lsp() {
    let Some(py) = python() else {
        eprintln!("skipping hello_lsp: no python3 on PATH");
        return;
    };

    // Workspace with one fake server script and one Rust file to "edit".
    let dir = std::env::temp_dir().join("re-test-lsp-hello");
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("hello_ls.py");
    std::fs::write(&script, FAKE_SERVER).unwrap();
    let source = dir.join("hello.rs");
    std::fs::write(&source, "fn main() {\n    println!(\"hi\");\n}\n").unwrap();

    // Build the manager through the public config surface (same path the TUI uses).
    let mut cmds = BTreeMap::new();
    cmds.insert(
        "rs".to_string(),
        re::config::LspServerCmd {
            command: py.to_str().unwrap().to_string(),
            args: vec![script.to_string_lossy().into_owned()],
        },
    );
    let cfg = re::config::LspConfig {
        enabled: true,
        commands: cmds,
    };

    // Drive it on a fresh runtime (tests are sync by default).
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let mgr = re::lsp::LspManager::new(cfg, dir.clone());

        // Nothing running yet.
        assert!(mgr.status().await.is_empty(), "no servers before any edit");

        // Push-based UI updates: subscribing before the first start must yield wakeups for
        // server-start and every diagnostics publish (the TUI selects on this channel).
        let mut ui = mgr.subscribe();

        // The agent's write/edit path: notify the manager about the changed file.
        re::lsp::file_changed(&mgr, &source).await;

        // Wait (bounded) for lazy start + handshake + diagnostics round trip.
        let mut seen = false;
        for _ in 0..50 {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            let st = mgr.status().await;
            if st
                .iter()
                .any(|(_name, alive, errors, _warnings)| *alive && *errors == 1)
            {
                seen = true;
                break;
            }
        }
        assert!(
            seen,
            "hello_lsp: fake server never reported its diagnostic; last status: {:?}",
            mgr.status().await
        );

        // At least the start + diagnostics-publish events must have arrived.
        let mut wakeups = 0;
        while ui.try_recv().is_ok() {
            wakeups += 1;
        }
        assert!(
            wakeups >= 2,
            "expected start+diagnostics wakeups, got {wakeups}"
        );

        // A second change must not duplicate the document or the diagnostic count (the fake
        // server both pushes on didOpen/didChange and answers pulls; per-URI counts must not
        // double-count the two sources).
        re::lsp::file_changed(&mgr, &source).await;
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let st = mgr.status().await;
        assert_eq!(st.len(), 1, "still exactly one server");
        assert_eq!(st[0].2, 1, "error count stays at 1 after didChange + pull");
    });

    println!("hello_lsp: ok — server started, document synced, diagnostic counted");
}

/// Regression for the empty-sidebar bug with rust-analyzer-shaped servers: one that never
/// pushes `publishDiagnostics` on its own and only answers `textDocument/diagnostic` pulls.
/// Before the fix re declared no diagnostic support in `initialize`, so such servers stayed
/// silent forever and the sidebar showed "(no servers yet)" despite an active server.
#[test]
fn pull_only_server_reports_diagnostics() {
    let Some(py) = python() else {
        eprintln!("skipping pull_only_server: no python3 on PATH");
        return;
    };

    let dir = std::env::temp_dir().join("re-test-lsp-pull-only");
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("pull_ls.py");
    std::fs::write(&script, FAKE_PULL_ONLY_SERVER).unwrap();
    let source = dir.join("sample.rs");
    std::fs::write(&source, "fn main() {}\n").unwrap();

    let mut cmds = BTreeMap::new();
    cmds.insert(
        "rs".to_string(),
        re::config::LspServerCmd {
            command: py.to_str().unwrap().to_string(),
            args: vec![script.to_string_lossy().into_owned()],
        },
    );
    let cfg = re::config::LspConfig {
        enabled: true,
        commands: cmds,
    };

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let mgr = re::lsp::LspManager::new(cfg, dir.clone());
        let mut ui = mgr.subscribe();

        re::lsp::file_changed(&mgr, &source).await;

        // The server never pushes: the only way a diagnostic appears is via our pull.
        let mut seen = false;
        for _ in 0..50 {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            let st = mgr.status().await;
            // The fake pulls a severity-2 (warning) diagnostic; the point here is that it
            // *arrived*, in whichever bucket — errors or warnings.
            if st.iter().any(|(_name, alive, e, w)| *alive && (*e + *w) == 1) {
                seen = true;
                break;
            }
        }
        assert!(
            seen,
            "pull-only server: diagnostics never arrived (the empty-sidebar bug); last status: {:?}",
            mgr.status().await
        );

        // The pull result must also wake the UI immediately.
        let mut woke = false;
        while ui.try_recv().is_ok() {
            woke = true;
        }
        assert!(woke, "pull diagnostics must notify subscribers");
    });

    println!("pull_only_server: ok — pulled diagnostics surfaced without any push");
}

/// Disabled config never starts anything, even for a matching file.
#[test]
fn disabled_starts_nothing() {
    let dir = std::env::temp_dir().join("re-test-lsp-disabled");
    std::fs::create_dir_all(&dir).unwrap();
    let source = dir.join("x.rs");
    std::fs::write(&source, "fn main() {}").unwrap();

    let cfg = re::config::LspConfig {
        enabled: false,
        commands: BTreeMap::new(),
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let mgr = re::lsp::LspManager::new(cfg, dir);
        re::lsp::file_changed(&mgr, &source).await;
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(mgr.status().await.is_empty(), "disabled LSP must stay idle");
    });
}

/// Unknown extensions match no built-in server and start nothing.
#[test]
fn unknown_extension_starts_nothing() {
    let dir = std::env::temp_dir().join("re-test-lsp-unknown");
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("notes.txt");
    std::fs::write(&file, "hello").unwrap();

    let cfg = re::config::LspConfig::default();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let mgr = re::lsp::LspManager::new(cfg, dir);
        re::lsp::file_changed(&mgr, &file).await;
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(mgr.status().await.is_empty(), ".txt has no language server");
    });
}

/// Sanity: the built-in resolution table maps the languages we use.
#[test]
fn builtin_table_covers_common_languages() {
    let cfg = re::config::LspConfig::default();
    for (file, expected) in [
        ("a.rs", "rust-analyzer"),
        // py-analyzer leads `.py` when installed; the type checkers are the fallbacks.
        ("b.py", "py-analyzer"),
        // TypeScript 7's own `tsc --lsp` first; typescript-language-server is the fallback
        ("c.ts", "tsc-lsp"),
        ("d.jsx", "tsc-lsp"),
        ("e.mjs", "tsc-lsp"),
        // go-analyzer leads `.go` when installed; gopls is the full-featured fallback.
        ("main.go", "go-analyzer"),
        ("site.css", "vscode-css-language-server"),
        ("app.scss", "vscode-css-language-server"),
        ("index.html", "vscode-html-language-server"),
        ("old.htm", "vscode-html-language-server"),
    ] {
        let name = re::lsp::resolve_for(PathBuf::from(file), &cfg)
            .unwrap_or_else(|| panic!("{file} should resolve to a built-in server"));
        assert_eq!(name, expected, "{file} resolved wrong");
    }
    assert!(re::lsp::resolve_for(PathBuf::from("e.txt"), &cfg).is_none());
}

/// Fake LSP server #3, shaped like the TypeScript 7 native server: right after `initialize`
/// it sends the client a *request* (`client/registerCapability`, with a string id) and then
/// handles nothing else until that request has been answered. A client that ignores
/// server-initiated requests never gets a diagnostic out of it.
const FAKE_ASKING_SERVER: &str = r#"
import json, sys

def read_msg():
    headers = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line or line in (b"\r\n", b"\n"):
            break
        k, _, v = line.decode().partition(":")
        headers[k.strip().lower()] = v.strip()
    n = int(headers.get("content-length", "0"))
    return json.loads(sys.stdin.buffer.read(n)) if n else None

def send(msg):
    body = json.dumps(msg).encode()
    sys.stdout.buffer.write(b"Content-Length: %d\r\n\r\n" % len(body) + body)
    sys.stdout.buffer.flush()

answered = False
queued = []

def handle(m):
    method = m.get("method")
    if method == "textDocument/didOpen":
        send({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics",
              "params": {"uri": m["params"]["textDocument"]["uri"], "diagnostics": [{
                  "message": "after the answer", "severity": 1,
                  "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}}}]}})

while True:
    m = read_msg()
    if m is None:
        break
    method = m.get("method")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": m["id"], "result": {"capabilities": {}}})
        send({"jsonrpc": "2.0", "id": "ts1", "method": "client/registerCapability",
              "params": {"registrations": []}})
    elif method is None and m.get("id") == "ts1":
        answered = True            # the client answered our request: now do the work
        for q in queued:
            handle(q)
        queued = []
    elif not answered:
        queued.append(m)           # stalled until answered
    else:
        handle(m)
"#;

/// A server that asks the client something and waits must get an answer, or its diagnostics
/// never arrive (the TypeScript 7 server behaves like this).
#[test]
fn a_server_that_waits_for_its_request_to_be_answered_still_reports() {
    let Some(py) = python() else {
        eprintln!("skipping: no python3 on PATH");
        return;
    };
    let dir = std::env::temp_dir().join("re-test-lsp-asking");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("asking_ls.py");
    std::fs::write(&script, FAKE_ASKING_SERVER).unwrap();
    let source = dir.join("a.rs");
    std::fs::write(&source, "fn main() {}\n").unwrap();

    let mut cmds = BTreeMap::new();
    cmds.insert(
        "rs".to_string(),
        re::config::LspServerCmd {
            command: py.to_str().unwrap().to_string(),
            args: vec![script.to_string_lossy().into_owned()],
        },
    );
    let cfg = re::config::LspConfig {
        enabled: true,
        commands: cmds,
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let mgr = re::lsp::LspManager::new(cfg, dir.clone());
        let errors = mgr
            .file_changed_report(&source, std::time::Duration::from_secs(5))
            .await;
        assert_eq!(
            errors.len(),
            1,
            "the server never got its request answered: {errors:?}"
        );
        assert_eq!(errors[0].message, "after the answer");
    });
    std::fs::remove_dir_all(&dir).ok();
}

/// A "server" that exits at once: the rustup `rust-analyzer` stub, or a `tsc` that predates
/// `--lsp`. Counts its starts in a file so a test can see whether it was retried.
fn crashing_server(dir: &std::path::Path) -> PathBuf {
    let script = dir.join("crash_ls.py");
    std::fs::write(
        &script,
        format!(
            "import sys\nopen(r'{}', 'a').write('x')\nsys.exit(1)\n",
            dir.join("starts.txt").display()
        ),
    )
    .unwrap();
    script
}

fn two_candidates(
    py: &std::path::Path,
    first: &std::path::Path,
    second: &std::path::Path,
) -> re::config::LspConfig {
    // The override is one candidate; a second one has to come from the built-ins, so the
    // tests use `.go` (gopls is not what is started: the override comes first).
    let mut cmds = BTreeMap::new();
    cmds.insert(
        "go".to_string(),
        re::config::LspServerCmd {
            command: py.to_str().unwrap().to_string(),
            args: vec![first.to_string_lossy().into_owned()],
        },
    );
    let _ = second;
    re::config::LspConfig {
        enabled: true,
        commands: cmds,
    }
}

/// A server that dies on start is reported once, not retried on every edit (each retry can
/// cost the whole `initialize` wait), and shows up in the sidebar hints with its reason.
#[test]
fn a_server_that_fails_to_start_is_remembered_and_shown() {
    let Some(py) = python() else {
        eprintln!("skipping: no python3 on PATH");
        return;
    };
    let dir = std::env::temp_dir().join("re-test-lsp-crash");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let script = crashing_server(&dir);
    let source = dir.join("main.go");
    std::fs::write(&source, "package main\n").unwrap();
    let cfg = two_candidates(&py, &script, &script);

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let mgr = re::lsp::LspManager::new(cfg, dir.clone());
        let started = std::time::Instant::now();
        let first = mgr
            .file_changed_report(&source, std::time::Duration::from_secs(2))
            .await;
        assert!(first.is_empty());
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "a server that exits at once must fail fast, not wait out `initialize`: {:?}",
            started.elapsed()
        );

        for _ in 0..3 {
            let t = std::time::Instant::now();
            let again = mgr
                .file_changed_report(&source, std::time::Duration::from_secs(2))
                .await;
            assert!(again.is_empty());
            assert!(
                t.elapsed() < std::time::Duration::from_millis(500),
                "retried: {:?}",
                t.elapsed()
            );
        }
        let starts = std::fs::read_to_string(dir.join("starts.txt")).unwrap_or_default();
        assert_eq!(
            starts.len(),
            1,
            "the failed server was started {} times, want once",
            starts.len()
        );

        let hints = mgr.missing_hints();
        assert!(
            hints
                .iter()
                .any(|h| h.starts_with("go-lsp: failed to start")),
            "the sidebar must say it failed: {hints:?}"
        );
        // The crashing override failed; the next candidate for `.go` (the built-in gopls, when it
        // is installed) takes over. Only the failed one must never appear as running.
        let st = mgr.status().await;
        assert!(
            st.iter().all(|(name, ..)| name != "go-lsp"),
            "the failed server is listed as running: {st:?}"
        );
    });
    std::fs::remove_dir_all(&dir).ok();
}

/// The LSP `languageId` is `typescript`, not the extension `ts`; the TypeScript servers key on
/// it. A server that echoes what it was opened as shows what `re` sent.
#[test]
fn documents_are_opened_with_the_languages_id_not_the_extension() {
    let Some(py) = python() else {
        eprintln!("skipping: no python3 on PATH");
        return;
    };
    let dir = std::env::temp_dir().join("re-test-lsp-langid");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("echo_ls.py");
    std::fs::write(
        &script,
        r#"
import json, sys
def read_msg():
    h = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line or line in (b"\r\n", b"\n"): break
        k, _, v = line.decode().partition(":"); h[k.strip().lower()] = v.strip()
    n = int(h.get("content-length", "0"))
    return json.loads(sys.stdin.buffer.read(n)) if n else None
def send(m):
    b = json.dumps(m).encode(); sys.stdout.buffer.write(b"Content-Length: %d\r\n\r\n" % len(b) + b); sys.stdout.buffer.flush()
while True:
    m = read_msg()
    if m is None: break
    if m.get("method") == "initialize":
        send({"jsonrpc": "2.0", "id": m["id"], "result": {"capabilities": {}}})
    elif m.get("method") == "textDocument/didOpen":
        td = m["params"]["textDocument"]
        send({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": {"uri": td["uri"], "diagnostics": [
            {"message": "opened as " + td["languageId"], "severity": 1,
             "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}}}]}})
    elif "id" in m:
        send({"jsonrpc": "2.0", "id": m["id"], "result": None})
"#,
    )
    .unwrap();

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        for (file, want) in [
            ("a.ts", "typescript"),
            ("b.tsx", "typescriptreact"),
            ("c.js", "javascript"),
            ("d.jsx", "javascriptreact"),
            ("e.rs", "rust"),
            ("f.css", "css"),
            ("g.htm", "html"),
        ] {
            let ext = file.rsplit('.').next().unwrap().to_string();
            let mut cmds = BTreeMap::new();
            cmds.insert(
                ext,
                re::config::LspServerCmd {
                    command: py.to_str().unwrap().to_string(),
                    args: vec![script.to_string_lossy().into_owned()],
                },
            );
            let mgr = re::lsp::LspManager::new(
                re::config::LspConfig {
                    enabled: true,
                    commands: cmds,
                },
                dir.clone(),
            );
            let f = dir.join(file);
            std::fs::write(&f, "x\n").unwrap();
            let errors = mgr
                .file_changed_report(&f, std::time::Duration::from_secs(5))
                .await;
            assert_eq!(errors.len(), 1, "{file}: {errors:?}");
            assert_eq!(errors[0].message, format!("opened as {want}"), "{file}");
        }
    });
    std::fs::remove_dir_all(&dir).ok();
}

/// With two candidates for an extension, a first one that dies on start hands over to the
/// second, which keeps serving later edits (the failed one is skipped, not retried).
#[test]
fn a_failed_candidate_hands_over_to_the_next_one() {
    let Some(py) = python() else {
        eprintln!("skipping: no python3 on PATH");
        return;
    };
    let dir = std::env::temp_dir().join("re-test-lsp-handover");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // `.py` has three built-in candidates (py-analyzer, pyright-langserver, pylsp). Put stand-in
    // binaries for all of them on a private PATH — hermetic whatever else is installed: the two
    // first crash, the third is the fake server that must take over.
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let write_exec = |name: &str, body: String| {
        use std::os::unix::fs::PermissionsExt;
        let path = bin.join(name);
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    let starts = dir.join("starts.txt");
    for name in ["py-analyzer", "pyright-langserver"] {
        write_exec(
            name,
            format!("#!/bin/sh\necho x >> {}\nexit 1\n", starts.display()),
        );
    }
    let fake = dir.join("fake_ls.py");
    std::fs::write(&fake, FAKE_SERVER).unwrap();
    write_exec(
        "pylsp",
        format!("#!/bin/sh\nexec {} {}\n", py.display(), fake.display()),
    );

    let old_path = std::env::var_os("PATH").unwrap_or_default();
    let mut paths = vec![bin.clone()];
    paths.extend(std::env::split_paths(&old_path));
    // SAFETY: this test is the only one in this binary that changes PATH, and sets it before
    // any server is started.
    unsafe { std::env::set_var("PATH", std::env::join_paths(paths).unwrap()) };

    let source = dir.join("a.py");
    std::fs::write(&source, "x = 1\n").unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let mgr = re::lsp::LspManager::new(
            re::config::LspConfig {
                enabled: true,
                commands: BTreeMap::new(),
            },
            dir.clone(),
        );
        for round in 1..=3 {
            let errors = mgr
                .file_changed_report(&source, std::time::Duration::from_secs(5))
                .await;
            assert_eq!(
                errors.len(),
                1,
                "round {round}: the second candidate must serve: {errors:?}"
            );
        }
        let tried = std::fs::read_to_string(&starts).unwrap_or_default();
        assert_eq!(
            tried.len(),
            4,
            "py-analyzer and pyright-langserver were started {} times, want once each (4 bytes)",
            tried.len() / 2
        );
        let st = mgr.status().await;
        assert_eq!(
            st.iter().map(|s| s.0.as_str()).collect::<Vec<_>>(),
            vec!["pylsp"],
            "{st:?}"
        );
        for failed in ["py-analyzer", "pyright"] {
            assert!(
                mgr.missing_hints()
                    .iter()
                    .any(|h| h.starts_with(&format!("{failed}: failed to start"))),
                "{failed} failure hint missing: {:?}",
                mgr.missing_hints()
            );
        }
    });
    unsafe { std::env::set_var("PATH", old_path) };
    std::fs::remove_dir_all(&dir).ok();
}

/// A stand-in for rust-analyzer: it wants `didSave`, reports its flycheck through `$/progress`,
/// and publishes the check's error only after the save, never on open or change. It records
/// which notifications it saw in `seen.log`, and a `release` file lets the test hold the check
/// open so the "busy" state can be observed.
const FAKE_SAVE_SERVER: &str = r#"
import json, os, sys, time
LOG = os.path.join(os.path.dirname(os.path.abspath(__file__)), "seen.log")
RELEASE = os.path.join(os.path.dirname(os.path.abspath(__file__)), "release")
def read_msg():
    h = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line or line in (b"\r\n", b"\n"): break
        k, _, v = line.decode().partition(":"); h[k.strip().lower()] = v.strip()
    n = int(h.get("content-length", "0"))
    return json.loads(sys.stdin.buffer.read(n)) if n else None
def send(m):
    b = json.dumps(m).encode(); sys.stdout.buffer.write(b"Content-Length: %d\r\n\r\n" % len(b) + b); sys.stdout.buffer.flush()
def log(s):
    open(LOG, "a").write(s + "\n")
while True:
    m = read_msg()
    if m is None: break
    method = m.get("method")
    if method: log(method)
    if method == "workspace/didChangeWatchedFiles":
        log("watched=" + ",".join(str(c["type"]) for c in m["params"]["changes"]))
    if method == "initialize":
        log("watched-cap=" + str(m["params"]["capabilities"].get("workspace", {}).get("didChangeWatchedFiles")))
        log("progress-cap=" + str(m["params"]["capabilities"].get("window", {}).get("workDoneProgress")))
        send({"jsonrpc": "2.0", "id": m["id"], "result": {"capabilities": {
            "textDocumentSync": {"openClose": True, "change": 1, "save": {"includeText": False}}}}})
    elif method == "textDocument/didSave":
        uri = m["params"]["textDocument"]["uri"]
        send({"jsonrpc": "2.0", "method": "$/progress", "params": {"token": "flycheck", "value":
              {"kind": "begin", "title": "cargo check", "percentage": 0}}})
        send({"jsonrpc": "2.0", "method": "$/progress", "params": {"token": "flycheck", "value":
              {"kind": "report", "message": "3/10", "percentage": 30}}})
        while not os.path.exists(RELEASE): time.sleep(0.02)
        send({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": {"uri": uri, "diagnostics": [
            {"message": "check error", "severity": 1,
             "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}}}]}})
        send({"jsonrpc": "2.0", "method": "$/progress", "params": {"token": "flycheck", "value": {"kind": "end"}}})
    elif "id" in m:
        send({"jsonrpc": "2.0", "id": m["id"], "result": None})
"#;

#[test]
fn a_save_runs_the_servers_check_and_its_progress_shows() {
    let Some(py) = python() else {
        eprintln!("skipping: no python3 on PATH");
        return;
    };
    let dir = std::env::temp_dir().join("re-test-lsp-save");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("save_ls.py");
    std::fs::write(&script, FAKE_SAVE_SERVER).unwrap();
    let source = dir.join("sample.rs");
    std::fs::write(&source, "fn main() {}\n").unwrap();

    let mut cmds = BTreeMap::new();
    cmds.insert(
        "rs".to_string(),
        re::config::LspServerCmd {
            command: py.to_str().unwrap().to_string(),
            args: vec![script.to_string_lossy().into_owned()],
        },
    );
    let cfg = re::config::LspConfig {
        enabled: true,
        commands: cmds,
    };

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let mgr = re::lsp::LspManager::new(cfg, dir.clone());
        let mut ui = mgr.subscribe();
        re::lsp::file_changed(&mgr, &source).await;

        // 1. The check is running: the sidebar can say so, with the server's own words.
        let mut busy = String::new();
        for _ in 0..100 {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            if let Some((_, label)) = mgr.activity().await.into_iter().next() {
                busy = label;
                break;
            }
        }
        assert_eq!(
            busy, "cargo check 3/10 30%",
            "progress label while the check runs"
        );
        let mut woke = false;
        while ui.try_recv().is_ok() {
            woke = true;
        }
        assert!(woke, "a progress change must wake the UI");
        assert!(
            mgr.status()
                .await
                .iter()
                .all(|(_, _, e, w)| *e == 0 && *w == 0),
            "the check has not reported yet: {:?}",
            mgr.status().await
        );

        // 2. Let the check finish: its error arrives (it only exists after the save), the
        //    count shows it, and the busy label is gone.
        std::fs::write(dir.join("release"), "").unwrap();
        let mut done = false;
        for _ in 0..100 {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            let st = mgr.status().await;
            if st.iter().any(|(_, alive, e, _w)| *alive && *e == 1)
                && mgr.activity().await.is_empty()
            {
                done = true;
                break;
            }
        }
        assert!(
            done,
            "check result never showed: {:?} {:?}",
            mgr.status().await,
            mgr.activity().await
        );
    });

    let seen = std::fs::read_to_string(dir.join("seen.log")).unwrap();
    assert!(
        seen.contains("progress-cap=True"),
        "must declare progress support: {seen}"
    );
    assert!(seen.contains("textDocument/didOpen"), "{seen}");
    assert!(
        seen.contains("textDocument/didSave"),
        "a server that asked for saves gets them: {seen}"
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// A server that did not ask for saves (no `textDocumentSync.save`) is not sent `didSave`.
#[test]
fn a_server_that_did_not_ask_for_saves_gets_none() {
    let Some(py) = python() else {
        eprintln!("skipping: no python3 on PATH");
        return;
    };
    let dir = std::env::temp_dir().join("re-test-lsp-nosave");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // Same server, but its capabilities carry no `save`.
    let script = dir.join("nosave_ls.py");
    std::fs::write(
        &script,
        FAKE_SAVE_SERVER.replace(
            r#""change": 1, "save": {"includeText": False}"#,
            r#""change": 1"#,
        ),
    )
    .unwrap();
    let source = dir.join("sample.rs");
    std::fs::write(&source, "fn main() {}\n").unwrap();
    let mut cmds = BTreeMap::new();
    cmds.insert(
        "rs".to_string(),
        re::config::LspServerCmd {
            command: py.to_str().unwrap().to_string(),
            args: vec![script.to_string_lossy().into_owned()],
        },
    );
    let cfg = re::config::LspConfig {
        enabled: true,
        commands: cmds,
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let mgr = re::lsp::LspManager::new(cfg, dir.clone());
        re::lsp::file_changed(&mgr, &source).await;
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    });
    let seen = std::fs::read_to_string(dir.join("seen.log")).unwrap();
    assert!(seen.contains("textDocument/didOpen"), "{seen}");
    assert!(!seen.contains("didSave"), "no save was asked for: {seen}");
    std::fs::remove_dir_all(&dir).ok();
}

/// A bulk change reaches the server as ONE `didChangeWatchedFiles` carrying every file with its
/// type (created / changed / deleted), however many there are, and the capability is declared.
#[test]
fn a_bulk_change_is_sent_as_one_watched_files_batch() {
    let Some(py) = python() else {
        eprintln!("skipping: no python3 on PATH");
        return;
    };
    let dir = std::env::temp_dir().join("re-test-lsp-watched-batch");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("batch_ls.py");
    std::fs::write(&script, FAKE_SAVE_SERVER).unwrap();
    std::fs::write(dir.join("release"), "").unwrap();
    let source = dir.join("sample.rs");
    std::fs::write(&source, "fn main() {}\n").unwrap();
    let mut cmds = BTreeMap::new();
    cmds.insert(
        "rs".to_string(),
        re::config::LspServerCmd {
            command: py.to_str().unwrap().to_string(),
            args: vec![script.to_string_lossy().into_owned()],
        },
    );
    let cfg = re::config::LspConfig {
        enabled: true,
        commands: cmds,
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let mgr = re::lsp::LspManager::new(cfg, dir.clone());
        re::lsp::file_changed(&mgr, &source).await; // starts the server
        let batch: Vec<(std::path::PathBuf, u8)> = (0..50)
            .map(|i| {
                (
                    dir.join(format!("f{i}.go")),
                    if i == 0 {
                        3
                    } else if i < 10 {
                        1
                    } else {
                        2
                    },
                )
            })
            .collect();
        mgr.watched_batch(&batch).await;
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    });
    let seen = std::fs::read_to_string(dir.join("seen.log")).unwrap();
    assert!(
        seen.contains("watched-cap=Some") || seen.contains("watched-cap={"),
        "{seen}"
    );
    let lines: Vec<&str> = seen.lines().filter(|l| l.starts_with("watched=")).collect();
    assert_eq!(lines.len(), 1, "one message for all 50 files: {seen}");
    let types: Vec<&str> = lines[0]["watched=".len()..].split(',').collect();
    assert_eq!(types.len(), 50, "{}", lines[0]);
    assert_eq!(types[0], "3", "deleted");
    assert_eq!(types[1], "1", "created");
    assert_eq!(types[49], "2", "changed");
    std::fs::remove_dir_all(&dir).ok();
}

/// After one file is synced, the server's OTHER open files are pulled again in the background:
/// an edit in a.rs changes the problems of b.rs, and a pull-only server never says so itself.
#[test]
fn syncing_a_file_refreshes_the_diagnostics_of_the_other_open_files() {
    let Some(py) = python() else {
        eprintln!("skipping: no python3 on PATH");
        return;
    };
    let dir = std::env::temp_dir().join("re-test-lsp-sibling-refresh");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("pull_ls.py");
    // pull-only server that logs the uri of every textDocument/diagnostic request
    std::fs::write(
        &script,
        r#"
import json, os, sys
LOG = os.path.join(os.path.dirname(os.path.abspath(__file__)), "pulls.log")
def read_msg():
    h = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line or line in (b"\r\n", b"\n"): break
        k, _, v = line.decode().partition(":"); h[k.strip().lower()] = v.strip()
    n = int(h.get("content-length", "0"))
    return json.loads(sys.stdin.buffer.read(n)) if n else None
def send(m):
    b = json.dumps(m).encode(); sys.stdout.buffer.write(b"Content-Length: %d\r\n\r\n" % len(b) + b); sys.stdout.buffer.flush()
while True:
    m = read_msg()
    if m is None: break
    if m.get("method") == "initialize":
        send({"jsonrpc": "2.0", "id": m["id"], "result": {"capabilities": {"diagnosticProvider": {}}}})
    elif m.get("method") == "textDocument/diagnostic":
        open(LOG, "a").write(m["params"]["textDocument"]["uri"].rsplit("/", 1)[-1] + "\n")
        send({"jsonrpc": "2.0", "id": m["id"], "result": {"kind": "full", "items": []}})
    elif "id" in m:
        send({"jsonrpc": "2.0", "id": m["id"], "result": None})
"#,
    )
    .unwrap();
    let (a, b) = (dir.join("a.rs"), dir.join("b.rs"));
    std::fs::write(&a, "fn a() {}\n").unwrap();
    std::fs::write(&b, "fn b() {}\n").unwrap();
    let mut cmds = BTreeMap::new();
    cmds.insert(
        "rs".to_string(),
        re::config::LspServerCmd {
            command: py.to_str().unwrap().to_string(),
            args: vec![script.to_string_lossy().into_owned()],
        },
    );
    let cfg = re::config::LspConfig {
        enabled: true,
        commands: cmds,
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let mgr = re::lsp::LspManager::new(cfg, dir.clone());
        re::lsp::file_changed(&mgr, &b).await; // b is open now
        std::fs::remove_file(dir.join("pulls.log")).ok();
        re::lsp::file_changed(&mgr, &a).await; // editing a must refresh b
        tokio::time::sleep(std::time::Duration::from_millis(600)).await;
    });
    let pulls = std::fs::read_to_string(dir.join("pulls.log")).unwrap_or_default();
    assert!(
        pulls.lines().any(|l| l == "a.rs"),
        "the edited file is pulled: {pulls:?}"
    );
    assert!(
        pulls.lines().any(|l| l == "b.rs"),
        "the sibling is refreshed too: {pulls:?}"
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// Fake LSP server #3: a *navigation* server. It advertises the four providers the `lsp_*` tools
/// need — two at the top level of `capabilities` (rust-analyzer's spelling), two nested under
/// `textDocument` (the LSP spec's) so both are exercised — and answers definition, references,
/// hover and documentSymbol with realistic payloads. It also pushes no diagnostics: navigation is
/// a separate round trip from the one the sidebar watches.
const FAKE_NAV_SERVER: &str = r#"
import json, sys

def read_msg():
    h = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line or line in (b"\r\n", b"\n"): break
        k, _, v = line.decode().partition(":"); h[k.strip().lower()] = v.strip()
    n = int(h.get("content-length", "0"))
    return json.loads(sys.stdin.buffer.read(n)) if n else None

def send(m):
    b = json.dumps(m).encode(); sys.stdout.buffer.write(b"Content-Length: %d\r\n\r\n" % len(b) + b); sys.stdout.buffer.flush()

def loc(uri, line):
    return {"uri": uri, "range": {"start": {"line": line, "character": 0},
                                  "end": {"line": line, "character": 1}}}

while True:
    m = read_msg()
    if m is None: break
    method = m.get("method")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": m["id"], "result": {"capabilities": {
            "definitionProvider": True, "referencesProvider": True,
            "textDocument": {"hoverProvider": {}, "documentSymbolProvider": True}}}})
    elif method == "textDocument/definition":
        uri = m["params"]["textDocument"]["uri"]
        send({"jsonrpc": "2.0", "id": m["id"], "result": loc(uri, 3)})
    elif method == "textDocument/references":
        uri = m["params"]["textDocument"]["uri"]
        send({"jsonrpc": "2.0", "id": m["id"], "result": [loc(uri, 0), loc(uri, 5)]})
    elif method == "textDocument/hover":
        send({"jsonrpc": "2.0", "id": m["id"], "result": {"contents": [
            {"kind": "markdown", "value": "fn go() -> u32"}, "Docs here."]}})
    elif method == "textDocument/documentSymbol":
        send({"jsonrpc": "2.0", "id": m["id"], "result": [{
            "name": "outer", "kind": 12, "range": {"start": {"line": 0}},
            "selectionRange": {"start": {"line": 0}},
            "children": [{"name": "inner", "kind": 6, "detail": "() -> u32",
                          "range": {"start": {"line": 1}},
                          "selectionRange": {"start": {"line": 1}}}]}]})
    elif "id" in m:
        send({"jsonrpc": "2.0", "id": m["id"], "result": None})
"#;

/// The four `lsp_*` tools end to end: a real language-server process, the real manager (which
/// starts it, syncs the file and checks the provider), and the real tool dispatch — so what is
/// verified is the whole path a model's call takes, not just the formatters. The unit tests in
/// `src/tools/lsp_tools/tests.rs` cover rendering; this covers wiring: 1-based lines in, 0-based
/// out, source shown beside each location, and every provider found wherever it is advertised.
#[test]
fn navigation_tools_answer_through_the_registry() {
    let Some(py) = python() else {
        eprintln!("skipping navigation_tools: no python3 on PATH");
        return;
    };
    let dir = std::env::temp_dir().join("re-test-lsp-nav");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("nav_ls.py");
    std::fs::write(&script, FAKE_NAV_SERVER).unwrap();
    // Six lines: the fake points at line 4 (0-based 3) and at lines 1 and 6 for references.
    let source = dir.join("hello.rs");
    std::fs::write(
        &source,
        "fn one() {}\nfn two() {}\nfn three() {}\nfn four() {}\nfn five() {}\nfn six() {}\n",
    )
    .unwrap();

    let mut cmds = BTreeMap::new();
    cmds.insert(
        "rs".to_string(),
        re::config::LspServerCmd {
            command: py.to_str().unwrap().to_string(),
            args: vec![script.to_string_lossy().into_owned()],
        },
    );
    let cfg = re::config::LspConfig {
        enabled: true,
        commands: cmds,
    };

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let out = rt.block_on(async {
        let mgr = std::sync::Arc::new(re::lsp::LspManager::new(cfg, dir.clone()));
        let mut reg = re::tools::Registry::new(dir.clone(), &[]);
        reg.set_lsp(Some(mgr));

        // The model's 1-based line in, the server's 0-based one behind it.
        let definition = reg
            .run(
                "lsp_definition",
                &serde_json::json!({ "path": "hello.rs", "line": 4 }),
            )
            .await;
        let references = reg
            .run(
                "lsp_references",
                &serde_json::json!({ "path": "hello.rs", "line": 1 }),
            )
            .await;
        let hover = reg
            .run(
                "lsp_hover",
                &serde_json::json!({ "path": "hello.rs", "line": 4 }),
            )
            .await;
        let symbols = reg
            .run("lsp_symbols", &serde_json::json!({ "path": "hello.rs" }))
            .await;
        (definition, references, hover, symbols)
    });

    // definition: the model's 1-based line became the server's 0-based one, and the source line
    // came back beside it so the hit can be judged without another `read`.
    assert!(out.0.ok, "lsp_definition failed: {}", out.0.output);
    assert_eq!(
        out.0.output, "hello.rs:4: fn four() {}",
        "the 1-based line became the server's 0-based one, and its source came back beside it"
    );

    // references: every use, in order, each with its own source line.
    assert!(out.1.ok, "lsp_references failed: {}", out.1.output);
    assert_eq!(
        out.1.output, "hello.rs:1: fn one() {}\nhello.rs:6: fn six() {}",
        "every use, each with its own source line"
    );

    // hover: every part of `contents` is shown, code first then the docs.
    assert!(out.2.ok, "lsp_hover failed: {}", out.2.output);
    assert_eq!(
        out.2.output, "fn go() -> u32\n\nDocs here.",
        "code first, then the docs"
    );

    // symbols: nested outline indented one level per depth, lines 1-based as always.
    assert!(out.3.ok, "lsp_symbols failed: {}", out.3.output);
    assert_eq!(
        out.3.output, "    1  function outer\n      2  method inner  () -> u32",
        "nested outline, indented one level per depth"
    );

    std::fs::remove_dir_all(&dir).ok();
}

/// A server without a provider must be told about by name: the model then knows to fall back to
/// `search`/`read` instead of concluding the symbol does not exist. (The diagnostics-only fake
/// from `hello_lsp` advertises no navigation providers at all.)
#[test]
fn an_unadvertised_provider_is_named_in_the_error() {
    let Some(py) = python() else {
        eprintln!("skipping provider_check: no python3 on PATH");
        return;
    };
    let dir = std::env::temp_dir().join("re-test-lsp-nocap");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("diag_only_ls.py");
    std::fs::write(&script, FAKE_SERVER).unwrap();
    let source = dir.join("hello.rs");
    std::fs::write(&source, "fn main() {}\n").unwrap();

    let mut cmds = BTreeMap::new();
    cmds.insert(
        "rs".to_string(),
        re::config::LspServerCmd {
            command: py.to_str().unwrap().to_string(),
            args: vec![script.to_string_lossy().into_owned()],
        },
    );
    let cfg = re::config::LspConfig {
        enabled: true,
        commands: cmds,
    };

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let out = rt.block_on(async {
        let mgr = std::sync::Arc::new(re::lsp::LspManager::new(cfg, dir.clone()));
        let mut reg = re::tools::Registry::new(dir.clone(), &[]);
        reg.set_lsp(Some(mgr));
        reg.run(
            "lsp_definition",
            &serde_json::json!({ "path": "hello.rs", "line": 1 }),
        )
        .await
    });

    // A failed query is a normal tool failure (the turn keeps going), and its message names both
    // the server and the capability it lacks, so the model can fall back to `search`/`read`.
    assert!(!out.ok, "a missing provider must not look like success");
    assert!(
        out.output.contains("definitionProvider"),
        "the error must name the missing capability: {}",
        out.output
    );
    std::fs::remove_dir_all(&dir).ok();
}
