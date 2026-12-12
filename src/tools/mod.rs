//! Built-in file tools (search/read/write/edit) + dispatch for MCP tools.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use regex::Regex;
use serde_json::{Value, json};

mod confine;
mod websearch;

pub mod subagent;

use crate::diff;
use crate::mcp::McpServer;
use websearch::{
    WebResult, collapse_ws, html_to_text, is_public_ip, parse_bing_results, parse_ddg_results,
    percent_encode, split_http_url,
};

const SEARCH_MAX_RESULTS_CAP: usize = 500;
const READ_FILE_CAP_BYTES: u64 = 1_000_000; // skip files larger than ~1 MB in search
const OUTPUT_CAP_CHARS: usize = 30_000; // hard cap on any tool output
/// How long a write/edit waits for the language server's answer about the new content before
/// it returns without one. The wait ends as soon as the server answers.
const LSP_REPORT_WAIT: Duration = Duration::from_secs(3);
/// Most errors appended to a write/edit result; the rest are counted.
const LSP_REPORT_MAX: usize = 10;
const BASH_DEFAULT_TIMEOUT_SECS: u64 = 60;
const BASH_MAX_TIMEOUT_SECS: u64 = 300;
const BASH_STREAM_CAP_CHARS: usize = 8_000; // per-stream cap, before the global OUTPUT_CAP_CHARS
const WEB_FETCH_DEFAULT_RESULTS: usize = 8;
const WEB_FETCH_MAX_RESULTS_CAP: usize = 20;
const WEB_FETCH_TIMEOUT_SECS: u64 = 30;
/// A browser-like UA; bare client UAs get challenged more often. Sent verbatim by curl,
/// which keeps the request byte-identical to what a real browser sends.
const WEB_FETCH_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Safari/537.36";
const WEB_SNIPPET_CAP_CHARS: usize = 300; // per-result snippet cap, before the global OUTPUT_CAP_CHARS

pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

/// Result of executing one tool call. `output` is what the model sees.
#[derive(Debug)]
pub struct ToolOutcome {
    pub ok: bool,
    pub output: String,
    /// Unified diff text when the tool mutated a file (for the TUI).
    pub diff: Option<String>,
    /// Short human summary, e.g. `edit src/main.rs +3 −1`.
    pub summary: String,
    /// Pre-run mtime snapshot carried by bash outcomes so the caller can notify language
    /// servers about files the command edited outside the write/edit tools. Never shown to
    /// the model; `None` for every non-bash outcome.
    pub lsp_before: Option<FileStamp>,
}

impl ToolOutcome {
    fn err(msg: impl Into<String>) -> Self {
        Self {
            ok: false,
            output: format!("error: {}", msg.into()),
            diff: None,
            summary: String::new(),
            lsp_before: None,
        }
    }
}

pub struct Registry {
    root: PathBuf,
    builtin_specs: Vec<ToolSpec>,
    mcp_tools: Vec<(String /* server name */, crate::mcp::McpTool)>,
    mcp_servers: HashMap<String, Arc<McpServer>>,
    /// LSP manager; `None` when disabled or unavailable. Set once at startup via `set_lsp`.
    lsp: Option<Arc<crate::lsp::LspManager>>,
    /// Subagent runner (model + tools for spawned agents); set from the TUI after the agent
    /// is built. `None` disables the `task` tool entirely.
    subagents: Option<Arc<subagent::SubagentRunner>>,
    /// Headless confinement (`Registry::confined`): every `path` argument must resolve inside
    /// `root`, and a file must be regular and at most `READ_FILE_CAP_BYTES`.
    confined: bool,
}

impl Registry {
    pub fn new(root: PathBuf, allow_builtins: &[String]) -> Self {
        let all = builtin_specs();
        let builtin_specs: Vec<ToolSpec> = if allow_builtins.is_empty() {
            all
        } else {
            all.into_iter()
                .filter(|s| {
                    allow_builtins
                        .iter()
                        .any(|a| canonical_tool_name(a) == s.name)
                })
                .collect()
        };
        Self {
            root,
            builtin_specs,
            mcp_tools: Vec::new(),
            mcp_servers: HashMap::new(),
            lsp: None,
            subagents: None,
            confined: false,
        }
    }

    /// Attach the subagent runner (called once from startup after the agent is built).
    pub fn set_subagents(&mut self, runner: Arc<subagent::SubagentRunner>) {
        self.subagents = Some(runner);
    }

    /// Entries of `allow` that match no built-in tool (typos, tools from other versions).
    pub fn unknown_allowed(allow: &[String]) -> Vec<String> {
        let all = builtin_specs();
        allow
            .iter()
            .filter(|a| !all.iter().any(|s| s.name == canonical_tool_name(a)))
            .cloned()
            .collect()
    }

    /// Names of the built-in tools actually enabled (what the model is offered). The sidebar
    /// lists these rather than the raw config, so a stale or misspelled `allow_tools` entry
    /// (e.g. the old `web_search`) is never shown as if it worked.
    pub fn builtin_names(&self) -> Vec<String> {
        self.builtin_specs.iter().map(|s| s.name.clone()).collect()
    }

    /// Attach the LSP manager (called once from startup after config is loaded).
    pub fn set_lsp(&mut self, mgr: Option<Arc<crate::lsp::LspManager>>) {
        self.lsp = mgr;
    }

    pub fn add_mcp(
        &mut self,
        server_name: String,
        tools: Vec<crate::mcp::McpTool>,
        client: Arc<McpServer>,
    ) {
        for t in tools {
            self.mcp_tools.push((server_name.clone(), t));
        }
        self.mcp_servers.insert(server_name, client);
    }

    /// OpenAI `tools` array entries. MCP tools are exposed as `mcp__<server>__<tool>`.
    pub fn openai_specs(&self) -> Vec<Value> {
        let mut out: Vec<Value> = self
            .builtin_specs
            .iter()
            .map(|s| json!({ "type": "function", "function": { "name": s.name, "description": s.description, "parameters": s.parameters } }))
            .collect();
        for (server, t) in &self.mcp_tools {
            out.push(json!({ "type": "function", "function": { "name": mcp_tool_name(server, &t.name), "description": format!("[MCP:{server}] {}", t.description), "parameters": t.input_schema } }));
        }
        out
    }

    /// Execute a tool call. `args` is the parsed JSON object from the model. Equivalent to
    /// `run_with_cancel` with an always-false flag — used by callers (tests, one-off scripts)
    /// that have no cancellation source of their own.
    pub async fn run(&self, name: &str, args: &Value) -> ToolOutcome {
        self.run_with_cancel(
            name,
            args,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .await
    }

    /// Execute a tool call with a shared cancellation flag. `task` forwards it to every
    /// subagent it spawns so Esc during a parent turn stops them too, instead of leaving
    /// orphaned model calls running after the tool result is already (forcibly) returned.
    pub async fn run_with_cancel(
        &self,
        name: &str,
        args: &Value,
        cancel: Arc<std::sync::atomic::AtomicBool>,
    ) -> ToolOutcome {
        if let Some((server, mcp_tool_name)) = split_mcp_name(name) {
            return self.run_mcp(server, mcp_tool_name, args).await;
        }
        if !self.builtin_specs.iter().any(|s| s.name == name) {
            return ToolOutcome::err(format!(
                "tool `{name}` is not enabled (see agent.allow_tools)"
            ));
        }
        if self.confined {
            if let Err(e) = confine::check(&self.root, args) {
                return ToolOutcome::err(e);
            }
        }
        // clone inputs so the blocking closure is 'static (spawn_blocking)
        let root = self.root.clone();
        let args = args.clone();
        match name {
            "search" => self.sync(move || do_search(&root, &args)).await,
            "read" => self.sync(move || do_read(&root, &args)).await,
            "write" => {
                let lsp_args = args.clone();
                let out = self.sync(move || do_write(&root, &args)).await;
                self.with_lsp_errors(out, &lsp_args).await
            }
            "edit" => {
                let lsp_args = args.clone();
                let out = self.sync(move || do_edit(&root, &args)).await;
                self.with_lsp_errors(out, &lsp_args).await
            }
            "bash" => {
                let out = self.run_bash(&args).await;
                // Refresh language servers for files the command edited (sed/tee/etc.).
                // Bounded and best-effort; awaited so tests observe it deterministically.
                if let Some(before) = out.lsp_before.as_ref() {
                    self.notify_lsp_bash_edits(before).await;
                }
                out
            }
            "web_fetch" => self.run_web_fetch(&args).await,
            "task" => match &self.subagents {
                Some(runner) => runner.run(&args, cancel).await,
                None => ToolOutcome::err("subagents are not available in this session"),
            },
            other => ToolOutcome::err(format!("unknown tool `{other}`")),
        }
    }

    /// `snapshot_mtimes` on the blocking pool. A failed join (the scan panicked) gives an empty
    /// map, the same as a scan that found nothing: the language-server refresh is best effort.
    async fn snapshot_blocking(&self) -> FileStamp {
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
    async fn notify_lsp_bash_edits(&self, before: &FileStamp) {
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
        batch.extend(
            changed
                .iter()
                .map(|(p, _)| (p.clone(), if before.contains_key(p) { 2 } else { 1 })),
        );
        mgr.watched_batch(&batch).await;

        let mut newly_opened = 0;
        for (path, _) in &changed {
            if !path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| LSP_WATCH_EXTS.contains(&e))
            {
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
    async fn with_lsp_errors(&self, mut out: ToolOutcome, args: &Value) -> ToolOutcome {
        let Some(mgr) = self.lsp.as_ref() else {
            return out;
        };
        let Ok(path_str) = arg_str(args, "path") else {
            return out;
        };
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

    async fn sync<
        F: FnOnce() -> Result<(String /*output*/, Option<String> /*diff*/)> + Send + 'static,
    >(
        &self,
        f: F,
    ) -> ToolOutcome {
        match tokio::task::spawn_blocking(f).await {
            Ok(Ok((output, d))) => ToolOutcome {
                ok: true,
                output: cap(&output),
                diff: d.map(|s| cap(&s)),
                summary: String::new(),
                lsp_before: None,
            },
            Ok(Err(e)) => ToolOutcome::err(format!("{e:#}")),
            Err(_) => ToolOutcome::err("tool execution failed (task join error)"),
        }
    }

    /// Run a shell command in the workspace root. Async-native rather than spawn_blocking:
    /// `timeout` + `kill_on_drop` manage the child process directly.
    async fn run_bash(&self, args: &Value) -> ToolOutcome {
        let command = match arg_str(args, "command") {
            Ok(c) => c.to_string(),
            Err(e) => return ToolOutcome::err(format!("{e:#}")),
        };
        if command.trim().is_empty() {
            return ToolOutcome::err("command is empty");
        }
        let timeout_secs = args
            .get("timeout")
            .and_then(Value::as_u64)
            .unwrap_or(BASH_DEFAULT_TIMEOUT_SECS)
            .clamp(1, BASH_MAX_TIMEOUT_SECS);

        // Unix: /bin/sh -c. Windows: powershell.exe (5.1 ships with the OS; pwsh is
        // not assumed). -NoProfile keeps startup fast and profile side effects out.
        let mut cmd = if cfg!(windows) {
            let mut c = tokio::process::Command::new("powershell.exe");
            c.arg("-NoProfile").arg("-Command");
            c
        } else {
            let mut c = tokio::process::Command::new("/bin/sh");
            c.arg("-c");
            c
        };
        // Snapshot file mtimes BEFORE spawning so we can tell afterwards which files the
        // command touched (edits via sed/awk/tee/etc. bypass the write/edit tools and would
        // never reach a language server otherwise). Best effort: fs errors just mean no refresh.
        // Skipped without a language server: nothing would consume it. The walk is synchronous
        // file I/O, so it runs on the blocking pool; on this current-thread runtime it would
        // otherwise stall key handling for as long as the walk takes.
        let before = if self.lsp.is_some() {
            Some(self.snapshot_blocking().await)
        } else {
            None
        };

        let child = match cmd
            .arg(&command)
            .current_dir(&self.root)
            // Never re's own stdin: under a worker it carries the model channel.
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
        {
            Ok(c) => c,
            Err(e) => return ToolOutcome::err(format!("failed to start shell: {e}")),
        };

        match tokio::time::timeout(Duration::from_secs(timeout_secs), child.wait_with_output())
            .await
        {
            Err(_) => ToolOutcome {
                ok: false,
                output: format!("error: command timed out after {}s", timeout_secs),
                diff: None,
                summary: format!("bash timed out ({}s)", timeout_secs),
                lsp_before: None,
            },
            Ok(Err(e)) => ToolOutcome::err(format!("shell failed: {e}")),
            Ok(Ok(out)) => {
                let code = out.status.code().unwrap_or(-1);
                let stdout = cap_stream(&String::from_utf8_lossy(&out.stdout));
                let stderr = cap_stream(&String::from_utf8_lossy(&out.stderr));
                let mut parts = vec![format!("exit code: {code}")];
                if !stdout.is_empty() {
                    parts.push(format!("stdout:\n{stdout}"));
                }
                if !stderr.is_empty() {
                    parts.push(format!("stderr:\n{stderr}"));
                }
                if parts.len() == 1 {
                    parts.push("(no output)".into());
                }
                ToolOutcome {
                    lsp_before: before,
                    ok: code == 0,
                    output: cap(&parts.join("\n")),
                    diff: None,
                    summary: bash_summary(code, &stdout, &stderr),
                }
            }
        }
    }

    /// Web search over keyless HTML endpoints via curl. Async-native like bash; a fixed
    /// timeout keeps the agent loop responsive when the network is slow or blocked. Provider
    /// chain: Bing first (works from most networks, incl. datacenter), DuckDuckGo as fallback —
    /// both are best-effort and can be rate-limited per IP. curl is used because its TLS/HTTP2
    /// fingerprint matches real browsers more closely than an embedded client; SERP providers
    /// challenge non-browser fingerprints (some answer 202 with a JS page instead of results).
    async fn run_web_fetch(&self, args: &Value) -> ToolOutcome {
        if let Some(url) = args.get("url").and_then(Value::as_str) {
            if args
                .get("query")
                .and_then(Value::as_str)
                .is_some_and(|q| !q.trim().is_empty())
            {
                return ToolOutcome::err("give exactly one of `url` or `query`, not both");
            }
            return self.fetch_page(url.trim()).await;
        }
        let query = match arg_str(args, "query") {
            Ok(q) => q.to_string(),
            Err(e) => return ToolOutcome::err(format!("{e:#}")),
        };
        if query.trim().is_empty() {
            return ToolOutcome::err("query is empty");
        }
        let max_results = (args
            .get("max_results")
            .and_then(Value::as_u64)
            .unwrap_or(WEB_FETCH_DEFAULT_RESULTS as u64) as usize)
            .clamp(1, WEB_FETCH_MAX_RESULTS_CAP);

        // (name, url with query already percent-encoded) per provider, tried in order.
        let q = percent_encode(query.as_bytes());
        let providers: [(&str, String); 2] = [
            ("bing", format!("https://www.bing.com/search?q={q}")),
            (
                "duckduckgo",
                format!("https://html.duckduckgo.com/html/?q={q}"),
            ),
        ];

        let mut blocked: Vec<String> = Vec::new();
        for (name, url) in providers {
            match self.curl_get(&url).await {
                Err(e) => {
                    blocked.push(format!("{name}: {e}"));
                    continue;
                }
                Ok(body) => {
                    // known bot-challenge markers → treat as blocked, not "no results"
                    let challenged = body.contains("challenge-form") || body.contains("anomaly.js");
                    let results = if name == "bing" {
                        parse_bing_results(&body)
                    } else {
                        parse_ddg_results(&body)
                    };
                    if !results.is_empty() {
                        return self.format_web_results(&query, &results, max_results);
                    }
                    if challenged {
                        blocked.push(format!("{name}: bot challenge"));
                        continue;
                    }
                    // clean 200 with zero results — a genuine "no results" from this provider
                    return ToolOutcome {
                        ok: true,
                        output: format!("no results for `{query}`"),
                        diff: None,
                        summary: "web_fetch: no results".into(),
                        lsp_before: None,
                    };
                }
            }
        }

        ToolOutcome::err(format!(
            "web search unavailable ({}) — retry later",
            blocked.join("; ")
        ))
    }

    /// Fetch one page and return readable text. Guards: http(s) only; every hop (including
    /// redirects, followed manually, max 5) must resolve to public addresses only, and curl is
    /// pinned to the vetted IP with `--resolve` so DNS can't change between check and use.
    async fn fetch_page(&self, start: &str) -> ToolOutcome {
        let mut url = start.to_string();
        for _hop in 0..=5 {
            let (host, port) = match split_http_url(&url) {
                Ok(hp) => hp,
                Err(e) => return ToolOutcome::err(e),
            };
            let addrs: Vec<std::net::IpAddr> =
                match tokio::net::lookup_host((host.as_str(), port)).await {
                    Ok(it) => it.map(|a| a.ip()).collect(),
                    Err(e) => return ToolOutcome::err(format!("cannot resolve {host}: {e}")),
                };
            if addrs.is_empty() {
                return ToolOutcome::err(format!("cannot resolve {host}"));
            }
            if let Some(bad) = addrs.iter().find(|ip| !is_public_ip(ip)) {
                return ToolOutcome::err(format!(
                    "refusing to fetch {host}: resolves to non-public address {bad}"
                ));
            }
            let pin = format!("{host}:{port}:{}", addrs[0]);
            let max_time = WEB_FETCH_TIMEOUT_SECS.to_string();
            let fut = tokio::process::Command::new("curl")
                .args([
                    "-sS",
                    "--max-time",
                    &max_time,
                    "--max-filesize",
                    "5000000",
                    "--proto",
                    "=http,https",
                    "--resolve",
                    &pin,
                    "-A",
                    WEB_FETCH_UA,
                    "-w",
                    "\n%{http_code}\n%{redirect_url}\n%{content_type}",
                    &url,
                ])
                .kill_on_drop(true)
                .output();
            let out = match tokio::time::timeout(Duration::from_secs(WEB_FETCH_TIMEOUT_SECS), fut)
                .await
            {
                Err(_) => return ToolOutcome::err(format!("fetch timed out after {max_time}s")),
                Ok(Err(e)) => return ToolOutcome::err(format!("failed to run curl: {e}")),
                Ok(Ok(o)) => o,
            };
            if !out.status.success() {
                let stderr = String::from_utf8_lossy(&out.stderr);
                return ToolOutcome::err(format!(
                    "curl exit {}: {}",
                    out.status.code().unwrap_or(-1),
                    collapse_ws(stderr.trim())
                ));
            }
            let raw = String::from_utf8_lossy(&out.stdout).into_owned();
            let mut tail = raw.rsplitn(4, '\n');
            let ctype = tail.next().unwrap_or("").to_string();
            let redirect = tail.next().unwrap_or("").to_string();
            let code: u32 = tail.next().unwrap_or("").trim().parse().unwrap_or(0);
            let body = tail.next().unwrap_or("").to_string();
            if (300..400).contains(&code) && !redirect.is_empty() {
                url = redirect;
                continue;
            }
            if !(200..=299).contains(&code) {
                return ToolOutcome::err(format!("HTTP {code} fetching {url}"));
            }
            let is_html = ctype.to_ascii_lowercase().contains("html")
                || body.trim_start().get(..15).is_some_and(|h| {
                    h.to_ascii_lowercase().starts_with("<!doctype html")
                        || h.to_ascii_lowercase().starts_with("<html")
                });
            let text = if is_html { html_to_text(&body) } else { body };
            return ToolOutcome {
                ok: true,
                output: cap(&format!("{url}\n\n{text}")),
                diff: None,
                summary: format!("web_fetch: {url}"),
                lsp_before: None,
            };
        }
        ToolOutcome::err("too many redirects (max 5)")
    }

    /// GET a URL with curl and return the body. `-w` appends the status code as the last line;
    /// non-2xx or missing status → error (the caller treats it as a blocked provider). `--max-time`
    /// bounds the whole transfer, so a slow drip cannot stall the agent loop.
    async fn curl_get(&self, url: &str) -> Result<String> {
        let max_time = WEB_FETCH_TIMEOUT_SECS.to_string();
        let fut = tokio::process::Command::new("curl")
            .args([
                "-sSL", // follow redirects (DDG 302s to html.duckduckgo.com)
                "--max-time",
                &max_time,
                "-A",
                WEB_FETCH_UA,
                "-w",
                "\n%{http_code}",
                url,
            ])
            .kill_on_drop(true)
            .output(); // future; spawn errors (curl missing) surface on await as io::Error
        let out = tokio::time::timeout(Duration::from_secs(WEB_FETCH_TIMEOUT_SECS), fut)
            .await
            .map_err(|_| anyhow::anyhow!("curl timed out after {max_time}s"))?
            .context("failed to run curl (is it installed?)")?;

        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(anyhow!(
                "curl exit {}: {}",
                out.status.code().unwrap_or(-1),
                collapse_ws(stderr.trim())
            ));
        }
        let body = String::from_utf8_lossy(&out.stdout).into_owned();
        // the status line is the last "\n<code>" appended by -w; split it off
        let (body, code) = match body.rfind('\n') {
            Some(i) if body[i + 1..].chars().all(|c| c.is_ascii_digit()) => {
                (&body[..i], &body[i + 1..])
            }
            _ => return Err(anyhow!("curl: no status code in response")),
        };
        let n: u32 = code.parse().unwrap_or(0); // garbage status (empty -w output) → treat as failure
        if !(200..=299).contains(&n) {
            return Err(anyhow!("HTTP {code}"));
        }
        Ok(body.to_string())
    }

    /// Numbered title/url/snippet lines for the model, capped per snippet and globally.
    fn format_web_results(
        &self,
        query: &str,
        results: &[WebResult],
        max_results: usize,
    ) -> ToolOutcome {
        let shown = results.len().min(max_results);
        let mut out = String::new();
        for (i, r) in results.iter().take(shown).enumerate() {
            out.push_str(&format!("{}. {}\n   {}\n", i + 1, r.title, r.url));
            if !r.snippet.is_empty() {
                let s: String = r.snippet.chars().take(WEB_SNIPPET_CAP_CHARS).collect();
                out.push_str(&format!("   {s}\n"));
            }
        }
        ToolOutcome {
            ok: true,
            output: cap(&out),
            diff: None,
            summary: format!(
                "web_fetch: {} result{} for `{}`",
                shown,
                if shown == 1 { "" } else { "s" },
                first_line_capped(query, 40)
            ),
            lsp_before: None,
        }
    }

    async fn run_mcp(&self, server: &str, tool: &str, args: &Value) -> ToolOutcome {
        let client = match self.mcp_servers.get(server) {
            Some(c) => c.clone(),
            None => return ToolOutcome::err(format!("unknown mcp server `{server}`")),
        };
        if !client.is_alive() {
            return ToolOutcome::err(format!("mcp server `{server}` is down"));
        }
        match client.call_tool(tool, args).await {
            Ok(text) => ToolOutcome {
                ok: true,
                output: cap(&text),
                diff: None,
                summary: format!("mcp:{server}:{tool}"),
                lsp_before: None,
            },
            Err(e) => ToolOutcome::err(format!("mcp {server}/{tool}: {e:#}")),
        }
    }
}

fn mcp_tool_name(server: &str, tool: &str) -> String {
    format!("mcp__{server}__{tool}")
}

/// The errors a language server reported for `path`, one per line as `path:line:col: message`,
/// at most [`LSP_REPORT_MAX`] with the rest counted. `None` when there are none.
fn format_lsp_errors(path: &str, errors: &[crate::lsp::Diag]) -> Option<String> {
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

/// Split `mcp__srv__tool` → (srv, tool); srv may itself contain no further underscores.
fn split_mcp_name(name: &str) -> Option<(&str, &str)> {
    let rest = name.strip_prefix("mcp__")?;
    let idx = rest.find("__")?;
    Some((&rest[..idx], &rest[idx + 2..]))
}

fn cap(s: &str) -> String {
    if s.chars().count() <= OUTPUT_CAP_CHARS {
        s.to_string()
    } else {
        let t: String = s.chars().take(OUTPUT_CAP_CHARS).collect();
        format!("{t}\n… [output truncated at {} chars]", OUTPUT_CAP_CHARS)
    }
}

/// Trim trailing newlines and cap one shell stream for the model.
fn cap_stream(s: &str) -> String {
    let t = s.trim_end_matches('\n');
    if t.chars().count() <= BASH_STREAM_CAP_CHARS {
        t.to_string()
    } else {
        let head: String = t.chars().take(BASH_STREAM_CAP_CHARS).collect();
        format!("{head}\n… [truncated at {} chars]", BASH_STREAM_CAP_CHARS)
    }
}

/// One-line transcript summary for a bash call.
fn bash_summary(code: i32, stdout: &str, stderr: &str) -> String {
    if code == 0 {
        match first_nonempty(stdout) {
            "" => "(no output)".into(),
            l => first_line_capped(l, 60),
        }
    } else {
        let detail = first_nonempty(stderr);
        if detail.is_empty() {
            format!("exit {code}")
        } else {
            format!("exit {code}: {}", first_line_capped(detail, 50))
        }
    }
}

fn first_nonempty(s: &str) -> &str {
    s.lines().find(|l| !l.trim().is_empty()).unwrap_or("")
}

fn first_line_capped(s: &str, max_chars: usize) -> String {
    let t: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars {
        format!("{t}…")
    } else {
        t
    }
}

/// Source-file extensions worth syncing to a language server after a bash edit.
const LSP_WATCH_EXTS: &[&str] = &[
    "rs", "py", "pyi", "ts", "tsx", "js", "jsx", "mjs", "cjs", "go", "java", "css", "scss", "less",
    "html", "htm",
];

/// Manifest/config files that change what language servers see (package graph, settings) even
/// though they are not source files: servers are told via `workspace/didChangeWatchedFiles`.
const LSP_WATCH_NAMES: &[&str] = &[
    "go.mod",
    "go.sum",
    "go.work",
    "Cargo.toml",
    "Cargo.lock",
    "pyproject.toml",
    "pyrightconfig.json",
    "tsconfig.json",
    "jsconfig.json",
    "package.json",
];

fn is_lsp_watched(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| LSP_WATCH_NAMES.contains(&n))
        || path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| LSP_WATCH_EXTS.contains(&e))
}

/// (mtime nanos, size) per source file — size catches same-instant rewrites that mtime alone
/// can miss on coarse filesystem clocks.
pub(crate) type FileStamp = std::collections::HashMap<std::path::PathBuf, (u64, u64)>;

/// Map of path → (mtime nanos, size) for source files under `root`, scanned shallowly and
/// bounded so a huge workspace can't make every bash call slow. Errors are ignored per entry.
fn snapshot_mtimes(root: &Path) -> FileStamp {
    let mut out = std::collections::HashMap::new();
    const MAX_FILES: usize = 5000;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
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
                if matches!(
                    n.as_ref(),
                    ".git"
                        | "target"
                        | "node_modules"
                        | ".venv"
                        | "dist"
                        | "vendor"
                        | "build"
                        | "__pycache__"
                        | ".next"
                        | ".tox"
                ) {
                    continue;
                }
                stack.push(path);
            } else if is_lsp_watched(&path) {
                if let Ok(m) = entry.metadata() {
                    if let Some(ns) = m
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    {
                        out.insert(path, (ns.as_nanos() as u64, m.len()));
                    }
                }
            }
        }
    }
    out
}

fn resolve(root: &Path, p: &str) -> PathBuf {
    let pb = Path::new(p);
    if pb.is_absolute() {
        pb.to_path_buf()
    } else {
        root.join(pb)
    }
}

// ---- built-in specs ---------------------------------------------------------

/// Old names still accepted in `allow_tools` so existing configs keep working after a rename
/// (`web_search` became `web_fetch`).
fn canonical_tool_name(name: &str) -> &str {
    match name {
        "web_search" => "web_fetch",
        other => other,
    }
}

/// Migrate an older config's `allow_tools` list to the current built-in set: canonicalize
/// renamed entries (`web_search` → `web_fetch`), drop duplicates that collapse after a rename,
/// and append any built-in not yet listed — so a config generated by an older `re init` gains
/// new tools like `task`. Returns the new list plus human-readable change descriptions.
/// Idempotent: running it on an already-current list yields no changes.
pub fn upgrade_allow_tools(allow: &[String]) -> (Vec<String>, Vec<String>) {
    let mut changes = Vec::new();
    let mut out: Vec<String> = Vec::with_capacity(allow.len());
    for entry in allow {
        let canon = canonical_tool_name(entry);
        if canon != entry {
            changes.push(format!("renamed `{entry}` → `{canon}`"));
        }
        if out.iter().any(|t| t == canon) {
            changes.push(format!("dropped duplicate `{entry}`"));
        } else {
            out.push(canon.to_string());
        }
    }
    for spec in builtin_specs() {
        if !out.contains(&spec.name) {
            changes.push(format!("added `{}`", spec.name));
            out.push(spec.name);
        }
    }
    (out, changes)
}

fn builtin_specs() -> Vec<ToolSpec> {
    vec![
        ToolSpec {
            name: "search".into(),
            description: "Search file contents with a regular expression. Walks the workspace respecting .gitignore, skips binary and >1MB files. Returns matches as 'path:line:text'. Use to locate code before reading or editing.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string", "description": "Regular expression (Rust regex syntax)."},
                    "path": {"type": "string", "description": "Directory or file to search in. Defaults to the workspace root."},
                    "glob": {"type": "string", "description": "Optional filename glob filter, e.g. '*.rs'."},
                    "max_results": {"type": "integer", "minimum": 1, "maximum": SEARCH_MAX_RESULTS_CAP}
                },
                "required": ["pattern"],
                "additionalProperties": false
            }),
        },
        ToolSpec {
            name: "read".into(),
            description: "Read a text file with line numbers. Optionally a range (start_line/end_line, 1-based inclusive). Output is capped; read ranges for large files.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "start_line": {"type": "integer", "minimum": 1},
                    "end_line": {"type": "integer", "minimum": 1}
                },
                "required": ["path"],
                "additionalProperties": false
            }),
        },
        ToolSpec {
            name: "write".into(),
            description: "Create or replace an entire file with the given content. Creates parent directories. Prefer edit for small changes to existing files.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "content": {"type": "string"}
                },
                "required": ["path", "content"],
                "additionalProperties": false
            }),
        },
        ToolSpec {
            name: "edit".into(),
            description: "Replace an exact text fragment in a file. old_string must occur exactly once (or set replace_all=true). Include one or two lines of surrounding context to make it unique.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "old_string": {"type": "string", "description": "Exact existing text to replace (whitespace-sensitive)."},
                    "new_string": {"type": "string"},
                    "replace_all": {"type": "boolean"}
                },
                "required": ["path", "old_string", "new_string"],
                "additionalProperties": false
            }),
        },
        ToolSpec {
            name: "bash".into(),
            description: "Run a shell command in the workspace directory (Unix: /bin/sh -c; Windows: powershell.exe) and return its exit code, stdout and stderr. Use for builds, tests, git, and anything the file tools cannot do. Commands run with your permissions; prefer non-interactive ones.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string", "description": "Shell command line to execute."},
                    "timeout": {"type": "integer", "minimum": 1, "maximum": BASH_MAX_TIMEOUT_SECS, "description": "Timeout in seconds. Defaults to 60; capped at 300."}
                },
                "required": ["command"],
                "additionalProperties": false
            }),
        },
        ToolSpec {
            name: "web_fetch".into(),
            description: "Fetch a web page or search the web. Pass `url` (http/https) to download a page and get its readable text (HTML stripped; local/private addresses refused). Pass `query` instead to search (Bing/DuckDuckGo, no API key) and get numbered title/url/snippet lines. Give exactly one of the two.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "url": {"type": "string", "description": "Page to fetch (http:// or https://). Use this to read a specific page."},
                    "query": {"type": "string", "description": "Search query (use instead of url)."},
                    "max_results": {"type": "integer", "minimum": 1, "maximum": WEB_FETCH_MAX_RESULTS_CAP, "description": "Search only: number of results."}
                },
                "additionalProperties": false
            }),
        },
        ToolSpec {
            name: "task".into(),
            description: subagent::TOOL_DESCRIPTION.into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "tasks": {
                        "type": "array",
                        "description": "One entry per subagent. All entries run in parallel; the tool returns when every one has finished.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "task": {"type": "string", "description": "Self-contained instructions for the subagent: what to do, which files are involved, what result you expect. The subagent sees ONLY this text plus AGENTS.md — include every fact it needs."},
                                "agent": {"type": "string", "enum": ["scout", "worker"], "description": "scout: read-only research (search/read/web_fetch), cheap model. worker: may edit files and run commands, full tool set. Default: scout for questions, worker for changes."}
                            },
                            "required": ["task"],
                            "additionalProperties": false
                        },
                        "minItems": 1,
                        "maxItems": subagent::MAX_PARALLEL
                    }
                },
                "required": ["tasks"],
                "additionalProperties": false
            }),
        },
    ]
}

// ---- implementations (blocking) --------------------------------------------

fn arg_str<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .with_context(|| format!("missing or non-string argument `{key}`"))
}

fn do_search(root: &Path, args: &Value) -> Result<(String, Option<String>)> {
    let pattern = arg_str(args, "pattern")?;
    let re = Regex::new(pattern).with_context(|| format!("invalid regex `{pattern}`"))?;
    let path = args.get("path").and_then(Value::as_str);
    let glob = args.get("glob").and_then(Value::as_str);
    let max_results = ((args
        .get("max_results")
        .and_then(Value::as_u64)
        .unwrap_or(200)) as usize)
        .min(SEARCH_MAX_RESULTS_CAP);

    let base = match path {
        Some(p) => resolve(root, p),
        None => root.to_path_buf(),
    };
    if !base.exists() {
        bail!("search path does not exist: {}", base.display());
    }

    let filter: Option<globset::GlobSet> = match glob {
        Some(g) => Some(
            globset::GlobSetBuilder::new()
                .add(globset::Glob::new(g).context("invalid glob")?)
                .build()
                .context("compiling glob")?,
        ),
        None => None,
    };

    let mut out = String::new();
    let (mut shown, mut total) = (0usize, 0usize);
    for entry in ignore::WalkBuilder::new(&base).build() {
        let Ok(entry) = entry else { continue };
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let p = entry.path();
        if let Some(f) = &filter {
            if !f.is_match(p) {
                continue;
            }
        }
        let Ok(meta) = entry.metadata() else { continue };
        if meta.len() > READ_FILE_CAP_BYTES
            || p.extension().is_some_and(|e| {
                [
                    "png", "jpg", "jpeg", "gif", "pdf", "zip", "gz", "bin", "so", "dylib", "dll",
                    "wasm",
                ]
                .contains(&e.to_str().unwrap_or_default())
            })
        {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(p) else {
            continue;
        }; // non-utf8 → skip
        if content.get(..8192).is_some_and(|h| h.contains('\0')) {
            continue; // binary
        }
        for (i, line) in content.lines().enumerate() {
            if re.is_match(line) {
                total += 1;
                if shown < max_results {
                    let rel = p.strip_prefix(root).unwrap_or(p);
                    let t: String = line.chars().take(300).collect();
                    out.push_str(&format!("{}:{}:{}\n", rel.display(), i + 1, t));
                    shown += 1;
                }
            }
        }
    }
    if total == 0 {
        out = format!("no matches for `{pattern}`");
    } else if total > shown {
        out.push_str(&format!(
            "… [{} more matches not shown — narrow the pattern or path]",
            total - shown
        ));
    }
    Ok((out, None))
}

fn do_read(root: &Path, args: &Value) -> Result<(String, Option<String>)> {
    let p = arg_str(args, "path")?;
    let start = args
        .get("start_line")
        .and_then(Value::as_u64)
        .unwrap_or(1)
        .max(1) as usize;
    let end = args.get("end_line").and_then(Value::as_u64);

    let path = resolve(root, p);
    let content = match std::fs::read_to_string(&path) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
            bail!("{} is not a text file", path.display());
        }
        Err(e) => return Err(anyhow!(e).context(format!("cannot read {}", path.display()))),
    };
    // Bytes, not a str slice: byte 8192 can fall inside a multibyte character.
    if content.as_bytes()[..content.len().min(8192)].contains(&0) {
        bail!("{} is not a text file", path.display());
    }
    let lines: Vec<&str> = content.lines().collect();
    let n = lines.len();
    if n == 0 {
        return Ok(("(empty file)".into(), None));
    }
    let start = start.min(n);
    let end = end.map(|e| e as usize).unwrap_or(n).clamp(start, n);

    let mut out = String::new();
    for (idx, line) in lines.iter().enumerate().take(end).skip(start - 1) {
        let t: String = line.chars().take(500).collect();
        out.push_str(&format!("{:>6}  {}\n", idx + 1, t));
    }
    if end < n {
        out.push_str(&format!("… [showing lines {}-{} of {}]", start, end, n));
    }
    Ok((cap(&out), None))
}

fn do_write(root: &Path, args: &Value) -> Result<(String, Option<String>)> {
    let p = arg_str(args, "path")?;
    let content = arg_str(args, "content")?;
    let path = resolve(root, p);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    let old = match std::fs::read_to_string(&path) {
        Ok(o) => Some(o),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(anyhow!("reading {}: {e}", path.display())),
    };
    std::fs::write(&path, content.as_bytes())
        .with_context(|| format!("writing {}", path.display()))?;

    let diff_text = old.as_ref().map(|o| diff::unified_diff(o, content));
    let (add, del) = match &old {
        Some(o) => diff::diff_stats(o, content),
        None => (content.lines().count(), 0),
    };
    let verb = if old.is_some() { "rewrote" } else { "created" };
    Ok((
        format!("{verb} {} (+{} −{})", rel(root, &path), add, del),
        diff_text.filter(|d| !d.is_empty()),
    ))
}

fn do_edit(root: &Path, args: &Value) -> Result<(String, Option<String>)> {
    let p = arg_str(args, "path")?;
    let old_string = arg_str(args, "old_string")?;
    let new_string = arg_str(args, "new_string")?;
    let replace_all = args
        .get("replace_all")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if old_string.is_empty() {
        bail!("old_string is empty");
    }
    if old_string == new_string {
        bail!("old_string and new_string are identical — nothing to do");
    }

    let path = resolve(root, p);
    let content = std::fs::read_to_string(&path)
        .with_context(|| format!("cannot read {} (does it exist?)", path.display()))?;

    let count = content.match_indices(old_string).count();
    if count == 0 {
        bail!(
            "old_string not found in {}. Read the file and copy the exact text, including whitespace.",
            rel(root, &path)
        );
    }
    if count > 1 && !replace_all {
        bail!(
            "old_string matches {} times in {}. Provide a larger unique fragment or set replace_all=true.",
            count,
            rel(root, &path)
        );
    }

    let new_content = if replace_all {
        content.replace(old_string, new_string)
    } else {
        // first occurrence only
        match content.find(old_string) {
            Some(i) => format!(
                "{}{}{}",
                &content[..i],
                new_string,
                &content[i + old_string.len()..]
            ),
            None => unreachable!(),
        }
    };

    std::fs::write(&path, new_content.as_bytes())
        .with_context(|| format!("writing {}", path.display()))?;
    let d = diff::unified_diff(&content, &new_content);
    let (add, del) = diff::diff_stats(&content, &new_content);
    Ok((
        format!("edited {} (+{} −{})", rel(root, &path), add, del),
        Some(d),
    ))
}

fn rel(root: &Path, p: &Path) -> String {
    p.strip_prefix(root)
        .map(|x| x.display().to_string())
        .unwrap_or_else(|_| p.display().to_string())
}

#[cfg(test)]
mod tests {
    #[test]
    fn manifests_and_sources_are_watched_for_bash_edits() {
        for f in [
            "go.mod",
            "go.sum",
            "Cargo.toml",
            "pyproject.toml",
            "tsconfig.json",
            "a/b.go",
            "x.py",
            "y.ts",
        ] {
            assert!(super::is_lsp_watched(std::path::Path::new(f)), "{f}");
        }
        for f in ["notes.txt", "README.md", "image.png"] {
            assert!(!super::is_lsp_watched(std::path::Path::new(f)), "{f}");
        }
    }

    use super::*;

    /// Unique temp directory that removes itself on drop (no `tempfile` dependency).
    fn tmpdir(tag: &str) -> ManualDir {
        let d = std::env::temp_dir().join(format!(
            "re-tests-{tag}-{:?}-{}",
            std::time::SystemTime::now(),
            std::process::id()
        ));
        std::fs::create_dir_all(&d).unwrap();
        ManualDir { path: d }
    }

    struct ManualDir {
        path: PathBuf,
    }
    impl Drop for ManualDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[tokio::test]
    async fn write_then_edit_with_diff() {
        let dir = tmpdir("we");
        let reg = Registry::new(
            dir.path.clone(),
            &[
                "search".into(),
                "read".into(),
                "write".into(),
                "edit".into(),
            ],
        );

        let o = reg
            .run(
                "write",
                &json!({"path":"a.txt","content":"one\ntwo\nthree\n"}),
            )
            .await;
        assert!(o.ok, "{:?}", o.output);

        // unique fragment edit → diff with -two +TWO
        let o = reg
            .run(
                "edit",
                &json!({"path":"a.txt","old_string":"one\ntwo\n","new_string":"one\nTWO\n"}),
            )
            .await;
        assert!(o.ok, "{:?}", o.output);
        let d = o.diff.unwrap();
        assert!(d.contains("-two") && d.contains("+TWO"), "{d}");

        // non-unique without replace_all → error with count
        let o = reg
            .run("write", &json!({"path":"b.txt","content":"x\ny\nx\n"}))
            .await;
        assert!(o.ok);
        let o = reg
            .run(
                "edit",
                &json!({"path":"b.txt","old_string":"x","new_string":"z"}),
            )
            .await;
        assert!(!o.ok, "expected error: {}", o.output);
        assert!(o.output.contains("2 times"), "{}", o.output);

        // replace_all works
        let o = reg
            .run(
                "edit",
                &json!({"path":"b.txt","old_string":"x","new_string":"z","replace_all":true}),
            )
            .await;
        assert!(o.ok, "{}", o.output);

        // missing file → error mentions read
        let o = reg
            .run(
                "edit",
                &json!({"path":"nope.txt","old_string":"a","new_string":"b"}),
            )
            .await;
        assert!(!o.ok && o.output.contains("cannot read"), "{}", o.output);
    }

    #[tokio::test]
    async fn search_finds_and_respects_max() {
        let dir = tmpdir("se");
        std::fs::write(
            dir.path.join("src.rs"),
            "fn alpha() {}\nlet beta = 1;\n// gamma comment\n",
        )
        .unwrap();
        let reg = Registry::new(dir.path.clone(), &["search".into()]);
        let o = reg.run("search", &json!({"pattern":"(alpha|beta)"})).await;
        assert!(o.ok, "{}", o.output);
        assert!(
            o.output.contains("src.rs:1:") && o.output.contains("src.rs:2:"),
            "{}",
            o.output
        );
        let o = reg
            .run("search", &json!({"pattern":"[a-z]+","max_results":1}))
            .await;
        assert!(o.ok);
        assert!(o.output.contains("more matches not shown"), "{}", o.output);
        // invalid regex is a clean error
        let o = reg.run("search", &json!({"pattern":"("})).await;
        assert!(!o.ok && o.output.contains("invalid regex"), "{}", o.output);
    }

    /// A text file whose byte 8192 falls inside a multibyte character (common in CI logs:
    /// box drawing, check marks) must read like any other text file.
    #[tokio::test]
    async fn read_handles_a_multibyte_char_across_the_binary_sniff_boundary() {
        let dir = tmpdir("utf8");
        let text = format!("{}\né tail\n", "a".repeat(8190));
        assert!(
            !text.is_char_boundary(8192),
            "fixture must straddle byte 8192"
        );
        std::fs::write(dir.path.join("log.txt"), &text).unwrap();
        let reg = Registry::new(dir.path.clone(), &["read".into()]);
        let o = reg.run("read", &json!({"path":"log.txt"})).await;
        assert!(o.ok && o.output.contains("é tail"), "{}", o.output);
    }

    #[tokio::test]
    async fn read_range_and_binary() {
        let dir = tmpdir("rd");
        std::fs::write(
            dir.path.join("f.txt"),
            (1..=10).map(|i| format!("line{i}\n")).collect::<String>(),
        )
        .unwrap();
        std::fs::write(dir.path.join("bin.dat"), [0u8, 1, 2, 3]).unwrap();
        let reg = Registry::new(dir.path.clone(), &["read".into()]);

        let o = reg
            .run("read", &json!({"path":"f.txt","start_line":4,"end_line":6}))
            .await;
        assert!(o.ok, "{}", o.output);
        for i in 4..=6 {
            assert!(
                o.output.contains(&format!("{:>6}  line{i}", i)),
                "{}",
                o.output
            );
        }
        assert!(!o.output.contains("line7"), "{}", o.output);
        assert!(
            o.output.contains("[showing lines 4-6 of 10]"),
            "{}",
            o.output
        );

        let o = reg.run("read", &json!({"path":"bin.dat"})).await;
        assert!(
            !o.ok && o.output.contains("not a text file"),
            "{}",
            o.output
        );

        let o = reg.run("read", &json!({"path":"missing.txt"})).await;
        assert!(!o.ok, "expected error for missing file");
    }

    #[tokio::test]
    async fn bash_runs_and_reports_exit_codes() {
        let dir = tmpdir("sh");
        std::fs::write(dir.path.join("marker.txt"), "m\n").unwrap();
        let reg = Registry::new(dir.path.clone(), &["bash".into()]);

        // success: exit code, stdout captured; cwd is the workspace root
        let o = reg
            .run("bash", &json!({"command":"echo hello && cat marker.txt"}))
            .await;
        assert!(o.ok, "{}", o.output);
        assert!(
            o.output.contains("exit code: 0")
                && o.output.contains("hello")
                && o.output.contains('m'),
            "{}",
            o.output
        );

        // non-zero exit is reported with stderr and marked failed
        let o = reg
            .run("bash", &json!({"command":"echo boom >&2; exit 3"}))
            .await;
        assert!(!o.ok, "{}", o.output);
        assert!(
            o.output.contains("exit code: 3") && o.output.contains("boom"),
            "{}",
            o.output
        );

        // missing argument → clean error
        let o = reg.run("bash", &json!({})).await;
        assert!(!o.ok && o.output.contains("command"), "{}", o.output);
    }

    /// re's stdin is a pipe here, kept open, as under a worker where it carries the model
    /// channel. A command that reads stdin must see it closed, not block on that pipe.
    #[cfg(unix)]
    #[tokio::test]
    async fn bash_commands_never_read_res_stdin() {
        let dir = tmpdir("sh-stdin");
        let reg = Registry::new(dir.path.clone(), &["bash".into()]);
        let mut fds = [0i32; 2];
        // SAFETY: plain libc calls on descriptors this test owns; fd 0 is restored below.
        let saved = unsafe {
            assert_eq!(libc::pipe(fds.as_mut_ptr()), 0);
            let saved = libc::dup(0);
            assert_eq!(libc::dup2(fds[0], 0), 0);
            saved
        };
        let o = tokio::time::timeout(
            Duration::from_secs(5),
            reg.run("bash", &json!({"command":"cat; echo read-done"})),
        )
        .await;
        unsafe {
            libc::dup2(saved, 0);
            libc::close(saved);
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
        let o = o.expect("the command blocked on re's stdin");
        assert!(o.ok && o.output.contains("read-done"), "{}", o.output);
    }

    #[tokio::test]
    async fn bash_timeout_kills_and_allowlist_enforced() {
        let dir = tmpdir("sh2");
        let reg = Registry::new(dir.path.clone(), &["bash".into()]);

        // timeout kills the child well before `sleep 5` finishes
        let t0 = std::time::Instant::now();
        let o = reg
            .run("bash", &json!({"command":"sleep 5","timeout":1}))
            .await;
        assert!(
            t0.elapsed().as_secs() < 4,
            "timeout did not kill the process"
        );
        assert!(!o.ok && o.output.contains("timed out"), "{}", o.output);

        // a tool that exists but is not in allow_tools is refused at dispatch
        let reg2 = Registry::new(dir.path.clone(), &["read".into()]);
        let o = reg2.run("bash", &json!({"command":"echo hi"})).await;
        assert!(!o.ok && o.output.contains("not enabled"), "{}", o.output);
    }

    #[test]
    fn allow_list_accepts_the_old_web_search_name_and_reports_unknowns() {
        let dir = tmpdir("alias");
        let allow: Vec<String> = ["read", "web_search", "bogus"].map(String::from).to_vec();
        let reg = Registry::new(dir.path.clone(), &allow);
        assert_eq!(
            reg.builtin_names(),
            ["read", "web_fetch"],
            "old name enables the renamed tool"
        );
        assert_eq!(Registry::unknown_allowed(&allow), ["bogus"]);
        assert!(Registry::unknown_allowed(&["web_fetch".into(), "bash".into()]).is_empty());
    }

    /// `re init --upgrade` migration: renamed entries are canonicalized, duplicates that only
    /// collapse after a rename are dropped, built-ins added since the file was generated (e.g.
    /// `task`) are appended, and an already-current list yields no changes at all.
    #[test]
    fn upgrade_allow_tools_migrates_old_configs_and_is_idempotent() {
        let old: Vec<String> = ["search", "web_search", "read"].map(String::from).to_vec();
        let (new, changes) = super::upgrade_allow_tools(&old);
        assert!(
            changes.iter().any(|c| c.contains("renamed `web_search`")),
            "{changes:?}"
        );
        assert!(changes.iter().any(|c| c == "added `task`"), "{changes:?}");
        assert_eq!(
            &new[..3],
            ["search", "web_fetch", "read"],
            "order preserved, rename in place"
        );
        for builtin in Registry::new(std::env::temp_dir(), &[]).builtin_names() {
            assert!(
                new.contains(&builtin),
                "`{builtin}` must be present after upgrade"
            );
        }

        // Idempotent: a second pass changes nothing.
        let (again, changes2) = super::upgrade_allow_tools(&new);
        assert_eq!(again, new);
        assert!(changes2.is_empty(), "{changes2:?}");

        // A rename that collides with an entry already listed drops the duplicate.
        let dup: Vec<String> = ["web_search", "web_fetch"].map(String::from).to_vec();
        let (new, changes) = super::upgrade_allow_tools(&dup);
        assert_eq!(new.iter().filter(|t| *t == "web_fetch").count(), 1);
        assert!(
            changes.iter().any(|c| c.contains("dropped duplicate")),
            "{changes:?}"
        );
    }

    #[tokio::test]
    async fn web_fetch_refused_when_not_allowed() {
        let dir = tmpdir("ws");
        let reg = Registry::new(dir.path.clone(), &["read".into()]);
        let o = reg.run("web_fetch", &json!({"query":"rust"})).await;
        assert!(!o.ok && o.output.contains("not enabled"), "{}", o.output);
    }

    #[tokio::test]
    async fn web_fetch_empty_query_rejected() {
        let dir = tmpdir("wse");
        let reg = Registry::new(dir.path.clone(), &["web_fetch".into()]);
        let o = reg.run("web_fetch", &json!({"query":"  "})).await;
        assert!(!o.ok && o.output.contains("empty"), "{}", o.output);
    }

    #[tokio::test]
    async fn web_fetch_url_refuses_local_and_both_args() {
        let dir = tmpdir("wsu");
        let reg = Registry::new(dir.path.clone(), &["web_fetch".into()]);
        let o = reg
            .run("web_fetch", &json!({"url":"http://127.0.0.1:1/"}))
            .await;
        assert!(!o.ok && o.output.contains("non-public"), "{}", o.output);
        let o = reg
            .run("web_fetch", &json!({"url":"http://localhost/"}))
            .await;
        assert!(!o.ok && o.output.contains("non-public"), "{}", o.output);
        let o = reg.run("web_fetch", &json!({"url":"ftp://x/"})).await;
        assert!(!o.ok && o.output.contains("only http"), "{}", o.output);
        let o = reg
            .run("web_fetch", &json!({"url":"https://a.com","query":"x"}))
            .await;
        assert!(!o.ok && o.output.contains("exactly one"), "{}", o.output);
    }

    #[tokio::test]
    async fn curl_get_reports_http_error_status() {
        let dir = tmpdir("wsc");
        let reg = Registry::new(dir.path.clone(), &["web_fetch".into()]);
        // 404 from httpbin's canonical error endpoint; must surface as an HTTP error, not a body
        let e = reg
            .curl_get("https://httpbingo.org/status/404")
            .await
            .unwrap_err();
        assert!(e.to_string().contains("HTTP 404"), "{e:#}");
    }

    #[tokio::test]
    async fn curl_get_unreachable_host_errors() {
        let dir = tmpdir("wsu");
        let reg = Registry::new(dir.path.clone(), &["web_fetch".into()]);
        let e = reg.curl_get("http://127.0.0.1:9/").await.unwrap_err(); // port 9 (discard), refused
        assert!(e.to_string().contains("curl exit"), "{e:#}");
    }

    #[tokio::test]
    #[ignore = "live network — run with `cargo test -- --ignored`"]
    async fn web_fetch_live_returns_results() {
        let dir = tmpdir("wsl");
        let reg = Registry::new(dir.path.clone(), &["web_fetch".into()]);
        let o = reg
            .run("web_fetch", &json!({"query":"rust programming language"}))
            .await;
        assert!(o.ok, "{}", o.output);
        assert!(o.output.contains("http"), "{}", o.output);
        eprintln!("---- live output ----\n{}", o.output);
    }

    #[test]
    fn snapshot_mtimes_captures_source_files_and_skips_heavy_dirs() {
        let dir = std::env::temp_dir().join("re-test-snapshot-mtimes");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::create_dir_all(dir.join("target")).unwrap();
        std::fs::create_dir_all(dir.join("vendor/x")).unwrap();
        std::fs::write(dir.join("vendor/x/v.go"), "package x").unwrap();
        std::fs::write(dir.join("src/a.rs"), "fn main() {}").unwrap();
        std::fs::write(dir.join("notes.txt"), "ignored").unwrap();
        std::fs::write(dir.join("target/b.rs"), "not scanned").unwrap();

        let snap = snapshot_mtimes(&dir);
        assert!(snap.contains_key(&dir.join("src/a.rs")), "rs file captured");
        assert!(
            !snap.contains_key(&dir.join("notes.txt")),
            "non-source skipped"
        );
        assert!(
            !snap.keys().any(|p| p.starts_with(dir.join("target"))),
            "target/ skipped"
        );
        assert!(
            !snap.contains_key(&dir.join("vendor/x/v.go")),
            "vendor/ skipped"
        );

        // Modify the file: a fresh snapshot must differ (mtime changed or file replaced).
        std::fs::write(dir.join("src/a.rs"), "fn main() { let x = 1; }").unwrap();
        let snap2 = snapshot_mtimes(&dir);
        assert_ne!(
            snap.get(&dir.join("src/a.rs")),
            snap2.get(&dir.join("src/a.rs")),
            "mtime change detected"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn bash_edits_reach_the_language_server() {
        // Regression for the sed/edit-outside-tools gap: a bash command that rewrites a .rs
        // file must notify the LSP manager even though no write/edit tool ran. Uses the same
        // fake python server as tests/test_lsp.rs (pushes one diagnostic per didOpen).
        let py = std::env::var_os("PATH").and_then(|paths| {
            ["python3", "python"]
                .iter()
                .flat_map(|name| std::env::split_paths(&paths).map(move |d| d.join(name)))
                .find(|p| p.is_file())
        });
        let Some(py) = py else {
            eprintln!("skipping bash_edits_reach_the_language_server: no python3");
            return;
        };

        let dir = std::env::temp_dir().join("re-test-bash-lsp");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Fake server: answers initialize, pushes one diagnostic per didOpen. The frame
        // separators are built from chr() so no escape sequences can be mangled by tooling.
        let script = dir.join("fake_ls.py");
        std::fs::write(
            &script,
            r#"
import json, sys
CRLF = bytes([13, 10])

def read_msg():
    h = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line or line.strip() == b"":
            break
        k, _, v = line.decode().partition(":")
        h[k.strip().lower()] = v.strip()
    n = int(h.get("content-length", "0"))
    return json.loads(sys.stdin.buffer.read(n)) if n else None

def send(m):
    b = json.dumps(m).encode()
    sys.stdout.buffer.write(b"Content-Length: " + str(len(b)).encode() + CRLF + CRLF + b)
    sys.stdout.buffer.flush()

while True:
    m = read_msg()
    if m is None:
        break
    if m.get("method") == "initialize":
        send({"jsonrpc": "2.0", "id": m["id"], "result": {"capabilities": {}}})
    elif m.get("method") == "textDocument/didOpen":
        uri = m["params"]["textDocument"]["uri"]
        send({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics",
              "params": {"uri": uri, "diagnostics": [{"message": "x", "severity": 1,
                "range": {"start": {"line": 0, "character": 0},
                          "end": {"line": 0, "character": 1}}}]}})
    elif "id" in m:
        send({"jsonrpc": "2.0", "id": m["id"], "result": None})
"#,
        )
        .unwrap();

        let mut cmds = std::collections::BTreeMap::new();
        cmds.insert(
            "rs".to_string(),
            crate::config::LspServerCmd {
                command: py.to_str().unwrap().to_string(),
                args: vec![script.to_string_lossy().into_owned()],
            },
        );
        let cfg = crate::config::LspConfig {
            enabled: true,
            commands: cmds,
        };
        let mgr = std::sync::Arc::new(crate::lsp::LspManager::new(cfg, dir.clone()));

        // Registry wired to the manager (same construction the TUI uses).
        let mut reg = crate::tools::Registry::new(dir.clone(), &[]);
        reg.set_lsp(Some(mgr.clone()));

        // First touch via write tool: starts the server and gives it a document to track.
        let f = dir.join("sample.rs");
        let w = reg
            .run(
                "write",
                &serde_json::json!({ "path": f.to_str().unwrap(), "content": "fn main() {}
" }),
            )
            .await;
        assert!(w.ok, "write tool failed: {}", w.output);

        // Wait for the fake server to come up and publish its first diagnostic.
        let mut started = false;
        for _ in 0..50 {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            if mgr
                .status()
                .await
                .iter()
                .any(|(_n, alive, e, _w)| *alive && (*e + _w) >= 1)
            {
                started = true;
                break;
            }
        }
        assert!(
            started,
            "fake server never reported after write tool: {:?}",
            mgr.status().await
        );

        // Now edit the SAME file via bash (redirect) with DIFFERENT content — no write/edit
        // tool involved. Size changes too, so the stamp comparison is unambiguous.
        let before = snapshot_mtimes(&dir);
        let out = reg
            .run(
                "bash",
                &serde_json::json!({ "command": format!("echo 'fn main() {{ println!(\"via bash\"); }}' > {}", f.display()) }),
            )
            .await;
        assert!(out.ok, "bash call failed: {}", out.output);

        // The bash path must have detected the mtime change and notified the manager.
        let after = snapshot_mtimes(&dir);
        let changed: Vec<(&std::path::PathBuf, &(u64, u64))> = after
            .iter()
            .filter(|(p, m)| match before.get(p.as_path()) {
                Some(b) => *b != **m, // filter yields &&(K,V): deref both sides
                None => true,
            })
            .collect();
        assert!(
            !changed.is_empty(),
            "bash edit of a source file must be detected by the mtime snapshot"
        );

        // The bash edit must have re-synced the file: confirm the server is still alive and
        // reporting (a regression here means notify_lsp_bash_edits never fired).
        for _ in 0..50 {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            let st = mgr.status().await;
            if st.iter().any(|(_n, alive, e, _w)| *alive && (*e + _w) >= 1) {
                let _ = std::fs::remove_dir_all(&dir);
                return;
            }
        }
        panic!("bash-edited file never reached the language server");
    }

    #[tokio::test]
    async fn deleted_files_clear_language_server_diagnostics() {
        // Regression for the sed/edit-outside-tools gap: a bash command that rewrites a .rs
        // file must notify the LSP manager even though no write/edit tool ran. Uses the same
        // fake python server as tests/test_lsp.rs (pushes one diagnostic per didOpen).
        let py = std::env::var_os("PATH").and_then(|paths| {
            ["python3", "python"]
                .iter()
                .flat_map(|name| std::env::split_paths(&paths).map(move |d| d.join(name)))
                .find(|p| p.is_file())
        });
        let Some(py) = py else {
            eprintln!("skipping deleted_files_clear_language_server_diagnostics: no python3");
            return;
        };

        let dir = std::env::temp_dir().join("re-test-delete-lsp");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Fake server: answers initialize, pushes one diagnostic per didOpen. The frame
        // separators are built from chr() so no escape sequences can be mangled by tooling.
        let script = dir.join("fake_ls.py");
        std::fs::write(
            &script,
            r#"
import json, sys
CRLF = bytes([13, 10])

def read_msg():
    h = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line or line.strip() == b"":
            break
        k, _, v = line.decode().partition(":")
        h[k.strip().lower()] = v.strip()
    n = int(h.get("content-length", "0"))
    return json.loads(sys.stdin.buffer.read(n)) if n else None

def send(m):
    b = json.dumps(m).encode()
    sys.stdout.buffer.write(b"Content-Length: " + str(len(b)).encode() + CRLF + CRLF + b)
    sys.stdout.buffer.flush()

while True:
    m = read_msg()
    if m is None:
        break
    if m.get("method") == "initialize":
        send({"jsonrpc": "2.0", "id": m["id"], "result": {"capabilities": {}}})
    elif m.get("method") == "textDocument/didOpen":
        uri = m["params"]["textDocument"]["uri"]
        send({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics",
              "params": {"uri": uri, "diagnostics": [{"message": "x", "severity": 1,
                "range": {"start": {"line": 0, "character": 0},
                          "end": {"line": 0, "character": 1}}}]}})
    elif "id" in m:
        send({"jsonrpc": "2.0", "id": m["id"], "result": None})
"#,
        )
        .unwrap();

        let mut cmds = std::collections::BTreeMap::new();
        cmds.insert(
            "rs".to_string(),
            crate::config::LspServerCmd {
                command: py.to_str().unwrap().to_string(),
                args: vec![script.to_string_lossy().into_owned()],
            },
        );
        let cfg = crate::config::LspConfig {
            enabled: true,
            commands: cmds,
        };
        let mgr = std::sync::Arc::new(crate::lsp::LspManager::new(cfg, dir.clone()));

        // Registry wired to the manager (same construction the TUI uses).
        let mut reg = crate::tools::Registry::new(dir.clone(), &[]);
        reg.set_lsp(Some(mgr.clone()));

        // First touch via write tool: starts the server and gives it a document to track.
        let f = dir.join("sample.rs");
        let w = reg
            .run(
                "write",
                &serde_json::json!({ "path": f.to_str().unwrap(), "content": "fn main() {}
" }),
            )
            .await;
        assert!(w.ok, "write tool failed: {}", w.output);

        // Wait for the fake server to come up and publish its first diagnostic.
        let mut started = false;
        for _ in 0..50 {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            if mgr
                .status()
                .await
                .iter()
                .any(|(_n, alive, e, _w)| *alive && (*e + _w) >= 1)
            {
                started = true;
                break;
            }
        }
        assert!(
            started,
            "fake server never reported after write tool: {:?}",
            mgr.status().await
        );

        // Delete the file via bash: its diagnostics must leave the sidebar counts.
        let out = reg
            .run(
                "bash",
                &serde_json::json!({ "command": format!("rm {}", f.display()) }),
            )
            .await;
        assert!(out.ok, "bash call failed: {}", out.output);
        for _ in 0..50 {
            let st = mgr.status().await;
            if st.iter().all(|(_n, alive, e, w)| *alive && *e + *w == 0) && !st.is_empty() {
                let _ = std::fs::remove_dir_all(&dir);
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        panic!("deleted file still counted: {:?}", mgr.status().await);
    }

    /// The mtime walk is synchronous file I/O. On the current-thread runtime it must run on the
    /// blocking pool, or a bash call freezes key handling for as long as the walk takes.
    #[tokio::test(flavor = "current_thread")]
    async fn snapshot_blocking_leaves_the_runtime_free() {
        let dir = std::env::temp_dir().join("re-test-snapshot-blocking");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.rs"), "fn main() {}").unwrap();
        let reg = Registry::new(dir.clone(), &[]);

        // A task on the same thread keeps ticking while the snapshot is awaited.
        let ticks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let t = ticks.clone();
        let ticker = tokio::spawn(async move {
            loop {
                t.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                tokio::task::yield_now().await;
            }
        });
        let snap = reg.snapshot_blocking().await;
        ticker.abort();
        assert!(
            snap.contains_key(&dir.join("a.rs")),
            "snapshot sees the source file"
        );
        assert!(
            ticks.load(std::sync::atomic::Ordering::Relaxed) > 0,
            "the runtime kept running"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Without a language server nothing consumes the snapshot, so bash does not take one.
    #[tokio::test]
    async fn bash_takes_no_snapshot_without_a_language_server() {
        let dir = std::env::temp_dir().join("re-test-bash-nolsp");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let reg = Registry::new(dir.clone(), &[]);
        let out = reg
            .run("bash", &serde_json::json!({ "command": "echo hi" }))
            .await;
        assert!(out.ok, "bash failed: {}", out.output);
        assert!(
            out.lsp_before.is_none(),
            "no snapshot without an LSP manager"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    fn diag(line: u64, col: u64, message: &str) -> crate::lsp::Diag {
        crate::lsp::Diag {
            line,
            col,
            severity: 1,
            message: message.to_string(),
        }
    }

    #[test]
    fn lsp_errors_are_listed_one_per_line_and_capped() {
        assert_eq!(format_lsp_errors("a.go", &[]), None);

        let one =
            format_lsp_errors("a.go", &[diag(268, 9, "no new variables\nsecond line")]).unwrap();
        assert_eq!(
            one,
            "language server: 1 error(s) in a.go\n  a.go:268:9: no new variables"
        );

        let many: Vec<_> = (1..=13).map(|n| diag(n, 1, "boom")).collect();
        let text = format_lsp_errors("a.go", &many).unwrap();
        assert!(
            text.starts_with("language server: 13 error(s) in a.go"),
            "{text}"
        );
        assert_eq!(text.matches("a.go:").count(), LSP_REPORT_MAX, "{text}");
        assert!(text.ends_with("… and 3 more"), "{text}");
    }

    /// Writes a fake language server that, on every didOpen/didChange, publishes an error
    /// while the text contains `BAD` and always a warning, and returns a registry wired to it.
    fn registry_with_fake_server(
        tag: &str,
        silent: bool,
    ) -> Option<(Registry, std::sync::Arc<crate::lsp::LspManager>, PathBuf)> {
        let py = std::env::var_os("PATH").and_then(|paths| {
            ["python3", "python"]
                .iter()
                .flat_map(|name| std::env::split_paths(&paths).map(move |d| d.join(name)))
                .find(|p| p.is_file())
        })?;
        let dir = std::env::temp_dir().join(format!("re-test-lsp-report-{tag}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("fake_ls.py");
        let publish = if silent { "pass" } else { "publish(m)" };
        std::fs::write(
            &script,
            format!(
                r#"
import json, sys
CRLF = bytes([13, 10])

def read_msg():
    h = {{}}
    while True:
        line = sys.stdin.buffer.readline()
        if not line or line.strip() == b"":
            break
        k, _, v = line.decode().partition(":")
        h[k.strip().lower()] = v.strip()
    n = int(h.get("content-length", "0"))
    return json.loads(sys.stdin.buffer.read(n)) if n else None

def send(m):
    b = json.dumps(m).encode()
    sys.stdout.buffer.write(b"Content-Length: " + str(len(b)).encode() + CRLF + CRLF + b)
    sys.stdout.buffer.flush()

def rng(line, ch):
    return {{"start": {{"line": line, "character": ch}}, "end": {{"line": line, "character": ch + 1}}}}

def publish(m):
    td = m["params"]["textDocument"]
    text = td.get("text")
    if text is None:
        text = m["params"]["contentChanges"][0]["text"]
    items = [{{"message": "just a warning", "severity": 2, "range": rng(0, 0)}}]
    for i, l in enumerate(text.split(chr(10))):
        if "BAD" in l:
            items.append({{"message": "bad thing\nmore detail", "severity": 1, "range": rng(i, l.index("BAD"))}})
    send({{"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics",
          "params": {{"uri": td["uri"], "diagnostics": items}}}})

while True:
    m = read_msg()
    if m is None:
        break
    if m.get("method") == "initialize":
        send({{"jsonrpc": "2.0", "id": m["id"], "result": {{"capabilities": {{}}}}}})
    elif m.get("method") in ("textDocument/didOpen", "textDocument/didChange"):
        {publish}
    elif "id" in m:
        send({{"jsonrpc": "2.0", "id": m["id"], "result": None}})
"#
            ),
        )
        .unwrap();
        let mut cmds = std::collections::BTreeMap::new();
        cmds.insert(
            "rs".to_string(),
            crate::config::LspServerCmd {
                command: py.to_str().unwrap().to_string(),
                args: vec![script.to_string_lossy().into_owned()],
            },
        );
        let cfg = crate::config::LspConfig {
            enabled: true,
            commands: cmds,
        };
        let mgr = std::sync::Arc::new(crate::lsp::LspManager::new(cfg, dir.clone()));
        let mut reg = Registry::new(dir.clone(), &[]);
        reg.set_lsp(Some(mgr.clone()));
        Some((reg, mgr, dir))
    }

    #[tokio::test]
    async fn write_and_edit_return_the_errors_the_language_server_reports() {
        let Some((reg, _mgr, dir)) = registry_with_fake_server("errors", false) else {
            eprintln!("skipping: no python3");
            return;
        };
        let f = dir.join("sample.rs");
        let path = f.to_str().unwrap();

        // A write with a mistake: the model is told, with line and column, in the same result.
        let w = reg
            .run(
                "write",
                &json!({ "path": path, "content": "fn main() {}\nlet x = BAD;\n" }),
            )
            .await;
        assert!(w.ok, "{}", w.output);
        assert!(
            w.output.contains("language server: 1 error(s)"),
            "{}",
            w.output
        );
        assert!(
            w.output.contains(&format!("{path}:2:9: bad thing")),
            "{}",
            w.output
        );
        assert!(
            !w.output.contains("just a warning"),
            "warnings are not reported: {}",
            w.output
        );
        assert!(
            !w.output.contains("more detail"),
            "one line per error: {}",
            w.output
        );

        // An edit that fixes it: the next result carries no error, not the stale one.
        let e = reg
            .run(
                "edit",
                &json!({ "path": path, "old_string": "BAD", "new_string": "1" }),
            )
            .await;
        assert!(e.ok, "{}", e.output);
        assert!(
            !e.output.contains("language server"),
            "stale error after the fix: {}",
            e.output
        );

        // An edit that breaks it again.
        let e = reg
            .run(
                "edit",
                &json!({ "path": path, "old_string": "fn main() {}", "new_string": "BAD() {}" }),
            )
            .await;
        assert!(
            e.output.contains(&format!("{path}:1:1: bad thing")),
            "{}",
            e.output
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn a_failed_edit_and_a_file_without_a_server_get_no_report() {
        let Some((reg, _mgr, dir)) = registry_with_fake_server("quiet", false) else {
            eprintln!("skipping: no python3");
            return;
        };
        let f = dir.join("sample.rs");
        std::fs::write(&f, "fn main() {}\n").unwrap();

        // old_string not found: the tool's own error stands, with nothing appended.
        let e = reg
            .run(
                "edit",
                &json!({ "path": f.to_str().unwrap(), "old_string": "BAD", "new_string": "x" }),
            )
            .await;
        assert!(!e.ok);
        assert!(!e.output.contains("language server"), "{}", e.output);

        // .txt has no configured server: output is exactly what it was before this feature.
        let t = dir.join("notes.txt");
        let w = reg
            .run(
                "write",
                &json!({ "path": t.to_str().unwrap(), "content": "BAD\n" }),
            )
            .await;
        assert!(w.ok);
        assert!(!w.output.contains("language server"), "{}", w.output);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn a_server_that_never_answers_does_not_hold_the_edit_past_the_wait() {
        let Some((_reg, mgr, dir)) = registry_with_fake_server("silent", true) else {
            eprintln!("skipping: no python3");
            return;
        };
        let f = dir.join("sample.rs");
        std::fs::write(&f, "let x = BAD;\n").unwrap();

        let started = std::time::Instant::now();
        let errors = mgr
            .file_changed_report(&f, Duration::from_millis(400))
            .await;
        let took = started.elapsed();
        assert!(errors.is_empty(), "{errors:?}");
        assert!(
            took >= Duration::from_millis(400),
            "returned before the wait: {took:?}"
        );
        assert!(
            took < Duration::from_secs(3),
            "waited far past the limit: {took:?}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}
