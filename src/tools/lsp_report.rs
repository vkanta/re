//! Keeping language servers in step with what the tools change on disk: mtime snapshots for
//! bash edits (sed/tee/etc. bypass write/edit) and the diagnostics appended to write/edit
//! results so a mistake is fixed in the next step, not found by a build.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

use super::fsops::arg_str;
use super::{Registry, ToolOutcome, resolve};

/// How long a write/edit waits for the language server's answer about the new content before
/// it returns without one. The wait ends as soon as the server answers.
const LSP_REPORT_WAIT: Duration = Duration::from_secs(3);
/// Most errors appended to a write/edit result; the rest are counted.
pub(super) const LSP_REPORT_MAX: usize = 10;

/// (mtime nanos, size) per source file — size catches same-instant rewrites that mtime alone
/// can miss on coarse filesystem clocks.
pub(crate) type FileStamp = std::collections::HashMap<PathBuf, (u64, u64)>;

/// Source-file extensions worth syncing to a language server after a bash edit.
const LSP_WATCH_EXTS: &[&str] = &[
    "rs", "py", "pyi", "ts", "tsx", "js", "jsx", "mjs", "cjs", "go", "java", "css", "scss",
    "less", "html", "htm",
];

/// Manifest/config files that change what language servers see (package graph, settings) even
/// though they are not source files: servers are told via `workspace/didChangeWatchedFiles`.
const LSP_WATCH_NAMES: &[&str] = &[
    "go.mod", "go.sum", "go.work", "Cargo.toml", "Cargo.lock", "pyproject.toml",
    "pyrightconfig.json", "tsconfig.json", "jsconfig.json", "package.json",
];

pub(super) fn is_lsp_watched(path: &Path) -> bool {
    path.file_name().and_then(|n| n.to_str()).is_some_and(|n| LSP_WATCH_NAMES.contains(&n))
        || path.extension().and_then(|e| e.to_str()).is_some_and(|e| LSP_WATCH_EXTS.contains(&e))
}

/// Map of path → (mtime nanos, size) for source files under `root`, scanned shallowly and
/// bounded so a huge workspace can't make every bash call slow. Errors are ignored per entry.
pub(super) fn snapshot_mtimes(root: &Path) -> FileStamp {
    let mut out = std::collections::HashMap::new();
    const MAX_FILES: usize = 5000;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for entry in rd.flatten() {
            if out.len() >= MAX_FILES {
                return out;
            }
            let path = entry.path();
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_dir() {
                // Skip heavy/irrelevant trees.
                let name = entry.file_name();
                let n = name.to_string_lossy();
                if matches!(n.as_ref(), ".git" | "target" | "node_modules" | ".venv" | "dist" | "vendor" | "build" | "__pycache__" | ".next" | ".tox") {
                    continue;
                }
                stack.push(path);
            } else if is_lsp_watched(&path) {
                if let Ok(m) = entry.metadata() {
                    if let Some(ns) = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()) {
                        out.insert(path, (ns.as_nanos() as u64, m.len()));
                    }
                }
            }
        }
    }
    out
}

impl Registry {
    /// `snapshot_mtimes` on the blocking pool. A failed join (the scan panicked) gives an empty
    /// map, the same as a scan that found nothing: the language-server refresh is best effort.
    pub(super) async fn snapshot_blocking(&self) -> FileStamp {
        let root = self.root.clone();
        tokio::task::spawn_blocking(move || snapshot_mtimes(&root))
            .await
            .unwrap_or_default()
    }

    /// After a bash command, tell the language servers what it changed on disk. Every new,
    /// changed or removed file goes to all servers in one `workspace/didChangeWatchedFiles`
    /// (cheap, so a bulk change is never cut off). Opening files is the costly part, so a
    /// source file is opened/updated only when it is already open in a server (always) or
    /// among the first few new ones (bounded, so a generator cannot start a flood of opens).
    pub(super) async fn notify_lsp_bash_edits(&self, before: &FileStamp) {
        let Some(mgr) = self.lsp.as_ref() else { return };
        const MAX_OPEN: usize = 20;
        let mut changed: Vec<_> = self
            .snapshot_blocking()
            .await
            .into_iter()
            .filter(|(p, m)| before.get(p) != Some(m)) // new or changed file
            .collect();
        // Files the command removed: in the pre-run snapshot, absent from the current one.
        // Only a path that is really gone counts (the scan is bounded and skips some trees).
        let deleted: Vec<_> = before.keys().filter(|p| !p.exists()).cloned().collect();
        for path in &deleted {
            mgr.file_deleted(path).await;
        }
        if changed.is_empty() && deleted.is_empty() {
            return;
        }
        changed.sort_by_key(|(p, _)| p.clone());
        let mut batch: Vec<(PathBuf, u8)> = deleted.iter().map(|p| (p.clone(), 3)).collect();
        batch.extend(changed.iter().map(|(p, _)| (p.clone(), if before.contains_key(p) { 2 } else { 1 })));
        mgr.watched_batch(&batch).await;

        let mut newly_opened = 0;
        for (path, _) in &changed {
            if !path.extension().and_then(|e| e.to_str()).is_some_and(|e| LSP_WATCH_EXTS.contains(&e)) {
                continue; // manifest: the notification above was all it needed
            }
            if mgr.is_open_anywhere(path).await {
                mgr.file_changed(path).await; // already open: keep its content in step, no cap
            } else if newly_opened < MAX_OPEN {
                newly_opened += 1;
                mgr.file_changed(path).await;
            }
        }
    }

    /// After a write/edit, tell the matching language server about the new content and, for a
    /// change that succeeded, append the errors it reports to what the model sees, so a
    /// mistake is fixed in the next step and not found by a build. LSP failures, a missing
    /// server and a slow one all leave the outcome as it was: the tool call never fails
    /// because of LSP.
    pub(super) async fn with_lsp_errors(&self, mut out: ToolOutcome, args: &Value) -> ToolOutcome {
        let Some(mgr) = self.lsp.as_ref() else { return out };
        let Ok(path_str) = arg_str(args, "path") else { return out };
        let path = resolve(&self.root, path_str);
        if !path.exists() {
            mgr.file_deleted(&path).await; // drop any stale diagnostics for a vanished file
            return out; // write failed or file was deleted — nothing to sync
        }
        if !out.ok {
            mgr.file_changed(&path).await; // content may still have changed; keep the server in step
            return out;
        }
        let errors = mgr.file_changed_report(&path, LSP_REPORT_WAIT).await;
        if let Some(text) = format_lsp_errors(path_str, &errors) {
            out.output.push('\n');
            out.output.push_str(&text);
        }
        out
    }
}

/// The errors a language server reported for `path`, one per line as `path:line:col: message`,
/// at most [`LSP_REPORT_MAX`] with the rest counted. `None` when there are none.
pub(super) fn format_lsp_errors(path: &str, errors: &[crate::lsp::Diag]) -> Option<String> {
    if errors.is_empty() {
        return None;
    }
    let mut text = format!("language server: {} error(s) in {path}", errors.len());
    for d in errors.iter().take(LSP_REPORT_MAX) {
        // one line each: a server may put a whole rendered diagnostic in the message
        let message = d.message.lines().next().unwrap_or("").trim();
        text.push_str(&format!("\n  {path}:{}:{}: {message}", d.line, d.col));
    }
    if errors.len() > LSP_REPORT_MAX {
        text.push_str(&format!("\n  … and {} more", errors.len() - LSP_REPORT_MAX));
    }
    Some(text)
}