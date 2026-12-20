//! Startup and the event loop. `run_app` loads the config and hands off to [`startup`], which
//! wires sessions, tools, MCP, LSP and model discovery into an [`App`]; then `run_loop`
//! multiplexes terminal keys, agent events, the suggestion timer and LSP sidebar updates until
//! quit.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use crossterm::event::{Event, EventStream};
use futures_util::StreamExt;
use ratatui::DefaultTerminal;

use crate::agent::{Agent, AgentEvent, NoteKind};
use crate::config::{self, Config};
use crate::copilot;
use crate::llmster::{ModelInfo, ServerClient};
use crate::lsp::LspManager;
use crate::openai::LlmClient;
use crate::session;
use crate::tools::Registry;

use super::app::{App, Block, Boot, MsgKind};
use super::auth::{reconnect_copilot, refresh_quota};
use super::events::apply_agent_event;
use super::keys::{Action, handle_key, request_model_suggestion, schedule_model_suggestion};
use super::models::{initial_reasoning_effort, maybe_auto_compact, pick_initial_model};
use super::render;
use super::replay::replay_history;
use super::sessions::auto_resume;
use super::turn::drain_queue;

/// Run the interactive TUI. `config_override` is the `--config` path if given;
/// `new_session` forces a fresh session instead of auto-resuming.
pub async fn run_app(config_override: Option<PathBuf>, new_session: bool) -> Result<()> {
    let cfg_path = config::config_path(config_override.as_deref())?;
    let cfg = if cfg_path.exists() {
        Config::load(&cfg_path)?
    } else {
        Config::default()
    };
    // Canonicalized launch directory — the scope of sessions and tool paths.
    let root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let root = std::fs::canonicalize(&root).unwrap_or(root); // stable session scope across symlinked launches

    let mut app = startup(cfg, cfg_path, root, new_session).await;

    let mut term = ratatui::init();
    let res = run_loop(&mut term, &mut app).await;
    ratatui::restore();
    if let Some(s) = &app.session {
        s.release_lock();
    }
    res
}

/// Everything between the config and the first draw: resume, tools + MCP, LSP, model discovery,
/// the agent, and the startup notes. Best effort throughout — failures become notes or status
/// messages, never abort startup.
async fn startup(cfg: Config, cfg_path: PathBuf, root: PathBuf, new_session: bool) -> App {
    // Session store + auto-resume (before the terminal is initialized, so a resume never
    // flashes an empty screen). A locked or unreadable session is skipped.
    let sessions_store = session::Store::open();
    let (resumed_session, resumed_msgs) = if !new_session && cfg.session.auto_resume {
        auto_resume(&sessions_store, &root)
    } else {
        (None, None)
    };

    // Tool registry + MCP servers + LSP manager.
    let (registry, mcp_status, lsp) = build_registry(&cfg, &root).await;

    // Model discovery + LLM client. The picker merges BOTH providers when `[copilot] enabled`.
    let Discovery {
        models,
        llm,
        server,
        copilot_ctx,
        copilot_github_api,
        warn: copilot_warn,
    } = discover_models(&cfg).await;
    let active_model = pick_initial_model(&models, &cfg.model.name, &server).await;

    // Thinking level from config (None = field not sent, server default applies). An invalid
    // value degrades to unset with a status warning rather than failing startup.
    let (reasoning_effort, effort_warn) = initial_reasoning_effort(&cfg);

    let (agent, agent_tx, builtin_tools, unknown_tools) =
        wire_agent(registry, &root, llm, &models, &active_model, &cfg);

    let mut app = App::from_startup(
        cfg,
        cfg_path,
        root,
        Boot {
            models,
            active_model,
            copilot_ctx,
            copilot_github_api,
            mcp_status,
            builtin_tools,
            unknown_tools,
            sessions_store,
            resumed_session,
            resumed_msgs: resumed_msgs.clone(),
            reasoning_effort,
            agent,
            agent_tx,
            lsp,
        },
    );
    finish_startup(&mut app, copilot_warn.as_ref(), effort_warn.as_ref());
    app
}

/// Tool registry with the MCP servers connected concurrently, plus the LSP manager (auto-enabled
/// by default; servers start lazily on first file change) attached to it.
async fn build_registry(
    cfg: &Config,
    root: &std::path::Path,
) -> (Registry, Vec<(String, bool)>, Option<Arc<LspManager>>) {
    let mut registry = Registry::new(root.to_path_buf(), &cfg.agent.allow_tools);
    let mcp_status = connect_mcp_servers(cfg, &mut registry).await;
    let lsp = if cfg.lsp.enabled {
        Some(Arc::new(LspManager::new(
            cfg.lsp.clone(),
            root.to_path_buf(),
        )))
    } else {
        None
    };
    registry.set_lsp(lsp.clone());
    (registry, mcp_status, lsp)
}

/// Builtin/unknown tool lists, optional subagent wiring, then the agent + its event channel.
fn wire_agent(
    mut registry: Registry,
    root: &std::path::Path,
    llm: LlmClient,
    models: &[ModelInfo],
    active_model: &Option<String>,
    cfg: &Config,
) -> (
    Arc<Agent>,
    tokio::sync::mpsc::UnboundedSender<AgentEvent>,
    Vec<String>,
    Vec<String>,
) {
    let builtin_tools = registry.builtin_names();
    let unknown_tools = Registry::unknown_allowed(&cfg.agent.allow_tools);
    if cfg.agent.subagents {
        wire_subagents(
            &mut registry,
            root,
            &llm,
            active_model.clone().unwrap_or_default(),
            scout_model_for(cfg, models, active_model),
            cfg,
        );
    }
    let agent = Arc::new(Agent::new(llm, Arc::new(registry)));
    let (agent_tx, _rx) = tokio::sync::mpsc::unbounded_channel::<AgentEvent>();
    (agent, agent_tx, builtin_tools, unknown_tools)
}

/// Header notes, then the compaction check a resumed session may already need: the estimate is
/// known before any request is sent, so checking now (not just at turn boundaries) keeps the
/// first message from shipping an over-budget prompt to the server.
fn finish_startup(
    app: &mut App,
    copilot_warn: Option<&String>,
    effort_warn: Option<&(String, MsgKind)>,
) {
    startup_notes(app, copilot_warn, effort_warn);
    maybe_auto_compact(app);
    if app.compact_pending {
        // Scroll to bottom so the user sees the "auto-compacting…" note below the replayed
        // history (otherwise it's invisible under 300+ messages).
        app.at_bottom = true;
        app.scroll = 0;
    }
}

/// What model discovery produced before the App is assembled.
struct Discovery {
    models: Vec<ModelInfo>,
    llm: LlmClient,
    server: ServerClient,
    copilot_ctx: Option<(String, String)>,
    copilot_github_api: Option<String>,
    warn: Option<String>,
}

/// Model discovery + LLM client (best effort). The picker merges BOTH providers when
/// `[copilot] enabled`: local llmster server models first, then GitHub Copilot models. Requests
/// route per model id (LlmClient::add_copilot_backend), so one pinned choice can come from
/// either provider without restarting re.
async fn discover_models(cfg: &Config) -> Discovery {
    let mut models: Vec<ModelInfo> = Vec::new();
    // Local server list (always attempted; its absence is not fatal when Copilot works).
    let server = ServerClient::new(&cfg.server.url, &cfg.server.api_token);
    if let Ok(list) = server.list_models().await {
        models = list;
    } else {
        tracing::warn!("model listing failed for {}", cfg.server.url);
    }

    // Copilot: resolve token + endpoint and merge its model list into the picker.
    let mut llm = LlmClient::new(&cfg.server.url, &cfg.server.api_token)
        .with_stream_idle(std::time::Duration::from_secs(cfg.server.stream_idle_secs))
        .with_first_token(std::time::Duration::from_secs(cfg.server.first_token_secs));
    let mut copilot_ctx = None;
    let mut copilot_github_api = None;
    let mut warn = None;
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
                warn = Some(format!("github copilot: {e:#} — run `re auth login`"));
            }
        }
    }
    Discovery {
        models,
        llm,
        server,
        copilot_ctx,
        copilot_github_api,
        warn,
    }
}

/// Connected concurrently: startup waits for the slowest server (an npx one can take seconds)
/// instead of the sum of all of them. join_all keeps config order, so the sidebar and the tool
/// list read the same as before. Failures become status entries, never abort startup.
async fn connect_mcp_servers(cfg: &Config, registry: &mut Registry) -> Vec<(String, bool)> {
    let mut mcp_status: Vec<(String, bool)> = Vec::new();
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
    mcp_status
}

/// Workers get every built-in tool except `task` itself (no recursive spawning).
/// The model subagents run on: `[agent].scout_model` resolved against what the providers actually offer.
///
/// Resolved here rather than inside the runner because subagents are wired once, at startup — a stale or
/// completion-only name would otherwise fail *every* `task` call with an opaque API error instead of being
/// caught before the first one. The fallback is silent on purpose: [`super::models::unusable_role_models`]
/// already reports it among the startup notes, and naming one misconfiguration twice is noise.
fn scout_model_for(cfg: &Config, models: &[ModelInfo], active_model: &Option<String>) -> String {
    super::models::role_model(
        &cfg.agent.scout_model,
        models,
        active_model.as_deref().unwrap_or_default(),
    )
    .id
}

fn wire_subagents(
    registry: &mut Registry,
    root: &std::path::Path,
    llm: &LlmClient,
    model: String,
    // Already resolved against the provider listings by `wire_agent`; empty means "use `model`".
    scout_model: String,
    cfg: &Config,
) {
    let worker_tools: Vec<String> = registry
        .builtin_names()
        .iter()
        .filter(|t| *t != "task")
        .cloned()
        .collect();
    registry.set_subagents(Arc::new(crate::tools::subagent::SubagentRunner::new(
        root.to_path_buf(),
        llm.clone(),
        worker_tools,
        model,
        scout_model,
        cfg.agent.max_parallel,
    )));
}

/// The header notes: config warnings, the resolved model (or why none could be), the resumed
/// session — then the replayed conversation below them. `app.history` already holds the resumed
/// messages at this point (empty for a fresh session, so the replay is a no-op there).
fn startup_notes(
    app: &mut App,
    copilot_warn: Option<&String>,
    effort_warn: Option<&(String, MsgKind)>,
) {
    if let Some(warn) = effort_warn {
        app.status_msg = Some(warn.clone());
    }
    // Surface copilot login problems prominently (the TUI still runs, just model-less).
    if let Some(w) = copilot_warn {
        app.transcript.push(Block::Note(NoteKind::Error, w.clone()));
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
    // A role model no provider offers is worth saying once here: it would otherwise surface as a failed
    // compaction or an opaque API error from every `task` call.
    for warn in crate::tui::models::unusable_role_models(app) {
        app.transcript.push(Block::Note(NoteKind::Info, warn));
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
    app.transcript.extend(replay_history(&app.history));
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
        if poll_once(term, app, &mut events, &mut lsp_rx, &mut rx).await? {
            break;
        }
    }
    Ok(())
}

/// One multiplexed iteration: terminal keys, agent events, the suggestion timer, redraw ticks
/// and LSP sidebar updates. Returns true when the app should quit.
async fn poll_once(
    _term: &mut DefaultTerminal,
    app: &mut App,
    events: &mut EventStream,
    lsp_rx: &mut Option<tokio::sync::mpsc::UnboundedReceiver<()>>,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<AgentEvent>,
) -> Result<bool> {
    // Recreated each iteration: a fired Sleep cannot be re-polled.
    let tick = tokio::time::sleep(std::time::Duration::from_millis(100));
    tokio::pin!(tick);
    let mut lsp_tick = lsp_backstop(app);
    tokio::select! {
        ev = events.next() => match ev {
            Some(Ok(Event::Key(k))) if k.kind == ratatui::crossterm::event::KeyEventKind::Press => {
                if matches!(handle_key(app, k).await?, Action::Quit) {
                    return Ok(true);
                }
                schedule_model_suggestion(app);
            }
            _ => {}
        },
        a = rx.recv() => match a {
            Some(ev) => on_agent_message(app, ev).await,
            None => return Ok(true), // all senders dropped — should not happen (app holds one)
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
        // 10 Hz redraw while a turn runs or the context is being compacted: keeps the spinner
        // and the tok/s figure live between events. The wake-up is the point; the frame itself
        // comes from the clock (`spinner_glyph`).
        _ = &mut tick, if app.generating || app.compact_pending => {}
        _ = async {
            match lsp_tick.as_mut() {
                Some(t) => { t.tick().await; }
                None => std::future::pending::<()>().await,
            }
        } => refresh_lsp_sidebar(app).await,
        // LSP state changed (diagnostics published/cleared, server died, missing-binary hint
        // recorded): refresh the sidebar immediately instead of on the next tick.
        _ = async {
            match lsp_rx.as_mut() {
                Some(rx) => { rx.recv().await; }
                None => std::future::pending::<()>().await,
            }
        }, if app.lsp.is_some() => refresh_lsp_sidebar(app).await,
    }
    Ok(false)
}

/// LSP status poll backstop, every 2 s; the push branch in `poll_once` is the fast path. The
/// interval is created once and re-armed after each fire (a fired sleep cannot be re-polled, but
/// resetting the deadline in place keeps a single timer alive).
fn lsp_backstop(app: &App) -> Option<tokio::time::Interval> {
    app.lsp
        .is_some()
        .then(|| tokio::time::interval(std::time::Duration::from_secs(2)))
}

/// An agent event arrived: apply it, then start any queued prompt. A finished login also
/// re-resolves the Copilot connection (a new/removed account changes models + routing).
async fn on_agent_message(app: &mut App, ev: AgentEvent) {
    let login_done = matches!(ev, AgentEvent::LoginFinished(..));
    apply_agent_event(app, ev);
    drain_queue(app).await;
    if login_done {
        reconnect_copilot(app).await;
    }
}

/// Refresh the sidebar's server list, activity labels and missing-binary hints.
async fn refresh_lsp_sidebar(app: &mut App) {
    if let Some(mgr) = &app.lsp {
        app.lsp_status = mgr.status().await;
        app.lsp_activity = mgr.activity().await;
        app.lsp_missing = mgr.missing_hints();
    }
}


    /// The scout model must arrive resolved, not verbatim: subagents are wired once at startup, so a name no
    /// provider offers would otherwise 400 on every `task` call instead of being caught up front.
    #[test]
    fn the_scout_model_is_resolved_before_subagents_are_wired() {
        // A Copilot model that is listed but cannot serve /chat/completions — the one case where being
        // offered is not enough (local models are always chat-capable, so `via_copilot` decides it).
        let copilot_completion_only = ModelInfo {
            id: "text-embedding".into(),
            display_name: "text-embedding".into(),
            loaded: true,
            context_length: None,
            via_copilot: true,
            chat_completions: false,
        };
        let offered = vec![
            ModelInfo {
                id: "gpt-4.1".into(),
                display_name: "gpt-4.1".into(),
                loaded: true,
                context_length: None,
                via_copilot: false,
                chat_completions: true,
            },
            copilot_completion_only,
        ];

        // Unset: subagents run on the selected model (the runner's own empty-string rule agrees).
        let mut cfg = Config::default();
        assert_eq!(scout_model_for(&cfg, &offered, &Some("gpt-4.1".into())), "gpt-4.1");

        // Offered and able to serve chat: used as configured.
        cfg.agent.scout_model = "gpt-4.1".into();
        assert_eq!(scout_model_for(&cfg, &offered, &Some("other".into())), "gpt-4.1");

        // Listed but completion-only, or not offered at all: the selected model, never the bad name.
        cfg.agent.scout_model = "text-embedding".into();
        assert_eq!(scout_model_for(&cfg, &offered, &Some("gpt-4.1".into())), "gpt-4.1");
        cfg.agent.scout_model = "typo-model".into();
        assert_eq!(scout_model_for(&cfg, &offered, &Some("gpt-4.1".into())), "gpt-4.1");

        // Nothing discovered from either provider: no basis to contradict the config, so it passes through.
        cfg.agent.scout_model = "typo-model".into();
        assert_eq!(scout_model_for(&cfg, &[], &Some("gpt-4.1".into())), "typo-model");
    }
#[cfg(test)]
mod tests {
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
}
