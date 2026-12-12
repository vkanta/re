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

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use tokio::process::Command;
use tokio::sync::{Mutex, mpsc, oneshot};

use crate::config::LspConfig;

/// How long to wait for a server's `initialize` response.
const INIT_TIMEOUT: Duration = Duration::from_secs(15);

/// How long to wait for one `textDocument/diagnostic` pull (analysis can be slow on first
/// pass over a large crate; the UI keeps its previous counts until this resolves).
const PULL_TIMEOUT: Duration = Duration::from_secs(30);

// ---------------------------------------------------------------------------
// Built-in language → command table (first match wins)
// ---------------------------------------------------------------------------

pub struct LangServer {
    pub name: &'static str,
    pub extensions: &'static [&'static str],
    pub command: &'static str,
    pub args: &'static [&'static str],
}

const BUILTINS: &[LangServer] = &[
    LangServer {
        name: "rust-analyzer",
        extensions: &["rs"],
        command: "rust-analyzer",
        args: &[],
    },
    LangServer {
        name: "pyright",
        extensions: &["py", "pyi"],
        command: "pyright-langserver",
        args: &["--stdio"],
    },
    // TypeScript 7 is native and has no tsserver; its own `tsc` is the language server. It is
    // tried first. A `tsc` that predates `--lsp` (TypeScript 5) exits at once, the start fails
    // and the next candidate is used.
    LangServer {
        name: "tsc-lsp",
        extensions: &["ts", "tsx", "js", "jsx", "mjs", "cjs"],
        command: "tsc",
        args: &["--lsp", "--stdio"],
    },
    LangServer {
        name: "typescript-language-server",
        extensions: &["ts", "tsx", "js", "jsx", "mjs", "cjs"],
        command: "typescript-language-server",
        args: &["--stdio"],
    },
    LangServer {
        name: "pylsp",
        extensions: &["py"],
        command: "pylsp",
        args: &[],
    },
    LangServer {
        name: "gopls",
        extensions: &["go"],
        command: "gopls",
        args: &[],
    },
    // vscode-langservers-extracted ships these two.
    LangServer {
        name: "vscode-css-language-server",
        extensions: &["css", "scss", "less"],
        command: "vscode-css-language-server",
        args: &["--stdio"],
    },
    LangServer {
        name: "vscode-html-language-server",
        extensions: &["html", "htm"],
        command: "vscode-html-language-server",
        args: &["--stdio"],
    },
    // Eclipse JDT LS: the de-facto Java server. It is a launcher script (often `jdtls`) that
    // needs a JDK on `$PATH`; when absent its start fails and the sidebar says why.
    LangServer {
        name: "jdtls",
        extensions: &["java"],
        command: "jdtls",
        args: &[],
    },
];

/// The LSP `languageId` for a file extension. Servers key their behaviour on it: the
/// TypeScript server wants `typescript`/`typescriptreact`, not the extension. An extension
/// without an entry is sent as is.
fn language_id(ext: &str) -> &str {
    match ext {
        "rs" => "rust",
        "py" | "pyi" => "python",
        "ts" => "typescript",
        "tsx" => "typescriptreact",
        "js" | "mjs" | "cjs" => "javascript",
        "jsx" => "javascriptreact",
        "htm" => "html",
        "go" => "go",
        "java" => "java",
        other => other,
    }
}

/// All server candidates for a path, best first: the config override (if any), then every
/// built-in matching the extension. `.py` has two (pyright, pylsp) so a machine with only
/// one of them still gets diagnostics — the old single-match table silently did nothing
/// when pyright was absent.
fn candidates_for(path: &Path, cfg: &LspConfig) -> Vec<LangSpec> {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(cmd) = cfg.commands.get(ext) {
        out.push(LangSpec {
            name: format!("{ext}-lsp"),
            command: cmd.command.clone(),
            args: cmd.args.clone(),
        });
    }
    for b in BUILTINS.iter().filter(|s| s.extensions.contains(&ext)) {
        out.push(LangSpec {
            name: b.name.to_string(),
            command: b.command.to_string(),
            args: b.args.iter().map(|s| s.to_string()).collect(),
        });
    }
    out
}

/// Resolve the language server for a file path, preferring config overrides over built-ins.
fn resolve_server(path: &Path, cfg: &LspConfig) -> Option<LangSpec> {
    candidates_for(path, cfg).into_iter().next()
}

/// True when `cmd` resolves to a file on `$PATH` (same rule the LSP integration tests use).
pub fn binary_on_path(cmd: &str) -> bool {
    let Some(paths) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&paths).any(|dir| dir.join(cmd).is_file())
}

/// One problem a language server reported for a file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diag {
    /// 1-based, as editors and compilers print them.
    pub line: u64,
    pub col: u64,
    /// LSP severity: 1 error, 2 warning, 3 information, 4 hint. A server that omits it is
    /// taken to mean an error, the safer reading.
    pub severity: u64,
    pub message: String,
}

/// What a server last published for one file.
#[derive(Default)]
struct Published {
    items: Vec<Diag>,
    /// Bumped on every publish or pull result for this file, including an empty one.
    generation: u64,
}

/// `Some(include_text)` when a `textDocumentSync` capability asks for `didSave`. The bare number
/// form (1 or 2) carries no save option, so it asks for nothing.
fn save_support_of(sync: &Value) -> Option<bool> {
    match sync.get("save")? {
        Value::Bool(true) => Some(false),
        Value::Object(o) => Some(
            o.get("includeText")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        ),
        _ => None,
    }
}

/// One running task a server reported through `$/progress`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Task {
    title: String,
    message: String,
    percentage: Option<u64>,
}

impl Task {
    /// The sidebar text, e.g. `cargo check 3/10` or `Indexing 40%`.
    fn label(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        for p in [&self.title, &self.message] {
            if !p.is_empty() {
                parts.push(p.clone());
            }
        }
        if let Some(pct) = self.percentage {
            parts.push(format!("{pct}%"));
        }
        parts.join(" ")
    }

    /// Fold a `begin` or `report` value into the task: a report that leaves a field out keeps
    /// what `begin` said (servers send the title once).
    fn update(&mut self, value: &Value) {
        let text = |k: &str| {
            value
                .get(k)
                .and_then(Value::as_str)
                .map(|t| t.trim().to_string())
        };
        if let Some(t) = text("title") {
            self.title = t;
        }
        if let Some(m) = text("message") {
            self.message = m;
        }
        if let Some(p) = value.get("percentage").and_then(Value::as_u64) {
            self.percentage = Some(p);
        }
    }
}

fn parse_diags(list: &[Value]) -> Vec<Diag> {
    list.iter()
        .map(|d| {
            let start = d.get("range").and_then(|r| r.get("start"));
            let pos = |key: &str| {
                start
                    .and_then(|s| s.get(key))
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
            };
            Diag {
                line: pos("line") + 1,
                col: pos("character") + 1,
                severity: d.get("severity").and_then(Value::as_u64).unwrap_or(1),
                message: d
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            }
        })
        .collect()
}

/// Record what the server said about `uri` and wake anyone waiting for it. An empty list
/// removes the entry from the sidebar count but still bumps the generation.
async fn store_diags(inner: &Inner, uri: &str, items: Vec<Diag>) {
    {
        let mut diags = inner.diags.lock().await;
        let entry = diags.entry(uri.to_string()).or_default();
        entry.items = items;
        entry.generation += 1;
        recount_diags(inner, &diags);
    }
    wake_diag_listeners(inner);
}

/// Drop everything stored for `uri` (the file was deleted) so its problems stop counting in
/// the sidebar. Returns whether anything was removed.
async fn forget_diags(inner: &Inner, uri: &str) -> bool {
    let removed = {
        let mut diags = inner.diags.lock().await;
        let removed = diags.remove(uri).is_some();
        if removed {
            recount_diags(inner, &diags);
        }
        removed
    };
    if removed {
        wake_diag_listeners(inner);
    }
    removed
}

/// Recompute the per-severity totals from scratch: file counts are small and this keeps the
/// map exact (no drift when a publish replaces an older one or a file disappears).
fn recount_diags(inner: &Inner, diags: &HashMap<String, Published>) {
    let mut by_sev: std::collections::BTreeMap<u64, usize> = Default::default();
    for p in diags.values() {
        for d in &p.items {
            *by_sev.entry(d.severity).or_default() += 1;
        }
    }
    *crate::lock_unpoisoned(&inner.diags_by_sev) = by_sev;
}

fn wake_diag_listeners(inner: &Inner) {
    inner.diags_changed.notify_waiters();
    if let Ok(subs) = inner.ui_subs.lock() {
        for tx in subs.iter() {
            let _ = tx.send(());
        }
    }
}

#[derive(Clone)]
struct LangSpec {
    name: String,
    command: String,
    args: Vec<String>,
}

// ---------------------------------------------------------------------------
// Per-server client state (one per running language server process)
// ---------------------------------------------------------------------------

struct Inner {
    pending: Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>,
    next_id: AtomicU64,
    alive: AtomicBool,
    /// Latest diagnostics keyed by URI string, with a per-URI publish counter so a caller can
    /// tell "the server answered after my change" from "this is the answer to an older one".
    diags: Mutex<HashMap<String, Published>>,
    /// Woken whenever `diags` changes, for [`LspClient::sync_and_report`] to wait on.
    diags_changed: tokio::sync::Notify,
    /// Per-severity diagnostic counts across all files (keyed by LSP severity: 1 error,
    /// 2 warning, ...), kept in step with `diags` so the sidebar can read them without taking
    /// the lock (a busy lock used to read as "0 problems").
    diags_by_sev: std::sync::Mutex<std::collections::BTreeMap<u64, usize>>,
    /// Work the server reports as running (`$/progress`), by token. Empty when idle.
    progress: std::sync::Mutex<BTreeMap<String, Task>>,
    /// Shared UI subscriber list (see [`LspManager::subscribe`]): poked whenever something
    /// the sidebar shows changed — diagnostics published, server died — so the TUI refreshes
    /// immediately instead of waiting for its poll tick.
    ui_subs: Arc<std::sync::Mutex<Vec<mpsc::UnboundedSender<()>>>>,
    /// Server capabilities from the `initialize` result. rust-analyzer (and most real
    /// servers) only push `publishDiagnostics` when the client declares support — without
    /// it the server stays silent and the sidebar shows no diagnostics at all.
    server_caps: Mutex<Value>,
}

pub struct LspClient {
    name: String,
    inner: Arc<Inner>,
    tx: mpsc::UnboundedSender<Vec<u8>>,
    /// Files this client has opened (URI strings). Used to avoid duplicate didOpen.
    opened: Mutex<HashSet<String>>,
    /// Per-URI document version, bumped on every didChange. Servers use it to order
    /// updates; a constant version can make them drop or mis-order republishes.
    versions: Mutex<HashMap<String, i64>>,
}

impl LspClient {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn is_alive(&self) -> bool {
        self.inner.alive.load(Ordering::Relaxed)
    }

    /// Total diagnostic count across all open files for this server, split by severity:
    /// (errors, warnings). Errors are LSP severity 1 (plus anything a server reports as more
    /// severe); warnings are severity 2. Information and hints are not counted — they would
    /// make the sidebar badge noisy without being actionable at a glance.
    pub fn diag_counts(&self) -> (usize, usize) {
        let map = crate::lock_unpoisoned(&self.inner.diags_by_sev);
        let errors = map.get(&1).copied().unwrap_or(0);
        let warnings = map.get(&2).copied().unwrap_or(0);
        (errors, warnings)
    }

    /// What the server says it is doing right now (indexing, `cargo check`, ...), or `None`
    /// when it reports no running work. The label is the newest running task's title, with its
    /// message and percentage when it gives them.
    pub fn activity(&self) -> Option<String> {
        let map = crate::lock_unpoisoned(&self.inner.progress);
        map.values().next_back().map(Task::label)
    }

    /// Sync `path` to the server, then wait up to `wait` for the server's answer about it,
    /// and return its errors (severity 1) sorted by position. A server that pulls answers
    /// before `sync_file` returns; a push-only server is waited for. An empty list means no
    /// errors or no answer in time; the caller cannot tell the two apart, and says nothing.
    pub async fn sync_and_report(&self, path: &Path, wait: Duration) -> Result<Vec<Diag>> {
        let uri = path_to_uri(path);
        let before = self.generation(&uri).await;
        self.sync_file(path).await?;
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            // Register for the wake-up before looking, so a publish between the look and the
            // wait is not lost.
            let changed = self.inner.diags_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.generation(&uri).await > before || !self.is_alive() {
                break;
            }
            if tokio::time::timeout_at(deadline, changed).await.is_err() {
                break;
            }
        }
        let diags = self.inner.diags.lock().await;
        let mut errors: Vec<Diag> = diags
            .get(&uri)
            .map(|p| {
                p.items
                    .iter()
                    .filter(|d| d.severity == 1)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        errors.sort_by_key(|d| (d.line, d.col));
        Ok(errors)
    }

    async fn generation(&self, uri: &str) -> u64 {
        self.inner
            .diags
            .lock()
            .await
            .get(uri)
            .map_or(0, |p| p.generation)
    }

    async fn request(&self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        if !self.is_alive() {
            bail!("lsp server `{}` is down", self.name);
        }
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let frame = encode_frame(
            &json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }),
        );
        let (tx, rx) = oneshot::channel();
        self.inner.pending.lock().await.insert(id, tx);
        if self.tx.send(frame).is_err() {
            self.inner.pending.lock().await.remove(&id);
            bail!("lsp server `{}` stdin closed", self.name);
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(Ok(v))) => Ok(v),
            Ok(Ok(Err(msg))) => bail!("lsp `{}`: {msg}", self.name),
            Ok(Err(_)) => bail!("lsp `{}` went away during `{method}`", self.name),
            Err(_) => {
                self.inner.pending.lock().await.remove(&id);
                bail!("lsp `{}` timed out on `{method}` ({timeout:?})", self.name)
            }
        }
    }

    fn notify(&self, method: &str, params: Value) {
        let _ = self.tx.send(encode_frame(
            &json!({ "jsonrpc": "2.0", "method": method, "params": params }),
        ));
    }

    /// Open or update a file in the server and request diagnostics. Safe to call repeatedly;
    /// duplicate opens are skipped (the server already has the content).
    pub async fn sync_file(&self, path: &Path) -> Result<()> {
        let uri = path_to_uri(path);
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading {} for lsp", path.display()))?;
        let is_new = {
            let mut opened = self.opened.lock().await;
            if opened.contains(&uri) {
                false
            } else {
                opened.insert(uri.clone());
                true
            }
        };

        // Monotonic per-URI version: didOpen starts at 1, every didChange increments.
        let mut versions = self.versions.lock().await;
        let version = versions.entry(uri.clone()).or_insert(0);
        *version += 1;
        let version = *version;
        drop(versions);

        if is_new {
            // The LSP languageId (`typescript`, not `ts`): servers key their behaviour on it.
            let lang = path
                .extension()
                .and_then(|e| e.to_str())
                .map(language_id)
                .unwrap_or("plaintext")
                .to_string();
            self.notify(
                "textDocument/didOpen",
                json!({
                    "textDocument": {
                        "uri": uri,
                        "languageId": lang,
                        "version": version,
                        "text": text,
                    }
                }),
            );
        } else {
            self.notify(
                "textDocument/didChange",
                json!({
                    "textDocument": { "uri": uri, "version": version },
                    "contentChanges": [{ "text": text }]
                }),
            );
        }

        // Tell the server the file is saved (it is on disk: the tool wrote it before this
        // call). rust-analyzer runs its `cargo check`/clippy pass on save, so without this
        // only its quick native diagnostics ever appear.
        if let Some(include_text) = self.save_support().await {
            let mut params = json!({ "textDocument": { "uri": uri } });
            if include_text {
                params["text"] = json!(text);
            }
            self.notify("textDocument/didSave", params);
        }

        // Pull-based diagnostics: when the server advertises `diagnosticProvider`, ask for
        // this document's problems right after syncing. Results arrive as a response and are
        // folded into the same per-URI counts publishDiagnostics uses, so the sidebar updates
        // even for servers that never push on their own (rust-analyzer included).
        self.pull_diagnostics(&uri).await;
        Ok(())
    }

    /// The file was deleted from disk: close it in the server (when it was open), tell the
    /// server it is gone, and forget its diagnostics so the sidebar counts stop including it.
    pub async fn file_deleted(&self, path: &Path) {
        let uri = path_to_uri(path);
        let was_open = self.opened.lock().await.remove(&uri);
        self.versions.lock().await.remove(&uri);
        if was_open {
            self.notify(
                "textDocument/didClose",
                json!({ "textDocument": { "uri": uri } }),
            );
            // type 3 = Deleted
            self.notify(
                "workspace/didChangeWatchedFiles",
                json!({ "changes": [{ "uri": uri, "type": 3 }] }),
            );
        }
        forget_diags(&self.inner, &uri).await;
    }

    /// Tell the server a file it may care about (a source file or a manifest such as `go.mod`)
    /// was created (`created`) or changed on disk. Fire-and-forget; works for unopened files.
    pub fn watched_changed(&self, path: &Path, created: bool) {
        self.watched_batch(&[(path.to_path_buf(), if created { 1 } else { 2 })]);
    }

    /// One `workspace/didChangeWatchedFiles` for many files: `(path, type)` with LSP
    /// FileChangeType 1 = Created, 2 = Changed, 3 = Deleted. A single message however long the
    /// list, so a bulk change (code generator, branch switch) costs one notification.
    pub fn watched_batch(&self, changes: &[(PathBuf, u8)]) {
        if changes.is_empty() {
            return;
        }
        let list: Vec<Value> = changes
            .iter()
            .map(|(p, t)| json!({ "uri": path_to_uri(p), "type": t }))
            .collect();
        self.notify(
            "workspace/didChangeWatchedFiles",
            json!({ "changes": list }),
        );
    }

    /// Whether this client has `path` open (it got a `didOpen` and no `didClose`).
    pub async fn is_open(&self, path: &Path) -> bool {
        self.opened.lock().await.contains(&path_to_uri(path))
    }

    /// Pull fresh diagnostics for the other open files (at most `limit`): an edit in one file
    /// changes the problems of its neighbours, and a pull-only server (rust-analyzer) never
    /// says so by itself. Servers that push (gopls, pyright) republish on their own.
    pub async fn refresh_open_except(&self, path: &Path, limit: usize) {
        let me = path_to_uri(path);
        let others: Vec<String> = self
            .opened
            .lock()
            .await
            .iter()
            .filter(|u| **u != me)
            .take(limit)
            .cloned()
            .collect();
        for uri in others {
            self.pull_diagnostics(&uri).await;
        }
    }

    /// Whether the server wants `didSave` (its `textDocumentSync.save` is `true` or an object),
    /// and if so whether it wants the text with it. `None` when it did not ask for saves.
    async fn save_support(&self) -> Option<bool> {
        let caps = self.inner.server_caps.lock().await;
        save_support_of(caps.get("textDocumentSync")?)
    }

    /// `textDocument/diagnostic` pull, best effort. Servers without support are skipped
    /// silently; failures only log (push-based diagnostics still work).
    async fn pull_diagnostics(&self, uri: &str) {
        let supports = {
            let caps = self.inner.server_caps.lock().await;
            caps.get("diagnosticProvider").is_some()
        };
        if !supports {
            return;
        }
        match self
            .request(
                "textDocument/diagnostic",
                json!({ "textDocument": { "uri": uri }, "identifier": "re" }),
                PULL_TIMEOUT,
            )
            .await
        {
            Ok(result) => {
                let items = result
                    .get("items")
                    .and_then(Value::as_array)
                    .map(|a| parse_diags(a))
                    .unwrap_or_default();
                store_diags(&self.inner, uri, items).await;
            }
            Err(e) => tracing::debug!(server = %self.name, uri, "diagnostic pull failed: {e:#}"),
        }
    }
}

// ---------------------------------------------------------------------------
// Manager: holds all running clients and routes file changes to the right server
// ---------------------------------------------------------------------------

pub struct LspManager {
    cfg: LspConfig,
    root: PathBuf,
    /// One client per language-server name (lazily started).
    clients: Mutex<HashMap<String, Arc<LspClient>>>,
    /// Extensions whose candidates are all missing from `$PATH` → sidebar hint
    /// ("py: install pyright-langserver/pylsp"). Logged once per extension.
    missing: std::sync::Mutex<std::collections::BTreeMap<String, String>>,
    /// Servers whose start failed this session → first line of the reason. A failed server is
    /// not retried on every edit (a start can cost the full `initialize` wait) and is listed
    /// in the sidebar.
    failed: std::sync::Mutex<std::collections::BTreeMap<String, String>>,
    /// UI subscribers woken on any sidebar-visible change (see [`LspManager::subscribe`]);
    /// shared with every running client's reader/dispatch tasks.
    subs: Arc<std::sync::Mutex<Vec<mpsc::UnboundedSender<()>>>>,
}

impl LspManager {
    pub fn new(cfg: LspConfig, root: PathBuf) -> Self {
        Self {
            cfg,
            root,
            clients: Mutex::new(HashMap::new()),
            missing: std::sync::Mutex::new(std::collections::BTreeMap::new()),
            failed: std::sync::Mutex::new(std::collections::BTreeMap::new()),
            subs: Arc::new(std::sync::Mutex::new(Vec::new())),
        }
    }

    /// Subscribe to LSP state changes: fires when a server starts or dies, diagnostics are
    /// published/cleared, or a missing-binary hint is recorded. The TUI selects on the
    /// receiver so the sidebar updates immediately; the 2 s poll remains only as a backstop.
    pub fn subscribe(&self) -> mpsc::UnboundedReceiver<()> {
        let (tx, rx) = mpsc::unbounded_channel();
        crate::lock_unpoisoned(&self.subs).push(tx);
        rx
    }

    fn notify_subs(&self) {
        if let Ok(subs) = self.subs.lock() {
            for tx in subs.iter() {
                let _ = tx.send(());
            }
        }
    }

    /// Sidebar hints: languages that have a built-in server but no binary on `$PATH`, and
    /// servers that are installed but failed to start, with why (`tsc-lsp: failed to start —
    /// ...`), so a broken server is visible instead of silently doing nothing.
    pub fn missing_hints(&self) -> Vec<String> {
        let mut hints: Vec<String> = self
            .missing
            .lock()
            .map(|m| m.values().cloned().collect())
            .unwrap_or_default();
        for (name, reason) in self.failed_starts() {
            let reason: String = reason.chars().take(70).collect();
            hints.push(format!("{name}: failed to start — {reason}"));
        }
        hints
    }

    /// Snapshot for the sidebar: (name, alive, errors, warnings). Sorted by name. Errors and
    /// warnings are counted separately so a server with only style-level noise does not look
    /// like it has problems; information/hint severities are left out entirely.
    pub async fn status(&self) -> Vec<(String, bool, usize, usize)> {
        let map = self.clients.lock().await;
        let mut out: Vec<_> = map
            .iter()
            .map(|(k, c)| {
                let (errors, warnings) = c.diag_counts();
                (k.clone(), c.is_alive(), errors, warnings)
            })
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    /// What each running server says it is doing: (name, label). Only servers with work in
    /// progress are listed. Separate from [`status`](Self::status) so that stays a plain tuple.
    pub async fn activity(&self) -> Vec<(String, String)> {
        let map = self.clients.lock().await;
        let mut out: Vec<_> = map
            .iter()
            .filter_map(|(k, c)| c.activity().map(|a| (k.clone(), a)))
            .collect();
        out.sort();
        out
    }

    /// Notify the appropriate server that `path` changed on disk. Lazily starts the server
    /// if needed. No-op when LSP is disabled or no server matches the extension; when every
    /// candidate binary is missing from `$PATH`, records a sidebar hint instead (once).
    pub async fn file_changed(&self, path: &Path) {
        if let Some(client) = self.client_for(path).await {
            if let Err(e) = client.sync_file(path).await {
                tracing::debug!(server = %client.name(), path = %path.display(), "lsp sync failed: {e:#}");
            } else {
                self.refresh_siblings(client, path);
            }
        }
    }

    /// `path` (a manifest or source file) was created or changed on disk: tell every running
    /// server via `workspace/didChangeWatchedFiles`. Never starts a server.
    pub async fn watched_changed(&self, path: &Path, created: bool) {
        self.watched_batch(&[(path.to_path_buf(), if created { 1 } else { 2 })])
            .await;
    }

    /// As [`LspManager::watched_changed`] for many files at once, one notification per server
    /// (FileChangeType 1 = Created, 2 = Changed, 3 = Deleted).
    pub async fn watched_batch(&self, changes: &[(PathBuf, u8)]) {
        let clients: Vec<Arc<LspClient>> = self.clients.lock().await.values().cloned().collect();
        for c in clients {
            c.watched_batch(changes);
        }
    }

    /// Whether any running server has `path` open.
    pub async fn is_open_anywhere(&self, path: &Path) -> bool {
        let clients: Vec<Arc<LspClient>> = self.clients.lock().await.values().cloned().collect();
        for c in clients {
            if c.is_open(path).await {
                return true;
            }
        }
        false
    }

    /// After `path` was synced, refresh the diagnostics of the other files its server has open
    /// in the background (the caller does not wait for it).
    fn refresh_siblings(&self, client: Arc<LspClient>, path: &Path) {
        let path = path.to_path_buf();
        tokio::spawn(async move { client.refresh_open_except(&path, 20).await });
    }

    /// `path` no longer exists on disk. Tells every running server that had it open; never
    /// starts one. No-op when none knows the file.
    pub async fn file_deleted(&self, path: &Path) {
        let clients: Vec<Arc<LspClient>> = self.clients.lock().await.values().cloned().collect();
        for c in clients {
            c.file_deleted(path).await;
        }
    }

    /// As [`LspManager::file_changed`], then wait up to `wait` for the server's answer and
    /// return the errors it reports for `path`, in file order. Empty when LSP is off, no
    /// server matches, the server is down or slow, or the file has no errors: the caller
    /// shows nothing in every one of those cases.
    pub async fn file_changed_report(&self, path: &Path, wait: Duration) -> Vec<Diag> {
        let Some(client) = self.client_for(path).await else {
            return Vec::new();
        };
        match client.sync_and_report(path, wait).await {
            Ok(errors) => {
                self.refresh_siblings(client, path);
                errors
            }
            Err(e) => {
                tracing::debug!(server = %client.name(), path = %path.display(), "lsp sync failed: {e:#}");
                Vec::new()
            }
        }
    }

    /// The running client for `path`'s language, started on first use. Candidates are tried
    /// best first; one whose binary is missing or whose start failed is skipped, and a start
    /// that fails is remembered (and shown in the sidebar) so the next edit does not pay for it
    /// again. `None` when LSP is disabled, no server is configured for the extension, or no
    /// candidate can run (a sidebar hint says which).
    async fn client_for(&self, path: &Path) -> Option<Arc<LspClient>> {
        if !self.cfg.enabled {
            return None;
        }
        let candidates = candidates_for(path, &self.cfg);
        let installed: Vec<&LangSpec> = candidates
            .iter()
            .filter(|s| binary_on_path(&s.command))
            .collect();
        if installed.is_empty() {
            if !candidates.is_empty() {
                self.record_missing(path, &candidates);
            }
            return None;
        }

        let mut map = self.clients.lock().await;
        for spec in installed {
            if let Some(c) = map.get(&spec.name) {
                if c.is_alive() {
                    return Some(c.clone());
                }
                continue; // started earlier and has since died: not restarted, the next one is tried
            }
            if crate::lock_unpoisoned(&self.failed).contains_key(&spec.name) {
                continue; // failed to start before: not retried on every edit
            }
            match start_server(spec, &self.root, self.subs.clone()).await {
                Ok(c) => {
                    map.insert(spec.name.clone(), c.clone());
                    tracing::info!(server = %spec.name, "lsp started");
                    self.notify_subs(); // new row appears in the sidebar now
                    return Some(c);
                }
                Err(e) => {
                    tracing::warn!(server = %spec.name, "lsp start failed: {e:#}");
                    let reason = format!("{e:#}");
                    let reason = reason.lines().next().unwrap_or("").to_string();
                    crate::lock_unpoisoned(&self.failed).insert(spec.name.clone(), reason);
                    self.notify_subs(); // the failure shows in the sidebar now
                }
            }
        }
        None
    }

    /// Servers that failed to start this session, with the first line of the reason, for the
    /// sidebar. They are not retried until `re` restarts.
    pub fn failed_starts(&self) -> Vec<(String, String)> {
        let map = crate::lock_unpoisoned(&self.failed);
        map.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
    }

    /// Record (once per extension) that no candidate server binary exists, for the sidebar.
    fn record_missing(&self, path: &Path, candidates: &[LangSpec]) {
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            return;
        };
        let mut map = crate::lock_unpoisoned(&self.missing);
        if map.contains_key(ext) {
            return; // already hinted + logged
        }
        let cmds: Vec<&str> = candidates.iter().map(|s| s.command.as_str()).collect();
        let hint = format!("{}: install {}", ext, cmds.join("/"));
        tracing::info!(ext = %ext, "no language server on PATH — {hint}");
        map.insert(ext.to_string(), hint);
        drop(map);
        self.notify_subs(); // hint row appears in the sidebar now
    }
}

// ---------------------------------------------------------------------------
// Server lifecycle
// ---------------------------------------------------------------------------

async fn start_server(
    spec: &LangSpec,
    root: &Path,
    ui_subs: Arc<std::sync::Mutex<Vec<mpsc::UnboundedSender<()>>>>,
) -> Result<Arc<LspClient>> {
    let mut cmd = Command::new(&spec.command);
    cmd.args(&spec.args)
        .current_dir(root)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);

    let mut child = cmd
        .spawn()
        .with_context(|| format!("spawning lsp `{}`", spec.command))?;

    let stdin = child.stdin.take().context("stdin of lsp child")?;
    let stdout = child.stdout.take().context("stdout of lsp child")?;
    if let Some(stderr) = child.stderr.take() {
        // Drain stderr to logs so a chatty server cannot block on a full pipe.
        let name = spec.name.clone();
        tokio::spawn(async move {
            use tokio::io::AsyncBufReadExt;
            let mut lines = tokio::io::BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                tracing::debug!(server = %name, "[lsp stderr] {line}");
            }
        });
    }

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
    let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();

    // Writer task.
    {
        let inner = inner.clone();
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

    // Reader task: demultiplex responses and handle notifications (diagnostics).
    let reply_tx = tx.clone(); // the reader answers the server's own requests through the writer
    {
        let inner = inner.clone();
        let name = spec.name.clone();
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

    // Status task: mark down when the child exits (and tell the UI right away).
    {
        let inner = inner.clone();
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

    let client = Arc::new(LspClient {
        name: spec.name.clone(),
        inner: inner.clone(),
        tx: tx.clone(),
        opened: Mutex::new(HashSet::new()),
        versions: Mutex::new(HashMap::new()),
    });

    // Handshake: initialize → initialized notification.
    let init_params = json!({
        "processId": std::process::id(),
        "clientInfo": { "name": "re", "version": env!("CARGO_PKG_VERSION") },
        "locale": "en",
        "rootUri": path_to_uri(root),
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
    });
    let init_result = client
        .request("initialize", init_params, INIT_TIMEOUT)
        .await?;
    *inner.server_caps.lock().await = init_result
        .get("capabilities")
        .cloned()
        .unwrap_or(Value::Null);
    client.notify("initialized", json!({}));

    Ok(client)
}

/// The answer to a request the server sent us, or `None` when `msg` is not one. A server asks
/// its client things (`workspace/configuration`, `client/registerCapability`,
/// `window/workDoneProgress/create`) and waits; one that is never answered can stall, as the
/// TypeScript 7 server does. `re` has no settings to offer and registers nothing, so the
/// honest answer is a null result, or an empty list for a configuration query (one null per
/// requested item). A method we do not know gets "method not found", as the spec says.
fn answer_server_request(msg: &Value) -> Option<Value> {
    let method = msg.get("method").and_then(Value::as_str)?;
    let id = msg.get("id")?.clone(); // a notification has no id and needs no answer
    let result = match method {
        "workspace/configuration" => {
            let items = msg
                .get("params")
                .and_then(|p| p.get("items"))
                .and_then(Value::as_array)
                .map_or(0, |a| a.len());
            json!(vec![Value::Null; items])
        }
        "client/registerCapability"
        | "client/unregisterCapability"
        | "window/workDoneProgress/create"
        | "workspace/diagnostic/refresh"
        | "workspace/semanticTokens/refresh"
        | "workspace/inlayHint/refresh"
        | "workspace/codeLens/refresh" => Value::Null,
        _ => {
            return Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": format!("`re` does not handle {method}") },
            }));
        }
    };
    Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

/// Track one `$/progress` notification: `begin` and `report` update the task, `end` removes it.
/// The UI is woken only when something visible changed, so a chatty report stream does not
/// redraw for nothing.
fn apply_progress(inner: &Inner, params: &Value) {
    let Some(token) = params.get("token") else {
        return;
    };
    let Some(value) = params.get("value") else {
        return;
    };
    let key = token.to_string();
    let changed = {
        let mut map = crate::lock_unpoisoned(&inner.progress);
        match value.get("kind").and_then(Value::as_str) {
            Some(kind @ ("begin" | "report")) => {
                let before = map.get(&key).cloned();
                // A `report` for a token we never saw `begin` for is treated as a begin.
                let mut task = if kind == "begin" {
                    Task::default()
                } else {
                    before.clone().unwrap_or_default()
                };
                task.update(value);
                let changed = before.as_ref() != Some(&task);
                map.insert(key, task);
                changed
            }
            Some("end") => map.remove(&key).is_some(),
            _ => false,
        }
    };
    if changed {
        if let Ok(subs) = inner.ui_subs.lock() {
            for tx in subs.iter() {
                let _ = tx.send(());
            }
        }
    }
}

async fn dispatch(
    inner: Arc<Inner>,
    server_name: String,
    msg: Value,
    reply: &mpsc::UnboundedSender<Vec<u8>>,
) {
    // A request from the server (it has a method and an id): answer it, whatever the id's type.
    if let Some(answer) = answer_server_request(&msg) {
        let _ = reply.send(encode_frame(&answer));
        return;
    }
    // Response to one of our requests.
    if let Some(id) = msg.get("id").and_then(Value::as_u64) {
        let res = if let Some(err) = msg.get("error") {
            Err(format!("jsonrpc error: {err}"))
        } else {
            Ok(msg.get("result").cloned().unwrap_or(Value::Null))
        };
        let mut pending = inner.pending.lock().await;
        if let Some(tx) = pending.remove(&id) {
            let _ = tx.send(res);
        }
        return;
    }

    if msg.get("method").and_then(Value::as_str) == Some("$/progress") {
        if let Some(params) = msg.get("params") {
            apply_progress(&inner, params);
        }
        return;
    }
    // Server-initiated notification: publishDiagnostics is the other one we use.
    if msg.get("method").and_then(Value::as_str) == Some("textDocument/publishDiagnostics") {
        if let Some(params) = msg.get("params") {
            let uri = params.get("uri").and_then(Value::as_str).unwrap_or("");
            let items = params
                .get("diagnostics")
                .and_then(Value::as_array)
                .map(|a| parse_diags(a))
                .unwrap_or_default();
            if !uri.is_empty() {
                let count = items.len();
                store_diags(&inner, uri, items).await;
                tracing::debug!(server = %server_name, uri, count, "lsp diagnostics updated");
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn path_to_uri(path: &Path) -> String {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    format!("file://{}", abs.display())
}

fn encode_frame(msg: &Value) -> Vec<u8> {
    crate::mcp::encode_frame(msg)
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn python_has_two_candidates_pyright_then_pylsp() {
        // Regression: `.py` used to resolve to pyright only — a machine with just pylsp
        // (or neither) silently got no diagnostics. Both must be offered, best first.
        let cfg = LspConfig::default();
        let cands = candidates_for(Path::new("x.py"), &cfg);
        let cmds: Vec<&str> = cands.iter().map(|s| s.command.as_str()).collect();
        assert_eq!(cmds, vec!["pyright-langserver", "pylsp"]);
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
    use super::*;
    use std::collections::BTreeMap;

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

// ---------------------------------------------------------------------------
// Test surface for the integration tests in tests/test_lsp.rs (binary crate:
// integration tests can only use what is publicly reachable, so these thin
// re-exports exist solely under `cfg(test)`-adjacent usage — they are harmless
// in normal builds and keep the test file honest about the public API).
// ---------------------------------------------------------------------------

/// Resolve the server name for a path with the given config (None = no match).
#[allow(dead_code)] // integration-test surface (tests/test_lsp.rs)
pub fn resolve_for(path: PathBuf, cfg: &LspConfig) -> Option<String> {
    resolve_server(&path, cfg).map(|s| s.name)
}

/// Notify the manager that `path` changed (same call the write/edit tools make).
#[allow(dead_code)] // integration-test surface (tests/test_lsp.rs)
pub async fn file_changed(mgr: &LspManager, path: &Path) {
    mgr.file_changed(path).await;
}
