//! Diagnostics bookkeeping: what a server last published per file, the per-severity totals
//! the sidebar reads, and waking anyone waiting for an answer.

use std::collections::HashMap;

use serde_json::Value;

use super::client::Inner;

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
pub(crate) struct Published {
    pub items: Vec<Diag>,
    /// Bumped on every publish or pull result for this file, including an empty one.
    pub generation: u64,
}

pub(crate) fn parse_diags(list: &[Value]) -> Vec<Diag> {
    list.iter()
        .map(|d| {
            let start = d.get("range").and_then(|r| r.get("start"));
            let pos = |key: &str| start.and_then(|s| s.get(key)).and_then(Value::as_u64).unwrap_or(0);
            Diag {
                line: pos("line") + 1,
                col: pos("character") + 1,
                severity: d.get("severity").and_then(Value::as_u64).unwrap_or(1),
                message: d.get("message").and_then(Value::as_str).unwrap_or("").to_string(),
            }
        })
        .collect()
}

/// Record what the server said about `uri` and wake anyone waiting for it. An empty list
/// removes the entry from the sidebar count but still bumps the generation.
pub(crate) async fn store_diags(inner: &Inner, uri: &str, items: Vec<Diag>) {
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
pub(crate) async fn forget_diags(inner: &Inner, uri: &str) -> bool {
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