//! Built-in tools (file ops, bash, language-server queries, web_fetch, task) and the dispatch
//! table for MCP tools.
//! The implementations live in per-area modules; this file owns the [`Registry`], the
//! [`ToolOutcome`] contract and the dispatch table.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Value, json};

mod bash;
mod edit_anchor;
mod fsops;
mod lsp_report;
mod lsp_tools;
mod specs;
mod webfetch;
mod webserp;
mod webtext;

pub mod subagent;

pub use specs::upgrade_allow_tools;

use crate::mcp::McpServer;
use lsp_report::FileStamp;
use specs::{builtin_specs, canonical_tool_name};

const SEARCH_MAX_RESULTS_CAP: usize = 500;
const OUTPUT_CAP_CHARS: usize = 30_000; // hard cap on any tool output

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
    /// A failed outcome: the model sees `msg` as the tool result and can react to it.
    pub(crate) fn err(msg: impl Into<String>) -> Self {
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
        // clone inputs so the blocking closure is 'static (spawn_blocking)
        let root = self.root.clone();
        let args = args.clone();
        match name {
            "search" => self.sync(move || fsops::do_search(&root, &args)).await,
            "read" => self.sync(move || fsops::do_read(&root, &args)).await,
            "write" => {
                let lsp_args = args.clone();
                let out = self.sync(move || fsops::do_write(&root, &args)).await;
                self.with_lsp_errors(out, &lsp_args).await
            }
            "edit" => {
                let lsp_args = args.clone();
                let out = self.sync(move || fsops::do_edit(&root, &args)).await;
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
            "lsp_definition" | "lsp_references" | "lsp_hover" | "lsp_symbols" => {
                self.run_lsp_query(name, &args).await
            }
            "web_fetch" => self.run_web_fetch(&args).await,
            "task" => match &self.subagents {
                Some(runner) => runner.run(&args, cancel).await,
                None => ToolOutcome::err("subagents are not available in this session"),
            },
            other => ToolOutcome::err(format!("unknown tool `{other}`")),
        }
    }

    async fn sync<
        F: FnOnce() -> anyhow::Result<(String /*output*/, Option<String> /*diff*/)> + Send + 'static,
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

fn resolve(root: &Path, p: &str) -> PathBuf {
    let pb = Path::new(p);
    if pb.is_absolute() {
        pb.to_path_buf()
    } else {
        root.join(pb)
    }
}

#[cfg(test)]
mod tests;
