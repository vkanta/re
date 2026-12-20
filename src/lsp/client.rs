//! Per-server client state (one per running language server process) and the JSON-RPC
//! surface the manager and tools use: sync a file, watch changes, pull diagnostics.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc, oneshot};

use super::builtins::language_id;
use super::diag::{Diag, Published, forget_diags, parse_diags, store_diags};
use super::protocol::{encode_frame, path_to_uri};

/// How long to wait for one `textDocument/diagnostic` pull (analysis can be slow on first
/// pass over a large crate; the UI keeps its previous counts until this resolves).
const PULL_TIMEOUT: Duration = Duration::from_secs(30);

/// `Some(include_text)` when a `textDocumentSync` capability asks for `didSave`. The bare number
/// form (1 or 2) carries no save option, so it asks for nothing.
pub(crate) fn save_support_of(sync: &Value) -> Option<bool> {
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

/// Whether a server's `initialize` capabilities advertise a provider — `definitionProvider`,
/// `referencesProvider`, `hoverProvider`, `documentSymbolProvider`, … Servers differ in where they
/// put it: the LSP spec has these at the top level of `ServerCapabilities` (rust-analyzer, pyright)
/// while others nest them under `textDocument`. Both spellings count; an explicit `false` or a null
/// does not.
pub(crate) fn provider_supported(caps: &Value, key: &str) -> bool {
    [caps.get(key), caps.pointer(&format!("/textDocument/{key}"))]
        .into_iter()
        .flatten()
        .any(|v| !v.is_null() && *v != Value::Bool(false))
}

/// One running task a server reported through `$/progress`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Task {
    title: String,
    message: String,
    percentage: Option<u64>,
}

impl Task {
    /// The sidebar text, e.g. `cargo check 3/10` or `Indexing 40%`.
    pub fn label(&self) -> String {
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
    pub fn update(&mut self, value: &Value) {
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

pub(crate) struct Inner {
    pub pending: Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>,
    pub next_id: AtomicU64,
    pub alive: AtomicBool,
    /// Latest diagnostics keyed by URI string, with a per-URI publish counter so a caller can
    /// tell "the server answered after my change" from "this is the answer to an older one".
    pub diags: Mutex<HashMap<String, Published>>,
    /// Woken whenever `diags` changes, for [`LspClient::sync_and_report`] to wait on.
    pub diags_changed: tokio::sync::Notify,
    /// Per-severity diagnostic counts across all files (keyed by LSP severity: 1 error,
    /// 2 warning, ...), kept in step with `diags` so the sidebar can read them without taking
    /// the lock (a busy lock used to read as "0 problems").
    pub diags_by_sev: std::sync::Mutex<std::collections::BTreeMap<u64, usize>>,
    /// Work the server reports as running (`$/progress`), by token. Empty when idle.
    pub progress: std::sync::Mutex<BTreeMap<String, Task>>,
    /// Shared UI subscriber list (see [`LspManager::subscribe`]): poked whenever something
    /// the sidebar shows changed — diagnostics published, server died — so the TUI refreshes
    /// immediately instead of waiting for its poll tick.
    pub ui_subs: Arc<std::sync::Mutex<Vec<mpsc::UnboundedSender<()>>>>,
    /// Server capabilities from the `initialize` result. rust-analyzer (and most real
    /// servers) only push `publishDiagnostics` when the client declares support — without
    /// it the server stays silent and the sidebar shows no diagnostics at all.
    pub server_caps: Mutex<Value>,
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
    /// Build the client around freshly spawned pipes (see [`super::server::start_server`]).
    pub(crate) fn new(name: String, inner: Arc<Inner>, tx: mpsc::UnboundedSender<Vec<u8>>) -> Self {
        Self {
            name,
            inner,
            tx,
            opened: Mutex::new(HashSet::new()),
            versions: Mutex::new(HashMap::new()),
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// The capabilities mutex, for the handshake in [`super::server`] to store `initialize`'s result.
    pub(crate) fn server_caps_mut(&self) -> &Mutex<Value> {
        &self.inner.server_caps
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

    pub(crate) async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value> {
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

    pub(crate) fn notify(&self, method: &str, params: Value) {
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

        self.notify_open_or_change(&uri, version, &text, is_new, path);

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

    /// `textDocument/didOpen` for a first sync, `didChange` afterwards. The LSP languageId
    /// (`typescript`, not `ts`) rides along on open: servers key their behaviour on it.
    fn notify_open_or_change(
        &self,
        uri: &str,
        version: i64,
        text: &str,
        is_new: bool,
        path: &Path,
    ) {
        if is_new {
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

    /// True when the server's `initialize` result advertises a provider (see
    /// [`provider_supported`]). A server that omits one would answer with an error anyway; asking
    /// first gives a message that names the gap instead of a protocol failure.
    pub async fn advertises_provider(&self, key: &str) -> bool {
        let caps = self.inner.server_caps.lock().await;
        provider_supported(&caps, key)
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

#[cfg(test)]
mod provider_tests {
    use super::provider_supported;
    use serde_json::json;

    #[test]
    fn providers_are_found_wherever_a_server_puts_them() {
        // rust-analyzer and pyright: top level, as the LSP spec has it
        let flat = json!({ "definitionProvider": true, "hoverProvider": {} });
        assert!(provider_supported(&flat, "definitionProvider"));
        assert!(provider_supported(&flat, "hoverProvider"));
        // servers that nest document features under textDocument
        let nested = json!({ "textDocument": { "documentSymbolProvider": true } });
        assert!(provider_supported(&nested, "documentSymbolProvider"));
        // an explicit false or a null is not support, in either spelling
        assert!(!provider_supported(
            &json!({ "definitionProvider": false }),
            "definitionProvider"
        ));
        assert!(!provider_supported(
            &json!({ "textDocument": { "hoverProvider": null } }),
            "hoverProvider"
        ));
        // and an absent one is not either
        assert!(!provider_supported(&json!({}), "referencesProvider"));
        assert!(!provider_supported(&json!(null), "referencesProvider"));
    }
}
