//! The server→client side of the wire: answering requests the server sends, folding
//! `$/progress` into the task map, and recording published diagnostics.

use std::path::Path;
use std::sync::Arc;

use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::client::{Inner, Task};
use super::diag::{parse_diags, store_diags};

/// The answer to a request the server sent us, or `None` when `msg` is not one. A server asks
/// its client things (`workspace/configuration`, `client/registerCapability`,
/// `window/workDoneProgress/create`) and waits; one that is never answered can stall, as the
/// TypeScript 7 server does. `re` has no settings to offer and registers nothing, so the
/// honest answer is a null result, or an empty list for a configuration query (one null per
/// requested item). A method we do not know gets "method not found", as the spec says.
pub(crate) fn answer_server_request(msg: &Value) -> Option<Value> {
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
pub(crate) fn apply_progress(inner: &Inner, params: &Value) {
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
        wake_ui(inner);
    }
}

/// One frame of server output: answer its requests, complete our pending ones, or record
/// what it published.
pub(crate) async fn dispatch(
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
            record_published(&inner, &server_name, params).await;
        }
    }
}

/// Fold a `textDocument/publishDiagnostics` payload into the per-URI counts.
async fn record_published(inner: &Inner, server_name: &str, params: &Value) {
    let uri = params.get("uri").and_then(Value::as_str).unwrap_or("");
    let items = params
        .get("diagnostics")
        .and_then(Value::as_array)
        .map(|a| parse_diags(a))
        .unwrap_or_default();
    if !uri.is_empty() {
        let count = items.len();
        store_diags(inner, uri, items).await;
        tracing::debug!(server = %server_name, uri, count, "lsp diagnostics updated");
    }
}

fn wake_ui(inner: &Inner) {
    if let Ok(subs) = inner.ui_subs.lock() {
        for tx in subs.iter() {
            let _ = tx.send(());
        }
    }
}

pub(crate) fn path_to_uri(path: &Path) -> String {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    format!("file://{}", abs.display())
}

/// The inverse of [`path_to_uri`]: a `file://` URI back to a path, with percent escapes undone.
/// Anything that is not a file URI (a server quoting an http or untitled document) comes back as
/// the raw string trimmed of its scheme, so a caller can still show it.
pub(crate) fn uri_to_path(uri: &str) -> String {
    let Some(rest) = uri.strip_prefix("file://") else {
        return uri.to_string();
    };
    let mut out = String::with_capacity(rest.len());
    let mut bytes = rest.bytes().peekable();
    while let Some(b) = bytes.next() {
        if b == b'%' {
            let hex: Option<u8> = (0..2)
                .map(|_| bytes.next())
                .collect::<Option<Vec<u8>>>()
                .and_then(|v| String::from_utf8(v).ok())
                .and_then(|s| u8::from_str_radix(&s, 16).ok());
            match hex {
                Some(byte) => out.push(byte as char),
                None => out.push('%'), // truncated escape: keep what we have
            }
            continue;
        }
        out.push(b as char);
    }
    out
}

pub(crate) fn encode_frame(msg: &Value) -> Vec<u8> {
    crate::mcp::encode_frame(msg)
}
