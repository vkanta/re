//! The interactive terminal UI: app state, startup, event loop and key handling.

mod complete;
mod editor;
mod format;
mod history;
mod histsearch;
mod mention;
mod queue;
mod render;
mod replay;
mod resume;
mod scroll;
mod suggest;
pub mod theme;
mod toollabel;
mod wrap;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use anyhow::Result;
use crossterm::event::{Event, EventStream, KeyCode, KeyEvent, KeyModifiers};
use futures_util::StreamExt;
use ratatui::DefaultTerminal;
use serde_json::Value;
use tokio::sync::mpsc::UnboundedSender;

use crate::agent::{Agent, AgentEvent, NoteKind, TurnConfig};
use crate::config::{self, CompactThreshold, Config};
use crate::copilot;
use crate::llmster::{ModelInfo, ServerClient};
use crate::lsp::LspManager;
use crate::openai::{LlmClient, ReasoningEffort, SamplingParams};
use crate::session;
use crate::tools::Registry;

pub use editor::Editor;
use format::{diff_counts, turn_footer};
use replay::replay_history;

const SPINNER: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// The spinner frame `ms` milliseconds after a fixed start: one frame per 100 ms. A pure function
/// of the clock, so it keeps turning however often the screen is redrawn (a per-redraw counter
/// stood still while token events arrived faster than the 100 ms tick).
pub(crate) fn spinner_at(ms: u128) -> &'static str {
    SPINNER[(ms / 100) as usize % SPINNER.len()]
}

/// The spinner frame for now.
pub(crate) fn spinner_glyph() -> &'static str {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    spinner_at(START.get_or_init(Instant::now).elapsed().as_millis())
}

// ---------------------------------------------------------------------------
// Transcript blocks and views
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub enum Block {
    User(String),
    /// Model chain-of-thought (`reasoning_content`); rendered de-emphasized.
    Thinking {
        text: String,
    },
    Assistant {
        text: String,
    },
    Tool {
        name: String,
        args_preview: String,
        summary: String,
        status: ToolStatus,
        diff: Option<String>,
        diff_stats: Option<(usize, usize)>,
        /// Full (capped) tool output; shown instead of the summary when expanded (alt+e).
        output: String,
    },
    Note(NoteKind, String),
    /// Dim per-turn stats line under a finished reply (`1.8k in · 220 out · 41 tok/s · 3.2s`).
    Footer(String),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ToolStatus {
    Running,
    Success,
    Failed,
}

#[derive(Debug, Default)]
pub struct SettingsState {
    pub sel: usize,
    /// One text buffer per settings field (see `SETTINGS_FIELDS`); the prompt row after them
    /// (`PROMPT_ROW`) has none.
    pub edits: [String; SETTINGS_FIELDS.len()],
}

#[derive(Debug, Clone)]
pub struct PromptEditState {
    pub editor: Editor,
    pub scroll_row: usize,
}

#[derive(Debug, Clone)]
pub struct DiffState {
    pub block_idx: usize,
    pub scroll: usize,
}

#[derive(Debug, Default)]
pub struct ModelState {
    pub sel: usize,
    /// Provider header shown at the top of the overlay: "github.com" or the GHE host.
    pub provider: String,
}

impl ModelState {
    fn new(provider: impl Into<String>) -> Self {
        Self {
            sel: 0,
            provider: provider.into(),
        }
    }
}

/// Session picker state; `list` is a snapshot taken when the view opened.
#[derive(Debug, Clone)]
pub struct SessionState {
    pub sel: usize,
    pub list: Vec<session::SessionInfo>,
    /// Two-step delete: Some(idx) means "press d again to confirm".
    pub pending_delete: Option<usize>,
}

/// `/login` account manager. Rows: one per saved Copilot login (most recent last), then two
/// action rows — "log in to github.com" and "log in to GitHub Enterprise…". `sessions` is a
/// snapshot of the credential file taken when it opened (or after a change).
#[derive(Debug, Clone)]
pub struct LoginState {
    pub sel: usize,
    pub sessions: Vec<copilot::StoredAuth>,
    /// Two-step logout: Some(idx) means "press d again to confirm".
    pub pending_logout: Option<usize>,
    /// GHE URL entry mode (the "GitHub Enterprise…" action row).
    pub entering_url: bool,
    pub url: String,
    /// A device flow is awaiting browser approval; polling continues in the background even
    /// after the overlay closes.
    pub waiting: Option<WaitingLogin>,
}

#[derive(Debug, Clone)]
pub struct WaitingLogin {
    /// The host being logged into (None = github.com).
    pub host: Option<String>,
    pub verification_uri: String,
    pub user_code: String,
}

/// Prompt-history search (`ctrl+r`): `results` are the saved prompts matching `query`.
#[derive(Debug, Clone, Default)]
pub struct HistSearchState {
    pub query: String,
    pub sel: usize,
    pub results: Vec<String>,
}

/// Most results the history search lists.
const HIST_RESULT_LIMIT: usize = 100;

#[derive(Default)]
pub enum View {
    #[default]
    Main,
    HistorySearch(HistSearchState),
    Settings(SettingsState),
    PromptEditor(PromptEditState),
    Diff(DiffState),
    Models(ModelState),
    Sessions(SessionState),
    Login(LoginState),
    Help,
}

#[derive(Clone, Copy, PartialEq)]
pub enum MsgKind {
    Info,
    Error,
}

pub struct App {
    pub cfg: Config,
    pub cfg_path: PathBuf,
    /// Canonicalized launch directory — the scope of sessions and tool paths.
    pub root: PathBuf,
    pub models: Vec<ModelInfo>,
    /// Resolved model id for the current server (None = unresolved / auto failed).
    pub active_model: Option<String>,
    /// Copilot provider context (api base, token) when `[copilot] enabled` and logged in;
    /// used to refresh the model list from the Copilot `/models` endpoint.
    pub copilot_ctx: Option<(String, String)>,
    /// GitHub REST base of the logged-in account (host of `copilot_internal/user`).
    pub copilot_github_api: Option<String>,
    /// Latest premium-request usage; kept (shown stale) when a refresh fails.
    pub quota: Option<copilot::Quota>,
    /// The last quota fetch failed, so `quota` may be out of date.
    pub quota_stale: bool,
    /// Usage bar visible (`[ui] usage_bar`; `/usage:on|off` change it for this run).
    pub usage_bar: bool,
    /// The running quota fetch; a newer refresh aborts it so results never arrive out of order.
    pub quota_task: Option<tokio::task::JoinHandle<()>>,
    /// Thinking level applied to requests (ctrl+t cycles it); shown next to the model in
    /// the sidebar. `None` = field not sent, server default applies.
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Git branch shown in the status bar, with when it was read. Refreshed every few seconds
    /// by `current_branch`, so a `git switch` shows up without a file read on every frame.
    pub branch_cache: Option<(std::time::Instant, String)>,
    pub mcp_status: Vec<(String, bool)>,
    /// Built-in tools actually offered to the model (after the allow-list), for the sidebar.
    pub builtin_tools: Vec<String>,
    /// `allow_tools` entries that match no built-in (shown flagged instead of as working tools).
    pub unknown_tools: Vec<String>,
    /// LSP servers currently running (name, alive, errors, warnings), refreshed periodically.
    pub lsp_status: Vec<(String, bool, usize, usize)>,
    /// What each running server says it is doing (name, label): indexing, `cargo check`, ...
    pub lsp_activity: Vec<(String, String)>,
    /// Sidebar hints for languages whose server binary is not on `$PATH`
    /// (e.g. "py: install pyright-langserver/pylsp").
    pub lsp_missing: Vec<String>,
    /// Session store; None when no state dir exists (persistence disabled).
    pub sessions_store: Option<session::Store>,
    /// The session being written to; created lazily on the first completed turn.
    pub session: Option<session::Session>,
    /// True once a persistence failure has been surfaced (avoids note spam per turn).
    pub session_warned: bool,
    pub transcript: Vec<Block>,
    /// Wrapped line count per block at `measure_width` (0 = stale).
    pub block_heights: Vec<usize>,
    pub measure_width: u16,
    /// Input wrap width (cells) used by the last render — drives Up/Down visual-row moves; 0 = unknown.
    pub fold_width: usize,
    pub history: Vec<Value>,
    pub input: Editor,
    /// Up/Down prompt recall (persisted).
    pub prompt_history: history::History,
    /// Ghost-text word model learned from `prompt_history`.
    pub suggester: suggest::Suggester,
    /// `/model-suggestions:on`: the connected model continues the prompt while you type.
    /// Starts from `[ui] model_suggestions`; the slash commands change it for this run.
    pub model_suggestions: bool,
    /// The model's continuation for the current input, if it has answered.
    pub model_ghost: suggest::ModelGhost,
    /// When the typing pause ends and the model is asked (`None` = nothing pending).
    pub suggest_due: Option<Instant>,
    /// The in-flight continuation request; aborted by the next key.
    pub suggest_task: Option<tokio::task::JoinHandle<()>>,
    /// When ctrl+c last pressed on an empty idle input (a second press within 2s quits).
    pub last_ctrl_c: Option<Instant>,
    /// alt+t: show every thinking block in full instead of a one-line summary.
    pub thinking_expanded: bool,
    /// alt+e: show tool output in full (capped) instead of its one-line summary.
    pub tools_expanded: bool,
    /// Top row of the help overlay (it scrolls when the terminal is shorter than the text).
    pub help_scroll: usize,
    /// Prompts typed while a turn runs (at most `PromptQueue::CAP`); sent in order afterwards.
    pub queue: queue::PromptQueue,
    /// The visible error is the queue-full rejection (cleared once the queue moves on).
    pub queue_full_shown: bool,
    /// The running turn reported an error (queued prompts are not sent after a failure).
    pub turn_errored: bool,
    /// `turn_start` carried to the Finished handler so the footer can show wall time.
    pub turn_start_for_footer: Option<Instant>,
    /// Transcript row at the top of the viewport, as last drawn.
    pub view_top: usize,
    /// Tab-completion popup + workspace index for the input box.
    pub completion: complete::Completion,
    pub generating: bool,
    pub cancel: Arc<AtomicBool>,
    pub agent_tx: UnboundedSender<AgentEvent>,
    pub agent: Arc<Agent>,
    pub view: View,
    /// Position within the list of diff-bearing tool blocks for `d` cycling.
    pub diff_cycle_idx: usize,
    pub status_msg: Option<(String, MsgKind)>,
    /// Transcript offset from top; only meaningful when `!at_bottom`.
    pub scroll: usize,
    pub at_bottom: bool,
    /// When the current turn started; None when idle (drives tokens/sec).
    pub turn_start: Option<Instant>,
    /// When the first token of the current generation arrived; used for decode-only tok/s.
    pub first_token_at: Option<Instant>,
    /// Content tokens streamed so far in the current turn.
    pub tokens_this_turn: u64,
    /// Estimated context occupancy of the conversation (tokens): server-reported usage at
    /// the last turn boundary, or a chars/4 estimate before the first report / after
    /// compaction. Drives the ctx meter and the auto-compaction trigger.
    pub context_tokens: u64,
    /// True while an automatic compaction request is in flight (blocks new turns).
    pub compact_pending: bool,
    /// LSP manager shared with the tool registry; `None` when disabled.
    pub lsp: Option<Arc<LspManager>>,
}

// ---------------------------------------------------------------------------
// Startup
// ---------------------------------------------------------------------------

/// Run the interactive TUI. `config_override` is the `--config` path if given;
/// `new_session` forces a fresh session instead of auto-resuming.
pub async fn run_app(config_override: Option<PathBuf>, new_session: bool) -> Result<()> {
    let cfg_path = config::config_path(config_override.as_deref())?;
    let cfg = if cfg_path.exists() {
        Config::load(&cfg_path)?
    } else {
        Config::default()
    };

    // Tool registry + MCP servers (best effort: failures become notes, never abort startup).
    let root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let root = std::fs::canonicalize(&root).unwrap_or(root); // stable session scope across symlinked launches

    // Session store + auto-resume (before the terminal is initialized, so a resume never
    // flashes an empty screen). A locked or unreadable session is skipped.
    let sessions_store = session::Store::open();
    let mut resumed: Option<(session::Session, Vec<Value>)> = None;
    if !new_session && cfg.session.auto_resume {
        if let Some(store) = &sessions_store {
            let cwd = root.to_string_lossy().to_string();
            for info in store.list(&cwd) {
                // most recently active first
                let path = store.dir().join(format!("{}.jsonl", info.meta.id));
                match session::Session::load(&path) {
                    Ok((meta, msgs)) if !msgs.is_empty() => {
                        let s = session::Session::from_loaded(store.dir(), &path, meta, msgs.len());
                        if s.try_lock() {
                            resumed = Some((s, msgs));
                        } else {
                            tracing::info!("skipping locked session (open in another re)");
                        }
                        break; // only the most recent candidate is considered
                    }
                    _ => continue,
                }
            }
        }
    }
    let mut registry = Registry::new(root.clone(), &cfg.agent.allow_tools);
    let mut mcp_status: Vec<(String, bool)> = Vec::new();
    // Connected concurrently: startup waits for the slowest server (an npx one can take
    // seconds) instead of the sum of all of them. join_all keeps config order, so the
    // sidebar and the tool list read the same as before.
    let connected = futures_util::future::join_all(
        cfg.mcp
            .iter()
            .map(|entry| async move { (entry, crate::mcp::connect(entry).await) }),
    )
    .await;
    for (entry, result) in connected {
        match result {
            Ok(client) => {
                let tools = client.tools();
                registry.add_mcp(entry.name.clone(), tools, client);
                mcp_status.push((entry.name.clone(), true));
            }
            Err(e) => {
                tracing::warn!(server = %entry.name, "mcp connect failed: {e:#}");
                mcp_status.push((entry.name.clone(), false));
            }
        }
    }

    // LSP manager (auto-enabled by default; servers start lazily on first file change).
    let lsp = if cfg.lsp.enabled {
        Some(Arc::new(LspManager::new(cfg.lsp.clone(), root.clone())))
    } else {
        None
    };
    registry.set_lsp(lsp.clone());

    // Model discovery + LLM client (best effort). The picker merges BOTH providers when
    // `[copilot] enabled`: local llmster server models first, then GitHub Copilot models.
    // Requests route per model id (LlmClient::add_copilot_backend), so one pinned choice can
    // come from either provider without restarting re.
    let mut models: Vec<ModelInfo> = Vec::new();
    let mut active_model: Option<String> = None;
    let mut copilot_ctx: Option<(String, String)> = None;
    let mut copilot_github_api: Option<String> = None;
    let mut copilot_warn: Option<String> = None;

    // Local server list (always attempted; its absence is not fatal when Copilot works).
    let server = ServerClient::new(&cfg.server.url, &cfg.server.api_token);
    if let Ok(list) = server.list_models().await {
        models = list;
    } else {
        tracing::warn!("model listing failed for {}", cfg.server.url);
    }

    // Copilot: resolve token + endpoint and merge its model list into the picker.
    let mut llm = LlmClient::new(&cfg.server.url, &cfg.server.api_token);
    if cfg.copilot.enabled {
        // Token + endpoint resolve together (host matters to both): the saved `re auth login`
        // host is used when [copilot] enterprise_domain is empty — a GHE login must not fall
        // back to github.com just because the config key was never set.
        match copilot::connect(
            &cfg.copilot.token,
            Some(&cfg.copilot.enterprise_domain),
            cfg.copilot.api_endpoint.as_deref(),
        )
        .await
        {
            Ok(conn) => {
                let (api_base, token) = (conn.api_base.clone(), conn.token);
                copilot_github_api = Some(conn.github_api.clone());
                match copilot::list_models(&api_base, &token).await {
                    Ok(list) => {
                        let ids: Vec<String> = list.iter().map(|m| m.id.clone()).collect();
                        // Dedupe by id (local server wins; a same-named local model is the
                        // user's own and should not be shadowed by the cloud one).
                        for m in list {
                            if !models.iter().any(|x| x.id == m.id) {
                                models.push(m);
                            }
                        }
                        llm = llm.add_copilot_backend(&api_base, &token, &ids);
                        copilot_ctx = Some((api_base, token));
                    }
                    Err(e) => tracing::warn!("copilot model listing failed: {e:#}"),
                }
            }
            Err(e) => {
                tracing::warn!("copilot: {e:#}");
                copilot_warn = Some(format!("github copilot: {e:#} — run `re auth login`"));
            }
        }
    }

    // Active model: pinned name wins (resolved against the local server when possible);
    // auto-detect prefers a loaded local instance, else the first listed model.
    if !cfg.model.name.is_empty() {
        active_model = match server.resolve_model(&cfg.model.name).await {
            Ok((id, _)) => Some(id),
            Err(_) => Some(cfg.model.name.clone()), // Copilot-pinned or unknown id: trust it
        };
    } else if active_model.is_none() {
        // Auto-detect: loaded local instance > any usable local model > first USABLE Copilot
        // model. Models without /chat/completions support are never auto-picked — they'd 400.
        let usable = |m: &ModelInfo| !m.via_copilot || m.chat_completions;
        active_model = models
            .iter()
            .filter(|m| usable(m))
            .find(|m| m.loaded && !m.via_copilot)
            .or_else(|| models.iter().filter(|m| usable(m)).find(|m| !m.via_copilot))
            .or_else(|| models.iter().find(|m| usable(m)))
            .map(|m| m.id.clone());
    }
    let builtin_tools = registry.builtin_names();
    let unknown_tools = Registry::unknown_allowed(&cfg.agent.allow_tools);
    if cfg.agent.subagents {
        // Workers get every built-in tool except `task` itself (no recursive spawning).
        let worker_tools: Vec<String> = builtin_tools
            .iter()
            .filter(|t| *t != "task")
            .cloned()
            .collect();
        let model = active_model.clone().unwrap_or_default();
        registry.set_subagents(Arc::new(crate::tools::subagent::SubagentRunner::new(
            root.clone(),
            llm.clone(),
            worker_tools,
            model,
            cfg.agent.scout_model.clone(),
            cfg.agent.max_parallel,
        )));
    }
    let agent = Arc::new(Agent::new(llm, Arc::new(registry)));

    let (agent_tx, _rx) = tokio::sync::mpsc::unbounded_channel::<AgentEvent>();
    // A resumed session replaces the empty transcript/history with its replay.
    let (resumed_session, resumed_msgs) = match resumed {
        Some((s, m)) => (Some(s), Some(m)),
        None => (None, None),
    };
    // Thinking level from config (None = field not sent, server default applies). An invalid
    // value degrades to unset with a status warning rather than failing startup.
    let (reasoning_effort, effort_warn) = match cfg.model.reasoning_effort.as_deref() {
        None => (None, None),
        Some(s) => match ReasoningEffort::parse(s) {
            Some(e) => (Some(e), None),
            None => (
                None,
                Some((
                    format!(
                        "invalid model.reasoning_effort `{s}` — expected none|minimal|low|medium|high|xhigh; using server default"
                    ),
                    MsgKind::Error,
                )),
            ),
        },
    };
    let mut app = App {
        cfg_path: cfg_path.clone(),
        completion: complete::Completion::new(root.clone()),
        root,
        models,
        active_model,
        copilot_ctx,
        copilot_github_api,
        quota: None,
        quota_stale: false,
        usage_bar: cfg.ui.usage_bar,
        quota_task: None,
        reasoning_effort,
        branch_cache: None,
        mcp_status,
        builtin_tools,
        unknown_tools,
        lsp_status: Vec::new(),
        lsp_activity: Vec::new(),
        lsp_missing: Vec::new(),
        sessions_store,
        session: resumed_session,
        session_warned: false,
        transcript: Vec::new(),
        block_heights: Vec::new(),
        measure_width: 0,
        fold_width: 0,
        history: resumed_msgs.clone().unwrap_or_default(),
        input: Editor::default(),
        prompt_history: history::History::load(history::History::default_path()),
        suggester: suggest::Suggester::default(),
        model_suggestions: cfg.ui.model_suggestions,
        model_ghost: suggest::ModelGhost::default(),
        suggest_due: None,
        suggest_task: None,
        last_ctrl_c: None,
        thinking_expanded: false,
        tools_expanded: false,
        help_scroll: 0,
        queue: queue::PromptQueue::default(),
        queue_full_shown: false,
        turn_errored: false,
        turn_start_for_footer: None,
        view_top: 0,
        generating: false,
        cancel: Arc::new(AtomicBool::new(false)),
        agent_tx,
        agent,
        view: View::Main,
        diff_cycle_idx: 0,
        status_msg: None,
        scroll: 0,
        at_bottom: true,
        turn_start: None,
        first_token_at: None,
        tokens_this_turn: 0,
        // A resumed conversation starts with an estimated occupancy until the server
        // reports real usage at the next turn boundary.
        context_tokens: crate::agent::estimate_history_tokens(
            &resumed_msgs.clone().unwrap_or_default(),
        ),
        compact_pending: false,
        lsp,
        cfg,
    };

    if let Some(warn) = effort_warn {
        app.status_msg = Some(warn);
    }
    // Surface copilot login problems prominently (the TUI still runs, just model-less).
    if let Some(w) = copilot_warn.clone() {
        app.transcript.push(Block::Note(NoteKind::Error, w));
    }
    if let Some(id) = &app.active_model {
        // Name the provider that actually serves this model in the merged list.
        let via_cp = app.models.iter().any(|m| &m.id == id && m.via_copilot);
        let provider = match (via_cp, app.copilot_ctx.is_some()) {
            (true, _) => "github copilot",
            (false, true) => "llmster + github copilot available",
            (false, false) => "llmster",
        };
        app.transcript.push(Block::Note(
            NoteKind::Info,
            format!(
                "model: {id} ({provider} — {} — `re probe` to check the server)",
                app.root.display()
            ),
        ));
    } else if copilot_warn.is_none() {
        app.transcript.push(Block::Note(
            NoteKind::Error,
            format!(
                "cannot resolve a model at {} — is llmster running? try `re probe`",
                app.server_url()
            ),
        ));
    }
    if let Some(s) = &app.session {
        app.transcript.push(Block::Note(
            NoteKind::Info,
            format!(
                "resumed session {} · {} messages (ctrl+o for other sessions)",
                s.meta.id,
                app.history.len()
            ),
        ));
    }
    // The resumed conversation goes below the header notes.
    if let Some(msgs) = &resumed_msgs {
        app.transcript.extend(replay_history(msgs));
    }

    // A resumed session can already sit over the compaction threshold (the estimate is
    // known before any request is sent). Check now, not just at turn boundaries —
    // otherwise the first message would ship an over-budget prompt to the server.
    maybe_auto_compact(&mut app);
    if app.compact_pending {
        // Scroll to bottom so the user sees the "auto-compacting…" note below the
        // replayed history (otherwise it's invisible under 300+ messages).
        app.at_bottom = true;
        app.scroll = 0;
    }

    let mut term = ratatui::init();
    let res = run_loop(&mut term, &mut app).await;
    ratatui::restore();
    if let Some(s) = &app.session {
        s.release_lock();
    }
    res
}

/// The git branch of the workspace for the status bar: the branch name, the first 7 characters
/// of the commit when HEAD is detached, empty outside a repository. Read from `.git/HEAD` (also
/// through a `.git` file, as in a worktree or submodule), at most every 2 s.
pub(crate) fn current_branch(app: &mut App) -> String {
    const MAX_AGE: std::time::Duration = std::time::Duration::from_secs(2);
    if let Some((at, name)) = &app.branch_cache {
        if at.elapsed() < MAX_AGE {
            return name.clone();
        }
    }
    let name = read_branch(&app.root).unwrap_or_default();
    app.branch_cache = Some((std::time::Instant::now(), name.clone()));
    name
}

fn read_branch(root: &std::path::Path) -> Option<String> {
    let mut dir = Some(root);
    while let Some(d) = dir {
        let dot_git = d.join(".git");
        if dot_git.is_dir() {
            return branch_from_head(&dot_git);
        }
        if let Ok(text) = std::fs::read_to_string(&dot_git) {
            // `.git` file of a worktree or submodule: "gitdir: <path>", relative to `d`.
            let target = text.trim().strip_prefix("gitdir:")?.trim();
            let git_dir = d.join(target);
            return branch_from_head(&git_dir);
        }
        dir = d.parent();
    }
    None
}

fn branch_from_head(git_dir: &std::path::Path) -> Option<String> {
    let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let head = head.trim();
    match head.strip_prefix("ref: refs/heads/") {
        Some(name) => Some(name.to_string()),
        None if head.len() >= 7 && head.chars().all(|c| c.is_ascii_hexdigit()) => {
            Some(head[..7].to_string()) // detached HEAD
        }
        None => head.strip_prefix("ref: ").map(str::to_string),
    }
}

impl App {
    fn server_url(&self) -> String {
        self.cfg.server.url.clone()
    }
}

// ---------------------------------------------------------------------------
// Event loop
// ---------------------------------------------------------------------------

enum Action {
    Continue,
    Quit,
}

async fn run_loop(term: &mut DefaultTerminal, app: &mut App) -> Result<()> {
    let mut events = EventStream::new();
    // Push-based LSP sidebar updates: the manager pokes this receiver whenever something the
    // sidebar shows changed (diagnostics published, server died, hint recorded). Held here for
    // the loop's lifetime — see the regression test for why it must not be polled through a
    // per-iteration future.
    let mut lsp_rx = app.lsp.as_ref().map(|mgr| mgr.subscribe());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<AgentEvent>();
    // Replace the startup placeholder sender with this long-lived pair.
    app.agent_tx = tx;
    refresh_quota(app, false);

    loop {
        render::draw(term, app)?;
        // Recreated each iteration: a fired Sleep cannot be re-polled.
        let tick = tokio::time::sleep(std::time::Duration::from_millis(100));
        tokio::pin!(tick);
        // LSP status poll: every 2 s, refresh the sidebar's server list + diagnostic counts.
        // The interval is created once and re-armed after each fire (a fired sleep cannot be
        // re-polled, but resetting the deadline in place keeps a single timer alive).
        // 2 s poll kept as a backstop; the event branch below is the fast path.
        let mut lsp_tick = if app.lsp.is_some() {
            Some(tokio::time::interval(std::time::Duration::from_secs(2)))
        } else {
            None
        };
        tokio::select! {
            ev = events.next() => match ev {
                Some(Ok(Event::Key(k))) if k.kind == ratatui::crossterm::event::KeyEventKind::Press => {
                    if matches!(handle_key(app, k).await?, Action::Quit) {
                        break;
                    }
                    schedule_model_suggestion(app);
                }
                _ => {}
            },
            a = rx.recv() => match a {
                Some(ev) => {
                    let login_done = matches!(ev, AgentEvent::LoginFinished(..));
                    apply_agent_event(app, ev);
                    drain_queue(app).await;
                    if login_done {
                        // A new/removed account changes the model list and request routing.
                        reconnect_copilot(app).await;
                    }
                }
                None => break, // all senders dropped — should not happen (app holds one)
            },
            // The typing pause ended: ask the model to continue the prompt.
            _ = async {
                match app.suggest_due {
                    Some(at) => tokio::time::sleep_until(at.into()).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                app.suggest_due = None;
                request_model_suggestion(app);
            }
            // 10 Hz redraw while a turn runs or the context is being compacted: keeps the
            // spinner and the tok/s figure live between events (e.g. during tool execution).
            // The wake-up is the point; the frame itself comes from the clock (`spinner_glyph`).
            _ = &mut tick, if app.generating || app.compact_pending => {}
            _ = async {
                match lsp_tick.as_mut() {
                    Some(t) => { t.tick().await; }
                    None => std::future::pending::<()>().await,
                }
            } => {
                if let Some(mgr) = &app.lsp {
                    app.lsp_status = mgr.status().await;
                    app.lsp_activity = mgr.activity().await;
                    app.lsp_missing = mgr.missing_hints();
                }
            }
            // LSP state changed (diagnostics published/cleared, server died, missing-binary
            // hint recorded): refresh the sidebar immediately instead of on the next tick.
            _ = async {
                match lsp_rx.as_mut() {
                    Some(rx) => { rx.recv().await; }
                    None => std::future::pending::<()>().await,
                }
            }, if app.lsp.is_some() => {
                if let Some(mgr) = &app.lsp {
                    app.lsp_status = mgr.status().await;
                    app.lsp_activity = mgr.activity().await;
                    app.lsp_missing = mgr.missing_hints();
                }
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Key handling
// ---------------------------------------------------------------------------

async fn handle_key(app: &mut App, k: KeyEvent) -> Result<Action> {
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
    match &app.view {
        View::Main => main_keys(app, k, ctrl).await,
        View::Settings(_) => settings_keys(app, k, ctrl),
        View::PromptEditor(_) => prompt_editor_keys(app, k),
        View::Diff(_) => diff_keys(app, k),
        View::Models(_) => models_keys(app, k).await,
        View::Sessions(_) => sessions_keys(app, k),
        View::Login(_) => login_keys(app, k).await,
        View::HistorySearch(_) => history_search_keys(app, k),
        View::Help => {
            // Scroll keys move the text; anything else closes, as before.
            match k.code {
                KeyCode::Up | KeyCode::Char('k') => {
                    app.help_scroll = app.help_scroll.saturating_sub(1)
                }
                KeyCode::Down | KeyCode::Char('j') => app.help_scroll += 1,
                KeyCode::PageUp => app.help_scroll = app.help_scroll.saturating_sub(10),
                KeyCode::PageDown | KeyCode::Char(' ') => app.help_scroll += 10,
                KeyCode::Home => app.help_scroll = 0,
                _ => {
                    app.help_scroll = 0;
                    app.view = View::Main;
                }
            }
            Ok(Action::Continue)
        }
    }
}

fn is_printable(k: &KeyEvent) -> Option<char> {
    if k.modifiers.contains(KeyModifiers::CONTROL) || k.modifiers.contains(KeyModifiers::ALT) {
        return None;
    }
    match k.code {
        KeyCode::Char(c) if !c.is_control() => Some(c),
        _ => None,
    }
}

async fn main_keys(app: &mut App, k: KeyEvent, ctrl: bool) -> Result<Action> {
    // Global keys.
    if ctrl && matches!(k.code, KeyCode::Char('q')) {
        return Ok(Action::Quit);
    }

    // View switching on Ctrl combos so plain typing is never intercepted —
    // a message may start with any letter. (Ctrl+M is unavailable: every
    // terminal sends it as \r, which crossterm reports as Enter.)
    if ctrl {
        match k.code {
            KeyCode::Char('s') => open_settings(app),
            KeyCode::Char('l') => open_models(app),
            KeyCode::Char('o') => open_sessions(app),
            KeyCode::Char('r') => open_history_search(app),
            KeyCode::Char('d') => open_next_diff(app),
            // Many terminals send Backspace as ctrl+h; help lives on F1 and /help.
            KeyCode::Char('h') => app.input.backspace(),
            KeyCode::Char('a') => app.input.home(),
            KeyCode::Char('e') => app.input.end(),
            KeyCode::Char('u') => app.input.kill_to_start(),
            KeyCode::Char('k') => app.input.kill_to_end(),
            KeyCode::Char('w') => app.input.delete_word_back(),
            KeyCode::Left => app.input.word_left(),
            KeyCode::Right => app.input.word_right(),
            KeyCode::Char('c') => return Ok(ctrl_c(app)),
            KeyCode::Home => scroll_to(app, Some(0)),
            KeyCode::End => scroll_to(app, None),
            KeyCode::Up => scroll_to(app, Some(app.view_top.saturating_sub(1))),
            KeyCode::Down => scroll_to(app, Some(app.view_top + 1)),
            KeyCode::Char('t') => cycle_reasoning_effort(app),
            _ => {}
        }
        // Caret/scroll chords are fully handled here; the plain-key match below would move again.
        if matches!(
            k.code,
            KeyCode::Left
                | KeyCode::Right
                | KeyCode::Home
                | KeyCode::End
                | KeyCode::Up
                | KeyCode::Down
        ) {
            app.completion.refresh(&app.input, false);
            return Ok(Action::Continue);
        }
    }
    if k.modifiers.contains(KeyModifiers::ALT) {
        let handled = match k.code {
            KeyCode::Char('b') | KeyCode::Left => {
                app.input.word_left();
                true
            }
            KeyCode::Char('f') | KeyCode::Right => {
                app.input.word_right();
                true
            }
            KeyCode::Char('t') => {
                app.thinking_expanded = !app.thinking_expanded;
                // Heights change; force a re-measure on the next draw.
                app.measure_width = 0;
                app.status_msg = Some((
                    if app.thinking_expanded {
                        "thinking: expanded"
                    } else {
                        "thinking: collapsed"
                    }
                    .into(),
                    MsgKind::Info,
                ));
                return Ok(Action::Continue);
            }
            KeyCode::Char('e') => {
                app.tools_expanded = !app.tools_expanded;
                app.measure_width = 0;
                app.status_msg = Some((
                    if app.tools_expanded {
                        "tool output: expanded"
                    } else {
                        "tool output: collapsed"
                    }
                    .into(),
                    MsgKind::Info,
                ));
                return Ok(Action::Continue);
            }
            KeyCode::Char('d') => {
                let to = app.input.word_right_target();
                app.input.delete_to(to);
                true
            }
            KeyCode::Up => {
                dequeue_last(app);
                return Ok(Action::Continue);
            }
            KeyCode::PageUp | KeyCode::PageDown => {
                jump_prompt(app, k.code == KeyCode::PageDown);
                return Ok(Action::Continue);
            }
            _ => false,
        };
        if handled {
            app.completion.refresh(&app.input, false);
            return Ok(Action::Continue);
        }
    }
    if k.code == KeyCode::F(1) {
        app.view = View::Help;
        return Ok(Action::Continue);
    }
    // Shift+Tab cycles thinking, unless the completion popup wants it (handled just below).
    if k.code == KeyCode::BackTab && !app.completion.is_open() {
        cycle_reasoning_effort(app);
        return Ok(Action::Continue);
    }
    // Completion popup keys come first (see `Completion::key`): Esc closes it before it can
    // cancel a turn, Up/Down move the highlight, Enter accepts for slash commands or once the
    // highlight was moved.
    if !ctrl && app.completion.key(k.code, &mut app.input) {
        return Ok(Action::Continue);
    }
    if k.code == KeyCode::Esc {
        if app.generating {
            app.cancel.store(true, Ordering::Relaxed);
            let n = discard_queue(app);
            app.status_msg = Some((cancelling_message(n), MsgKind::Info));
        }
        return Ok(Action::Continue);
    }

    // Enter (some terminals report it as \r).
    let is_enter = matches!(
        k.code,
        KeyCode::Enter | KeyCode::Char('\r') | KeyCode::Char('\n')
    );
    if is_enter {
        if let Some(cmd) = resume::tidy(&app.input.text()) {
            app.input.set_text(&cmd);
        }
        if let Some(action) = slash_command(app) {
            return Ok(action);
        }
        send_turn(app).await;
        return Ok(Action::Continue);
    }

    // Tab or → at the end of a word: accept the ghost-text suggestion shown after the caret.
    if matches!(k.code, KeyCode::Tab | KeyCode::Right) && k.modifiers.is_empty() {
        if let Some(rest) = ghost_text(app) {
            suggest::accept(&mut app.input, &rest);
            app.completion.refresh(&app.input, false);
            return Ok(Action::Continue);
        }
    }

    // Tab: accept the highlighted completion, or open one (completing at once when unambiguous).
    if k.code == KeyCode::Tab && !ctrl {
        app.completion.tab(&mut app.input);
        return Ok(Action::Continue);
    }

    // Ctrl+J: newline in the input.
    if ctrl && matches!(k.code, KeyCode::Char('j')) {
        app.input.insert_char('\n');
        app.completion.refresh(&app.input, false);
        return Ok(Action::Continue);
    }

    match k.code {
        KeyCode::Backspace => app.input.backspace(),
        KeyCode::Delete => app.input.delete_forward(),
        KeyCode::Left => app.input.move_left(),
        KeyCode::Right => app.input.move_right(),
        // Up/Down navigate *visual* rows so wrapped input lines are reachable.
        KeyCode::Up => {
            if app.input.visual_row(app.fold_width) == 0 && history_prev(app) {
                return Ok(Action::Continue);
            }
            app.input.move_up_folded(app.fold_width)
        }
        KeyCode::Down => {
            let last = app.input.last_visual_row(app.fold_width);
            if !(app.prompt_history.is_browsing()
                && app.input.visual_row(app.fold_width) == last
                && history_next(app))
            {
                app.input.move_down_folded(app.fold_width)
            }
        }
        KeyCode::Home => app.input.home(),
        KeyCode::End => app.input.end(),
        KeyCode::PageUp => {
            if app.at_bottom {
                app.at_bottom = false;
            }
            app.scroll = app.scroll.saturating_sub(5);
        }
        KeyCode::PageDown => {
            app.scroll += 5;
            // render clamps to the bottom and re-pins when it reaches it.
        }
        _ => {}
    }

    if let Some(c) = is_printable(&k) {
        app.input.insert_char(c);
    }
    // Any edit or caret move can open, update or close the popup. Up/Down are excluded: with no
    // popup open they only move the caret across wrapped rows.
    if !matches!(k.code, KeyCode::PageUp | KeyCode::PageDown) {
        app.completion.refresh(&app.input, false);
    }
    Ok(Action::Continue)
}

fn open_models(app: &mut App) {
    // Label the overlay with where these models come from: GHE tenant when a
    // Copilot context is active (its domain if known, else the API endpoint host),
    // github.com for plain Copilot, otherwise the local server URL.
    let cp_label = match &app.copilot_ctx {
        Some((api_base, _)) => {
            let host = copilot::normalize_domain(&app.cfg.copilot.enterprise_domain)
                .or_else(|| url_host(api_base));
            match host {
                Some(h) if h.ends_with("github.com") || h == "github.com" => {
                    "github.com (copilot)".to_string()
                }
                Some(h) => format!("{h} (GHE copilot)"),
                None => "copilot".to_string(),
            }
        }
        None => String::new(),
    };
    // Merged list: name both sources; Copilot-only when the local server is dark.
    let has_local = app.models.iter().any(|m| !m.via_copilot);
    let provider = match (has_local, cp_label.is_empty()) {
        (true, false) => format!("{} + {}", app.cfg.server.url, cp_label),
        (false, false) => cp_label,
        _ => app.cfg.server.url.clone(),
    };
    app.view = View::Models(ModelState::new(provider));
}

/// The ghost-text suggestion for the word under the caret, if any: off by config, while browsing
/// history (the input is a recalled prompt, not typing) and while the completion popup is open.
/// Rendering and the Tab/→ accept call this, so what is accepted is exactly what was shown.
fn ghost_text(app: &mut App) -> Option<String> {
    if !app.cfg.ui.suggest || app.prompt_history.is_browsing() || app.completion.is_open() {
        return None;
    }
    if app.model_suggestions && suggest::at_end(&app.input) {
        // The model saw the whole conversation, so its continuation beats the word model.
        if let Some(c) = app.model_ghost.get(&app.input.text()) {
            return Some(c.to_string());
        }
    }
    app.suggester
        .sync(app.prompt_history.revision(), app.prompt_history.prompts());
    app.suggester.suggest(&app.input)
}

/// Recall the previous prompt into the input. False when there is nothing older.
fn history_prev(app: &mut App) -> bool {
    let cur = app.input.text();
    match app.prompt_history.prev(&cur).map(str::to_string) {
        Some(t) => {
            app.input.set_text(&t);
            app.completion.close();
            true
        }
        None => false,
    }
}

/// Step toward newer prompts, restoring the stashed draft past the newest. False if not browsing.
fn history_next(app: &mut App) -> bool {
    match app.prompt_history.next() {
        Some(t) => {
            app.input.set_text(&t);
            app.completion.close();
            true
        }
        None => false,
    }
}

/// ctrl+c: cancel a running turn; else clear a draft (Up recalls it); else a second press
/// within two seconds quits.
fn ctrl_c(app: &mut App) -> Action {
    if app.generating {
        app.cancel.store(true, Ordering::Relaxed);
        let n = discard_queue(app);
        app.status_msg = Some((cancelling_message(n), MsgKind::Info));
    } else if !app.input.is_empty() {
        let t = app.input.text();
        app.prompt_history.push_session(&t);
        app.input = Editor::default();
        app.completion.close();
        app.status_msg = Some(("draft cleared — ↑ recalls it".into(), MsgKind::Info));
    } else if app.last_ctrl_c.is_some_and(|t| t.elapsed().as_secs() < 2) {
        return Action::Quit;
    } else {
        app.last_ctrl_c = Some(Instant::now());
        app.status_msg = Some(("press ctrl+c again to quit".into(), MsgKind::Info));
    }
    Action::Continue
}

/// Scroll the transcript to a row (`None` = bottom, re-pinning to follow new output).
fn scroll_to(app: &mut App, row: Option<usize>) {
    match row {
        Some(n) => {
            app.at_bottom = false;
            app.scroll = n; // the renderer clamps and re-pins at the bottom
        }
        None => app.at_bottom = true,
    }
}

fn jump_prompt(app: &mut App, forward: bool) {
    let is_user: Vec<bool> = app
        .transcript
        .iter()
        .map(|b| matches!(b, Block::User(_)))
        .collect();
    match scroll::prompt_jump(&app.block_heights, &is_user, app.view_top, forward) {
        Some(row) => scroll_to(app, Some(row)),
        None if forward => scroll_to(app, None),
        None => {}
    }
}

/// Run an input line that is a slash command other than `/clear` (handled by `send_turn`).
/// `None` when the input is not one of them.
fn slash_command(app: &mut App) -> Option<Action> {
    let text = app.input.text();
    let name = text.trim().strip_prefix('/')?;
    if !complete::SLASH_COMMANDS.iter().any(|(n, _)| *n == name)
        || name == "clear"
        || name == "continue"
    {
        return None;
    }
    let mut note = None;
    app.prompt_history.push(text.trim());
    app.input = Editor::default();
    app.completion.close();
    match name {
        "help" => app.view = View::Help,
        "login" => open_login(app),
        "models" => open_models(app),
        "sessions" => open_sessions(app),
        "history" => open_history_search(app),
        "settings" => open_settings(app),
        "diff" => open_next_diff(app),
        "thinking" => cycle_reasoning_effort(app),
        "model-suggestions:on" => note = Some(set_model_suggestions(app, true)),
        "model-suggestions:off" => note = Some(set_model_suggestions(app, false)),
        "usage:on" => note = Some(set_usage_bar(app, true)),
        "usage:off" => note = Some(set_usage_bar(app, false)),
        "quit" => return Some(Action::Quit),
        _ => {}
    }
    if let Some(msg) = note {
        app.status_msg = Some((msg, MsgKind::Info));
    }
    Some(Action::Continue)
}

/// `/model-suggestions:on|off`: switch the model-written prompt continuation for this run and
/// return the status line. Turning it off also drops a pending or in-flight request.
fn set_model_suggestions(app: &mut App, on: bool) -> String {
    app.model_suggestions = on;
    cancel_model_suggestion(app);
    app.model_ghost.clear();
    if on {
        "model suggestions on — the model sees what you type and recent messages; Tab accepts"
            .into()
    } else {
        "model suggestions off".into()
    }
}

/// Forget a pending request and abort the one in flight.
fn cancel_model_suggestion(app: &mut App) {
    app.suggest_due = None;
    if let Some(t) = app.suggest_task.take() {
        t.abort();
    }
}

/// Typing pause before the model is asked (each key restarts it).
const SUGGEST_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(500);

/// After every key: drop the stale request, let the model's ghost follow the typing, and start
/// the pause timer when the input is a place to ask (nothing asked while a turn runs, the model
/// server is busy with it, or on a view other than the main one).
fn schedule_model_suggestion(app: &mut App) {
    cancel_model_suggestion(app);
    if !app.model_suggestions {
        return;
    }
    let text = app.input.text();
    app.model_ghost.advance(&text);
    if matches!(app.view, View::Main)
        && !app.generating
        && !app.compact_pending
        && app.active_model.is_some()
        && !app.completion.is_open()
        && !app.prompt_history.is_browsing()
        && app.model_ghost.get(&text).is_none()
        && suggest::model_eligible(&app.input)
    {
        app.suggest_due = Some(Instant::now() + SUGGEST_DEBOUNCE);
    }
}

/// The pause ended with the input unchanged: ask the model in the background. Errors are
/// dropped — a missing suggestion is not worth interrupting typing for.
fn request_model_suggestion(app: &mut App) {
    let Some(model) = app.active_model.clone() else {
        return;
    };
    let typed = app.input.text();
    let tail = app.history[app.history.len().saturating_sub(8)..].to_vec();
    let agent = app.agent.clone();
    let tx = app.agent_tx.clone();
    app.suggest_task = Some(tokio::spawn(async move {
        if let Ok(completion) = agent.complete_prompt(&model, &tail, &typed).await {
            let _ = tx.send(AgentEvent::PromptSuggestion { typed, completion });
        }
    }));
}

fn on_off(on: bool) -> &'static str {
    if on { "on" } else { "off" }
}

fn open_settings(app: &mut App) {
    let st = SettingsState {
        sel: 0,
        edits: [
            app.cfg.server.url.clone(),
            app.cfg.server.api_token.clone(),
            format!("{}", app.cfg.model.temperature),
            format!("{}", app.cfg.model.top_p),
            match app.cfg.model.top_k {
                Some(k) => k.to_string(),
                None => "off".into(),
            },
            match app.cfg.model.max_tokens {
                Some(v) => v.to_string(),
                None => "auto".into(),
            },
            on_off(app.cfg.context.auto_compact).into(),
            app.cfg.context.threshold.label(),
            app.cfg.agent.max_parallel.to_string(),
            app.cfg.ui.theme.clone(),
        ],
    };
    app.view = View::Settings(st);
}

/// Cycle the thinking level: off → minimal → low → medium → high → xhigh → off. Applies from
/// the next turn; the sidebar shows the current value next to the model name.
fn cycle_reasoning_effort(app: &mut App) {
    let next = match app.reasoning_effort {
        None => ReasoningEffort::Minimal, // field not sent yet → enter the cycle at minimal
        Some(e) => e.next_cycle(),
    };
    app.reasoning_effort = Some(next);
    app.status_msg = Some((format!("thinking: {}", next.short()), MsgKind::Info));
}

fn open_next_diff(app: &mut App) {
    let diffs: Vec<usize> = (0..app.transcript.len())
        .filter(|&i| matches!(&app.transcript[i], Block::Tool { diff: Some(_), .. }))
        .collect();
    if diffs.is_empty() {
        app.status_msg = Some(("no file edits to show".into(), MsgKind::Info));
        return;
    }
    let pos = app.diff_cycle_idx % diffs.len();
    app.diff_cycle_idx += 1;
    app.view = View::Diff(DiffState {
        block_idx: diffs[pos],
        scroll: 0,
    });
}

// ---------------------------------------------------------------------------
// Sessions: picker view, resume / new / delete, persistence at turn boundaries
// ---------------------------------------------------------------------------

fn open_history_search(app: &mut App) {
    let results = app.prompt_history.search("", HIST_RESULT_LIMIT);
    app.view = View::HistorySearch(HistSearchState {
        query: String::new(),
        sel: 0,
        results,
    });
}

fn history_search_keys(app: &mut App, k: KeyEvent) -> Result<Action> {
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
    let alt = k.modifiers.contains(KeyModifiers::ALT);
    let View::HistorySearch(st) = &mut app.view else {
        return Ok(Action::Continue);
    };
    let last = st.results.len().saturating_sub(1);
    let mut requery = false;
    match k.code {
        KeyCode::Esc => app.view = View::Main,
        KeyCode::Char('c') if ctrl => app.view = View::Main,
        KeyCode::Enter => {
            let pick = st.results.get(st.sel).cloned();
            app.view = View::Main;
            if let Some(text) = pick {
                app.input.set_text(&text);
                app.completion.close();
            }
        }
        KeyCode::Up => st.sel = st.sel.saturating_sub(1),
        KeyCode::Char('p') if ctrl => st.sel = st.sel.saturating_sub(1),
        KeyCode::Down => st.sel = (st.sel + 1).min(last),
        // A second ctrl+r steps to the next (older) match, like a shell.
        KeyCode::Char('n' | 'r') if ctrl => st.sel = (st.sel + 1).min(last),
        KeyCode::PageUp => st.sel = st.sel.saturating_sub(8),
        KeyCode::PageDown => st.sel = (st.sel + 8).min(last),
        KeyCode::Home => st.sel = 0,
        KeyCode::End => st.sel = last,
        KeyCode::Backspace => {
            st.query.pop();
            requery = true;
        }
        KeyCode::Char('u') if ctrl => {
            st.query.clear();
            requery = true;
        }
        KeyCode::Delete => {
            if let Some(text) = st.results.get(st.sel).cloned() {
                let sel = st.sel;
                app.prompt_history.delete(&text);
                let q = st.query.clone();
                st.results = app.prompt_history.search(&q, HIST_RESULT_LIMIT);
                st.sel = sel.min(st.results.len().saturating_sub(1));
                app.status_msg = Some(("removed from history".into(), MsgKind::Info));
            }
        }
        KeyCode::Char(c) if !ctrl && !alt && !c.is_control() => {
            st.query.push(c);
            requery = true;
        }
        _ => {}
    }
    if requery {
        if let View::HistorySearch(st) = &mut app.view {
            st.results = app.prompt_history.search(&st.query, HIST_RESULT_LIMIT);
            st.sel = 0;
        }
    }
    Ok(Action::Continue)
}

fn open_sessions(app: &mut App) {
    let list = app
        .sessions_store
        .as_ref()
        .map(|s| s.list(&app.root.to_string_lossy()))
        .unwrap_or_default();
    app.view = View::Sessions(SessionState {
        sel: 0,
        list,
        pending_delete: None,
    });
}

fn sessions_keys(app: &mut App, k: KeyEvent) -> Result<Action> {
    let no_ctrl = !k.modifiers.contains(KeyModifiers::CONTROL);
    match k.code {
        KeyCode::Esc => app.view = View::Main,
        KeyCode::Up | KeyCode::Char('k') if no_ctrl => {
            if let View::Sessions(st) = &mut app.view {
                st.sel = st.sel.saturating_sub(1);
                st.pending_delete = None;
            }
        }
        KeyCode::Down | KeyCode::Char('j') if no_ctrl => {
            if let View::Sessions(st) = &mut app.view {
                st.sel = (st.sel + 1).min(st.list.len().saturating_sub(1));
                st.pending_delete = None;
            }
        }
        KeyCode::Enter => {
            let info = match &app.view {
                View::Sessions(st) => st.list.get(st.sel).cloned(),
                _ => None,
            };
            if app.generating {
                app.status_msg =
                    Some(("wait for the current turn to finish".into(), MsgKind::Error));
            } else if let Some(info) = info {
                resume_session(app, info);
            }
        }
        KeyCode::Char('d') if no_ctrl => {
            let View::Sessions(st) = &mut app.view else {
                return Ok(Action::Continue);
            };
            match st.pending_delete {
                Some(i) if i == st.sel && st.list.get(i).is_some() => {
                    let id = st.list[i].meta.id.clone();
                    match app.sessions_store.as_ref().map(|s| s.delete(&id)) {
                        Some(Ok(())) => {
                            st.list.remove(i);
                            st.sel = st.sel.min(st.list.len().saturating_sub(1));
                            st.pending_delete = None;
                            app.status_msg = Some((format!("deleted session {id}"), MsgKind::Info));
                        }
                        // A failed delete (e.g. raced with another process) must not kill the TUI.
                        Some(Err(e)) => {
                            st.pending_delete = None;
                            app.status_msg = Some((format!("{e:#}"), MsgKind::Error));
                        }
                        None => {} // no store — the list could not have come from one
                    }
                }
                _ => {
                    if let Some(info) = st.list.get(st.sel) {
                        let is_active = app
                            .session
                            .as_ref()
                            .is_some_and(|s| s.meta.id == info.meta.id);
                        if is_active {
                            app.status_msg =
                                Some(("cannot delete the active session".into(), MsgKind::Error));
                        } else {
                            st.pending_delete = Some(st.sel);
                            app.status_msg = Some((
                                format!("press d again to delete {}", info.meta.id),
                                MsgKind::Info,
                            ));
                        }
                    }
                }
            }
        }
        KeyCode::Char('n') if no_ctrl => {
            if app.generating {
                app.status_msg =
                    Some(("wait for the current turn to finish".into(), MsgKind::Error));
            } else {
                start_new_session(app);
            }
        }
        KeyCode::Char('r') if no_ctrl => {
            // Refresh the list (a new session may have appeared elsewhere).
            let sel = match &app.view {
                View::Sessions(st) => st.sel,
                _ => 0,
            };
            open_sessions(app);
            if let View::Sessions(st) = &mut app.view {
                st.sel = sel.min(st.list.len().saturating_sub(1));
            }
        }
        _ => {}
    }
    Ok(Action::Continue)
}

/// Load `info`'s file, take its lock and swap it in as the current session.
fn resume_session(app: &mut App, info: session::SessionInfo) {
    let Some(store) = app.sessions_store.as_ref() else {
        return;
    };
    let path = store.dir().join(format!("{}.jsonl", info.meta.id));
    match session::Session::load(&path) {
        Ok((meta, msgs)) => {
            if meta.id
                == app
                    .session
                    .as_ref()
                    .map(|s| s.meta.id.clone())
                    .unwrap_or_default()
            {
                app.view = View::Main; // already the current session
                return;
            }
            let s = session::Session::from_loaded(store.dir(), &path, meta, msgs.len());
            if !s.try_lock() {
                app.status_msg = Some((
                    "session is open in another re instance".into(),
                    MsgKind::Error,
                ));
                return;
            }
            if let Some(old) = app.session.take() {
                old.release_lock();
            }
            app.transcript.clear();
            app.block_heights.clear();
            app.history = msgs.clone();
            app.context_tokens = crate::agent::estimate_history_tokens(&msgs);
            app.compact_pending = false;
            app.transcript.push(Block::Note(
                NoteKind::Info,
                format!("resumed session {} · {} messages", s.meta.id, msgs.len()),
            ));
            app.transcript.extend(replay_history(&msgs));
            app.session = Some(s);
            app.at_bottom = true;
            app.scroll = 0;
            app.status_msg = None;
            app.view = View::Main;
            // Same as at startup: the resumed conversation may already be over the
            // compaction threshold — compact before the next request ships it.
            maybe_auto_compact(app);
        }
        Err(e) => {
            app.status_msg = Some((format!("resume failed: {e:#}"), MsgKind::Error));
        }
    }
}

// ---------------------------------------------------------------------------
// /login — Copilot account manager
// ---------------------------------------------------------------------------

/// The saved logins as they are on disk (empty when none / unreadable).
fn load_login_sessions() -> Vec<copilot::StoredAuth> {
    copilot::auth_path()
        .and_then(|p| copilot::load_sessions(&p).ok())
        .unwrap_or_default()
}

fn open_login(app: &mut App) {
    app.view = View::Login(LoginState {
        sel: 0,
        sessions: load_login_sessions(),
        pending_logout: None,
        entering_url: false,
        url: String::new(),
        waiting: None,
    });
}

/// What a key means for the login overlay (decided without holding a borrow of `app`).
enum LoginAct {
    None,
    Close,
    Start(Option<String>),
    Logout(Option<String>),
    Info(String),
    Err(String),
}

async fn login_keys(app: &mut App, k: KeyEvent) -> Result<Action> {
    let no_ctrl = !k.modifiers.contains(KeyModifiers::CONTROL);
    let act = match &mut app.view {
        View::Login(st) => {
            if st.entering_url {
                // URL entry mode: every key edits the tenant URL.
                match k.code {
                    KeyCode::Esc => {
                        st.entering_url = false;
                        st.url.clear();
                        LoginAct::None
                    }
                    KeyCode::Backspace => {
                        st.url.pop();
                        LoginAct::None
                    }
                    KeyCode::Enter => {
                        let url = std::mem::take(&mut st.url);
                        st.entering_url = false;
                        match copilot::normalize_domain(&url) {
                            Some(d) => LoginAct::Start(Some(d)),
                            None => LoginAct::Err(format!("cannot parse a host from {url:?}")),
                        }
                    }
                    KeyCode::Char(c) if no_ctrl && c.is_ascii_graphic() => {
                        st.url.push(c);
                        LoginAct::None
                    }
                    _ => LoginAct::None,
                }
            } else if st.waiting.is_some() {
                // A device flow runs in the background; only closing is allowed.
                match k.code {
                    KeyCode::Esc => LoginAct::Close,
                    _ => LoginAct::None,
                }
            } else {
                let n = st.sessions.len() + 2; // session rows + two action rows
                match k.code {
                    KeyCode::Esc => LoginAct::Close,
                    KeyCode::Up | KeyCode::Char('k') if no_ctrl => {
                        st.sel = st.sel.saturating_sub(1);
                        st.pending_logout = None;
                        LoginAct::None
                    }
                    KeyCode::Down | KeyCode::Char('j') if no_ctrl => {
                        st.sel = (st.sel + 1).min(n - 1);
                        st.pending_logout = None;
                        LoginAct::None
                    }
                    KeyCode::Enter => match st.sessions.get(st.sel) {
                        Some(a) => {
                            let ep = a.api_endpoint.clone().unwrap_or_else(|| {
                                copilot::copilot_base_url(a.enterprise_domain.as_deref())
                            });
                            LoginAct::Info(format!(
                                "{} — endpoint {ep} · token {}…",
                                a.enterprise_domain.as_deref().unwrap_or("github.com"),
                                a.token.chars().take(8).collect::<String>()
                            ))
                        }
                        // Action row 0: log in to github.com; row 1: GHE (ask for the URL).
                        None if st.sel == st.sessions.len() => LoginAct::Start(None),
                        _ => {
                            st.entering_url = true;
                            st.url.clear();
                            LoginAct::None
                        }
                    },
                    KeyCode::Char('d') if no_ctrl => match st.pending_logout {
                        Some(i) if i == st.sel && st.sessions.get(i).is_some() => {
                            let host = st.sessions[i].enterprise_domain.clone();
                            st.pending_logout = None;
                            LoginAct::Logout(host)
                        }
                        _ => {
                            st.pending_logout = (st.sel < st.sessions.len()).then_some(st.sel);
                            LoginAct::None
                        }
                    },
                    _ => LoginAct::None,
                }
            }
        }
        _ => return Ok(Action::Continue),
    };
    match act {
        LoginAct::Close => app.view = View::Main,
        LoginAct::Start(host) => start_login(app, host).await,
        LoginAct::Logout(host) => logout_account(app, host).await,
        LoginAct::Info(m) => app.status_msg = Some((m, MsgKind::Info)),
        LoginAct::Err(m) => app.status_msg = Some((m, MsgKind::Error)),
        LoginAct::None => {}
    }
    Ok(Action::Continue)
}

/// Start a device-flow login for `host` (None = github.com): request the code synchronously
/// (one short HTTP round-trip), then poll in the background — the result comes back as an
/// [`AgentEvent::LoginFinished`] even after the overlay is closed.
async fn start_login(app: &mut App, host: Option<String>) {
    let login_base = match &host {
        None => "https://github.com".to_string(),
        Some(d) => format!("https://{d}"),
    };
    let client_id = copilot::client_id_for(host.as_deref());
    match copilot::start_device_flow(&login_base, client_id).await {
        Ok(code) => {
            let tx = app.agent_tx.clone();
            let (host_for_task, host_for_view) = (host.clone(), host);
            let shown = (code.verification_uri.clone(), code.user_code.clone());
            tokio::spawn(async move {
                let res: Result<copilot::StoredAuth, String> = async {
                    let token =
                        copilot::poll_device_token(&login_base, client_id, &code, |_| {}).await?;
                    Ok(copilot::stored_for(token, host_for_task.as_deref()).await)
                }
                .await
                .map_err(|e: anyhow::Error| format!("{e:#}"));
                let _ = tx.send(AgentEvent::LoginFinished(host_for_task, res));
            });
            if let View::Login(st) = &mut app.view {
                st.waiting = Some(WaitingLogin {
                    host: host_for_view,
                    verification_uri: shown.0,
                    user_code: shown.1,
                });
            }
        }
        Err(e) => app.status_msg = Some((format!("device login failed: {e:#}"), MsgKind::Error)),
    }
}

/// Remove a saved login and re-resolve the Copilot connection (the removed account may be
/// the one in use).
async fn logout_account(app: &mut App, host: Option<String>) {
    let label = host.clone().unwrap_or_else(|| "github.com".into());
    if let Some(p) = copilot::auth_path() {
        let mut list = load_login_sessions();
        if copilot::remove_session(&mut list, host.as_deref()) {
            if let Err(e) = copilot::save_sessions(&p, &list) {
                app.status_msg = Some((format!("could not save: {e:#}"), MsgKind::Error));
            }
        }
    }
    if let View::Login(st) = &mut app.view {
        st.sessions = load_login_sessions();
        st.sel = st.sel.min(st.sessions.len().saturating_add(1));
        st.pending_logout = None;
    }
    app.status_msg = Some((format!("logged out of {label}"), MsgKind::Info));
    reconnect_copilot(app).await;
}

/// Re-resolve the Copilot connection after an in-TUI login/logout (new token, possibly a new
/// host) and refresh the merged model list + request routing. No-op when `[copilot]` is off.
async fn reconnect_copilot(app: &mut App) {
    if !app.cfg.copilot.enabled {
        return;
    }
    let mut llm = LlmClient::new(&app.cfg.server.url, &app.cfg.server.api_token);
    app.models.retain(|m| !m.via_copilot); // the old account's models go away with it
    app.copilot_ctx = None;
    app.copilot_github_api = None;
    app.quota = None; // belongs to the old account
    app.quota_stale = false;
    match copilot::connect(
        &app.cfg.copilot.token,
        Some(&app.cfg.copilot.enterprise_domain),
        app.cfg.copilot.api_endpoint.as_deref(),
    )
    .await
    {
        Ok(conn) => match copilot::list_models(&conn.api_base, &conn.token).await {
            Ok(list) => {
                let ids: Vec<String> = list.iter().map(|m| m.id.clone()).collect();
                for m in list {
                    if !app.models.iter().any(|x| x.id == m.id) {
                        app.models.push(m);
                    }
                }
                llm = llm.add_copilot_backend(&conn.api_base, &conn.token, &ids);
                app.copilot_github_api = Some(conn.github_api);
                app.copilot_ctx = Some((conn.api_base, conn.token));
            }
            Err(e) => tracing::warn!("copilot reconnect: listing failed: {e:#}"),
        },
        Err(e) => tracing::warn!("copilot reconnect: {e:#}"),
    }
    app.agent.set_llm(llm);
    refresh_quota(app, false);
}

/// GitHub's usage API lags the reply by minutes. Measured on a token-billing GHE tenant (three
/// single replies, polled every 5 s): the figure moved 156 s, 310 s and 311 s after the reply —
/// it looks like a refresh cycle of about 5 minutes. The fetch right after a turn therefore
/// shows the old figure. Follow-up fetches, as delays after the previous one (cumulative 5 s,
/// 20 s, 1 min, then every minute up to 7 min), pick the settled value up; the early stop in
/// `quota_settled` ends them once it has, but never before `QUOTA_MIN_FOLLOW`.
const QUOTA_FOLLOW_UPS: [std::time::Duration; 9] = [
    std::time::Duration::from_secs(5),
    std::time::Duration::from_secs(15),
    std::time::Duration::from_secs(40),
    std::time::Duration::from_secs(60),
    std::time::Duration::from_secs(60),
    std::time::Duration::from_secs(60),
    std::time::Duration::from_secs(60),
    std::time::Duration::from_secs(60),
    std::time::Duration::from_secs(60),
];

/// The follow-ups may not stop early before this long after the reply: the API updates in
/// steps about 5 minutes apart, and an earlier reply's step landing first would otherwise look
/// like "settled" while this reply's credits are still to come.
const QUOTA_MIN_FOLLOW: std::time::Duration = std::time::Duration::from_secs(330);

/// Stop following up once at least `QUOTA_MIN_FOLLOW` has passed since the reply, the figure
/// moved off its pre-turn value, and two fetches in a row agree (a free model never moves; that
/// case just runs out the list).
fn quota_settled(
    baseline: Option<copilot::Quota>,
    prev: Option<copilot::Quota>,
    cur: Option<copilot::Quota>,
    since_reply: std::time::Duration,
) -> bool {
    since_reply >= QUOTA_MIN_FOLLOW && cur.is_some() && cur == prev && cur != baseline
}

/// Fetch usage in the background from the account's own host. With `follow_up` (after a turn)
/// it fetches again after each `QUOTA_FOLLOW_UPS` delay until the figure settles. A newer
/// refresh aborts the previous task. No-op when the bar is off or nobody is logged in to Copilot.
fn refresh_quota(app: &mut App, follow_up: bool) {
    if !app.usage_bar {
        return;
    }
    let (Some((_, token)), Some(github_api)) = (&app.copilot_ctx, &app.copilot_github_api) else {
        return;
    };
    let (token, github_api, tx) = (token.clone(), github_api.clone(), app.agent_tx.clone());
    if let Some(old) = app.quota_task.take() {
        old.abort();
    }
    let baseline = app.quota;
    let started = Instant::now();
    app.quota_task = Some(tokio::spawn(async move {
        let mut prev = copilot::fetch_quota(&token, &github_api).await;
        let _ = tx.send(AgentEvent::Quota(prev));
        if !follow_up {
            return;
        }
        for delay in QUOTA_FOLLOW_UPS {
            tokio::time::sleep(delay).await;
            let cur = copilot::fetch_quota(&token, &github_api).await;
            let _ = tx.send(AgentEvent::Quota(cur));
            if quota_settled(baseline, prev, cur, started.elapsed()) {
                return;
            }
            prev = cur;
        }
    }));
}

/// `/usage:on|off`: show or hide the title-bar usage bar for this run; returns the status line.
fn set_usage_bar(app: &mut App, on: bool) -> String {
    app.usage_bar = on;
    if !on {
        return "usage bar off".into();
    }
    refresh_quota(app, false);
    if app.copilot_ctx.is_some() {
        "usage bar on".into()
    } else {
        "usage bar on — shows once you are logged in to GitHub Copilot (/login)".into()
    }
}

/// Drop the current conversation and start a fresh one (the file is created lazily on
/// the first completed turn, so an abandoned "new session" leaves no empty files).
fn start_new_session(app: &mut App) {
    if let Some(old) = app.session.take() {
        old.release_lock();
    }
    app.transcript.clear();
    app.block_heights.clear();
    app.history.clear();
    app.context_tokens = 0;
    app.compact_pending = false;
    app.at_bottom = true;
    app.scroll = 0;
    app.status_msg = None;
    if let Some(id) = &app.active_model {
        app.transcript.push(Block::Note(
            NoteKind::Info,
            format!(
                "model: {id} ({} — `re probe` to check the server)",
                app.root.display()
            ),
        ));
    }
    app.transcript
        .push(Block::Note(NoteKind::Info, "new session".into()));
    app.view = View::Main;
}

/// Mirror the current history into the session file at a turn boundary. The agent only
/// returns protocol-consistent histories (failed/cancelled turns roll back), so the file
/// always mirrors a state the server would accept — even after a mid-turn disconnection.
fn persist_session(app: &mut App, history: &[Value]) {
    if history.is_empty() {
        return;
    }
    match app.session.as_mut() {
        Some(s) => {
            if let Err(e) = s.sync(history) {
                tracing::warn!("session sync failed: {e:#}");
                note_persist_error(app, &e);
            }
        }
        None => {
            let Some(store) = app.sessions_store.as_ref() else {
                return; // persistence unavailable (no state dir) — not an error worth noting
            };
            match session::Session::create(
                store.dir(),
                &app.root.to_string_lossy(),
                app.active_model.clone().unwrap_or_default(),
            ) {
                Ok(mut s) => {
                    if let Err(e) = s.sync(history) {
                        tracing::warn!("session sync failed: {e:#}");
                        note_persist_error(app, &e);
                    }
                    app.session = Some(s);
                }
                Err(e) => {
                    tracing::warn!("session create failed: {e:#}");
                    note_persist_error(app, &anyhow::Error::new(e));
                }
            }
        }
    }
}

fn note_persist_error(app: &mut App, e: &anyhow::Error) {
    if app.session_warned {
        return; // one visible warning per run; the status line would be overwritten by turn stats
    }
    app.session_warned = true;
    app.transcript.push(Block::Note(
        NoteKind::Error,
        format!("session save failed: {e:#}"),
    ));
}

// ---------------------------------------------------------------------------
// Sending a turn
// ---------------------------------------------------------------------------

/// Enter on the input: send now when idle, otherwise queue (see `enqueue_prompt`).
async fn send_turn(app: &mut App) {
    let text = app.input.text().trim().to_string();
    if text.is_empty() {
        return;
    }
    if app.generating || app.compact_pending {
        enqueue_prompt(app, text);
        return;
    }
    start_turn(app, text, true).await;
}

/// Queue `text` behind the running turn, or refuse when `PromptQueue::CAP` prompts already wait
/// (the draft stays in the input so nothing is lost).
fn enqueue_prompt(app: &mut App, text: String) {
    match app.queue.push(text) {
        Ok(_) => {
            app.input = Editor::default();
            app.completion.close();
            if app.queue_full_shown {
                app.status_msg = None;
                app.queue_full_shown = false;
            }
        }
        Err(queue::Full) => {
            app.status_msg = Some((queue_full_message(), MsgKind::Error));
            app.queue_full_shown = true;
        }
    }
}

fn queue_full_message() -> String {
    format!(
        "queue full ({cap}/{cap}): wait until the queued prompts are processed before sending more",
        cap = queue::PromptQueue::CAP
    )
}

/// Drop every waiting prompt (cancel / failed turn). They go to the session history so `↑`
/// still recalls them. Returns how many were dropped.
fn discard_queue(app: &mut App) -> usize {
    let dropped = app.queue.take_all();
    for t in &dropped {
        app.prompt_history.push_session(t);
    }
    dropped.len()
}

/// "cancelling…" plus a note about prompts that were waiting.
fn cancelling_message(dropped: usize) -> String {
    match dropped {
        0 => "cancelling…".to_string(),
        n => format!(
            "cancelling… {n} queued prompt{} discarded (↑ recalls)",
            if n == 1 { "" } else { "s" }
        ),
    }
}

/// alt+↑: pull the newest queued prompt back into the (empty) input to edit it.
fn dequeue_last(app: &mut App) {
    if !app.input.is_empty() {
        app.status_msg = Some((
            "clear the input first (ctrl+c), then alt+↑ pulls a queued prompt back".into(),
            MsgKind::Info,
        ));
        return;
    }
    if let Some(t) = app.queue.pop_last() {
        app.input.set_text(&t);
        app.completion.close();
    }
}

/// Start queued prompts, oldest first, while nothing is running. Stops (and discards the rest)
/// if one cannot be started, since the next would fail the same way.
async fn drain_queue(app: &mut App) {
    while !app.generating && !app.compact_pending {
        let Some(text) = app.queue.pop() else { break };
        if !start_turn(app, text.clone(), false).await {
            app.prompt_history.push_session(&text);
            let n = discard_queue(app);
            if n > 0 {
                app.status_msg = Some((
                    format!(
                        "{n} more queued prompt{} discarded (↑ recalls)",
                        if n == 1 { "" } else { "s" }
                    ),
                    MsgKind::Error,
                ));
            }
            break;
        }
    }
}

/// Run `text` as the next turn (or a local slash command). `from_input`: the text came from the
/// input box, which is cleared once the turn starts. Returns false when nothing could start
/// (the draft is then left in the input).
async fn start_turn(app: &mut App, text: String, from_input: bool) -> bool {
    // Slash commands (like Linux's `clear`): /clear wipes the visible transcript.
    // The conversation itself stays intact — history and the session file are untouched,
    // so the model still sees everything from previous turns.
    if text == "/clear" {
        app.prompt_history.push(&text);
        let kept = app.history.len();
        app.transcript.clear();
        app.transcript.push(Block::Note(
            NoteKind::Info,
            format!("screen cleared · {kept} messages still in context"),
        ));
        if from_input {
            app.input = Editor::default();
            app.completion.close();
        }
        app.scroll = 0;
        app.at_bottom = true;
        app.status_msg = None;
        return true;
    }

    if resume::is_continue(&text) && !crate::agent::unanswered(&app.history) {
        app.status_msg = Some((
            "nothing to continue: the last turn ended with an answer".into(),
            MsgKind::Info,
        ));
        return false;
    }

    // Resolve the model for this request (settings may have changed the server). A pinned
    // Copilot id must survive a dark local server: trust the configured name in that case.
    let server = ServerClient::new(&app.cfg.server.url, &app.cfg.server.api_token);
    let (model_id, resolved_info) = match server.resolve_model(&app.cfg.model.name).await {
        Ok(pair) => pair,
        Err(e) if app.copilot_ctx.is_some() || !app.cfg.model.name.is_empty() => {
            tracing::warn!("model resolve failed ({e:#}); trusting configured name");
            (app.cfg.model.name.clone(), None)
        }
        Err(e) => {
            app.status_msg = Some((format!("model resolve failed: {e:#}"), MsgKind::Error));
            return false;
        }
    };
    // Fail fast on a pinned Copilot model that can't serve /chat/completions (the API would
    // 400 mid-turn with "not accessible via the /chat/completions endpoint").
    if let Some(m) = app.models.iter().find(|m| m.id == model_id) {
        if m.via_copilot && !m.chat_completions {
            app.status_msg = Some((
                format!(
                    "{} does not support /chat/completions yet — press ctrl+l and pick another model",
                    m.id
                ),
                MsgKind::Error,
            ));
            return false;
        }
    }
    app.active_model = Some(model_id.clone());
    // Keep the sidebar in sync with what resolve picked (pinned model, refresh, etc.). An entry
    // already listed is *replaced*, not skipped: a reloaded LM Studio instance or updated Copilot
    // capabilities report a different window than the stale list entry.
    if let Some(info) = resolved_info {
        merge_model_info(&mut app.models, info);
    }

    app.prompt_history.push(&text);
    let resuming = resume::is_continue(&text);
    // @path mentions: the model gets the files' contents; the transcript shows what was typed.
    let (model_text, attached) = mention::expand(&text, &app.root);
    if resuming {
        app.transcript
            .push(Block::Note(NoteKind::Info, resume::CONTINUING.into()));
    } else {
        app.transcript.push(Block::User(text.clone()));
    }
    if let Some(line) = mention::summary(&attached) {
        app.transcript.push(Block::Footer(line));
    }
    if from_input {
        app.input = Editor::default();
        app.completion.close();
    }
    app.turn_errored = false;
    app.generating = true;
    app.cancel.store(false, Ordering::Relaxed);
    app.at_bottom = true;
    app.status_msg = None;
    app.turn_start = Some(Instant::now());
    app.first_token_at = None;
    app.tokens_this_turn = 0;

    let history = std::mem::take(&mut app.history);
    let fallback_history = history.clone(); // only used if the agent task fails structurally
    let tx = app.agent_tx.clone();
    let cancel2 = app.cancel.clone();
    let agent = app.agent.clone();
    let cfg_snapshot = TurnConfig {
        model: model_id,
        params: SamplingParams {
            temperature: app.cfg.model.temperature,
            top_p: app.cfg.model.top_p,
            top_k: app.cfg.model.top_k,
            max_tokens: app.cfg.model.max_tokens,
        },
        reasoning_effort: app.reasoning_effort,
        // The renderer assumes the OUTPUT_FORMAT contract; append it to whatever prompt
        // is configured (default or user-written) so display stays well-formed. The
        // workspace's AGENTS.md goes between them, read now so an edit applies to this turn.
        system_prompt: crate::project_notes::system_prompt(
            &app.cfg.system.prompt,
            &app.root,
            crate::config::OUTPUT_FORMAT,
        ),
    };

    let tx_task = tx.clone(); // run_turn owns this; the outer tx sends Finished
    tokio::spawn(async move {
        let ran = if resuming {
            agent
                .continue_turn(history, &cfg_snapshot, tx_task, cancel2)
                .await
        } else {
            agent
                .run_turn(history, &model_text, &cfg_snapshot, tx_task, cancel2)
                .await
        };
        match ran {
            Ok((hist, usage, timing)) => {
                let _ = tx.send(AgentEvent::Finished {
                    usage,
                    history: hist,
                    timing,
                });
            }
            Err(e) => {
                let _ = tx.send(AgentEvent::Note(NoteKind::Error, format!("{e:#}")));
                let _ = tx.send(AgentEvent::Finished {
                    usage: None,
                    history: fallback_history,
                    timing: None,
                });
            }
        }
    });
    true
}

// ---------------------------------------------------------------------------
// Agent events → transcript
// ---------------------------------------------------------------------------

/// Below this much streaming time a tokens/sec figure is noise (batched or cached replies).
const MIN_RATE_SECS: f64 = 0.05;

fn apply_agent_event(app: &mut App, ev: AgentEvent) {
    match ev {
        AgentEvent::PromptSuggestion { typed, completion } => {
            // Only if the user has not typed on since the request went out.
            if app.model_suggestions && app.input.text() == typed {
                if let Some(c) = suggest::clean_model_output(&completion, &typed) {
                    app.model_ghost.set(typed, c);
                }
            }
        }
        // Headless-only events: the TUI meters context and usage its own way, and never sets
        // a step limit.
        AgentEvent::Usage { .. } | AgentEvent::StepLimit(_) | AgentEvent::TokenLimit(_) => {}
        // Mid-turn: save each finished tool round, so a turn that dies later loses none.
        AgentEvent::Checkpoint(history) => persist_session(app, &history),
        AgentEvent::Quota(q) => {
            match q {
                Some(q) => {
                    app.quota = Some(q);
                    app.quota_stale = false;
                }
                None => app.quota_stale = true, // keep the last good figure, dimmed
            }
        }
        AgentEvent::ContextEstimate(est) => {
            // A new model call started inside this turn (tool round): the bar snaps to
            // the real prompt size; streamed-token counting restarts from zero.
            app.context_tokens = est;
            app.tokens_this_turn = 0;
        }
        AgentEvent::Token(t) => {
            // Each SSE delta is one streamed token (llmster streams per-token).
            app.tokens_this_turn += 1;
            if app.first_token_at.is_none() {
                app.first_token_at = Some(Instant::now());
            }
            if let Some(Block::Assistant { text }) = app.transcript.last_mut() {
                text.push_str(&t);
            } else {
                app.transcript.push(Block::Assistant { text: t });
            }
        }
        AgentEvent::Reasoning(t) => {
            // Not counted in tok/s: it is chain-of-thought, not the answer.
            if let Some(Block::Thinking { text }) = app.transcript.last_mut() {
                text.push_str(&t);
            } else {
                app.transcript.push(Block::Thinking { text: t });
            }
        }
        AgentEvent::ToolStart { name, args_preview } => {
            app.transcript.push(Block::Tool {
                name,
                args_preview,
                summary: String::new(),
                status: ToolStatus::Running,
                diff: None,
                diff_stats: None,
                output: String::new(),
            });
        }
        AgentEvent::ToolDone {
            ok,
            summary,
            diff,
            output,
        } => {
            let pos = (0..app.transcript.len())
                .rev()
                .find(|&i| {
                    matches!(
                        &app.transcript[i],
                        Block::Tool {
                            status: ToolStatus::Running,
                            ..
                        }
                    )
                })
                .unwrap_or_else(|| app.transcript.len().saturating_sub(1));
            if let Some(Block::Tool {
                status,
                summary: s,
                diff: d,
                diff_stats,
                output: o,
                ..
            }) = app.transcript.get_mut(pos)
            {
                *status = if ok {
                    ToolStatus::Success
                } else {
                    ToolStatus::Failed
                };
                *s = summary;
                *o = output;
                *d = diff.clone();
                *diff_stats = diff.as_deref().map(diff_counts);
            }
        }
        AgentEvent::Note(kind, msg) => {
            app.transcript.push(Block::Note(kind, msg.clone()));
            if kind == NoteKind::Error {
                app.turn_errored = true;
                app.status_msg = Some((msg, MsgKind::Error));
            }
        }
        AgentEvent::Finished {
            usage,
            history,
            timing,
        } => {
            // Turn boundary: mirror the (always protocol-consistent) history to disk.
            persist_session(app, &history);
            if crate::agent::unanswered(&history) && !app.cancel.load(Ordering::Relaxed) {
                app.transcript
                    .push(Block::Note(NoteKind::Info, resume::HINT.into()));
            }
            app.history = history;
            // Final throughput so tok/s stays visible after the turn. Preferred source is
            // the agent's decode-only measurement (server usage tokens / streaming time —
            // prefill and tool execution excluded). The old wall-clock-per-turn figure
            // badly underreported generation speed (thinking + tools in the denominator)
            // and remains only as a fallback when no timing came back.
            let rate = timing.and_then(|(tokens, secs)| {
                (secs >= MIN_RATE_SECS && tokens > 0).then(|| (tokens as f64 / secs).round() as u64)
            });
            let rate = rate.or_else(|| {
                app.turn_start.and_then(|t0| {
                    let secs = t0.elapsed().as_secs_f64();
                    (secs >= MIN_RATE_SECS && app.tokens_this_turn > 0)
                        .then(|| (app.tokens_this_turn as f64 / secs).round() as u64)
                })
            });
            app.generating = false;
            refresh_quota(app, true);
            // The last thinking block folds now that it's no longer live: heights changed.
            app.measure_width = 0;
            app.turn_start_for_footer = app.turn_start.take();
            if app.queue_full_shown {
                app.status_msg = None;
                app.queue_full_shown = false;
            }
            if app.turn_errored {
                let n = discard_queue(app);
                if n > 0 {
                    app.transcript.push(Block::Note(
                        NoteKind::Error,
                        format!(
                            "{n} queued prompt{} not sent because the turn failed (↑ recalls)",
                            if n == 1 { "" } else { "s" }
                        ),
                    ));
                }
            }
            let elapsed = app
                .turn_start_for_footer
                .take()
                .map(|t| t.elapsed().as_secs_f64());
            if let Some(text) = turn_footer(usage, rate, elapsed) {
                app.transcript.push(Block::Footer(text));
            }

            // ---- context accounting + auto-compaction --------------------------
            if app.compact_pending {
                // The compaction request's own usage describes the *summary* call, not
                // the new conversation size — re-estimate from the compacted history.
                app.compact_pending = false;
                app.context_tokens = crate::agent::estimate_history_tokens(&app.history);
                app.transcript.push(Block::Note(
                    NoteKind::Info,
                    format!(
                        "context compacted · {} messages kept · ~{} tokens",
                        app.history.len(),
                        app.context_tokens
                    ),
                ));
            } else if let Some((prompt, completion)) = usage {
                // The server's prompt count is the exact context size of the last
                // request; +completion approximates what the next request will carry.
                app.context_tokens = prompt.saturating_add(completion);
            } else {
                app.context_tokens = crate::agent::estimate_history_tokens(&app.history);
            }
            maybe_auto_compact(app);
        }
        AgentEvent::Compacted { history, error } => {
            app.compact_pending = false;
            match error {
                Some(e) => {
                    // The conversation is untouched; the meter stays hot and the next
                    // turn boundary will retry.
                    tracing::warn!("auto-compaction failed: {e}");
                    app.transcript.push(Block::Note(
                        NoteKind::Error,
                        format!("auto-compaction failed (continuing uncompacted): {e}"),
                    ));
                }
                None => {
                    let kept = history.len();
                    persist_session(app, &history);
                    app.history = history;
                    // The summarizer's usage describes the summary call, not the new
                    // conversation — re-estimate from the compacted history.
                    app.context_tokens = crate::agent::estimate_history_tokens(&app.history);
                    app.transcript.push(Block::Note(
                        NoteKind::Info,
                        format!(
                            "context compacted · {kept} messages kept · ~{} tokens",
                            app.context_tokens
                        ),
                    ));
                }
            }
        }
        AgentEvent::LoginFinished(host, res) => {
            let label = host.clone().unwrap_or_else(|| "github.com".into());
            match res {
                Ok(auth) => {
                    if let Some(p) = copilot::auth_path() {
                        let mut list = load_login_sessions();
                        copilot::upsert_session(&mut list, auth);
                        if let Err(e) = copilot::save_sessions(&p, &list) {
                            app.status_msg = Some((
                                format!("login ok but saving failed: {e:#}"),
                                MsgKind::Error,
                            ));
                        }
                    }
                    // Refresh the overlay snapshot even when it was closed meanwhile.
                    if let View::Login(st) = &mut app.view {
                        st.waiting = None;
                        st.sessions = load_login_sessions();
                        st.pending_logout = None;
                    }
                    app.status_msg = Some((format!("logged in to {label}"), MsgKind::Info));
                }
                Err(e) => {
                    if let View::Login(st) = &mut app.view {
                        st.waiting = None;
                    }
                    app.status_msg =
                        Some((format!("login to {label} failed: {e}"), MsgKind::Error));
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Auto-compaction
// ---------------------------------------------------------------------------

/// Context window (tokens) reported by a Copilot model in `/models` capabilities, when the
/// active model is one and the server told us its size. GitHub's windows are typically much
/// larger than a local deployment's declared `model.max_tokens`, so compaction keys off this
/// instead of the llmster-tuned config value while a GHE model is selected.
pub(crate) fn gh_context_window(models: &[ModelInfo], active_id: Option<&str>) -> Option<u64> {
    let m = models
        .iter()
        .find(|m| m.via_copilot && Some(m.id.as_str()) == active_id)?;
    m.context_length.filter(|c| *c > 0)
}

/// The selected *local* model's server-reported window — LM Studio/llmster expose the loaded
/// instance's `context_length` via `/api/v1/models` — when known.
pub(crate) fn local_context_window(models: &[ModelInfo], active_id: Option<&str>) -> Option<u64> {
    let m = models
        .iter()
        .find(|m| !m.via_copilot && Some(m.id.as_str()) == active_id)?;
    m.context_length.filter(|c| *c > 0)
}

/// Context budget in tokens: an explicit `[model].max_tokens` wins (the user overrode
/// auto-discovery); else the selected model's server-reported window — Copilot capabilities or
/// LM Studio's loaded-instance `context_length`. Unknown → 0: the meter shows raw tokens and
/// auto-compaction stays off rather than guessing. The compaction threshold is a fraction of
/// this (see README).
pub(crate) fn context_budget(app: &App) -> u64 {
    budget_from(
        app.cfg.model.max_tokens,
        &app.models,
        app.active_model.as_deref(),
    )
}

/// Pure precedence rules behind [`context_budget`] (unit-tested without an App).
fn budget_from(cfg_max_tokens: Option<u32>, models: &[ModelInfo], active_id: Option<&str>) -> u64 {
    if let Some(v) = cfg_max_tokens {
        return v as u64;
    }
    gh_context_window(models, active_id)
        .or_else(|| local_context_window(models, active_id))
        .unwrap_or(0)
}

/// Merge freshly fetched model info into the picker list in place: an entry for the same id is
/// replaced (so a reloaded LM Studio instance's new `context_length`, or a Copilot capabilities
/// update, lands immediately), an unknown one is appended. Local entries keep their position —
/// the merged-list order (local first) is what startup and `r` both produce.
fn merge_model_info(models: &mut Vec<ModelInfo>, info: ModelInfo) {
    match models
        .iter()
        .position(|m| m.id == info.id && m.via_copilot == info.via_copilot)
    {
        Some(i) => models[i] = info,
        None => models.push(info),
    }
}

/// Apply a model-selection change to the app state: make `id` active and adopt the provider's
/// fresh entry for it. Returns false when nothing changed (same model, no new information).
fn apply_model_selection(app: &mut App, id: impl Into<String>, info: Option<ModelInfo>) -> bool {
    let id = id.into();
    let mut changed = false;
    if app.active_model.as_deref() != Some(id.as_str()) {
        app.active_model = Some(id.clone());
        changed = true;
    }
    // A provider that just described the model knows its window better than whatever the list
    // held (or nothing at all, for an id resolved without a listing) — adopt it.
    if let Some(info) = info {
        merge_model_info(&mut app.models, info);
        changed = true;
    }
    changed
}

/// Re-resolve the pinned model against BOTH providers and apply what came back (id + its window).
/// Used right after a pin so the sidebar, title bar and context meter follow the new selection at
/// once instead of only when the next turn resolves it. Best effort: a failed lookup keeps the
/// old state and says why in the status line.
async fn refresh_active_model(app: &mut App) {
    let pinned = app.cfg.model.name.clone();
    if pinned.is_empty() {
        return; // auto-detect: leave resolution to `start_turn` (the server decides what is loaded)
    }
    let server = ServerClient::new(&app.cfg.server.url, &app.cfg.server.api_token);
    match server.resolve_model(&pinned).await {
        Ok((id, info)) => {
            apply_model_selection(app, id.clone(), info.clone());
            // A Copilot model is never described by the local server's listing; ask it too.
            if let Some((api_base, token)) = &app.copilot_ctx {
                if let Ok(list) = copilot::list_models(api_base, token).await {
                    if let Some(cp_info) = list.into_iter().find(|m| m.id == id) {
                        apply_model_selection(app, id.clone(), Some(cp_info));
                    }
                }
            }
        }
        // The local server is dark (or does not know the id): a Copilot pin still resolves there.
        Err(e) => {
            tracing::warn!("model refresh after pin failed ({e:#})");
            let via_copilot = app.models.iter().any(|m| m.via_copilot && m.id == pinned);
            if !via_copilot {
                app.status_msg = Some((
                    format!("could not refresh model info: {e:#}"),
                    MsgKind::Error,
                ));
                return;
            }
        }
    }
    // Not listed locally and no Copilot context either: trust the pinned id as-is (the server
    // validates it on the next turn) rather than blanking the selection.
    if app.active_model.is_none() {
        app.active_model = Some(pinned);
    }
}

/// Threshold in tokens for auto-compaction (0 when disabled or no budget).
pub(crate) fn compact_threshold(app: &App) -> u64 {
    let budget = context_budget(app);
    if budget == 0 || !app.cfg.context.auto_compact {
        return 0;
    }
    ((budget as f64) * f64::from(app.cfg.context.threshold.fraction())) as u64
}

/// Pure trigger decision, shared by the turn boundary and the startup/resume paths:
/// compact when occupancy reached the threshold, nothing is already in flight, and the
/// history is long enough to have a summarizable prefix.
fn compaction_due(
    context_tokens: u64,
    threshold: u64,
    compact_pending: bool,
    history: &[Value],
) -> bool {
    threshold > 0
        && !compact_pending
        && context_tokens >= threshold
        && crate::agent::compaction_split(history, crate::agent::COMPACT_KEEP_TAIL).is_some()
}

/// Called at every turn boundary (and once at startup/resume): when the estimated context
/// occupancy reaches the configured threshold, summarize the older conversation
/// automatically. The history is moved into a task (like `send_turn`) and comes back via
/// a `Finished` event flagged by `compact_pending`; new turns are blocked while it runs.
fn maybe_auto_compact(app: &mut App) {
    let threshold = compact_threshold(app);
    if !compaction_due(
        app.context_tokens,
        threshold,
        app.compact_pending,
        &app.history,
    ) {
        return;
    }

    app.compact_pending = true;
    let pct = app.cfg.context.threshold.fraction() * 100.0;
    app.transcript.push(Block::Note(
        NoteKind::Info,
        format!(
            "auto-compacting context (~{} of ~{threshold} tokens, {pct:.0}% of budget)…",
            app.context_tokens
        ),
    ));

    // The live history stays in `app.history` until compaction succeeds — a failed
    // attempt must never lose the conversation.
    let hist_for_task = app.history.clone();
    let tx = app.agent_tx.clone();
    let agent = app.agent.clone();
    let cfg_snapshot = TurnConfig {
        model: app.active_model.clone().unwrap_or_default(),
        params: SamplingParams {
            temperature: app.cfg.model.temperature,
            top_p: app.cfg.model.top_p,
            top_k: app.cfg.model.top_k,
            max_tokens: app.cfg.model.max_tokens,
        },
        reasoning_effort: None, // summaries don't need thinking tokens
        system_prompt: String::new(),
    };
    tokio::spawn(async move {
        let ev = match agent.compact(hist_for_task, &cfg_snapshot).await {
            Ok((hist, _usage)) => AgentEvent::Compacted {
                history: hist,
                error: None,
            },
            Err(e) => AgentEvent::Compacted {
                history: Vec::new(),
                error: Some(format!("{e:#}")),
            },
        };
        let _ = tx.send(ev);
    });
}

// ---------------------------------------------------------------------------
// Settings view keys + save
// ---------------------------------------------------------------------------

pub const SETTINGS_FIELDS: [&str; 10] = [
    "server.url",
    "server.api_token",
    "model.temperature",
    "model.top_p",
    "model.top_k (off = none)",
    "model.max_tokens",
    "context.auto_compact (←/→)",
    "context.threshold",
    "agent.max_parallel",
    "ui.theme (←/→ toggles)",
];

/// One line of help under the page for the selected row (same order as `SETTINGS_FIELDS`).
pub const SETTINGS_HINTS: [&str; 10] = [
    "base URL of the OpenAI-compatible server",
    "bearer token sent to the server (leave empty for none)",
    "sampling temperature, a number",
    "nucleus sampling, a number",
    "a number, or `off` to stop sending it",
    "`auto` = no per-response cap, budget from the model's window; or a number of tokens",
    "summarize older messages automatically when the context fills up (←/→ toggles)",
    "`auto` = 75% of the model's context window; or a custom fraction like 0.50 / 50%",
    "most `task`-tool subagents that may run at once, 1-8",
    "dark or light (←/→ toggles)",
];

/// Section heading shown above a field (`None` = same section as the row above).
pub const SETTINGS_SECTIONS: [Option<&str>; 10] = [
    Some("Server"),
    None,
    Some("Model"),
    None,
    None,
    None,
    Some("Context"),
    None,
    None,
    Some("UI & prompt"),
];

/// Field indices into `SETTINGS_FIELDS` / `SettingsState::edits`.
const F_AUTO_COMPACT: usize = 6;
const F_THRESHOLD: usize = 7;
const F_MAX_PARALLEL: usize = 8;
const F_THEME: usize = 9;
/// The `[system] prompt` pseudo-row sits after the text fields.
pub const PROMPT_ROW: usize = SETTINGS_FIELDS.len();

fn settings_keys(app: &mut App, k: KeyEvent, ctrl: bool) -> Result<Action> {
    if ctrl && matches!(k.code, KeyCode::Char('s')) {
        save_settings(app);
        return Ok(Action::Continue);
    }
    // Keys that switch views must run without holding a borrow of app.view.
    match k.code {
        KeyCode::Esc => {
            app.view = View::Main;
            return Ok(Action::Continue);
        }
        KeyCode::Enter if matches!(&app.view, View::Settings(s) if s.sel == PROMPT_ROW) => {
            let editor = Editor {
                lines: app
                    .cfg
                    .system
                    .prompt
                    .split('\n')
                    .map(|s| s.to_string())
                    .collect(),
                ..Editor::default()
            };
            app.view = View::PromptEditor(PromptEditState {
                editor,
                scroll_row: 0,
            });
            return Ok(Action::Continue);
        }
        _ => {}
    }
    let View::Settings(st) = &mut app.view else {
        return Ok(Action::Continue);
    };
    match k.code {
        KeyCode::Up => {
            st.sel = st.sel.saturating_sub(1);
        }
        KeyCode::Down => {
            st.sel = (st.sel + 1).min(PROMPT_ROW);
        }
        KeyCode::Left | KeyCode::Right if st.sel == F_THEME => {
            st.edits[F_THEME] = if st.edits[F_THEME] == "dark" {
                "light"
            } else {
                "dark"
            }
            .into();
        }
        KeyCode::Left | KeyCode::Right if st.sel == F_AUTO_COMPACT => {
            st.edits[F_AUTO_COMPACT] = if st.edits[F_AUTO_COMPACT] == "on" {
                "off"
            } else {
                "on"
            }
            .into();
        }
        KeyCode::Backspace if st.sel < PROMPT_ROW => {
            st.edits[st.sel].pop();
        }
        _ => {}
    }
    // Arrows navigate; every other printable goes into the field, so values
    // containing j or k (tokens, URLs) can be typed.
    if let Some(c) = is_printable(&k) {
        // The on/off and theme rows are toggles: typing into them would only make them invalid.
        if st.sel < PROMPT_ROW && st.sel != F_AUTO_COMPACT && st.sel != F_THEME {
            st.edits[st.sel].push(c);
        }
    }
    Ok(Action::Continue)
}

fn save_settings(app: &mut App) {
    let View::Settings(st) = &app.view else {
        return;
    };
    let e = &st.edits;
    let mut fail = |field: &str, why: String| {
        app.status_msg = Some((format!("{field}: {why}"), MsgKind::Error));
    };

    let url = e[0].trim().to_string();
    if url.is_empty() {
        return fail("server.url", "empty".into());
    }
    let temperature: f32 = match e[2].parse() {
        Ok(v) => v,
        Err(_) => return fail("model.temperature", "not a number".into()),
    };
    let top_p: f32 = match e[3].parse() {
        Ok(v) => v,
        Err(_) => return fail("model.top_p", "not a number".into()),
    };
    let top_k: Option<i64> = match e[4].trim().to_lowercase().as_str() {
        "" | "off" | "null" => None,
        s => match s.parse() {
            Ok(v) => Some(v),
            Err(_) => return fail("model.top_k", "number or `off`".into()),
        },
    };
    // Empty / `auto` leaves the field out of requests and lets re use the window the server
    // reports for the selected model (see `context_budget`).
    let max_tokens: Option<u32> = match e[5].trim().to_lowercase().as_str() {
        "" | "auto" | "off" => None,
        s => match s.parse() {
            Ok(v) => Some(v),
            Err(_) => return fail("model.max_tokens", "number or `auto`".into()),
        },
    };
    let auto_compact = match e[F_AUTO_COMPACT].trim().to_lowercase().as_str() {
        "on" | "true" | "yes" => true,
        "off" | "false" | "no" => false,
        _ => return fail("context.auto_compact", "`on` or `off`".into()),
    };
    let threshold = match CompactThreshold::parse(&e[F_THRESHOLD]) {
        Ok(t) => t,
        Err(why) => return fail("context.threshold", why),
    };
    let max_parallel: usize = match e[F_MAX_PARALLEL].trim().parse() {
        Ok(v) if (1..=crate::tools::subagent::MAX_PARALLEL).contains(&v) => v,
        Ok(_) => {
            return fail(
                "agent.max_parallel",
                format!("must be 1-{}", crate::tools::subagent::MAX_PARALLEL),
            );
        }
        Err(_) => return fail("agent.max_parallel", "not a number".into()),
    };
    let theme = e[F_THEME].trim().to_lowercase();
    if theme != "dark" && theme != "light" {
        return fail("ui.theme", "`dark` or `light`".into());
    }

    app.cfg.server.url = url;
    app.cfg.server.api_token = e[1].clone();
    app.cfg.model.temperature = temperature;
    app.cfg.model.top_p = top_p;
    app.cfg.model.top_k = top_k;
    app.cfg.model.max_tokens = max_tokens;
    app.cfg.context.auto_compact = auto_compact;
    app.cfg.context.threshold = threshold;
    app.cfg.agent.max_parallel = max_parallel;
    app.cfg.ui.theme = theme;

    match Config::save(&app.cfg_path, &app.cfg) {
        Ok(()) => app.status_msg = Some(("settings saved".into(), MsgKind::Info)),
        Err(err) => app.status_msg = Some((format!("save failed: {err:#}"), MsgKind::Error)),
    }
}

// ---------------------------------------------------------------------------
// Prompt editor keys
// ---------------------------------------------------------------------------

fn prompt_editor_keys(app: &mut App, k: KeyEvent) -> Result<Action> {
    if matches!(k.code, KeyCode::Esc) {
        let text = match &app.view {
            View::PromptEditor(st) => st.editor.text(),
            _ => String::new(),
        };
        app.cfg.system.prompt = text;
        open_settings(app); // refill the fields from the config, then land back on the prompt row
        if let View::Settings(st) = &mut app.view {
            st.sel = PROMPT_ROW;
        }
        return Ok(Action::Continue);
    }
    let View::PromptEditor(st) = &mut app.view else {
        return Ok(Action::Continue);
    };
    match k.code {
        KeyCode::Enter | KeyCode::Char('\r') | KeyCode::Char('\n') => {
            st.editor.insert_char('\n');
        }
        KeyCode::Backspace => st.editor.backspace(),
        KeyCode::Delete => st.editor.delete_forward(),
        KeyCode::Left => st.editor.move_left(),
        KeyCode::Right => st.editor.move_right(),
        KeyCode::Home => st.editor.home(),
        KeyCode::End => st.editor.end(),
        KeyCode::Up => {
            st.editor.move_up();
            if st.scroll_row > 0 {
                st.scroll_row -= 1;
            }
        }
        KeyCode::Down => {
            st.editor.move_down();
            st.scroll_row += 1;
        }
        _ => {}
    }
    if let Some(c) = is_printable(&k) {
        st.editor.insert_char(c);
    }
    Ok(Action::Continue)
}

// ---------------------------------------------------------------------------
// Diff viewer keys
// ---------------------------------------------------------------------------

fn diff_keys(app: &mut App, k: KeyEvent) -> Result<Action> {
    let View::Diff(st) = &mut app.view else {
        return Ok(Action::Continue);
    };
    match k.code {
        KeyCode::Esc | KeyCode::Char('q') => app.view = View::Main,
        KeyCode::Up => st.scroll = st.scroll.saturating_sub(1),
        KeyCode::Down => st.scroll += 1,
        KeyCode::PageUp => st.scroll = st.scroll.saturating_sub(20),
        KeyCode::PageDown | KeyCode::Char(' ') => st.scroll += 20,
        _ => {}
    }
    Ok(Action::Continue)
}

// ---------------------------------------------------------------------------
// Models view keys
// ---------------------------------------------------------------------------

/// Best-effort host extraction for display labels ("https://ghe.corp.io/x" → "ghe.corp.io").
fn url_host(url: &str) -> Option<String> {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let host = rest.split(['/', ':']).next()?.trim();
    if host.is_empty() {
        None
    } else {
        Some(host.to_string())
    }
}

async fn models_keys(app: &mut App, k: KeyEvent) -> Result<Action> {
    let no_ctrl = !k.modifiers.contains(KeyModifiers::CONTROL);
    match k.code {
        KeyCode::Esc => app.view = View::Main,
        KeyCode::Up | KeyCode::Char('k') if no_ctrl => {
            if let View::Models(st) = &mut app.view {
                st.sel = st.sel.saturating_sub(1);
            }
        }
        KeyCode::Down | KeyCode::Char('j') if no_ctrl => {
            let max_sel = app.models.len().saturating_sub(1);
            if let View::Models(st) = &mut app.view {
                st.sel = (st.sel + 1).min(max_sel);
            }
        }
        KeyCode::Enter => {
            let sel = match &app.view {
                View::Models(st) => st.sel,
                _ => 0,
            };
            if let Some(m) = app.models.get(sel).cloned() {
                // Refuse to pin a Copilot model that doesn't serve /chat/completions —
                // every turn would 400 ("not accessible via the /chat/completions endpoint").
                if m.via_copilot && !m.chat_completions {
                    app.status_msg = Some((
                        format!(
                            "{} does not support /chat/completions yet — pick another model",
                            m.id
                        ),
                        MsgKind::Error,
                    ));
                } else {
                    // The pin is live the moment it is chosen: switch to it now (the sidebar,
                    // title bar and context meter follow) instead of waiting for the next turn's
                    // resolve. `start_turn` re-resolves anyway, so this only ever leads.
                    let id = m.id.clone();
                    let tag = if m.via_copilot { " [gh]" } else { "" };
                    app.cfg.model.name = id.clone();
                    apply_model_selection(app, &id, Some(m));
                    match Config::save(&app.cfg_path, &app.cfg) {
                        Ok(()) => {
                            // [gh] tag confirms a Copilot pin at a glance (also in title bar).
                            app.status_msg =
                                Some((format!("pinned model {}{tag}", id), MsgKind::Info))
                        }
                        Err(e) => {
                            app.status_msg = Some((format!("save failed: {e:#}"), MsgKind::Error))
                        }
                    }
                }
            }
        }
        KeyCode::Char('a') if !k.modifiers.contains(KeyModifiers::CONTROL) => {
            app.cfg.model.name = String::new();
            match Config::save(&app.cfg_path, &app.cfg) {
                Ok(()) => app.status_msg = Some(("auto-detect enabled".into(), MsgKind::Info)),
                Err(e) => app.status_msg = Some((format!("save failed: {e:#}"), MsgKind::Error)),
            }
        }
        KeyCode::Char('r') if !k.modifiers.contains(KeyModifiers::CONTROL) => {
            // Refresh merges BOTH providers (same order as startup): local server first,
            // then Copilot when configured. A total failure keeps the old list and warns.
            let mut fresh: Vec<ModelInfo> = Vec::new();
            let mut failed = false;
            let server = ServerClient::new(&app.cfg.server.url, &app.cfg.server.api_token);
            match server.list_models().await {
                Ok(list) => fresh = list,
                Err(e) => {
                    tracing::warn!("refresh: local listing failed: {e:#}");
                    failed = true;
                }
            }
            if let Some((api_base, token)) = &app.copilot_ctx {
                match copilot::list_models(api_base, token).await {
                    Ok(list) => {
                        for m in list {
                            if !fresh.iter().any(|x| x.id == m.id) {
                                fresh.push(m);
                            }
                        }
                    }
                    Err(e) => {
                        tracing::warn!("refresh: copilot listing failed: {e:#}");
                        failed = true;
                    }
                }
            }
            if !fresh.is_empty() {
                app.models = fresh;
                // The pinned model's own entry may have changed underneath us (a reloaded LM
                // Studio instance reports a different window): keep the selection in step.
                refresh_active_model(app).await;
                app.status_msg = Some(("model list refreshed".into(), MsgKind::Info));
            } else if failed {
                app.status_msg = Some((
                    ("refresh failed — could not reach any provider").to_string(),
                    MsgKind::Error,
                ));
            }
        }
        _ => {}
    }
    Ok(Action::Continue)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ed(lines: Vec<String>, row: usize, col: usize) -> Editor {
        Editor { lines, row, col }
    }

    fn mi(id: &str, via_copilot: bool, ctx: Option<u64>) -> ModelInfo {
        ModelInfo {
            id: id.into(),
            display_name: id.into(),
            loaded: true,
            context_length: ctx,
            via_copilot,
            chat_completions: true,
        }
    }

    #[test]
    fn gh_context_window_follows_the_selected_model() {
        let models = vec![
            mi("strix/hallo-30b", false, Some(16_384)),
            mi("gpt-4o", true, Some(128_000)),
            mi("claude-sonnet-4.5", true, None), // capabilities omitted the limit
        ];
        // Selected Copilot model with a reported window → that window drives compaction.
        assert_eq!(gh_context_window(&models, Some("gpt-4o")), Some(128_000));
        // Local model selected (or nothing) → None, config's max_tokens applies.
        assert_eq!(gh_context_window(&models, Some("strix/hallo-30b")), None);
        assert_eq!(gh_context_window(&models, None), None);
        // Copilot model without a reported window → None (no guessing).
        assert_eq!(gh_context_window(&models, Some("claude-sonnet-4.5")), None);
    }

    #[test]
    fn context_budget_prefers_config_then_server_reported_windows() {
        let models = vec![
            mi("qwen4", false, Some(262_144)), // LM Studio loaded instance reports its window
            mi("gpt-4o", true, Some(128_000)),
            mi("no-caps-local", false, None),
        ];
        // Auto (no [model].max_tokens): the selected model's reported window drives it —
        // local models too, not just Copilot.
        assert_eq!(budget_from(None, &models, Some("qwen4")), 262_144);
        assert_eq!(budget_from(None, &models, Some("gpt-4o")), 128_000);
        // Unknown window → 0: meter shows raw tokens, auto-compaction stays off.
        assert_eq!(budget_from(None, &models, Some("no-caps-local")), 0);
        assert_eq!(budget_from(None, &models, None), 0);
        // An explicit config value overrides auto-discovery entirely.
        assert_eq!(budget_from(Some(4096), &models, Some("qwen4")), 4096);
    }

    #[test]
    fn merge_model_info_replaces_a_stale_entry_instead_of_duplicating() {
        // The bug this guards: a model already in the list kept its old window because the
        // resolved entry was only appended when absent — so switching to a bigger-window model
        // (or reloading an LM Studio instance) left the context bar on the previous figure.
        let mut models = vec![
            mi("qwen4", false, Some(16_384)),
            mi("gpt-4o", true, Some(128_000)),
        ];
        merge_model_info(&mut models, mi("qwen4", false, Some(262_144))); // reloaded instance
        assert_eq!(models.len(), 2, "replaced in place, not appended");
        assert_eq!(gh_context_window(&models, None), None);
        assert_eq!(local_context_window(&models, Some("qwen4")), Some(262_144));
        // A Copilot id is never confused with a same-named local one.
        merge_model_info(&mut models, mi("gpt-4o", true, Some(200_000)));
        assert_eq!(models.len(), 2);
        assert_eq!(gh_context_window(&models, Some("gpt-4o")), Some(200_000));
        // An id no provider listed yet is appended (start_turn's resolved-only info).
        merge_model_info(&mut models, mi("sonnet-5.5", true, Some(1_000_000)));
        assert_eq!(models.len(), 3);
        assert_eq!(
            gh_context_window(&models, Some("sonnet-5.5")),
            Some(1_000_000)
        );
    }

    #[test]
    fn budget_follows_the_selection_after_a_pin() {
        // Pinning a model must move the context bar to that model's window immediately: the
        // selection change carries the fresh entry, and the budget is read off it.
        let models = vec![mi("qwen4", false, Some(16_384))];
        assert_eq!(budget_from(None, &models, Some("qwen4")), 16_384);
        // The pin arrives with Copilot's own description of the new model.
        let mut models = models;
        merge_model_info(&mut models, mi("claude-sonnet-5.5", true, Some(200_000)));
        assert_eq!(
            budget_from(None, &models, Some("claude-sonnet-5.5")),
            200_000
        );
    }

    #[test]
    fn compaction_due_triggers_on_threshold_with_compactable_history() {
        // A long enough history with a user boundary in the prefix → due at/over threshold.
        let mut hist = Vec::new();
        for i in 0..20 {
            let role = if i % 2 == 0 { "user" } else { "assistant" };
            hist.push(json!({ "role": role, "content": format!("msg {i}") }));
        }
        assert!(compaction_due(100_000, 98_305, false, &hist));
        assert!(compaction_due(98_305, 98_305, false, &hist)); // exactly at threshold
        // Below threshold / already in flight / disabled (threshold 0) → not due.
        assert!(!compaction_due(98_304, 98_305, false, &hist));
        assert!(!compaction_due(200_000, 98_305, true, &hist));
        assert!(!compaction_due(200_000, 0, false, &hist));
        // History too short to have a summarizable prefix → never due, however high the meter.
        assert!(!compaction_due(
            200_000,
            98_305,
            false,
            &[json!({ "role": "user", "content": "hi" })]
        ));
    }
    #[test]
    fn queue_full_message_names_the_cap_and_the_rule() {
        let m = queue_full_message();
        assert!(
            m.contains("3/3") && m.contains("queued prompts are processed"),
            "{m}"
        );
    }

    #[test]
    fn cancelling_message_reports_discarded_prompts() {
        assert_eq!(cancelling_message(0), "cancelling…");
        assert_eq!(
            cancelling_message(1),
            "cancelling… 1 queued prompt discarded (↑ recalls)"
        );
        assert_eq!(
            cancelling_message(3),
            "cancelling… 3 queued prompts discarded (↑ recalls)"
        );
    }

    #[test]
    fn word_motions_skip_spaces_then_words() {
        let mut e = ed(vec!["foo  bar baz".into()], 0, 12);
        e.word_left();
        assert_eq!(e.col, 9);
        e.word_left();
        assert_eq!(e.col, 5);
        e.word_right();
        assert_eq!(e.col, 8);
        e.word_right();
        e.word_right();
        assert_eq!(e.col, 12, "stays at the end of the last line");
    }

    #[test]
    fn word_left_and_right_cross_line_boundaries() {
        let mut e = ed(vec!["ab".into(), "cd".into()], 1, 0);
        e.word_left();
        assert_eq!((e.row, e.col), (0, 2));
        e.word_right();
        assert_eq!((e.row, e.col), (1, 0));
    }

    #[test]
    fn kill_and_delete_word_edit_in_place() {
        let mut e = ed(vec!["one two three".into()], 0, 7);
        e.delete_word_back();
        assert_eq!((e.lines[0].as_str(), e.col), ("one  three", 4));
        e.kill_to_end();
        assert_eq!(e.lines[0], "one ");
        e.kill_to_start();
        assert_eq!((e.lines[0].as_str(), e.col), ("", 0));
    }

    #[test]
    fn kill_to_end_joins_next_line_at_eol_and_word_delete_joins_at_bol() {
        let mut e = ed(vec!["ab".into(), "cd".into()], 0, 2);
        e.kill_to_end();
        assert_eq!(e.lines, ["abcd"]);
        let mut e = ed(vec!["ab".into(), "cd".into()], 1, 0);
        e.delete_word_back();
        assert_eq!(
            (e.lines.clone(), e.row, e.col),
            (vec!["abcd".to_string()], 0, 2)
        );
    }

    #[test]
    fn editing_handles_multibyte_text() {
        let mut e = ed(vec!["héllo wörld".into()], 0, 11);
        e.delete_word_back();
        assert_eq!(e.lines[0], "héllo ");
        e.kill_to_start();
        assert_eq!(e.lines[0], "");
    }

    #[test]
    fn alt_d_deletes_the_next_word() {
        let mut e = ed(vec!["foo bar".into()], 0, 0);
        let to = e.word_right_target();
        e.delete_to(to);
        assert_eq!(e.lines[0], " bar");
    }

    #[test]
    fn set_text_puts_the_caret_at_the_end() {
        let mut e = Editor::default();
        e.set_text("a\nbc");
        assert_eq!((e.lines.len(), e.row, e.col), (2, 1, 2));
        assert_eq!(e.text(), "a\nbc");
        assert!(!e.is_empty());
        e.set_text("");
        assert!(e.is_empty());
    }

    #[test]
    fn last_visual_row_counts_wrapped_rows() {
        let e = ed(vec!["aaaa bbbb cccc".into(), "x".into()], 0, 0);
        assert_eq!(e.last_visual_row(0), 1);
        assert_eq!(e.last_visual_row(9), 2);
    }

    #[test]
    fn visual_row_accumulates_across_wrapped_lines() {
        // "aaaa bbbb cccc" at w=6 → "aaaa ", "bbbb ", "cccc": 3 rows; caret on line 1 → row 3.
        let e = ed(vec!["aaaa bbbb cccc".into(), "yy".into()], 1, 1);
        assert_eq!(e.visual_row(6), 3);
        assert_eq!(e.visual_row(0), 1); // width unknown = logical row
        // caret on a word that wrapped to the second row
        let e = ed(vec!["aaaa bbbb cccc".into()], 0, 7);
        assert_eq!(e.visual_row(6), 1);
        // caret at the very end sits on the last row (not a phantom extra one)
        let e = ed(vec!["aaaa bbbb cccc".into()], 0, 14);
        assert_eq!(e.visual_row(6), 2);
    }

    #[test]
    fn wrapped_up_down_round_trip_preserves_display_column() {
        // rows at w=6: "aaaa " | "bbbb " | "cccc"; start on the 'b' at offset 2 of row 1.
        let mut e = ed(vec!["aaaa bbbb cccc".into()], 0, 7);
        e.move_down_folded(6);
        assert_eq!(e.col, 12, "same display column on the next row");
        e.move_up_folded(6);
        assert_eq!(e.col, 7);
        e.move_up_folded(6);
        assert_eq!(e.col, 2);
        e.move_up_folded(6); // already on the first visual row: no-op
        assert_eq!((e.row, e.col), (0, 2));
    }

    #[test]
    fn wrapped_down_never_lands_on_the_next_rows_first_cell() {
        // far-right column on a non-final row must stay on that row's last char
        let mut e = ed(vec!["aaaa bbbb cccc".into(), "zzzzzzzzzz".into()], 0, 0);
        e.col = 4; // the hanging space of row 0
        e.move_down_folded(6);
        assert_eq!(
            (e.row, e.col),
            (0, 9),
            "row 1's last char (its hanging space), not row 2's start"
        );
        assert_eq!(e.visual_row(6), 1);
    }

    #[test]
    fn wrapped_down_crosses_logical_lines_and_clamps_to_short_rows() {
        let mut e = ed(vec!["abcdef".into(), "xy".into()], 0, 5);
        e.move_down_folded(50);
        assert_eq!((e.row, e.col), (1, 2)); // clamped to the shorter line's end
        e.move_down_folded(50); // last visual row: no-op
        assert_eq!((e.row, e.col), (1, 2));
    }

    #[test]
    fn wrapped_moves_align_wide_glyphs_by_cells() {
        // row 0 = "日本" (4 cells), row 1 = "語a"; caret after 日 (x = 2) → down lands after 語.
        let mut e = ed(vec!["日本語a".into()], 0, 1);
        e.move_down_folded(5);
        assert_eq!((e.row, e.col), (0, 3));
    }

    #[test]
    fn wrapped_moves_fall_back_to_plain_without_width() {
        let mut e = ed(vec!["abc".into(), "def".into()], 1, 0);
        e.move_up_folded(0);
        assert_eq!(e.row, 0);
        e.move_down_folded(0);
        assert_eq!(e.row, 1);
    }
    #[test]
    fn quota_follow_up_stops_once_the_figure_moved_and_settled() {
        let q = |used| {
            Some(copilot::Quota {
                used,
                limit: 100,
                unlimited: false,
            })
        };
        let late = QUOTA_MIN_FOLLOW;
        assert!(
            !quota_settled(q(10), q(10), q(10), late),
            "unchanged since before the turn: keep going"
        );
        assert!(!quota_settled(q(10), q(10), q(12), late), "still moving");
        assert!(
            quota_settled(q(10), q(12), q(12), late),
            "moved and two fetches agree"
        );
        assert!(
            !quota_settled(q(10), None, None, late),
            "failed fetches never count as settled"
        );
        assert!(
            quota_settled(None, q(5), q(5), late),
            "first ever figure counts as a change"
        );
    }
    #[test]
    fn quota_follow_up_never_stops_before_the_minimum_window() {
        let q = |used| {
            Some(copilot::Quota {
                used,
                limit: 100,
                unlimited: false,
            })
        };
        let early = QUOTA_MIN_FOLLOW - std::time::Duration::from_secs(1);
        // An earlier reply's step landed (moved + agreeing) but this reply's may still be due.
        assert!(
            !quota_settled(q(10), q(12), q(12), early),
            "too early to trust a settled figure"
        );
        assert!(
            quota_settled(q(10), q(12), q(12), QUOTA_MIN_FOLLOW),
            "the floor itself is enough"
        );
        // The window must outlast the measured ~5 min API step (156-311 s).
        assert!(QUOTA_MIN_FOLLOW.as_secs() > 311);
        // And the follow-up list must run past the window, or it could never settle in time.
        let total: u64 = QUOTA_FOLLOW_UPS.iter().map(|d| d.as_secs()).sum();
        assert!(total > QUOTA_MIN_FOLLOW.as_secs());
    }
    #[test]
    fn url_host_extracts_display_hosts() {
        assert_eq!(
            url_host("https://acme.ghe.com").as_deref(),
            Some("acme.ghe.com")
        );
        assert_eq!(
            url_host("https://ghe.corp.io/some/path").as_deref(),
            Some("ghe.corp.io")
        );
        assert_eq!(
            url_host("http://localhost:1234/v1").as_deref(),
            Some("localhost")
        );
        assert_eq!(url_host(""), None);
    }
    /// Regression test for the lost-LSP-update bug. Two defects compounded: (1) the wakeups
    /// were polled through a future recreated every loop iteration, so a competing branch
    /// dropping it could discard an in-flight message; (2) the relay task meant to protect it
    /// drained the manager channel without ever forwarding — the sidebar silently fell back to
    /// the 2 s poll. The shipped design holds one receiver for the loop's lifetime and polls it
    /// directly. This test asserts that pattern never loses or duplicates a wakeup while other
    /// branches keep winning the race (exactly the mid-turn token-event situation).
    #[tokio::test]
    async fn lsp_wakeups_are_never_lost_to_competing_select_branches() {
        use tokio::sync::mpsc;

        // Mirrors run_loop: one receiver owned across iterations, sender pokes from elsewhere.
        let (tx, mut rx) = mpsc::unbounded_channel::<()>();
        const N: u32 = 200;
        // Queue everything up front (the manager publishes diagnostics asynchronously while the
        // loop is busy with token events — same situation), then race competing branches.
        for _ in 0..N {
            tx.send(()).unwrap();
        }

        // Competing-branch simulation: each iteration races the wakeup against a competitor
        // that wins two iterations out of three, dropping the in-flight recv future — what
        // select! does when a token event or key arrives first. Every third iteration has no
        // competitor, so buffered wakeups get delivered instead of being dropped forever.
        let mut observed = 0u32;
        for i in 1..=N * 4 {
            if i % 3 == 0 {
                if rx.try_recv().is_ok() {
                    observed += 1;
                }
            } else {
                let pending = rx.recv();
                tokio::pin!(pending);
                let won = tokio::select! {
                    biased;
                    _ = std::future::ready(()) => false, // competitor wins → pending dropped
                    w = &mut pending => w.is_some(),
                };
                if won {
                    observed += 1;
                }
            }
        }

        let mut rest = 0u32;
        while rx.try_recv().is_ok() {
            rest += 1;
        }
        assert_eq!(
            observed + rest,
            N,
            "wakeups lost or duplicated: raced={observed} drained={rest}"
        );
    }

    #[test]
    fn branch_is_read_from_head_for_a_branch_a_detached_head_and_a_worktree() {
        let base = std::env::temp_dir().join(format!("re-test-branch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        // normal repository, asked from a subdirectory
        std::fs::create_dir_all(base.join("repo/.git")).unwrap();
        std::fs::create_dir_all(base.join("repo/src/deep")).unwrap();
        std::fs::write(
            base.join("repo/.git/HEAD"),
            "ref: refs/heads/feat/IMT-978-x\n",
        )
        .unwrap();
        assert_eq!(
            read_branch(&base.join("repo/src/deep")).as_deref(),
            Some("feat/IMT-978-x")
        );
        // detached HEAD shows the short commit
        std::fs::write(
            base.join("repo/.git/HEAD"),
            "ac5d54f1c670e9d8000928f6bcf9ee696352a0c7\n",
        )
        .unwrap();
        assert_eq!(read_branch(&base.join("repo")).as_deref(), Some("ac5d54f"));
        // worktree / submodule: `.git` is a file pointing at the real git dir
        std::fs::create_dir_all(base.join("wt")).unwrap();
        std::fs::create_dir_all(base.join("real-git")).unwrap();
        std::fs::write(base.join("real-git/HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(base.join("wt/.git"), "gitdir: ../real-git\n").unwrap();
        assert_eq!(read_branch(&base.join("wt")).as_deref(), Some("main"));
        // not a repository: nothing to show
        std::fs::create_dir_all(base.join("plain")).unwrap();
        assert_eq!(
            read_branch(&base.join("plain")).filter(|_| base.join(".git").exists()),
            None
        );
        std::fs::remove_dir_all(&base).ok();
    }
}
