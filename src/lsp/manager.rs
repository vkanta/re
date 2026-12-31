//! Manager: holds all running clients and routes file changes to the right server.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use tokio::sync::{Mutex, mpsc};

use crate::config::LspConfig;

use super::builtins::{LangSpec, binary_on_path, candidates_for};
use super::client::LspClient;
use super::diag::Diag;
use super::server::start_server;

/// How long after starting a language server still counts as cold: rust-analyzer, gopls and jdtls
/// all answer navigation queries with nothing until they have indexed the workspace, which takes
/// seconds on a real crate.
pub const COLD_START_WINDOW: Duration = Duration::from_secs(30);

pub struct LspManager {
    cfg: LspConfig,
    root: PathBuf,
    /// One client per language-server name (lazily started).
    clients: Mutex<HashMap<String, Arc<LspClient>>>,
    /// When each client was started. A server this young has not indexed the workspace yet and
    /// answers navigation queries with nothing — see [`LspManager::request_for`].
    started_at: Mutex<HashMap<String, std::time::Instant>>,
    /// Extensions whose candidates are all missing from `$PATH` → sidebar hint
    /// ("py: install py-analyzer/pyright-langserver/pylsp"). Logged once per extension.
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
            started_at: Mutex::new(HashMap::new()),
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

    /// Run one language-server request for `path`, starting its server on first use and putting
    /// the file's current content in step beforehand so positions refer to what is on disk. The
    /// navigation tools (`lsp_definition` & co.) go through this, so they share the start/fail/
    /// missing-binary bookkeeping with diagnostics instead of duplicating it. `provider` is the
    /// capability key the server must advertise (`definitionProvider`, …). A disabled LSP, a
    /// missing server, an unadvertised capability or a slow answer is an error the caller turns
    /// into a tool result.
    pub async fn request_for(
        &self,
        path: &Path,
        method: &str,
        provider: &str,
        params: Value,
        timeout: Duration,
    ) -> anyhow::Result<(
        Value,
        Option<Duration>, /* how long the server has been up */
    )> {
        let (client, _freshly_started) = self.client_with_status(path).await.ok_or_else(|| {
            anyhow::anyhow!(
                "no language server is available for {} (check [lsp] and that its binary is on PATH)",
                path.display()
            )
        })?;
        if !client.advertises_provider(provider).await {
            anyhow::bail!("{} does not offer {provider}", client.name());
        }
        // Best effort: a server that cannot open the file may still answer from disk.
        let _ = client.sync_file(path).await;
        let age = self
            .started_at
            .lock()
            .await
            .get(client.name())
            .map(|t| t.elapsed());
        Ok((client.request(method, params, timeout).await?, age))
    }

    /// True when the server for `path` started within [`COLD_START_WINDOW`] — young enough that an
    /// empty answer usually means "still indexing" rather than "not there".
    pub async fn is_cold(&self, path: &Path) -> bool {
        let Some(client) = self.client_for(path).await else {
            return false;
        };
        match self.started_at.lock().await.get(client.name()) {
            Some(t) => t.elapsed() < COLD_START_WINDOW,
            None => false,
        }
    }

    /// The running client for `path`'s language, started on first use. Candidates are tried
    /// best first; one whose binary is missing or whose start failed is skipped, and a start
    /// that fails is remembered (and shown in the sidebar) so the next edit does not pay for it
    /// again. `None` when LSP is disabled, no server is configured for the extension, or no
    /// candidate can run (a sidebar hint says which).
    async fn client_for(&self, path: &Path) -> Option<Arc<LspClient>> {
        self.client_with_status(path).await.map(|(c, _)| c)
    }

    /// As [`Self::client_for`], plus whether this call is the one that started the server — a
    /// freshly started server has not indexed anything yet and answers navigation queries with
    /// nothing for a while, which the caller may want to say out loud.
    async fn client_with_status(&self, path: &Path) -> Option<(Arc<LspClient>, bool)> {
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
                    return Some((c.clone(), false));
                }
                continue; // started earlier and has since died: not restarted, the next one is tried
            }
            if crate::lock_unpoisoned(&self.failed).contains_key(&spec.name) {
                continue; // failed to start before: not retried on every edit
            }
            match start_server(spec, &self.root, self.subs.clone()).await {
                Ok(c) => {
                    map.insert(spec.name.clone(), c.clone());
                    self.started_at
                        .lock()
                        .await
                        .insert(spec.name.clone(), std::time::Instant::now());
                    tracing::info!(server = %spec.name, "lsp started");
                    self.notify_subs(); // new row appears in the sidebar now
                    return Some((c, true));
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
