//! The model picker (ctrl+l), model selection and pinning, the context budget behind the meter,
//! and auto-compaction. Also the startup helpers that pick the initial model and parse the
//! configured reasoning effort.

use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::Value;

use crate::agent::{AgentEvent, NoteKind, TurnConfig};
use crate::config::Config;
use crate::copilot;
use crate::llmster::{ModelInfo, ServerClient};
use crate::openai::{ReasoningEffort, SamplingParams};

use super::app::{App, Block, ModelState, MsgKind, View};
use super::keys::Action;

pub(crate) fn open_models(app: &mut App) {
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

pub(crate) async fn models_keys(app: &mut App, k: KeyEvent) -> Result<Action> {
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
        KeyCode::Enter => pin_selected_model(app),
        KeyCode::Char('a') if no_ctrl => enable_auto_detect(app),
        KeyCode::Char('r') if no_ctrl => refresh_model_list(app).await,
        _ => {}
    }
    Ok(Action::Continue)
}

/// Enter pins the highlighted model. Refuses a Copilot model that doesn't serve
/// /chat/completions (every turn would 400); otherwise the pin is live the moment it is chosen —
/// sidebar, title bar and context meter follow — instead of waiting for the next turn's resolve.
fn pin_selected_model(app: &mut App) {
    let sel = match &app.view {
        View::Models(st) => st.sel,
        _ => 0,
    };
    let Some(m) = app.models.get(sel).cloned() else {
        return;
    };
    if m.via_copilot && !m.chat_completions {
        app.status_msg = Some((
            format!(
                "{} does not support /chat/completions yet — pick another model",
                m.id
            ),
            MsgKind::Error,
        ));
        return;
    }
    // `start_turn` re-resolves anyway, so pinning now only ever leads. The [gh] tag confirms a
    // Copilot pin at a glance (also in the title bar).
    let id = m.id.clone();
    let tag = if m.via_copilot { " [gh]" } else { "" };
    app.cfg.model.name = id.clone();
    apply_model_selection(app, &id, Some(m));
    match Config::save(&app.cfg_path, &app.cfg) {
        Ok(()) => app.status_msg = Some((format!("pinned model {}{tag}", id), MsgKind::Info)),
        Err(e) => app.status_msg = Some((format!("save failed: {e:#}"), MsgKind::Error)),
    }
}

fn enable_auto_detect(app: &mut App) {
    app.cfg.model.name = String::new();
    match Config::save(&app.cfg_path, &app.cfg) {
        Ok(()) => app.status_msg = Some(("auto-detect enabled".into(), MsgKind::Info)),
        Err(e) => app.status_msg = Some((format!("save failed: {e:#}"), MsgKind::Error)),
    }
}

/// `r`: refresh merges BOTH providers (same order as startup): local server first, then Copilot
/// when configured. A total failure keeps the old list and warns.
async fn refresh_model_list(app: &mut App) {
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
        // The pinned model's own entry may have changed underneath us (a reloaded LM Studio
        // instance reports a different window): keep the selection in step.
        refresh_active_model(app).await;
        app.status_msg = Some(("model list refreshed".into(), MsgKind::Info));
    } else if failed {
        app.status_msg = Some((
            ("refresh failed — could not reach any provider").to_string(),
            MsgKind::Error,
        ));
    }
}

/// Cycle the thinking level: off → minimal → low → medium → high → xhigh → off. Applies from
/// the next turn; the sidebar shows the current value next to the model name.
pub(crate) fn cycle_reasoning_effort(app: &mut App) {
    let next = match app.reasoning_effort {
        None => ReasoningEffort::Minimal, // field not sent yet → enter the cycle at minimal
        Some(e) => e.next_cycle(),
    };
    app.reasoning_effort = Some(next);
    app.status_msg = Some((format!("thinking: {}", next.short()), MsgKind::Info));
}

/// The configured `[model].reasoning_effort`, or a warning when it does not parse (degrades to
/// unset — server default applies — rather than failing startup).
pub(crate) fn initial_reasoning_effort(
    cfg: &Config,
) -> (Option<ReasoningEffort>, Option<(String, MsgKind)>) {
    match cfg.model.reasoning_effort.as_deref() {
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
    }
}

/// The startup active model: a pinned name wins (resolved against the local server when
/// possible); auto-detect prefers a loaded local instance, else the first usable listed model.
pub(crate) async fn pick_initial_model(
    models: &[ModelInfo],
    pinned: &str,
    server: &ServerClient,
) -> Option<String> {
    if !pinned.is_empty() {
        return match server.resolve_model(pinned).await {
            Ok((id, _)) => Some(id),
            Err(_) => Some(pinned.to_string()), // Copilot-pinned or unknown id: trust it
        };
    }
    // Auto-detect: loaded local instance > any usable local model > first USABLE Copilot model.
    // Models without /chat/completions support are never auto-picked — they'd 400.
    let usable = |m: &ModelInfo| !m.via_copilot || m.chat_completions;
    models
        .iter()
        .filter(|m| usable(m))
        .find(|m| m.loaded && !m.via_copilot)
        .or_else(|| models.iter().filter(|m| usable(m)).find(|m| !m.via_copilot))
        .or_else(|| models.iter().find(|m| usable(m)))
        .map(|m| m.id.clone())
}

// ---------------------------------------------------------------------------
// Context budget + auto-compaction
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

// ---------------------------------------------------------------------------
// Model roles: which model does which job
// ---------------------------------------------------------------------------

/// Which model a *role* should use, and what to tell the user when it could not be had. Roles exist
/// because not every job needs the model you converse in: summarising a conversation and completing a
/// half-typed prompt are cheap work that a smaller model does fine.
#[derive(Debug)]
pub(crate) struct RoleModel {
    pub id: String,
    /// Why the configured name could not be used — shown to the user only where a job is rare enough
    /// for it to be news rather than noise (compaction), never for per-keystroke work (suggestions).
    pub warning: Option<String>,
}

/// Resolve one role's configured model against what the providers actually offer, falling back to
/// `fallback` when it cannot be used. The name may be an id or a display name — the same two spellings
/// [`ServerClient::resolve_model`] accepts, so what works in `[model].name` works here too.
///
/// Three ways a configured role model is *not* usable, each with its own answer:
/// - listed but cannot serve `/chat/completions` (Copilot completion-only models): using it would 400
///   mid-job, so fall back and say why;
/// - not in any listing at all: a stale config or an unloaded model — fall back and say so;
/// - nothing discovered yet (no listing from either provider): there is no basis to contradict the user,
///   so the name goes out as configured. Guessing wrong here costs one failed request, which is cheaper
///   than second-guessing a config that may be perfectly valid on a server we simply could not read.
pub(crate) fn role_model(configured: &str, models: &[ModelInfo], fallback: &str) -> RoleModel {
    let configured = configured.trim();
    if configured.is_empty() {
        return RoleModel {
            id: fallback.to_string(),
            warning: None,
        };
    }
    if models.is_empty() {
        return RoleModel {
            id: configured.to_string(),
            warning: None,
        };
    }
    match models
        .iter()
        .find(|m| m.id == configured || m.display_name == configured)
    {
        Some(m) if !m.via_copilot || m.chat_completions => RoleModel {
            id: m.id.clone(),
            warning: None,
        },
        Some(_) => RoleModel {
            id: fallback.to_string(),
            warning: Some(format!(
                "`{configured}` cannot serve chat completions — using `{fallback}` for this job"
            )),
        },
        None => RoleModel {
            id: fallback.to_string(),
            warning: Some(format!(
                "no provider offers `{configured}` — using `{fallback}`"
            )),
        },
    }
}

/// Configured role models no provider can serve today, as one line each — reported once at startup rather
/// than discovered mid-job. Each role resolves on its own schedule (compaction and suggestions at use time,
/// subagents when they are wired), but all three are checked here so a bad name is named before the first job
/// that would fail on it — including `scout_model` when `[agent].subagents` is off, where nothing else would
/// ever look at it.
pub(crate) fn unusable_role_models(app: &App) -> Vec<String> {
    let fallback = app.active_model.as_deref().unwrap_or_default();
    let configured = [
        ("[agent].scout_model", app.cfg.agent.scout_model.as_str()),
        (
            "[agent].compact_model",
            app.cfg.agent.compact_model.as_str(),
        ),
        (
            "[agent].suggest_model",
            app.cfg.agent.suggest_model.as_str(),
        ),
    ];
    configured
        .into_iter()
        .filter(|(_, name)| !name.trim().is_empty())
        .filter_map(|(key, name)| {
            role_model(name, &app.models, fallback)
                .warning
                .map(|w| format!("{key}: {w}"))
        })
        .collect()
}

/// Merge freshly fetched model info into the picker list in place: an entry for the same id is
/// replaced (so a reloaded LM Studio instance's new `context_length`, or a Copilot capabilities
/// update, lands immediately), an unknown one is appended. Local entries keep their position —
/// the merged-list order (local first) is what startup and `r` both produce.
pub(crate) fn merge_model_info(models: &mut Vec<ModelInfo>, info: ModelInfo) {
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
/// occupancy reaches the configured threshold, summarize the older conversation automatically.
pub(crate) fn maybe_auto_compact(app: &mut App) {
    let threshold = compact_threshold(app);
    if !compaction_due(
        app.context_tokens,
        threshold,
        app.compact_pending,
        &app.history,
    ) {
        return;
    }
    let pct = app.cfg.context.threshold.fraction() * 100.0;
    begin_compaction(
        app,
        format!(
            "auto-compacting context (~{} of ~{threshold} tokens, {pct:.0}% of budget)…",
            app.context_tokens
        ),
    );
}

/// `/compact`: summarize the older conversation now instead of waiting for a turn boundary to cross the
/// threshold. Returns false when it could not start — with the reason in the status line — so the user is
/// never left wondering whether the command did anything.
pub(crate) fn request_compaction(app: &mut App) -> bool {
    if app.compact_pending {
        app.status_msg = Some(("a compaction is already running".into(), MsgKind::Info));
        return false;
    }
    // The conversation belongs to the agent while a turn runs (it is moved into that task), so summarising
    // `app.history` here would describe a stale copy — and replace it when the answer lands.
    if app.generating {
        app.status_msg = Some((
            "a turn is running — wait for it to finish, then /compact".into(),
            MsgKind::Info,
        ));
        return false;
    }
    let kept = crate::agent::compaction_split(&app.history, crate::agent::COMPACT_KEEP_TAIL);
    if kept.is_none() {
        app.status_msg = Some((
            format!(
                "nothing to compact yet — {} messages (the recent tail is kept whole)",
                app.history.len()
            ),
            MsgKind::Info,
        ));
        return false;
    }
    let before = app.context_tokens;
    begin_compaction(app, "compacting context on request…".to_string());
    tracing::info!(
        messages = app.history.len(),
        tokens = before,
        "/compact requested"
    );
    true
}

/// Mark a compaction in flight (which blocks new turns), say what is happening and hand the history to the
/// task. Shared by the automatic threshold check and `/compact` so both announce themselves identically.
fn begin_compaction(app: &mut App, note: String) {
    app.compact_pending = true;
    app.transcript.push(Block::Note(NoteKind::Info, note));
    spawn_compaction_task(app);
}

/// The history is moved into a task (like `send_turn`) and comes back via a `Compacted` event;
/// new turns are blocked while it runs (`compact_pending`). The live history stays in
/// `app.history` until compaction succeeds — a failed attempt must never lose the conversation.
fn spawn_compaction_task(app: &mut App) {
    let hist_for_task = app.history.clone();
    let tx = app.agent_tx.clone();
    let agent = app.agent.clone();
    // `[agent].compact_model` when it can be had, else the selected model. A warning goes to the
    // transcript: compaction is rare enough that "your configured summariser was not used" is news.
    let role = role_model(
        &app.cfg.agent.compact_model,
        &app.models,
        app.active_model.as_deref().unwrap_or_default(),
    );
    if let Some(w) = &role.warning {
        app.transcript.push(Block::Note(NoteKind::Info, w.clone()));
    }
    let cfg_snapshot = TurnConfig {
        model: role.id,
        params: SamplingParams {
            temperature: app.cfg.model.temperature,
            top_p: app.cfg.model.top_p,
            top_k: app.cfg.model.top_k,
            max_tokens: app.cfg.model.max_tokens,
        },
        reasoning_effort: None, // summaries don't need thinking tokens
        plan_mode: false,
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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

    /// `/compact` must refuse rather than pretend: a compaction already in flight, a turn that owns the
    /// history right now, or a conversation too short to have anything but the kept tail. Each says why, and
    /// none of them may leave `compact_pending` set (that would block every later turn).
    #[test]
    fn manual_compaction_refuses_when_it_cannot_do_any_good() {
        let mut app = super::super::render::testkit::app_with(vec![], false);

        // Too short: the recent tail is kept whole, so there is nothing older to summarize.
        assert!(!request_compaction(&mut app));
        assert!(
            app.status_msg
                .as_ref()
                .is_some_and(|(m, _)| m.contains("nothing to compact")),
            "{:?}",
            app.status_msg.as_ref().map(|(m, _)| m)
        );
        assert!(
            !app.compact_pending,
            "a refused compaction must not block turns"
        );

        // A running turn owns `app.history` (it was moved into the agent task): summarizing this copy would
        // describe something stale and then replace it when the answer lands.
        app.history = long_history(20);
        app.generating = true;
        assert!(!request_compaction(&mut app));
        assert!(
            app.status_msg
                .as_ref()
                .is_some_and(|(m, _)| m.contains("turn is running")),
            "{:?}",
            app.status_msg.as_ref().map(|(m, _)| m)
        );
        assert!(!app.compact_pending);

        // Already in flight.
        app.generating = false;
        app.compact_pending = true;
        assert!(!request_compaction(&mut app));
        assert!(
            app.status_msg
                .as_ref()
                .is_some_and(|(m, _)| m.contains("already running")),
            "{:?}",
            app.status_msg.as_ref().map(|(m, _)| m)
        );
    }

    /// A history long enough to have a summarizable prefix *and* a user-message boundary for the tail to
    /// start at — the shape `compaction_split` requires before anything can be compacted.
    fn long_history(n: usize) -> Vec<serde_json::Value> {
        (0..n)
            .map(|i| {
                serde_json::json!({ "role": if i % 2 == 0 { "user" } else { "assistant" },
                                    "content": format!("message {i}") })
            })
            .collect()
    }

    /// The startup check: name every configured role model that cannot be served, and stay quiet about the
    /// ones that can. Silence matters as much as the warning — a healthy config must add no noise at launch.
    #[test]
    fn unusable_role_models_reports_only_what_no_provider_can_serve() {
        let mut app = super::super::render::testkit::app_with(vec![], false);
        app.models = vec![mi("qwen4", false, Some(262_144)), mi("gpt-4o", true, None)];
        app.active_model = Some("qwen4".into());

        assert!(
            unusable_role_models(&app).is_empty(),
            "defaults are all unset"
        );

        app.cfg.agent.scout_model = "tiny-scout".into(); // not offered anywhere
        app.cfg.agent.compact_model = "gpt-4o".into(); // fine
        let warns = unusable_role_models(&app);
        assert_eq!(warns.len(), 1, "{warns:?}");
        assert!(warns[0].starts_with("[agent].scout_model:"), "{warns:?}");

        // A Copilot model that cannot serve chat completions is unusable too, not just an unknown name.
        let mut completion_only = mi("copilot-only", true, None);
        completion_only.chat_completions = false;
        app.models.push(completion_only);
        app.cfg.agent.suggest_model = "copilot-only".into();
        let warns = unusable_role_models(&app);
        assert_eq!(warns.len(), 2, "{warns:?}");
        assert!(
            warns.iter().any(|w| w.contains("chat completions")),
            "{warns:?}"
        );
    }

    /// Roles exist so cheap jobs need not use the model you converse in — but only when a provider can
    /// actually serve the name. Each way it cannot has its own answer, and none of them may fail the job.
    #[test]
    fn a_role_model_falls_back_when_the_configured_one_cannot_be_used() {
        let mut local = mi("qwen4", false, Some(262_144));
        let copilot_ok = mi("gpt-4o", true, Some(128_000));
        let mut completion_only = mi("copilot-completion-only", true, None);
        completion_only.chat_completions = false; // listed, but re's wire cannot drive it
        local.display_name = "Qwen 4 30B".into();

        // Unset: the selected model, silently. This is the default for every role today.
        let r = role_model("", &[local.clone(), copilot_ok.clone()], "qwen4");
        assert_eq!(r.id, "qwen4");
        assert!(r.warning.is_none());

        // Configured and offered → used as-is (by id or by the display name the picker shows).
        for name in ["gpt-4o", "Qwen 4 30B"] {
            let r = role_model(name, &[local.clone(), copilot_ok.clone()], "qwen4");
            assert_eq!(
                r.id,
                if name == "Qwen 4 30B" {
                    "qwen4"
                } else {
                    "gpt-4o"
                },
                "{name}"
            );
            assert!(r.warning.is_none(), "{name}: {r:?}");
        }

        // Listed but cannot serve chat completions → fall back and say why, rather than 400 mid-job.
        let r = role_model(
            "copilot-completion-only",
            &[local.clone(), completion_only],
            "qwen4",
        );
        assert_eq!(r.id, "qwen4");
        assert!(
            r.warning
                .as_deref()
                .is_some_and(|w| w.contains("chat completions")),
            "{:?}",
            r.warning
        );

        // Not offered by anyone → fall back and say so (a stale config or an unloaded model).
        let r = role_model("no-such-model", &[local.clone()], "qwen4");
        assert_eq!(r.id, "qwen4");
        assert!(
            r.warning
                .as_deref()
                .is_some_and(|w| w.contains("no provider offers")),
            "{:?}",
            r.warning
        );

        // Nothing discovered at all: no basis to contradict the user, so the name is sent as configured.
        let r = role_model("gpt-4o", &[], "qwen4");
        assert_eq!(r.id, "gpt-4o");
        assert!(
            r.warning.is_none(),
            "an empty listing must not produce a warning: {r:?}"
        );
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
}
