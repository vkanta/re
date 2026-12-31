//! Sending a turn: Enter on the input sends now when idle or queues behind the running turn;
//! `start_turn` resolves the model, pushes the user block and spawns the agent task. The queue
//! is a bounded FIFO (`queue::PromptQueue`) with the App-level glue around it.

use std::sync::atomic::Ordering;
use std::time::Instant;

use crate::agent::{AgentEvent, NoteKind, TurnConfig};
use crate::llmster::ServerClient;
use crate::openai::SamplingParams;

use super::app::{App, Block, MsgKind};
use super::editor::Editor;
use super::mention;
use super::models::merge_model_info;
use super::queue;

/// Enter on the input: send now when idle, otherwise queue (see `enqueue_prompt`).
pub(crate) async fn send_turn(app: &mut App) {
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
        cap = super::queue::PromptQueue::CAP
    )
}

/// Drop every waiting prompt (cancel / failed turn). They go to the session history so `↑`
/// still recalls them. Returns how many were dropped.
pub(crate) fn discard_queue(app: &mut App) -> usize {
    let dropped = app.queue.take_all();
    for t in &dropped {
        app.prompt_history.push_session(t);
    }
    dropped.len()
}

/// "cancelling…" plus a note about prompts that were waiting.
pub(crate) fn cancelling_message(dropped: usize) -> String {
    match dropped {
        0 => "cancelling…".to_string(),
        n => format!(
            "cancelling… {n} queued prompt{} discarded (↑ recalls)",
            if n == 1 { "" } else { "s" }
        ),
    }
}

/// alt+↑: pull the newest queued prompt back into the (empty) input to edit it.
pub(crate) fn dequeue_last(app: &mut App) {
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
pub(crate) async fn drain_queue(app: &mut App) {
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
async fn start_turn(app: &mut App, mut text: String, from_input: bool) -> bool {
    if text == "/clear" {
        return clear_screen(app, from_input);
    }
    if text == "/plan" {
        return set_plan_mode(app, !app.plan_mode, from_input);
    }
    if text == "/build" {
        // The explicit way out of plan mode: `/plan` toggles, but a command that names the mode you are
        // going *to* is what someone reaches for when they just want to stop planning.
        return set_plan_mode(app, false, from_input);
    }
    if text == "/continue" {
        // Rewrite the nudge and fall through: `/continue` is a turn like any other once it is allowed.
        match continue_target(app) {
            Some(nudge) => text = nudge.to_string(),
            None => return false, // the reason is already in the status line
        }
    }
    let Some(model_id) = resolve_turn_model(app).await else {
        return false;
    };
    app.prompt_history.push(&text);
    let user_content = push_user_block(app, &text, from_input).await;
    begin_generation(app);
    launch_agent_turn(app, model_id, user_content);
    true
}

/// `/continue`: ask the model to pick up where the last turn stopped. A dropped connection now keeps the
/// rounds it finished (see `agent::run_turn`), so the conversation is mid-flight rather than lost — this
/// is the one word that resumes it instead of making the user retype the prompt.
fn continue_target(app: &mut App) -> Option<&'static str> {
    if app.generating || app.compact_pending {
        app.status_msg = Some((
            "a turn is still running — wait for it (or press Esc) first".into(),
            MsgKind::Info,
        ));
        return None;
    }
    if app.history.is_empty() {
        app.status_msg = Some(("nothing to continue yet".into(), MsgKind::Info));
        return None;
    }
    app.status_msg = None; // a stale note from an earlier attempt would otherwise linger
    Some("continue where you stopped")
}

/// Switch plan mode (`/plan` toggles, `/build` turns it off). Per run, not persisted: a mode that survived a
/// restart would be surprising. The change is written to the transcript as well as the status line, so the
/// record of *why* a turn was read-only survives scrolling past it.
pub(crate) fn set_plan_mode(app: &mut App, on: bool, from_input: bool) -> bool {
    let command = if on { "/plan" } else { "/build" };
    app.prompt_history.push(command);
    if app.plan_mode == on {
        // Say so rather than pretending something changed.
        app.status_msg = Some((
            if on {
                "already in plan mode (/build to leave it)"
            } else {
                "not in plan mode — building"
            }
            .into(),
            MsgKind::Info,
        ));
        return true;
    }
    app.plan_mode = on;
    if from_input {
        app.input = Editor::default();
        app.completion.close();
    }
    let note = if on {
        "plan mode on — the model can read and search but not change anything (/build to leave it)"
    } else {
        "build mode — the model may edit files and run commands again"
    };
    app.status_msg = Some((note.into(), MsgKind::Info));
    app.transcript
        .push(Block::Note(NoteKind::Info, note.to_string()));
    app.scroll = 0;
    app.at_bottom = true;
    true
}

/// Plan mode's instruction to the model. The tool list is already filtered (`agent::PLAN_MODE_TOOLS`) and
/// mutating calls are refused at dispatch; this is what makes the *output* a plan rather than an apology.
pub(crate) const PLAN_MODE_PROMPT: &str = "\n\n## Plan mode is ON\nDo not modify anything and do not ask to \
run commands that change files: propose the change instead. Read and search freely, then output a numbered \
plan — each step naming the file(s) and what changes in them, and any risk or ordering constraint. The user \
approves by turning plan mode off (/plan) and asking you to proceed.";

/// `/clear` wipes the visible transcript. The conversation itself stays intact — history and
/// the session file are untouched, so the model still sees everything from previous turns.
fn clear_screen(app: &mut App, from_input: bool) -> bool {
    app.prompt_history.push("/clear");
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
    true
}

/// Resolve the model for this request (settings may have changed the server). A pinned Copilot
/// id must survive a dark local server: trust the configured name in that case. Returns None —
/// with a status message set — when no turn can start.
async fn resolve_turn_model(app: &mut App) -> Option<String> {
    let server = ServerClient::new(&app.cfg.server.url, &app.cfg.server.api_token);
    let (model_id, resolved_info) = match server.resolve_model(&app.cfg.model.name).await {
        Ok(pair) => pair,
        Err(e) if app.copilot_ctx.is_some() || !app.cfg.model.name.is_empty() => {
            tracing::warn!("model resolve failed ({e:#}); trusting configured name");
            (app.cfg.model.name.clone(), None)
        }
        Err(e) => {
            app.status_msg = Some((format!("model resolve failed: {e:#}"), MsgKind::Error));
            return None;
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
            return None;
        }
    }
    app.active_model = Some(model_id.clone());
    // Keep the sidebar in sync with what resolve picked (pinned model, refresh, etc.). An entry
    // already listed is *replaced*, not skipped: a reloaded LM Studio instance or updated Copilot
    // capabilities report a different window than the stale list entry.
    if let Some(info) = resolved_info {
        merge_model_info(&mut app.models, info);
    }
    Some(model_id)
}

/// @path mentions: the model gets the files' contents; the transcript shows what was typed.
/// Image paths named in the prompt (bare or `@`-mentioned) are read and sent as vision content
/// parts — see [`crate::agent::vision`]. Returns the user message *content* (a plain string, or a
/// multimodal array when images were attached); clears the input when the turn came from it.
async fn push_user_block(app: &mut App, text: &str, from_input: bool) -> serde_json::Value {
    let (model_text, attached) = mention::expand(text, &app.root);
    // Scan the text as typed — not `model_text` — so an attached file's *contents* can never
    // smuggle a new image path into the request. May hit the network for image URLs; that is
    // bounded (20 s cap per image) and matches what resolve_turn_model already does inline.
    let images = crate::agent::vision::scan(text, &app.root).await;
    app.transcript.push(Block::User(text.to_string()));
    let mut footers: Vec<String> = Vec::new();
    if let Some(line) = mention::summary(&attached) {
        footers.push(line);
    }
    if let Some(line) = crate::agent::vision::summary(&images) {
        footers.push(line);
    }
    if !footers.is_empty() {
        app.transcript.push(Block::Footer(footers.join(" · ")));
    }
    if from_input {
        app.input = Editor::default();
        app.completion.close();
    }
    crate::agent::vision::user_content(&model_text, &images)
}

fn begin_generation(app: &mut App) {
    app.turn_errored = false;
    app.generating = true;
    app.cancel.store(false, Ordering::Relaxed);
    app.at_bottom = true;
    app.status_msg = None;
    app.turn_start = Some(Instant::now());
    app.first_token_at = None;
    app.tokens_this_turn = 0;
}

/// Snapshot the request config and hand the turn to the agent in a task; the outcome comes back
/// as `Finished` (or a `Note` + `Finished` when the task fails structurally).
fn launch_agent_turn(app: &mut App, model_id: String, user_content: serde_json::Value) {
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
        plan_mode: app.plan_mode,
        // The renderer assumes the OUTPUT_FORMAT contract; append it to whatever prompt is
        // configured (default or user-written) so display stays well-formed. The workspace's
        // AGENTS.md goes between them, read now so an edit applies to this turn.
        system_prompt: {
            let mut prompt = crate::project_notes::system_prompt(
                &app.cfg.system.prompt,
                &app.root,
                crate::config::OUTPUT_FORMAT,
            );
            if app.plan_mode {
                prompt.push_str(PLAN_MODE_PROMPT);
            }
            prompt
        },
    };

    let tx_task = tx.clone(); // run_turn owns this; the outer tx sends Finished
    tokio::spawn(async move {
        match agent
            .run_turn(history, user_content, &cfg_snapshot, tx_task, cancel2)
            .await
        {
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::render::testkit::app_with;

    /// `/continue` is only meaningful mid-conversation and never while something is running.
    #[test]
    fn continue_resumes_only_when_there_is_something_to_resume() {
        let mut app = app_with(vec![], false);
        assert_eq!(
            continue_target(&mut app),
            None,
            "a fresh session has nothing to continue"
        );
        assert!(
            app.status_msg
                .as_ref()
                .is_some_and(|(m, _)| m.contains("nothing to continue")),
            "expected a note about having nothing to continue: {:?}",
            app.status_msg.as_ref().map(|(m, _)| m)
        );

        // With a conversation and nothing running, it hands back the nudge to send.
        app.history
            .push(serde_json::json!({ "role": "user", "content": "hi" }));
        assert_eq!(
            continue_target(&mut app),
            Some("continue where you stopped")
        );
        assert!(app.status_msg.is_none());

        // A running turn (or a compaction) must not be interrupted by it.
        app.generating = true;
        assert_eq!(continue_target(&mut app), None);
        assert!(
            app.status_msg
                .as_ref()
                .is_some_and(|(m, _)| m.contains("still running")),
            "expected a note about the running turn: {:?}",
            app.status_msg.as_ref().map(|(m, _)| m)
        );
    }

    /// An `App` whose prompt history lives in memory only. `History::push` appends to the real state file, so
    /// a test that reached it would write into the developer's actual prompt history — and `load` rewrites the
    /// file when it has grown past twice its cap. Nothing here should touch `~/.local/state`.
    fn harness() -> App {
        let mut app = app_with(vec![], false);
        app.prompt_history = crate::tui::history::History::load(None);
        app
    }

    /// The queue is the promise that typing ahead during a turn is not lost. It must hold while the app is busy
    /// and run the moment it is free — one prompt at a time, never two turns at once.
    #[tokio::test]
    async fn queued_prompts_wait_for_the_app_to_be_free() {
        let mut app = harness();
        app.queue.push("/plan".into()).unwrap();

        // A turn in flight: the queue holds, and nothing runs.
        app.generating = true;
        drain_queue(&mut app).await;
        assert_eq!(app.queue.len(), 1, "the prompt is still waiting");
        assert!(!app.plan_mode, "and did not run");

        // Free again: it runs exactly once.
        app.generating = false;
        drain_queue(&mut app).await;
        assert!(app.plan_mode, "the queued prompt ran");
        assert_eq!(app.queue.len(), 0);
    }

    /// A compaction owns the conversation too (it swaps the history), so the queue waits for that as well —
    /// starting a turn against a history mid-replacement would send a half-built conversation.
    #[tokio::test]
    async fn an_in_flight_compaction_holds_the_queue() {
        let mut app = harness();
        app.queue.push("/plan".into()).unwrap();
        app.compact_pending = true;

        drain_queue(&mut app).await;
        assert_eq!(app.queue.len(), 1);
        assert!(!app.plan_mode);
    }

    /// When a queued prompt cannot start, the rest are dropped rather than left to run against a conversation
    /// that never began — but every one of them lands in session history, so ↑ brings them back instead of
    /// losing typing silently. That recall is the whole point of dropping them.
    #[tokio::test]
    async fn a_prompt_that_cannot_start_discards_the_rest_but_keeps_them_recalled() {
        let mut app = harness();
        // `/continue` with an empty conversation cannot start; anything behind it is collateral.
        app.queue.push("/continue".into()).unwrap();
        app.queue.push("the prompt after it".into()).unwrap();

        drain_queue(&mut app).await;

        assert_eq!(app.queue.len(), 0, "nothing is left stranded in the queue");
        let status = app
            .status_msg
            .as_ref()
            .map(|(m, _)| m.clone())
            .unwrap_or_default();
        assert!(
            status.contains("1 more queued prompt discarded"),
            "{status}"
        );
        // Walked back the way ↑ actually walks it: `prompts()` deliberately excludes session-only entries, so
        // asserting through it would have tested the wrong door.
        let mut recalled = Vec::new();
        while let Some(t) = app.prompt_history.prev("") {
            recalled.push(t.to_string());
        }
        assert!(
            recalled.iter().any(|t| t == "the prompt after it"),
            "dropped prompts must come back on ↑, got {recalled:?}"
        );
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
}
