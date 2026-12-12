//! `re exec`: one agent turn without the TUI, for scripts and workers.
//!
//! The prompt comes from `--prompt`, `--file` or stdin. stdout carries one JSON object per
//! line: a `start` record, the turn's events (`step`, `tool_start`, `tool_refused`,
//! `tool_done`, `usage`, `note`, `budget`), and exactly one `final` record last, with the
//! answer, the status and the token usage summed over every model call. Nothing else is
//! written to stdout; logs go to stderr.
//!
//! Exit codes: 0 answered, 1 model or transport error, 2 bad arguments or configuration,
//! 3 stopped by a budget (`--max-steps`, `--max-tokens`, `--timeout`) or by SIGTERM or
//! SIGINT (budget `stopped`; the turn is cancelled and the final record still written), 4 the model asked
//! for a tool outside `--tools` (the answer, if any, is still in the final record).
//!
//! Tools are only the built-ins named with `--tools` (none by default), every path they
//! take must resolve inside `--root`, and no MCP server or subagent is started.

use std::future::Future;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::agent::{Agent, AgentEvent, NoteKind, TurnConfig};
use crate::openai::{LlmClient, ReasoningEffort, SamplingParams};
use crate::tools::Registry;

pub const EXIT_ANSWERED: i32 = 0;
pub const EXIT_ERROR: i32 = 1;
pub const EXIT_BAD_ARGS: i32 = 2;
pub const EXIT_BUDGET: i32 = 3;
pub const EXIT_REFUSED: i32 = 4;

/// How long a cancelled turn gets to wind down before its task is aborted.
const CANCEL_GRACE: Duration = Duration::from_secs(10);

#[derive(clap::Args, Debug, Clone)]
pub struct ExecArgs {
    /// The prompt text
    #[arg(long, conflicts_with = "file")]
    pub prompt: Option<String>,
    /// Read the prompt from this file (`-` = stdin). Without --prompt or --file, stdin is read
    #[arg(long)]
    pub file: Option<PathBuf>,
    /// Built-in tools the model may call, comma-separated (e.g. read,search). Default: none
    #[arg(long, value_delimiter = ',')]
    pub tools: Vec<String>,
    /// Workspace root the tools are confined to (default: the current directory)
    #[arg(long)]
    pub root: Option<PathBuf>,
    /// Named provider from the config (a `[[provider]]` entry): URL, model, token variable
    /// and capability flags
    #[arg(long)]
    pub provider: Option<String>,
    /// Model id (default: the provider's model, else [model] name from the config)
    #[arg(long)]
    pub model: Option<String>,
    /// Server base URL (default: [server] url from the config). Token: $RE_API_TOKEN or the config
    #[arg(long)]
    pub server_url: Option<String>,
    /// Refuse a server URL that is not https, unless it is loopback
    #[arg(long)]
    pub require_https: bool,
    /// System prompt file (default: [system] prompt from the config)
    #[arg(long)]
    pub system: Option<PathBuf>,
    /// Most model calls in the turn
    #[arg(long, default_value_t = 20)]
    pub max_steps: u32,
    /// Most prompt + completion tokens over the turn, as the server reports them (checked
    /// after each model call). Default: no token limit
    #[arg(long)]
    pub max_tokens: Option<u64>,
    /// Wall-clock limit for the turn, in seconds
    #[arg(long, default_value_t = 600)]
    pub timeout: u64,
    /// Reach the model through the parent process instead of HTTP: requests go out on stdout
    /// and answers come in on stdin (`stdio`, the protocol in `re::channel`). For `re worker`;
    /// needs --file (not stdin) and --events, and refuses --provider and --server-url
    #[arg(long, value_parser = ["stdio"])]
    pub model_channel: Option<String>,
    /// Write the JSON-lines events to this file instead of stdout
    #[arg(long)]
    pub events: Option<PathBuf>,
}

/// Run `re exec` and return the process exit code. Every path, including bad arguments,
/// ends with exactly one `final` record on `out`.
/// [`run`] with events to `--events` when given, else to stdout.
pub async fn run_cli(args: ExecArgs, config: Option<PathBuf>) -> i32 {
    match args.events.clone() {
        Some(path) => match std::fs::File::create(&path) {
            Ok(f) => run(args, config, f).await,
            Err(e) => {
                eprintln!(
                    "re exec: cannot create the events file {}: {e}",
                    path.display()
                );
                2
            }
        },
        None => run(args, config, std::io::stdout().lock()).await,
    }
}

pub async fn run<W: Write>(args: ExecArgs, config: Option<PathBuf>, out: W) -> i32 {
    // Installed before anything else, so a signal during setup is not the default kill.
    let stop = stop_signal();
    run_until(args, config, out, stop).await
}

/// SIGTERM or SIGINT, whichever comes first. The handlers are installed when this is called,
/// not when the future is first polled. A handler that cannot be installed never fires.
#[cfg(unix)]
fn stop_signal() -> impl Future<Output = ()> {
    use tokio::signal::unix::{SignalKind, signal};
    let handlers = (
        signal(SignalKind::terminate()),
        signal(SignalKind::interrupt()),
    );
    async move {
        if let (Ok(mut term), Ok(mut int)) = handlers {
            tokio::select! {
                _ = term.recv() => return,
                _ = int.recv() => return,
            }
        }
        std::future::pending::<()>().await
    }
}

#[cfg(not(unix))]
fn stop_signal() -> impl Future<Output = ()> {
    async {
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await
        }
    }
}

/// [`run`], stopping the turn when `stop` completes, as a budget named `stopped`.
pub async fn run_until<W: Write>(
    args: ExecArgs,
    config: Option<PathBuf>,
    out: W,
    stop: impl Future<Output = ()>,
) -> i32 {
    let mut out = Emitter { w: out };
    let started = Instant::now();
    let setup = match Setup::build(&args, config.as_deref()) {
        Ok(s) => s,
        Err(e) => {
            let outcome = Outcome::bad_args(format!("{e:#}"));
            out.emit(&outcome.final_record(started));
            return outcome.exit_code;
        }
    };
    tracing::info!(
        model = %setup.turn.model,
        tools = ?setup.allowed,
        "re exec: start"
    );
    out.emit(&json!({
        "type": "start",
        "model": setup.turn.model,
        "tools": setup.allowed,
        "root": setup.root.display().to_string(),
    }));
    let outcome = drive(&setup, &mut out, stop).await;
    let record = outcome.final_record(started);
    out.emit(&record);
    if let Some(ch) = &setup.channel {
        if let Err(e) = ch.send_final(&record).await {
            tracing::warn!(error = %e, "re exec: cannot send the final record to the parent");
        }
    }
    outcome.exit_code
}

struct Emitter<W: Write> {
    w: W,
}

impl<W: Write> Emitter<W> {
    /// One JSON object per line, flushed, so a reader sees each event as it happens. A
    /// closed stdout is not an error worth dying for here: the exit code still reports.
    fn emit(&mut self, v: &Value) {
        let _ = writeln!(self.w, "{v}");
        let _ = self.w.flush();
    }
}

struct Setup {
    agent: Arc<Agent>,
    turn: TurnConfig,
    prompt: String,
    allowed: Vec<String>,
    root: PathBuf,
    max_tokens: Option<u64>,
    timeout: Duration,
    /// Set with `--model-channel stdio`: where the final record goes too.
    channel: Option<Arc<crate::channel::StdioChannel>>,
}

impl Setup {
    fn build(args: &ExecArgs, config: Option<&Path>) -> Result<Self> {
        let cfg = load_config(config)?;
        let channel = model_channel(args)?;
        let prompt = read_prompt(args)?;
        let allowed = check_tools(&args.tools)?;
        let (client, model) = match &channel {
            Some(ch) => (
                LlmClient::new("stdio:", "").with_channel(ch.clone()),
                args.model.clone().unwrap_or_else(|| "relay".into()),
            ),
            None => endpoint(args, &cfg, !allowed.is_empty())?,
        };
        let root = args.root.clone().map_or_else(std::env::current_dir, Ok)?;
        let root = root
            .canonicalize()
            .with_context(|| format!("workspace root {}", root.display()))?;
        let base_prompt = match &args.system {
            Some(p) => std::fs::read_to_string(p)
                .with_context(|| format!("system prompt {}", p.display()))?,
            None => cfg.system.prompt.clone(),
        };
        let mut turn = TurnConfig {
            model,
            params: SamplingParams {
                temperature: cfg.model.temperature,
                top_p: cfg.model.top_p,
                top_k: cfg.model.top_k,
                max_tokens: cfg.model.max_tokens,
            },
            reasoning_effort: cfg
                .model
                .reasoning_effort
                .as_deref()
                .and_then(ReasoningEffort::parse),
            system_prompt: String::new(),
        };
        let registry = Registry::confined(root.clone(), &allowed);
        // Generated from the registry, so the prompt names exactly the tools that exist.
        turn.system_prompt =
            crate::exec_prompt::compose(&base_prompt, &root, &registry.openai_specs());
        let mut agent = Agent::new(client, Arc::new(registry));
        agent.set_max_steps(Some(args.max_steps));
        agent.set_max_tokens(args.max_tokens);
        Ok(Self {
            agent: Arc::new(agent),
            turn,
            prompt,
            allowed,
            root,
            max_tokens: args.max_tokens,
            timeout: Duration::from_secs(args.timeout),
            channel,
        })
    }
}

/// The model channel `--model-channel stdio` asks for, after checking the flags that must go
/// with it. Checked before the prompt is read, so stdin is never consumed as a prompt.
fn model_channel(args: &ExecArgs) -> Result<Option<Arc<crate::channel::StdioChannel>>> {
    if args.model_channel.is_none() {
        return Ok(None);
    }
    if args.provider.is_some() || args.server_url.is_some() {
        bail!(
            "--model-channel stdio reaches the model through the parent; drop --provider and --server-url"
        );
    }
    if args.events.is_none() {
        bail!("--model-channel stdio needs --events: stdout carries only the channel");
    }
    if args.prompt.is_none() && args.file.as_ref().is_none_or(|f| f.as_os_str() == "-") {
        bail!("--model-channel stdio needs --prompt or --file: stdin carries only the channel");
    }
    Ok(Some(Arc::new(crate::channel::StdioChannel::new())))
}

/// The client and model for this run: a named `--provider`, or `[server]` and `[model]` from
/// the config. `--server-url` and `--model` override either.
fn endpoint(
    args: &ExecArgs,
    cfg: &crate::config::Config,
    wants_tools: bool,
) -> Result<(LlmClient, String)> {
    crate::provider::validate(&cfg.providers)?;
    let (url, default_model, provider) = match &args.provider {
        Some(name) => {
            let p = crate::provider::find(&cfg.providers, name)?;
            if wants_tools && !p.tools {
                bail!("provider {name} does not support tools; drop --tools");
            }
            let url = args.server_url.clone().unwrap_or_else(|| p.url.clone());
            (url, p.model.clone(), Some(p))
        }
        None => {
            let url = args
                .server_url
                .clone()
                .unwrap_or_else(|| cfg.server.url.clone());
            (url, String::new(), None)
        }
    };
    check_url(&url, args.require_https)?;
    let client = match provider {
        Some(p) => p.client(Some(&url))?,
        None => {
            let token =
                std::env::var("RE_API_TOKEN").unwrap_or_else(|_| cfg.server.api_token.clone());
            LlmClient::new(&url, &token)
        }
    };
    let model = [
        args.model.clone().unwrap_or_default(),
        default_model,
        cfg.model.name.clone(),
    ]
    .into_iter()
    .find(|m| !m.is_empty())
    .context("no model: pass --model, or set it in the provider or [model] name")?;
    Ok((client, model))
}

/// The named config must exist; the default location is optional (a confined process may
/// have no home directory at all), and its absence means defaults.
pub(crate) fn load_config(explicit: Option<&Path>) -> Result<crate::config::Config> {
    load_config_from(explicit, crate::config::config_path(None))
}

/// `explicit` must load; the default location loads only if a file is there, else defaults.
fn load_config_from(
    explicit: Option<&Path>,
    default: Result<PathBuf>,
) -> Result<crate::config::Config> {
    if let Some(p) = explicit {
        // Config::load treats a missing file as "defaults" (right for the TUI's first run);
        // a headless run given a path that is not there must not run on defaults instead.
        if !p.exists() {
            bail!("config file {} not found", p.display());
        }
        return crate::config::Config::load(p);
    }
    // Config::load already answers a missing default file with the defaults.
    match default {
        Ok(p) => crate::config::Config::load(&p),
        Err(_) => Ok(crate::config::Config::default()),
    }
}

fn read_prompt(args: &ExecArgs) -> Result<String> {
    read_prompt_from(args, &mut std::io::stdin())
}

/// `--prompt`, else `--file` (`-` means `stdin`), else `stdin`.
fn read_prompt_from(args: &ExecArgs, stdin: &mut impl Read) -> Result<String> {
    let text = match (&args.prompt, &args.file) {
        (Some(p), _) => p.clone(),
        (None, Some(f)) if f.as_os_str() != "-" => {
            std::fs::read_to_string(f).with_context(|| format!("prompt file {}", f.display()))?
        }
        _ => {
            let mut s = String::new();
            stdin
                .read_to_string(&mut s)
                .context("reading the prompt from stdin")?;
            s
        }
    };
    if text.trim().is_empty() {
        bail!("empty prompt");
    }
    Ok(text)
}

/// With `require_https`, only https or a loopback http URL is accepted. The URL is parsed
/// the way the HTTP client parses it, so the host judged is the host connected to
/// (`http://127.0.0.1:1@evil.com` is evil.com). Credentials in the URL are refused.
fn check_url(url: &str, require_https: bool) -> Result<()> {
    let parsed = reqwest::Url::parse(url).with_context(|| format!("server URL {url}"))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        bail!("server URL must not carry credentials; use $RE_API_TOKEN");
    }
    let Some(host) = parsed.host_str() else {
        bail!("server URL has no host: {url}");
    };
    let bare = host.trim_start_matches('[').trim_end_matches(']'); // IPv6 literals come bracketed
    let loopback = bare.eq_ignore_ascii_case("localhost")
        || bare
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    match parsed.scheme() {
        "https" => Ok(()),
        "http" if require_https && !loopback => {
            bail!(
                "--require-https: refusing plain http to {}",
                parsed.host_str().unwrap_or_default()
            )
        }
        "http" => Ok(()),
        other => bail!("server URL scheme must be http or https, not {other}"),
    }
}

/// Canonical tool names; unknown names and `task` (no subagents in exec) are bad arguments.
fn check_tools(tools: &[String]) -> Result<Vec<String>> {
    let tools: Vec<String> = tools
        .iter()
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .collect();
    let unknown = Registry::unknown_allowed(&tools);
    if !unknown.is_empty() {
        bail!("unknown tool(s): {}", unknown.join(", "));
    }
    let names = Registry::confined(PathBuf::new(), &tools).builtin_names();
    if names.iter().any(|n| n == "task") {
        bail!("the task tool (subagents) is not available in re exec");
    }
    Ok(names)
}

async fn drive<W: Write>(
    s: &Setup,
    out: &mut Emitter<W>,
    stop: impl Future<Output = ()>,
) -> Outcome {
    tokio::pin!(stop);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<AgentEvent>();
    let cancel = Arc::new(AtomicBool::new(false));
    let (agent, turn, prompt, c2) = (
        s.agent.clone(),
        s.turn.clone(),
        s.prompt.clone(),
        cancel.clone(),
    );
    let handle =
        tokio::spawn(async move { agent.run_turn(Vec::new(), &prompt, &turn, tx, c2).await });

    let mut tally = Tally::new(s.allowed.clone(), s.max_tokens, s.turn.model.clone());
    let deadline = tokio::time::Instant::now() + s.timeout;
    loop {
        let next = tokio::select! {
            r = tokio::time::timeout_at(deadline, rx.recv()) => r,
            () = &mut stop => {
                tally.budget = Some("stopped".into());
                out.emit(&json!({ "type": "budget", "reason": "stopped" }));
                cancel.store(true, Ordering::Relaxed);
                break;
            }
        };
        match next {
            Ok(Some(ev)) => {
                if let Some(line) = tally.on_event(ev) {
                    out.emit(&line);
                }
                if tally.budget.is_some() {
                    cancel.store(true, Ordering::Relaxed);
                }
            }
            Ok(None) => break, // run_turn returned and dropped its sender
            Err(_) => {
                tally.budget = Some("timeout".into());
                out.emit(
                    &json!({ "type": "budget", "reason": "timeout", "limit": s.timeout.as_secs() }),
                );
                cancel.store(true, Ordering::Relaxed);
                break;
            }
        }
    }
    let history = wind_down(handle, &mut tally).await;
    tally.into_outcome(&history)
}

/// What `Agent::run_turn` returns: history, usage, timing.
type TurnResult = anyhow::Result<(Vec<Value>, Option<(u64, u64)>, Option<(u64, f64)>)>;

/// The turn's history once its task ends, waiting at most [`CANCEL_GRACE`] after a cancel.
async fn wind_down(
    mut handle: tokio::task::JoinHandle<TurnResult>,
    tally: &mut Tally,
) -> Vec<Value> {
    match tokio::time::timeout(CANCEL_GRACE, &mut handle).await {
        Ok(Ok(Ok((history, _, _)))) => history,
        // A failed turn has no history: the outcome comes from the recorded errors.
        Ok(Ok(Err(e))) => {
            tally.fail(format!("{e:#}"));
            Vec::new()
        }
        Ok(Err(e)) => {
            tally.fail(format!("agent task failed: {e}"));
            Vec::new()
        }
        Err(_) => {
            handle.abort();
            tally.fail("agent task did not stop after cancel".into());
            Vec::new()
        }
    }
}

/// What the event stream has said so far, and the JSONL line each event becomes.
struct Tally {
    allowed: Vec<String>,
    max_tokens: Option<u64>,
    model: String,
    steps: u32,
    calls: u32,
    prompt_tokens: u64,
    completion_tokens: u64,
    refused: u32,
    errors: Vec<String>,
    budget: Option<String>,
}

impl Tally {
    fn new(allowed: Vec<String>, max_tokens: Option<u64>, model: String) -> Self {
        Self {
            allowed,
            max_tokens,
            model,
            steps: 0,
            calls: 0,
            prompt_tokens: 0,
            completion_tokens: 0,
            refused: 0,
            errors: Vec::new(),
            budget: None,
        }
    }

    fn on_event(&mut self, ev: AgentEvent) -> Option<Value> {
        match ev {
            AgentEvent::ContextEstimate(est) => {
                self.steps += 1;
                Some(json!({ "type": "step", "n": self.steps, "context_estimate": est }))
            }
            AgentEvent::ToolStart { name, args_preview } if !self.allowed.contains(&name) => {
                self.refused += 1;
                Some(json!({ "type": "tool_refused", "name": name, "args": args_preview }))
            }
            AgentEvent::ToolStart { name, args_preview } => {
                Some(json!({ "type": "tool_start", "name": name, "args": args_preview }))
            }
            AgentEvent::ToolDone {
                ok,
                summary,
                output,
                ..
            } => Some(json!({
                "type": "tool_done", "ok": ok, "summary": summary, "output_chars": output.chars().count(),
            })),
            AgentEvent::Usage { prompt, completion } => Some(self.add_usage(prompt, completion)),
            AgentEvent::StepLimit(max) => {
                self.budget = Some("max_steps".into());
                Some(json!({ "type": "budget", "reason": "max_steps", "limit": max }))
            }
            AgentEvent::TokenLimit(max) => {
                self.budget = Some("max_tokens".into());
                Some(json!({ "type": "budget", "reason": "max_tokens", "limit": max }))
            }
            AgentEvent::Note(kind, text) => {
                let level = if kind == NoteKind::Error {
                    "error"
                } else {
                    "info"
                };
                if kind == NoteKind::Error {
                    self.errors.push(text.clone());
                }
                Some(json!({ "type": "note", "level": level, "text": text }))
            }
            _ => None, // streamed tokens and TUI-only events
        }
    }

    fn add_usage(&mut self, prompt: u64, completion: u64) -> Value {
        self.calls += 1;
        self.prompt_tokens += prompt;
        self.completion_tokens += completion;
        let total = self.prompt_tokens + self.completion_tokens;
        if self.max_tokens.is_some_and(|max| total > max) {
            self.budget = Some("max_tokens".into());
        }
        json!({ "type": "usage", "prompt_tokens": prompt, "completion_tokens": completion })
    }

    /// Record why the turn failed.
    fn fail(&mut self, msg: String) {
        self.errors.push(msg);
    }

    fn into_outcome(self, history: &[Value]) -> Outcome {
        let answer = final_answer(history);
        let (status, exit_code) = match (&self.budget, &answer, self.refused) {
            (Some(_), _, _) => ("budget", EXIT_BUDGET),
            (None, None, _) => ("error", EXIT_ERROR),
            (None, Some(_), n) if n > 0 => ("refused", EXIT_REFUSED),
            _ => ("answered", EXIT_ANSWERED),
        };
        let error = (answer.is_none() && self.budget.is_none())
            .then(|| self.errors.join("; "))
            .map(|e| {
                if e.is_empty() {
                    "the model gave no answer".into()
                } else {
                    e
                }
            });
        Outcome {
            status,
            exit_code,
            answer,
            error,
            model: Some(self.model),
            budget: self.budget,
            usage: json!({
                "prompt_tokens": self.prompt_tokens,
                "completion_tokens": self.completion_tokens,
                "calls": self.calls,
            }),
            steps: self.steps,
            refused: self.refused,
        }
    }
}

/// The text of the last assistant message, if the turn ended with one.
fn final_answer(history: &[Value]) -> Option<String> {
    let last = history.last()?;
    if last.get("role").and_then(Value::as_str) != Some("assistant") {
        return None;
    }
    if last.get("tool_calls").is_some_and(|c| !c.is_null()) {
        return None;
    }
    let text = last.get("content").and_then(Value::as_str)?.trim();
    (!text.is_empty()).then(|| text.to_string())
}

struct Outcome {
    status: &'static str,
    exit_code: i32,
    answer: Option<String>,
    error: Option<String>,
    model: Option<String>,
    budget: Option<String>,
    usage: Value,
    steps: u32,
    refused: u32,
}

impl Outcome {
    fn bad_args(error: String) -> Self {
        Self {
            status: "bad_args",
            exit_code: EXIT_BAD_ARGS,
            answer: None,
            error: Some(error),
            model: None,
            budget: None,
            usage: json!({ "prompt_tokens": 0, "completion_tokens": 0, "calls": 0 }),
            steps: 0,
            refused: 0,
        }
    }

    fn final_record(&self, started: Instant) -> Value {
        json!({
            "type": "final",
            "status": self.status,
            "exit_code": self.exit_code,
            "answer": self.answer,
            "error": self.error,
            "model": self.model,
            "budget": self.budget,
            "usage": self.usage,
            "steps": self.steps,
            "refused_calls": self.refused,
            "elapsed_ms": started.elapsed().as_millis() as u64,
        })
    }
}

#[cfg(test)]
#[path = "exec_tests.rs"]
mod tests;
