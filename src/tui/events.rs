//! Agent events → transcript and app state: one small handler per event kind, dispatched by
//! [`apply_agent_event`] from the run loop. Turn-boundary bookkeeping (persistence, footer,
//! context accounting) lives here; login results route to `auth`.

use std::time::Instant;

use serde_json::Value;

use crate::agent::{AgentEvent, NoteKind};
use crate::copilot;

use super::app::{App, Block, MsgKind, ToolStatus};
use super::auth::{on_login_finished, refresh_quota};
use super::format::{diff_counts, turn_footer};
use super::models::maybe_auto_compact;
use super::sessions::persist_session;
use super::suggest;
use super::turn::discard_queue;

pub(crate) fn apply_agent_event(app: &mut App, ev: AgentEvent) {
    match ev {
        AgentEvent::PromptSuggestion { typed, completion } => {
            on_prompt_suggestion(app, typed, completion)
        }
        AgentEvent::Quota(q) => on_quota(app, q),
        AgentEvent::ContextEstimate(est) => {
            // A new model call started inside this turn (tool round): the bar snaps to
            // the real prompt size; streamed-token counting restarts from zero.
            app.context_tokens = est;
            app.tokens_this_turn = 0;
        }
        AgentEvent::Token(t) => on_token(app, t),
        AgentEvent::Reasoning(t) => on_reasoning(app, t),
        AgentEvent::StreamReset => drop_partial_answer(&mut app.transcript),
        AgentEvent::ToolStart { name, args_preview } => push_tool_block(app, name, args_preview),
        AgentEvent::ToolDone {
            ok,
            summary,
            diff,
            output,
        } => on_tool_done(app, ok, summary, diff, output),
        AgentEvent::Note(kind, msg) => on_note(app, kind, msg),
        AgentEvent::Finished {
            usage,
            history,
            timing,
        } => on_finished(app, usage, history, timing),
        AgentEvent::Compacted { history, error } => on_compacted(app, history, error),
        AgentEvent::LoginFinished(host, res) => on_login_finished(app, host, res),
    }
}

fn on_prompt_suggestion(app: &mut App, typed: String, completion: String) {
    // Only if the user has not typed on since the request went out.
    if app.model_suggestions && app.input.text() == typed {
        if let Some(c) = suggest::clean_model_output(&completion, &typed) {
            app.model_ghost.set(typed, c);
        }
    }
}

fn on_quota(app: &mut App, q: Option<copilot::Quota>) {
    match q {
        Some(q) => {
            app.quota = Some(q);
            app.quota_stale = false;
        }
        None => app.quota_stale = true, // keep the last good figure, dimmed
    }
}

fn on_token(app: &mut App, t: String) {
    // Each SSE delta counts as one token (llmster streams per-token). The agent logs how far that
    // assumption drifts from the server's exact count when a provider batches deltas.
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

fn on_reasoning(app: &mut App, t: String) {
    // Counted like answer tokens: thinking is model output, and leaving it out of the count while
    // its streaming time sits in the measurement made the rate drop when the turn ended.
    app.tokens_this_turn += 1;
    if app.first_token_at.is_none() {
        app.first_token_at = Some(Instant::now());
    }
    if let Some(Block::Thinking { text }) = app.transcript.last_mut() {
        text.push_str(&t);
    } else {
        app.transcript.push(Block::Thinking { text: t });
    }
}

/// Drop the trailing partial-answer blocks a failed model call already showed (sent as
/// [`AgentEvent::StreamReset`] right before a retry). During a live stream nothing else can
/// follow those blocks — tools only start once a stream completes — so this removes exactly
/// the current attempt's visible output; earlier rounds end on Tool/Note/User blocks and stay
/// untouched. Token counters are deliberately not touched here: the ContextEstimate that
/// opens the retry restarts them, exactly like it does for a tool round.
fn drop_partial_answer(blocks: &mut Vec<Block>) {
    while matches!(
        blocks.last(),
        Some(Block::Assistant { .. }) | Some(Block::Thinking { .. })
    ) {
        blocks.pop();
    }
}

fn push_tool_block(app: &mut App, name: String, args_preview: String) {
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

/// Fill the most recent still-running tool block with its outcome.
fn on_tool_done(app: &mut App, ok: bool, summary: String, diff: Option<String>, output: String) {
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

fn on_note(app: &mut App, kind: NoteKind, msg: String) {
    app.transcript.push(Block::Note(kind, msg.clone()));
    if kind == NoteKind::Error {
        app.turn_errored = true;
        app.status_msg = Some((msg, MsgKind::Error));
    }
}

/// Below this much streaming time a tokens/sec figure is noise (batched or cached replies).
const MIN_RATE_SECS: f64 = 0.05;

fn on_finished(
    app: &mut App,
    usage: Option<(u64, u64)>,
    history: Vec<Value>,
    timing: Option<(u64, f64)>,
) {
    // Turn boundary: mirror the (always protocol-consistent) history to disk.
    persist_session(app, &history);
    app.history = history;
    let rate = finish_rate(app, timing);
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
        drop_queue_after_error(app);
    }
    let elapsed = app
        .turn_start_for_footer
        .take()
        .map(|t| t.elapsed().as_secs_f64());
    if let Some(text) = turn_footer(usage, rate, elapsed) {
        app.transcript.push(Block::Footer(text));
    }
    update_context_after_turn(app, usage);
    maybe_auto_compact(app);
}

/// Final throughput so tok/s stays visible after the turn. Preferred source is the agent's
/// decode-only measurement (server usage tokens / streaming time — prefill and tool execution
/// excluded). The old wall-clock-per-turn figure badly underreported generation speed (thinking
/// + tools in the denominator) and remains only as a fallback when no timing came back.
fn finish_rate(app: &App, timing: Option<(u64, f64)>) -> Option<u64> {
    let rate = timing.and_then(|(tokens, secs)| {
        (secs >= MIN_RATE_SECS && tokens > 0).then(|| (tokens as f64 / secs).round() as u64)
    });
    rate.or_else(|| {
        app.turn_start.and_then(|t0| {
            let secs = t0.elapsed().as_secs_f64();
            (secs >= MIN_RATE_SECS && app.tokens_this_turn > 0)
                .then(|| (app.tokens_this_turn as f64 / secs).round() as u64)
        })
    })
}

fn drop_queue_after_error(app: &mut App) {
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

/// Context accounting at the turn boundary: a finished compaction re-estimates from the compacted
/// history, otherwise the server's prompt count (+completion) is the exact next-request size.
fn update_context_after_turn(app: &mut App, usage: Option<(u64, u64)>) {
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
        // The server's prompt count is the exact context size of the last request;
        // +completion approximates what the next request will carry.
        app.context_tokens = prompt.saturating_add(completion);
    } else {
        app.context_tokens = crate::agent::estimate_history_tokens(&app.history);
    }
}

fn on_compacted(app: &mut App, history: Vec<Value>, error: Option<String>) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_reset_drops_exactly_the_trailing_partial_answer() {
        // Earlier rounds' blocks survive; the live attempt's Thinking/Assistant tail — in
        // either interleaving — is removed whole.
        let mut blocks = vec![
            Block::User("keep".into()),
            Block::Thinking { text: "hmm".into() },
            Block::Assistant {
                text: "partial".into(),
            },
            Block::Thinking {
                text: "more".into(),
            },
            Block::Assistant {
                text: "tail".into(),
            },
        ];
        drop_partial_answer(&mut blocks);
        assert_eq!(blocks.len(), 1);

        // Pre-first-token failure (nothing shown yet): an empty tail is a no-op.
        let mut blocks = vec![Block::User("keep".into())];
        drop_partial_answer(&mut blocks);
        assert_eq!(blocks.len(), 1);

        // An all-partial transcript empties completely.
        let mut blocks = vec![
            Block::Thinking { text: "t".into() },
            Block::Assistant { text: "a".into() },
        ];
        drop_partial_answer(&mut blocks);
        assert!(blocks.is_empty());
    }
}
