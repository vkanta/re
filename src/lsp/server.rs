//! Spawning a language server process: the child, its writer/reader/status tasks and the
//! `initialize` handshake. One module per concern so each piece stays readable.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::{Value, json};
use tokio::process::Command;
use tokio::sync::{Mutex, mpsc};

use super::builtins::LangSpec;
use super::client::{Inner, LspClient};
use super::protocol::dispatch;

const INIT_TIMEOUT: Duration = Duration::from_secs(15);

/// Spawn `spec` and complete the handshake; the returned client owns the pipe tasks.
pub(crate) async fn start_server(
    spec: &LangSpec,
    root: &Path,
    ui_subs: Arc<std::sync::Mutex<Vec<mpsc::UnboundedSender<()>>>>,
) -> Result<Arc<LspClient>> {
    let mut child = spawn_child(spec, root)?;
    drain_stderr(child.stderr.take(), &spec.name);
    let stdin = child.stdin.take().context("stdin of lsp child")?;
    let stdout = child.stdout.take().context("stdout of lsp child")?;

    let inner = Arc::new(Inner {
        pending: Mutex::new(HashMap::new()),
        next_id: AtomicU64::new(0),
        alive: AtomicBool::new(true),
        diags: Mutex::new(HashMap::new()),
        diags_changed: tokio::sync::Notify::new(),
        diags_by_sev: std::sync::Mutex::new(Default::default()),
        progress: std::sync::Mutex::new(BTreeMap::new()),
        ui_subs,
        server_caps: Mutex::new(Value::Null),
    });
    let (tx, rx) = mpsc::unbounded_channel::<Vec<u8>>();
    spawn_writer(stdin, rx, inner.clone());
    // The reader answers the server's own requests through the writer.
    let reply_tx = tx.clone();
    spawn_reader(stdout, inner.clone(), spec.name.clone(), reply_tx);
    spawn_status_watcher(child, inner.clone());

    let client = Arc::new(LspClient::new(spec.name.clone(), inner.clone(), tx));
    handshake(&client, root).await?;
    Ok(client)
}

/// Unix: /bin/sh -c is not involved here — the server binary runs directly, in `root`.
fn spawn_child(spec: &LangSpec, root: &Path) -> Result<tokio::process::Child> {
    let mut cmd = Command::new(&spec.command);
    cmd.args(&spec.args)
        .current_dir(root)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    cmd.spawn().with_context(|| format!("spawning lsp `{}`", spec.command))
}

/// Drain stderr to logs so a chatty server cannot block on a full pipe.
fn drain_stderr(stderr: Option<tokio::process::ChildStderr>, name: &str) {
    let Some(stderr) = stderr else { return };
    let name = name.to_string();
    tokio::spawn(async move {
        use tokio::io::AsyncBufReadExt;
        let mut lines = tokio::io::BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            tracing::debug!(server = %name, "[lsp stderr] {line}");
        }
    });
}

/// Writer task: everything the client sends goes out in order; a closed stdin means down.
fn spawn_writer(
    stdin: tokio::process::ChildStdin,
    mut rx: mpsc::UnboundedReceiver<Vec<u8>>,
    inner: Arc<Inner>,
) {
    tokio::spawn(async move {
        use tokio::io::AsyncWriteExt;
        let mut stdin = stdin;
        while let Some(bytes) = rx.recv().await {
            if stdin.write_all(&bytes).await.is_err() || stdin.flush().await.is_err() {
                break;
            }
        }
        inner.alive.store(false, Ordering::Relaxed);
    });
}

/// Reader task: demultiplex responses and handle notifications (diagnostics, `$/progress`).
fn spawn_reader(
    stdout: tokio::process::ChildStdout,
    inner: Arc<Inner>,
    name: String,
    reply_tx: mpsc::UnboundedSender<Vec<u8>>,
) {
    tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut stdout = stdout;
        let mut dec = crate::mcp::FrameDecoder::new();
        let mut buf = vec![0u8; 65536];
        loop {
            match stdout.read(&mut buf).await {
                Ok(0) => break, // EOF → server exited
                Ok(n) => {
                    if let Ok(frames) = dec.push(&buf[..n]) {
                        for msg in frames {
                            dispatch(inner.clone(), name.clone(), msg, &reply_tx).await;
                        }
                    } else {
                        tracing::warn!(server = %name, "[lsp] malformed frame");
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        inner.alive.store(false, Ordering::Relaxed);
    });
}

/// Status task: mark down when the child exits (and tell the UI right away).
fn spawn_status_watcher(mut child: tokio::process::Child, inner: Arc<Inner>) {
    tokio::spawn(async move {
        let _ = child.wait().await;
        inner.alive.store(false, Ordering::Relaxed);
        // Requests still waiting for an answer will never get one: drop their senders so
        // each fails now ("went away") instead of sitting out its timeout. A binary that
        // exits at once (the rustup stub, a `tsc` without `--lsp`) otherwise costs the
        // whole 15s `initialize` wait.
        inner.pending.lock().await.clear();
        // A dead server reports nothing: drop its stale diagnostic counts so the
        // sidebar never shows "⚠5" from a process that is no longer running.
        inner.diags.lock().await.clear();
        crate::lock_unpoisoned(&inner.diags_by_sev).clear();
        crate::lock_unpoisoned(&inner.progress).clear();
        inner.diags_changed.notify_waiters(); // a waiting edit must not sit out its timeout
        if let Ok(subs) = inner.ui_subs.lock() {
            for tx in subs.iter() {
                let _ = tx.send(());
            }
        }
    });
}

/// The `initialize` params: the capabilities that decide what a server pushes at all.
fn init_params(root: &Path) -> Value {
    json!({
        "processId": std::process::id(),
        "clientInfo": { "name": "re", "version": env!("CARGO_PKG_VERSION") },
        "locale": "en",
        "rootUri": super::protocol::path_to_uri(root),
        "capabilities": {
            "textDocument": {
                // Diagnostic pull support: servers that answer `textDocument/diagnostic`
                // are polled after each sync (rust-analyzer needs this when it does not
                // push on its own). Push support keeps publish-driven updates working.
                "diagnostic": {
                    "dynamicRegistration": false,
                    "relatedDocumentSupport": false,
                },
                "publishDiagnostics": {
                    "relatedInformation": true,
                    "versionSupport": false,
                    "tagSupport": { "valueSet": [1, 2] },
                },
            },
            // rust-analyzer gates its analysis on these; harmless for servers that ignore them.
            "workspace": {
                "advanced": { "parentProcess": {} },
                // Servers (gopls, pyright, tsserver, rust-analyzer) ask to be told about
                // on-disk changes to manifests and unopened files; `re` sends them after
                // every edit. The registrations they send back are answered with null.
                "didChangeWatchedFiles": { "dynamicRegistration": true },
            },
            // Lets the server report what it is doing (indexing, `cargo check`) via `$/progress`;
            // the sidebar shows it, so a quiet server is told apart from a busy one.
            "window": { "workDoneProgress": true },
        }
    })
}

/// Handshake: initialize → remember capabilities → initialized notification.
async fn handshake(client: &LspClient, root: &Path) -> Result<()> {
    let init_result = client.request("initialize", init_params(root), INIT_TIMEOUT).await?;
    *client.server_caps_mut().lock().await = init_result
        .get("capabilities")
        .cloned()
        .unwrap_or(Value::Null);
    client.notify("initialized", json!({}));
    Ok(())
}