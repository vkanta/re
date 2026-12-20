//! App state: the transcript blocks and view enums, the [`App`] struct, the spinner clock and
//! the git-branch cache. Startup assembles an App from a [`Boot`] (what discovery produced);
//! everything else lives in the behaviour modules (`run`, `keys`, `events`, …).

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use serde_json::Value;
use tokio::sync::mpsc::UnboundedSender;

use crate::agent::{Agent, AgentEvent, NoteKind};
use crate::config::Config;
use crate::copilot;
use crate::llmster::ModelInfo;
use crate::lsp::LspManager;
use crate::openai::ReasoningEffort;
use crate::session;

use super::settings::SETTINGS_FIELDS;
use super::{Editor, complete, history, queue, suggest};

const SPINNER: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// The spinner frame `ms` milliseconds after a fixed start: one frame per 100 ms. A pure function
/// of the clock, so it keeps turning however often the screen is redrawn (a per-redraw counter
/// stood still while token events arrived faster than the 100 ms tick).
pub(crate) fn spinner_at(ms: u128) -> &'static str {
    SPINNER[(ms / 100) as usize % SPINNER.len()]
}

/// The spinner frame for now.
pub(crate) fn spinner_glyph() -> &'static str {
    static START: std::sync::LazyLock<Instant> = std::sync::LazyLock::new(Instant::now);
    spinner_at(START.elapsed().as_millis())
}

// ---------------------------------------------------------------------------
// Transcript blocks and views
// ---------------------------------------------------------------------------

// `PartialEq` exists for the transcript's render cache (`Rendered::source`): a frame reuses a
// block's rendered lines until the block itself differs. Comparing is far cheaper than rendering.
#[derive(Debug, Clone, PartialEq)]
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

/// One transcript block as the renderer last saw it: a fingerprint that says whether its cached
/// rendering is still valid, how many rows it occupies, and — while it is near the viewport — the
/// rendered lines themselves.
///
/// Deliberately small. The expensive part of a frame used to be re-rendering every block; caching
/// them all would then trade CPU for memory that grows with the session (a copy of each block's text
/// *and* its styled lines). So only the fingerprint and height are kept per block, and lines are held
/// just for the blocks around what is on screen — see `render::main_view`'s eviction.
#[derive(Debug, Clone)]
pub struct Rendered {
    /// Fingerprint of the block's content plus everything that changes its rendering (fold flags,
    /// measuring width). Mismatch means `lines`/`height` are stale; see [`block_fingerprint`].
    pub stamp: u64,
    /// Visual rows this block occupies at the stamped width (scrolling and prompt jumps count these,
    /// for every block — 8 bytes each is nothing next to duplicating their text).
    pub height: usize,
    /// Rendered lines, or `None` when evicted because the block is far off-screen. Heights stay valid
    /// either way, so scrolling stays exact; a block scrolled back into view re-renders on demand.
    pub lines: Option<Vec<ratatui::text::Line<'static>>>,
}

impl Rendered {
    /// True when `stamp` still describes this entry (content and rendering flags unchanged).
    pub fn fresh(&self, stamp: u64) -> bool {
        self.stamp == stamp
    }

    /// Forget the rendered lines but keep the height — what eviction does to off-screen blocks.
    pub fn evict_lines(&mut self) {
        self.lines = None;
    }
}

/// Fingerprint of a block and of everything that changes how it renders: its variant, every string it
/// carries, its status/diff stats, the fold flags and the width lines were measured at. Hashed once
/// when an entry is built and compared (16 bytes) on every frame after that, so verifying the whole
/// transcript costs nothing measurable while a copy of each block's text does not have to be kept.
pub fn block_fingerprint(
    b: &Block,
    collapsed_thinking: bool,
    expanded_tools: bool,
    width: u16,
) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    // Variant tag first: two variants with identical fields must not collide.
    std::mem::discriminant(b).hash(&mut h);
    match b {
        Block::User(t) | Block::Footer(t) => t.hash(&mut h),
        Block::Thinking { text } | Block::Assistant { text } => text.hash(&mut h),
        Block::Note(kind, msg) => {
            (*kind as u8).hash(&mut h);
            msg.hash(&mut h);
        }
        Block::Tool {
            name,
            args_preview,
            summary,
            status,
            diff,
            diff_stats,
            output,
        } => {
            name.hash(&mut h);
            args_preview.hash(&mut h);
            summary.hash(&mut h);
            (*status as u8).hash(&mut h);
            diff.hash(&mut h);
            diff_stats.hash(&mut h);
            output.hash(&mut h);
        }
    }
    collapsed_thinking.hash(&mut h);
    expanded_tools.hash(&mut h);
    width.hash(&mut h);
    h.finish()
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
    pub(crate) fn new(provider: impl Into<String>) -> Self {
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
    /// Each block's rendered lines and wrapped height, parallel to `transcript` and reused across
    /// frames until that block changes. Rendering a block means measuring how many rows it wraps to,
    /// which costs more than drawing it — and during a stream only the newest block is changing, so
    /// redoing all of them every frame is what made long sessions slow (see `render::bench`).
    pub rendered: Vec<Rendered>,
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
    /// Generated deltas streamed so far in the current model call (answer + thinking): what the
    /// live tok/s counts, and the live part of the context estimate.
    pub tokens_this_turn: u64,
    /// Estimated context occupancy of the conversation (tokens): server-reported usage at
    /// the last turn boundary, or a chars/4 estimate before the first report / after
    /// compaction. Drives the ctx meter and the auto-compaction trigger.
    pub context_tokens: u64,
    /// True while an automatic compaction request is in flight (blocks new turns).
    pub compact_pending: bool,
    /// Plan mode (`/plan`): turns run with the read-only tool set only — see `agent::PLAN_MODE_TOOLS`.
    pub plan_mode: bool,
    /// LSP manager shared with the tool registry; `None` when disabled.
    pub lsp: Option<Arc<LspManager>>,
}

/// What startup discovery produced; feeds [`App::from_startup`].
pub(crate) struct Boot {
    pub(crate) models: Vec<ModelInfo>,
    pub(crate) active_model: Option<String>,
    pub(crate) copilot_ctx: Option<(String, String)>,
    pub(crate) copilot_github_api: Option<String>,
    pub(crate) mcp_status: Vec<(String, bool)>,
    pub(crate) builtin_tools: Vec<String>,
    pub(crate) unknown_tools: Vec<String>,
    pub(crate) sessions_store: Option<session::Store>,
    pub(crate) resumed_session: Option<session::Session>,
    pub(crate) resumed_msgs: Option<Vec<Value>>,
    pub(crate) reasoning_effort: Option<ReasoningEffort>,
    pub(crate) agent: Arc<Agent>,
    pub(crate) agent_tx: UnboundedSender<AgentEvent>,
    pub(crate) lsp: Option<Arc<LspManager>>,
}

impl App {
    pub(crate) fn server_url(&self) -> String {
        self.cfg.server.url.clone()
    }

    /// Assemble the app at startup from the launch inputs and what discovery produced. The
    /// literal is grouped by concern; `rustfmt::skip` keeps the grouping — one field per line
    /// would push this past the 60-line function limit.
    #[rustfmt::skip]
    pub(crate) fn from_startup(cfg: Config, cfg_path: PathBuf, root: PathBuf, boot: Boot) -> Self {
        // Read the config-driven fields before `cfg` moves into the struct below.
        let model_suggestions = cfg.ui.model_suggestions;
        let usage_bar = cfg.ui.usage_bar;
        Self {
            // launch inputs + what discovery produced
            cfg_path,
            completion: complete::Completion::new(root.clone()),
            root, cfg,
            models: boot.models, active_model: boot.active_model,
            copilot_ctx: boot.copilot_ctx, copilot_github_api: boot.copilot_github_api,
            reasoning_effort: boot.reasoning_effort, lsp: boot.lsp,
            agent: boot.agent, agent_tx: boot.agent_tx,
            mcp_status: boot.mcp_status, builtin_tools: boot.builtin_tools,
            unknown_tools: boot.unknown_tools, sessions_store: boot.sessions_store,
            session: boot.resumed_session,
            // A resumed conversation starts with an estimated occupancy until the server
            // reports real usage at the next turn boundary.
            context_tokens: crate::agent::estimate_history_tokens(boot.resumed_msgs.as_deref().unwrap_or(&[])),
            history: boot.resumed_msgs.unwrap_or_default(),
            prompt_history: history::History::load(history::History::default_path()),
            model_suggestions, usage_bar,
            // fresh-app defaults
            quota: None, quota_stale: false, quota_task: None, branch_cache: None,
            lsp_status: Vec::new(), lsp_activity: Vec::new(), lsp_missing: Vec::new(),
            session_warned: false, transcript: Vec::new(), rendered: Vec::new(),
            measure_width: 0, fold_width: 0, input: Editor::default(),
            suggester: suggest::Suggester::default(), model_ghost: suggest::ModelGhost::default(),
            suggest_due: None, suggest_task: None, last_ctrl_c: None,
            thinking_expanded: false, tools_expanded: false, help_scroll: 0,
            queue: queue::PromptQueue::default(), queue_full_shown: false, turn_errored: false,
            turn_start_for_footer: None, view_top: 0, generating: false,
            cancel: Arc::new(AtomicBool::new(false)), view: View::Main, diff_cycle_idx: 0,
            status_msg: None, scroll: 0, at_bottom: true, turn_start: None,
            first_token_at: None, tokens_this_turn: 0, compact_pending: false, plan_mode: false,
        }
    }
}

// ---------------------------------------------------------------------------
// Git branch cache (status bar)
// ---------------------------------------------------------------------------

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

#[cfg(test)]
mod tests {
    use super::*;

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
