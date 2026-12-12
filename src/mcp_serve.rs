//! `re mcp-serve`: re as an MCP server over stdio, so an MCP client (a Claude Code session)
//! can hand work to a re agent.
//!
//! JSON-RPC 2.0, one message per line on stdin and stdout (the MCP stdio transport); logs go
//! to stderr. Methods: `initialize`, `ping`, `tools/list`, `tools/call`. Tools:
//!
//! - `list_agents`: the agents and whether each is idle or busy.
//! - `send_message {to, body, wait_seconds?}`: queue a message, return its id at once, or
//!   the reply if it comes within `wait_seconds`.
//! - `receive {message_id, wait_seconds?}`: the reply, or `pending` after a bounded wait.
//! - `cancel {message_id}`: stop a queued or running message.
//!
//! Send-then-receive rather than one blocking call: a turn on a local model can outlast an
//! MCP client's tool timeout, and every wait here is at most [`MAX_WAIT_SECS`]. Each turn is
//! one `re exec` child with the budgets and the confined tools given to this command. The
//! server speaks only to the client that started it; it never opens a conversation.
//!
//! This file is the MCP adapter only: the message shape and the agents are `crate::agents`.

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

use crate::agents::exec_worker::ExecWorker;
use crate::agents::local::{AgentSpec, LocalAgents};
use crate::agents::{AgentId, Delivery, MailError, Mailbox, MessageId, Reply};
use crate::tools::Registry;

/// Longest a single tool call waits for a reply.
pub const MAX_WAIT_SECS: u64 = 50;
/// `receive` waits this long when the caller does not say.
pub const DEFAULT_RECEIVE_WAIT_SECS: u64 = 30;
/// Protocol revisions this server answers in kind; others get [`crate::mcp::PROTOCOL_VERSION`].
const KNOWN_VERSIONS: [&str; 3] = ["2025-11-25", "2025-06-18", "2025-03-26"];
/// Who messages from the MCP client are from.
const CALLER: &str = "mcp-client";

const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
const PARSE_ERROR: i64 = -32700;

#[derive(clap::Args, Debug, Clone)]
pub struct McpServeArgs {
    /// The agent's id, as list_agents shows it and send_message addresses it
    #[arg(long, default_value = "re")]
    pub name: String,
    /// Built-in tools the agent may call, comma-separated
    #[arg(long, value_delimiter = ',', default_value = "read,search")]
    pub tools: Vec<String>,
    /// Workspace root the tools are confined to (default: the current directory)
    #[arg(long)]
    pub root: Option<PathBuf>,
    /// Named provider from the config (a `[[provider]]` entry)
    #[arg(long)]
    pub provider: Option<String>,
    /// Model id (default: the provider's model, else [model] name from the config)
    #[arg(long)]
    pub model: Option<String>,
    /// Server base URL (default: [server] url from the config)
    #[arg(long)]
    pub server_url: Option<String>,
    /// Refuse a server URL that is not https, unless it is loopback
    #[arg(long)]
    pub require_https: bool,
    /// System prompt file
    #[arg(long)]
    pub system: Option<PathBuf>,
    /// Most model calls per message
    #[arg(long, default_value_t = 20)]
    pub max_steps: u32,
    /// Most prompt + completion tokens per message. Default: no token limit
    #[arg(long)]
    pub max_tokens: Option<u64>,
    /// Wall-clock limit per message, in seconds
    #[arg(long, default_value_t = 600)]
    pub timeout: u64,
}

/// Serve on stdin and stdout until stdin closes. Running turns are stopped on return.
pub async fn run(args: McpServeArgs, config: Option<PathBuf>) -> Result<()> {
    let exe = std::env::current_exe().context("locating the re binary")?;
    let spec = agent_spec(&args, exe, config)?;
    tracing::info!(agent = %spec.id.0, "re mcp-serve: start");
    let agents: Arc<dyn Mailbox> = Arc::new(LocalAgents::new(vec![spec]));
    serve(tokio::io::stdin(), tokio::io::stdout(), agents).await
}

/// The agent these flags describe, after checking what can be checked before a turn runs.
pub fn agent_spec(args: &McpServeArgs, exe: PathBuf, config: Option<PathBuf>) -> Result<AgentSpec> {
    if args.name.trim().is_empty() {
        bail!("--name must not be empty");
    }
    let tools: Vec<String> = args
        .tools
        .iter()
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .collect();
    let unknown = Registry::unknown_allowed(&tools);
    if !unknown.is_empty() {
        bail!("unknown tool(s): {}", unknown.join(", "));
    }
    let tools = Registry::confined(PathBuf::new(), &tools).builtin_names();
    if tools.iter().any(|t| t == "task") {
        bail!("the task tool (subagents) is not available to an MCP agent");
    }
    let root = args.root.clone().map_or_else(std::env::current_dir, Ok)?;
    let root = root
        .canonicalize()
        .with_context(|| format!("workspace root {}", root.display()))?;
    let description = format!(
        "re agent in {}; tools: {}; per message at most {} model calls{}, {} s",
        root.display(),
        if tools.is_empty() {
            "none".to_string()
        } else {
            tools.join(", ")
        },
        args.max_steps,
        args.max_tokens
            .map(|t| format!(", {t} tokens"))
            .unwrap_or_default(),
        args.timeout,
    );
    let worker = ExecWorker {
        exe,
        config,
        exec_args: exec_args(args, &tools, root),
        timeout: Duration::from_secs(args.timeout),
    };
    Ok(AgentSpec {
        id: AgentId(args.name.trim().to_string()),
        description,
        worker: Arc::new(worker),
    })
}

/// The `re exec` flags for every turn of this agent.
fn exec_args(args: &McpServeArgs, tools: &[String], root: PathBuf) -> Vec<OsString> {
    let mut v: Vec<OsString> = vec!["--root".into(), root.into()];
    if !tools.is_empty() {
        v.extend(["--tools".into(), tools.join(",").into()]);
    }
    let named = [
        ("--provider", args.provider.clone().map(OsString::from)),
        ("--model", args.model.clone().map(OsString::from)),
        ("--server-url", args.server_url.clone().map(OsString::from)),
        ("--system", args.system.clone().map(OsString::from)),
        (
            "--max-tokens",
            args.max_tokens.map(|t| t.to_string().into()),
        ),
    ];
    for (flag, value) in named {
        if let Some(value) = value {
            v.extend([flag.into(), value]);
        }
    }
    if args.require_https {
        v.push("--require-https".into());
    }
    v.extend(["--max-steps".into(), args.max_steps.to_string().into()]);
    v.extend(["--timeout".into(), args.timeout.to_string().into()]);
    v
}

/// The JSON-RPC loop over any reader and writer. Requests are handled concurrently, so a
/// long `receive` does not hold up a `ping` or a `cancel`.
pub async fn serve<R, W>(input: R, output: W, agents: Arc<dyn Mailbox>) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let writer = tokio::spawn(write_loop(output, rx));
    let mut lines = BufReader::new(input).lines();
    let mut tasks = tokio::task::JoinSet::new();
    while let Some(line) = lines.next_line().await? {
        while tasks.try_join_next().is_some() {}
        if line.trim().is_empty() {
            continue;
        }
        let msg = match serde_json::from_str::<Value>(&line) {
            Ok(m) => m,
            Err(e) => {
                let _ = tx.send(error_response(Value::Null, PARSE_ERROR, &e.to_string()));
                continue;
            }
        };
        let (agents, tx) = (agents.clone(), tx.clone());
        tasks.spawn(async move {
            if let Some(resp) = handle(agents.as_ref(), msg).await {
                let _ = tx.send(resp);
            }
        });
    }
    tasks.abort_all();
    drop(tx);
    writer.await.context("stdout writer")?
}

async fn write_loop<W: AsyncWrite + Unpin>(
    mut out: W,
    mut rx: tokio::sync::mpsc::UnboundedReceiver<Value>,
) -> Result<()> {
    while let Some(msg) = rx.recv().await {
        // serde_json escapes newlines inside strings: one message is one line.
        out.write_all(format!("{msg}\n").as_bytes()).await?;
        out.flush().await?;
    }
    Ok(())
}

fn error_response(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// One incoming message; `None` for notifications and anything else that takes no answer.
pub async fn handle(agents: &dyn Mailbox, msg: Value) -> Option<Value> {
    let id = msg.get("id").cloned();
    let Some(method) = msg.get("method").and_then(Value::as_str) else {
        // A response from the client (this server sends no requests) or junk.
        return id.map(|id| error_response(id, INVALID_REQUEST, "not a request"));
    };
    let id = id?; // notifications (initialized, cancelled) need no answer
    let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));
    let result = match method {
        "initialize" => Ok(initialize(&params)),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tool_specs() })),
        "tools/call" => call_tool(agents, &params).await,
        other => Err((METHOD_NOT_FOUND, format!("method not found: {other}"))),
    };
    Some(match result {
        Ok(r) => json!({ "jsonrpc": "2.0", "id": id, "result": r }),
        Err((code, m)) => error_response(id, code, &m),
    })
}

fn initialize(params: &Value) -> Value {
    let asked = params["protocolVersion"].as_str().unwrap_or("");
    let version = if KNOWN_VERSIONS.contains(&asked) {
        asked
    } else {
        crate::mcp::PROTOCOL_VERSION
    };
    json!({
        "protocolVersion": version,
        "capabilities": { "tools": { "listChanged": false } },
        "serverInfo": { "name": "re", "version": env!("CARGO_PKG_VERSION") },
        "instructions": "re agents run headless turns on a local model with workspace-confined \
    tools. send_message returns a message_id; call receive with it until the status is done, \
    incomplete or failed (pending means ask again).",
    })
}

fn tool_specs() -> Value {
    let wait = json!({ "type": "integer", "minimum": 0, "maximum": MAX_WAIT_SECS,
        "description": "Seconds to wait for the reply before returning pending" });
    let message_id = json!({ "type": "string", "description": "The id send_message returned" });
    json!([
        {
            "name": "list_agents",
            "description": "List the re agents and whether each is idle or busy.",
            "inputSchema": { "type": "object", "properties": {} },
        },
        {
            "name": "send_message",
            "description": "Give a re agent a task. Returns a message_id at once (status \
    pending), or the reply if it arrives within wait_seconds (default 0).",
            "inputSchema": { "type": "object", "required": ["to", "body"], "properties": {
                "to": { "type": "string", "description": "Agent id from list_agents" },
                "body": { "type": "string", "description": "The task, self-contained" },
                "wait_seconds": wait,
            }},
        },
        {
            "name": "receive",
            "description": format!("The reply to a message: status done, incomplete or \
    failed with text, or pending. Waits up to wait_seconds (default \
    {DEFAULT_RECEIVE_WAIT_SECS}) for it."),
            "inputSchema": { "type": "object", "required": ["message_id"], "properties": {
                "message_id": message_id, "wait_seconds": wait,
            }},
        },
        {
            "name": "cancel",
            "description": "Stop a queued or running message; it is answered failed.",
            "inputSchema": { "type": "object", "required": ["message_id"], "properties": {
                "message_id": message_id,
            }},
        },
    ])
}

type RpcResult = Result<Value, (i64, String)>;

/// `tools/call`. A malformed call or an unknown tool is a protocol error; a call the tool
/// cannot carry out is a result with `isError`, which the model sees and can correct.
async fn call_tool(agents: &dyn Mailbox, params: &Value) -> RpcResult {
    let Some(name) = params.get("name").and_then(Value::as_str) else {
        return Err((INVALID_PARAMS, "tools/call needs a string name".into()));
    };
    let args = match params.get("arguments") {
        None | Some(Value::Null) => json!({}),
        Some(a @ Value::Object(_)) => a.clone(),
        Some(_) => return Err((INVALID_PARAMS, "arguments must be an object".into())),
    };
    let out = match name {
        "list_agents" => Ok(json!({ "agents": agents.list() })),
        "send_message" => send_message(agents, &args).await,
        "receive" => receive(agents, &args).await,
        "cancel" => cancel(agents, &args),
        other => return Err((INVALID_PARAMS, format!("Unknown tool: {other}"))),
    };
    Ok(match out {
        Ok(v) => tool_result(v, false),
        Err(e) => tool_result(json!({ "error": e }), true),
    })
}

fn tool_result(v: Value, is_error: bool) -> Value {
    json!({
        "content": [{ "type": "text", "text": v.to_string() }],
        "structuredContent": v,
        "isError": is_error,
    })
}

async fn send_message(agents: &dyn Mailbox, args: &Value) -> Result<Value, String> {
    let to = str_arg(args, "to")?;
    let body = str_arg(args, "body")?;
    let wait = wait_arg(args, 0)?;
    let msg = agents
        .send(AgentId(CALLER.into()), &AgentId(to), body)
        .map_err(|e| e.to_string())?;
    if wait.is_zero() {
        return Ok(delivery_json(&msg.id, Delivery::Pending));
    }
    let d = agents.receive(&msg.id, wait).await;
    d.map(|d| delivery_json(&msg.id, d))
        .map_err(|e| e.to_string())
}

async fn receive(agents: &dyn Mailbox, args: &Value) -> Result<Value, String> {
    let id = message_id(args)?;
    let wait = wait_arg(args, DEFAULT_RECEIVE_WAIT_SECS)?;
    let d = agents.receive(&id, wait).await;
    d.map(|d| delivery_json(&id, d))
        .map_err(|e: MailError| e.to_string())
}

fn cancel(agents: &dyn Mailbox, args: &Value) -> Result<Value, String> {
    let id = message_id(args)?;
    let d = agents.cancel(&id).map_err(|e| e.to_string())?;
    Ok(delivery_json(&id, d))
}

/// A reply as the client sees it, or `{message_id, status: pending}`.
fn delivery_json(id: &MessageId, d: Delivery) -> Value {
    match d {
        Delivery::Pending => json!({ "message_id": id, "status": "pending" }),
        Delivery::Replied(Reply {
            id,
            from,
            status,
            text,
            usage,
        }) => json!({
            "message_id": id, "from": from, "status": status, "text": text, "usage": usage,
        }),
    }
}

fn str_arg(args: &Value, key: &str) -> Result<String, String> {
    match args.get(key) {
        Some(Value::String(s)) => Ok(s.clone()),
        Some(_) => Err(format!("{key} must be a string")),
        None => Err(format!("missing argument {key}")),
    }
}

fn message_id(args: &Value) -> Result<MessageId, String> {
    str_arg(args, "message_id").map(MessageId)
}

fn wait_arg(args: &Value, default: u64) -> Result<Duration, String> {
    let secs = match args.get("wait_seconds") {
        None | Some(Value::Null) => default,
        Some(v) => v
            .as_u64()
            .ok_or("wait_seconds must be a whole number of seconds")?,
    };
    Ok(Duration::from_secs(secs.min(MAX_WAIT_SECS)))
}

#[cfg(test)]
#[path = "mcp_serve_tests.rs"]
mod tests;
