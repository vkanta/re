//! Read-only language-server questions a model can ask instead of guessing: where a symbol is
//! defined, who uses it, what its type says, and how a file is structured. Positions are 1-based in
//! both directions (the numbering `read` shows); LSP counts from zero, so the conversion happens here
//! and nowhere else. Everything is best effort: no server, an unadvertised capability or a slow
//! answer becomes an error result naming the gap — never a failed turn.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};

use super::fsops::arg_str;
use super::{Registry, ToolOutcome, cap, resolve};
use crate::lsp::{path_to_uri, uri_to_path};

/// How long a navigation query may take before it is abandoned. Longer than the diagnostics wait
/// because `references` and `documentSymbol` walk a whole project on some servers.
const QUERY_TIMEOUT: Duration = Duration::from_secs(15);
/// Most locations listed for one answer; the rest are counted.
const MAX_LOCATIONS: usize = 60;
/// Most outline entries rendered by `lsp_symbols`.
const MAX_SYMBOLS: usize = 300;
/// Cap on a hover's text (a generic instantiation can be enormous).
const HOVER_CAP_CHARS: usize = 2_000;
/// Characters of source shown beside each location, so a hit can be judged without a second `read`
/// per line.
const CONTEXT_LINE_CHARS: usize = 160;
/// Patience for a server that has just started: how long to keep asking after an empty answer, and
/// in what steps. A cold rust-analyzer answers `null` for everything until it has indexed the
/// workspace; waiting a few seconds beats reporting a miss the model would then go and grep for —
/// but only for a young server, so a warm one that says "nothing" returns immediately.
const COLD_WAIT_MAX: Duration = Duration::from_secs(5);
const COLD_POLL_STEP: Duration = Duration::from_millis(500);

/// One language-server question: the method to call, the capability the server must advertise, and
/// whether it needs a position.
struct Query {
    method: &'static str,
    provider: &'static str,
    needs_position: bool,
}

impl Query {
    fn for_tool(name: &str) -> Option<Query> {
        Some(match name {
            "lsp_definition" => Query {
                method: "textDocument/definition",
                provider: "definitionProvider",
                needs_position: true,
            },
            "lsp_references" => Query {
                method: "textDocument/references",
                provider: "referencesProvider",
                needs_position: true,
            },
            "lsp_hover" => Query {
                method: "textDocument/hover",
                provider: "hoverProvider",
                needs_position: true,
            },
            "lsp_symbols" => Query {
                method: "textDocument/documentSymbol",
                provider: "documentSymbolProvider",
                needs_position: false,
            },
            _ => return None,
        })
    }
}

impl Registry {
    /// Answer one language-server question about a file. The four tools share this; they differ only
    /// in method, capability and how the answer is rendered.
    pub(super) async fn run_lsp_query(&self, name: &str, args: &Value) -> ToolOutcome {
        let Some(query) = Query::for_tool(name) else {
            return ToolOutcome::err(format!("unknown language-server query `{name}`"));
        };
        let Some(mgr) = self.lsp.as_ref() else {
            return ToolOutcome::err("language servers are disabled ([lsp].enabled = false)");
        };
        let Ok(path_str) = arg_str(args, "path") else {
            return ToolOutcome::err("missing argument `path`");
        };
        let path = resolve(&self.root, path_str);
        if !path.exists() {
            return ToolOutcome::err(format!("{path_str} does not exist"));
        }

        let mut params = serde_json::Map::new();
        params.insert("textDocument".into(), json!({ "uri": path_to_uri(&path) }));
        if query.needs_position {
            match position(args) {
                Ok(pos) => params.insert("position".into(), pos),
                Err(e) => return ToolOutcome::err(e),
            };
            if matches!(name, "lsp_references") {
                // the declaration itself is usually what the caller already has in hand
                params.insert("context".into(), json!({ "includeDeclaration": true }));
            }
        }

        let params = Value::Object(params);
        let (mut answer, age) = match ask(mgr, &path, &query, &params).await {
            Ok(v) => v,
            Err(e) => return ToolOutcome::err(format!("{e:#}")),
        };
        // A server that has just started answers nothing while it indexes: wait a little for the
        // real answer instead of reporting a miss.
        let cold = age.is_some_and(|a| a < crate::lsp::COLD_START_WINDOW);
        if cold && is_empty_answer(name, &answer) {
            let mut waited = COLD_POLL_STEP;
            while waited <= COLD_WAIT_MAX {
                tokio::time::sleep(waited).await;
                waited *= 2;
                if let Ok((retry, _)) = ask(mgr, &path, &query, &params).await {
                    answer = retry;
                    if !is_empty_answer(name, &answer) {
                        break;
                    }
                }
            }
        }

        let mut output = match name {
            "lsp_hover" => format_hover(&answer),
            "lsp_symbols" => format_symbols(&answer),
            _ => format_locations(&self.root, &answer),
        };
        // Still nothing from a young server: say why, so the model does not conclude the symbol
        // does not exist and go rewriting code around a phantom.
        if cold && is_empty_answer(name, &answer) {
            output.push_str("\n(the language server has just started and may still be indexing — ask again in a moment)");
        }
        ToolOutcome {
            ok: true,
            output: cap(&output),
            diff: None,
            summary: String::new(),
            lsp_before: None,
        }
    }
}

/// One navigation request, spelled out so the cold-start retry can repeat it.
async fn ask(
    mgr: &crate::lsp::LspManager,
    path: &Path,
    query: &Query,
    params: &Value,
) -> anyhow::Result<(Value, Option<Duration>)> {
    mgr.request_for(
        path,
        query.method,
        query.provider,
        params.clone(),
        QUERY_TIMEOUT,
    )
    .await
}

/// Whether an answer carries nothing at all — the shape every server uses for "no", and also for
/// "not ready yet". Used only to decide whether to ask once more.
fn is_empty_answer(name: &str, answer: &Value) -> bool {
    match name {
        "lsp_hover" => {
            let mut parts = Vec::new();
            match answer.get("contents") {
                Some(c) => collect_marked(c, &mut parts),
                None => return true,
            }
            parts.is_empty()
        }
        "lsp_symbols" => as_items(answer).is_empty(),
        _ => collect_locations(answer).is_empty(),
    }
}

/// The 0-based LSP position for a 1-based `line`/`column` pair. A missing column means the start of
/// the line; a missing or zero line is an error, since every positioned query needs one.
fn position(args: &Value) -> Result<Value, String> {
    let line = args
        .get("line")
        .and_then(Value::as_u64)
        .ok_or("missing argument `line` (1-based, as read shows it)")?;
    if line < 1 {
        return Err("`line` is 1-based: pass the number read shows".to_string());
    }
    let column = args.get("column").and_then(Value::as_u64).unwrap_or(1);
    Ok(json!({ "line": line - 1, "character": column.saturating_sub(1) }))
}

/// Locations (`Location` or `LocationLink`, one value or a list) as `path:line:` lines with the
/// source beside each, so a hit can be judged without reading every file.
fn format_locations(root: &Path, answer: &Value) -> String {
    let locs = collect_locations(answer);
    if locs.is_empty() {
        return "nothing found at that position".to_string();
    }
    let shown = locs.len().min(MAX_LOCATIONS);
    let mut cache: HashMap<PathBuf, Option<String>> = HashMap::new();
    let mut out = String::new();
    for (path, line) in locs.iter().take(shown) {
        match source_line(&mut cache, path, *line) {
            Some(text) => out.push_str(&format!("{}:{line}: {text}\n", relative(root, path))),
            None => out.push_str(&format!("{}:{}\n", relative(root, path), line)),
        }
    }
    if locs.len() > shown {
        out.push_str(&format!("… and {} more", locs.len() - shown));
    }
    out.trim_end().to_string()
}

/// Every location in a `Location | Location[] | LocationLink[]` answer, in order. A link keeps its
/// target's selection range when it has one, which is the narrower and more useful span.
fn collect_locations(answer: &Value) -> Vec<(PathBuf, usize)> {
    let mut out = Vec::new();
    for v in as_items(answer) {
        let uri = v
            .get("targetUri")
            .or_else(|| v.get("uri"))
            .and_then(Value::as_str);
        let range = v
            .get("targetSelectionRange")
            .or_else(|| v.get("selectionRange"))
            .or_else(|| v.get("range"));
        let (Some(uri), Some(range)) = (uri, range) else {
            continue;
        };
        let line = range
            .pointer("/start/line")
            .and_then(Value::as_u64)
            .map_or(1, |l| l as usize + 1);
        out.push((PathBuf::from(uri_to_path(uri)), line));
    }
    out
}

/// The source line a location points at, trimmed — read once per file and reused across hits.
fn source_line(
    cache: &mut HashMap<PathBuf, Option<String>>,
    path: &Path,
    line: usize,
) -> Option<String> {
    if !cache.contains_key(path) {
        let text = std::fs::read_to_string(path).ok();
        cache.insert(path.to_path_buf(), text);
    }
    clip_line(
        cache
            .get(path)?
            .as_ref()?
            .lines()
            .nth(line.checked_sub(1)?)?,
    )
}

fn clip_line(line: &str) -> Option<String> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None; // an empty source line adds nothing next to the location
    }
    let count = trimmed.chars().count();
    let text: String = trimmed.chars().take(CONTEXT_LINE_CHARS).collect();
    Some(if count > CONTEXT_LINE_CHARS {
        format!("{text}…")
    } else {
        text
    })
}

fn relative(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| path.display().to_string())
}

/// A hover's contents, which arrive as a string, a marked string, a `{kind, value}` object or an
/// array of any of those. Markdown is passed through as the server wrote it: it reads fine either way.
fn format_hover(answer: &Value) -> String {
    let Some(contents) = answer.get("contents") else {
        return "the server returned no hover text".to_string();
    };
    let mut parts: Vec<String> = Vec::new();
    collect_marked(contents, &mut parts);
    if parts.is_empty() {
        return "nothing to show at that position".to_string();
    }
    let joined = parts.join("\n\n");
    let count = joined.chars().count();
    if count <= HOVER_CAP_CHARS {
        return joined;
    }
    let clipped: String = joined.chars().take(HOVER_CAP_CHARS).collect();
    format!("{clipped}\n… [hover truncated at {HOVER_CAP_CHARS} chars]")
}

fn collect_marked(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(s) => out.push(s.clone()),
        Value::Array(items) => {
            for i in items {
                collect_marked(i, out);
            }
        }
        // MarkedString {language, value} or MarkupContent {kind, value}
        other => {
            if let Some(v) = other.get("value").and_then(Value::as_str) {
                out.push(v.to_string());
            }
        }
    }
}

/// A document's outline: nested `DocumentSymbol[]` indented by depth. Anything else (a flat
/// `SymbolInformation[]`, an empty answer) says so rather than printing nothing.
fn format_symbols(answer: &Value) -> String {
    let mut out = String::new();
    let mut written = 0usize;
    for item in as_items(answer) {
        written += document_symbol(item, 0, &mut out);
        if written >= MAX_SYMBOLS {
            break;
        }
    }
    if written == 0 {
        return "the server reported no symbols for this file".to_string();
    }
    if written >= MAX_SYMBOLS {
        out.push_str(&format!("\n… [outline stopped at {MAX_SYMBOLS} entries]"));
    }
    out.trim_end().to_string()
}

/// One symbol of an outline: `DocumentSymbol` (nested, with `range`) or `SymbolInformation` (flat,
/// position under `location`) — servers pick per what the client declared it supports. Returns how
/// many entries were written.
fn document_symbol(sym: &Value, depth: usize, out: &mut String) -> usize {
    let Some(name) = sym.get("name").and_then(Value::as_str) else {
        return 0;
    };
    let line = [
        "/range/start/line",
        "/selectionRange/start/line",
        "/location/range/start/line",
    ]
    .iter()
    .filter_map(|p| sym.pointer(p).and_then(Value::as_u64))
    .next()
    .map_or(0, |l| l as usize + 1);
    let detail = sym.get("detail").and_then(Value::as_str).unwrap_or("");
    out.push_str(&format!(
        "{}{line:>5}  {} {name}{}\n",
        "  ".repeat(depth),
        symbol_kind(sym.get("kind").and_then(Value::as_u64).unwrap_or(0)),
        if detail.trim().is_empty() {
            String::new()
        } else {
            format!("  {}", clip_line(detail).unwrap_or_default())
        }
    ));
    let mut written = 1;
    if let Some(children) = sym.get("children").and_then(Value::as_array) {
        for c in children {
            written += document_symbol(c, depth + 1, out);
        }
    }
    written
}

/// LSP `SymbolKind` numbers as words (the protocol's own numbering, which is *not* the order the
/// names suggest alphabetically). Anything outside this list shows a placeholder rather than a
/// number the model would have to look up.
fn symbol_kind(n: u64) -> &'static str {
    match n {
        1 => "file",
        2 => "module",
        3 => "namespace",
        4 => "package",
        5 => "class",
        6 => "method",
        7 => "property",
        8 => "field",
        9 => "constructor",
        10 => "enum",
        11 => "interface",
        12 => "function",
        13 => "variable",
        14 => "constant",
        15 => "string",
        16 => "number",
        17 => "bool",
        18 => "array",
        19 => "object",
        20 => "key",
        22 => "enum-variant",
        23 => "struct",
        24 => "event",
        25 => "operator",
        26 => "type-param",
        _ => "symbol",
    }
}

/// A JSON value that is legitimately a single object or an array of them: one item, none, or the
/// list. An empty answer (null, `{}`) yields no items rather than one meaningless entry.
fn as_items(v: &Value) -> Vec<&Value> {
    match v {
        Value::Array(items) => items.iter().collect(),
        Value::Null => Vec::new(),
        Value::Object(o) if o.is_empty() => Vec::new(),
        other => vec![other],
    }
}

#[cfg(test)]
mod tests;
