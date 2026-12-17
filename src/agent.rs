//! The agentic loop: user message → streamed assistant turn → tool execution → repeat.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedSender;

use crate::openai::{AssistantTurn, ChunkEvent, LlmClient, ReasoningEffort, SamplingParams};
use crate::tools::Registry;

/// How many recent messages are kept verbatim when compacting (the split then moves
/// forward to the next user-message boundary so no tool result is orphaned).
pub const COMPACT_KEEP_TAIL: usize = 6;

/// System prompt for the compaction summarization request.
const COMPACTION_PROMPT: &str = "\
You compact a coding agent's conversation history before its context window fills up. \
Write a concise but complete summary of the conversation so far that lets another model \
continue the work seamlessly. Preserve: the user's goals, every decision made, exact file \
paths and identifiers, code changes already applied (with what/why), tool findings that \
matter, and the concrete next steps. Keep names, numbers and paths verbatim — never \
paraphrase them. Output only the summary text, no preamble.";

/// System prompt for the as-you-type prompt continuation request.
const SUGGEST_PROMPT: &str = "\
You autocomplete the message a user is typing to a coding agent. Continue it from exactly \
where it stops, using the conversation for context. Output only the continuation: no quotes, \
no repetition of the typed text, no explanation, at most 12 words, one line. If you cannot \
predict a useful continuation, output nothing.";

/// Recent messages shown to the model as context for a continuation, and the per-message cap.
const SUGGEST_CONTEXT_MESSAGES: usize = 4;
const SUGGEST_CONTEXT_CHARS: usize = 400;
/// Tokens the continuation may use (it is a handful of words).
const SUGGEST_MAX_TOKENS: u32 = 32;

/// Upper bound on the transcript fed to the summarizer (chars). Older content beyond this
/// is dropped from the summary request itself (it is being discarded anyway).
const SUMMARY_INPUT_CAP: usize = 60_000;

/// Total tries for one model call inside `run_turn` before a transient failure is reported
/// to the user (1 initial attempt + 2 retries). Bounded so a genuinely dead server surfaces
/// its error instead of looking hung.
const STREAM_MAX_ATTEMPTS: usize = 3;

/// Tries allowed when an attempt had already streamed [`LATE_DROP_DELTAS`] or more deltas before
/// dying. A local server that drops a connection late in a long generation is usually under load
/// rather than gone, and each retry costs the model its whole output — so these get one more
/// chance than a call that never produced anything (three retries: 1 s + 2 s + 4 s of waiting).
const STREAM_MAX_ATTEMPTS_LATE: usize = 4;

/// Deltas an attempt must have streamed to count as "died late" (see [`STREAM_MAX_ATTEMPTS_LATE`]).
/// Deliberately small: one sentence of real output means the request was understood and the model
/// was working, which is what distinguishes it from a connection problem.
const LATE_DROP_DELTAS: u64 = 32;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum NoteKind {
    Info,
    Error,
}

/// Events the agent emits to the UI while a turn runs.
#[derive(Debug, Clone)]
pub enum AgentEvent {
    /// A content token from the current assistant message (for live streaming).
    Token(String),
    /// Estimated prompt size right before a model call. Emitted once per request inside
    /// the agentic loop, so the context meter tracks tool rounds mid-turn instead of only
    /// jumping at the turn boundary.
    ContextEstimate(u64),
    /// A reasoning/thinking token — rendered de-emphasized, kept out of `content`.
    Reasoning(String),
    /// The current model call is being retried after a mid-stream failure: the UI must drop
    /// the partial assistant/thinking text this attempt already showed — the retry streams a
    /// fresh answer and keeping both would duplicate it. Sent before the retry Note; during
    /// a live stream nothing else can follow those blocks, so dropping the trailing ones is
    /// exactly "forget what this attempt displayed".
    StreamReset,
    ToolStart {
        name: String,
        args_preview: String,
    },
    ToolDone {
        ok: bool,
        summary: String,
        diff: Option<String>,
        /// The tool's full output, capped (`cap_output`) — shown by the UI's expand key.
        output: String,
    },
    Note(NoteKind, String),
    /// Turn complete. Carries the updated conversation history (owned by the UI).
    /// `timing` is `(generated_tokens, decode_secs)` measured client-side around the model
    /// streams only — prefill/think/tool time excluded — so tok/s reflects real generation
    /// speed. It stays in one unit: the server's exact token counts when every generating call
    /// reported usage, counted deltas otherwise (see [`turn_timing`]). Both count thinking as
    /// generated work, and calls that produced no output are left out of both halves.
    Finished {
        usage: Option<(u64, u64)>,
        history: Vec<Value>,
        timing: Option<(u64, f64)>,
    },
    /// Auto-compaction finished. On success `history` is the compacted conversation; on
    /// failure it is empty and `error` explains why (the UI keeps its current history).
    Compacted {
        history: Vec<Value>,
        error: Option<String>,
    },
    /// A background `/login` device flow finished for `host` (None = github.com): the stored
    /// credential on success, a human-readable reason on failure. The UI persists it and
    /// re-resolves the Copilot connection.
    LoginFinished(Option<String>, Result<crate::copilot::StoredAuth, String>),
    /// The model's continuation of the half-typed prompt `typed` (raw text, not yet cleaned).
    /// Stale when the input has moved on; the UI checks.
    PromptSuggestion {
        typed: String,
        completion: String,
    },
    /// Result of a background Copilot quota fetch (`None` = failed or no quota reported).
    Quota(Option<crate::copilot::Quota>),
}

#[derive(Debug, Clone)]
pub struct TurnConfig {
    pub model: String,
    pub params: SamplingParams,
    pub system_prompt: String,
    /// Thinking level for Qwen4-style models; `None` = don't send the field.
    pub reasoning_effort: Option<ReasoningEffort>,
}

pub struct Agent {
    /// Behind a mutex so `/login` can swap the client (new Copilot account/endpoint) while
    /// turns run; callers clone it out before awaiting any stream.
    llm: std::sync::Mutex<LlmClient>,
    tools: Arc<Registry>,
}

impl Agent {
    pub fn new(llm: LlmClient, tools: Arc<Registry>) -> Self {
        Self {
            llm: std::sync::Mutex::new(llm),
            tools,
        }
    }

    /// Replace the client in place (e.g. after re-resolving the Copilot connection).
    pub fn set_llm(&self, llm: LlmClient) {
        *crate::lock_unpoisoned(&self.llm) = llm;
    }

    /// Run one user turn. Takes ownership of `history` (full conversation; system prompt
    /// excluded — it is prepended from `cfg`) and returns the updated history plus final
    /// token usage. Errors are surfaced as [`AgentEvent::Note`] events so the UI always
    /// ends up unlocked with a consistent transcript.
    pub async fn run_turn(
        &self,
        mut history: Vec<Value>,
        user_input: &str,
        cfg: &TurnConfig,
        tx: UnboundedSender<AgentEvent>,
        cancel: Arc<AtomicBool>,
    ) -> Result<(Vec<Value>, Option<(u64, u64)>, Option<(u64, f64)>)> {
        let start_len = history.len();
        history.push(json!({ "role": "user", "content": user_input }));

        let mut last_usage: Option<(u64, u64)> = None;
        // Decode-throughput accounting for the whole turn: one sample per model call (tool rounds
        // included), turned into a single figure by [`turn_timing`] at the end.
        let mut samples: Vec<DecodeSample> = Vec::new();
        // Retries spent on the *current* model call: transient failures before anything
        // reaches the UI are retried with backoff (see the two `continue 'step` sites).
        // Reset after every successful call so each tool round gets a fresh budget.
        let mut attempt = 0usize;
        // Where this conversation may safely be left if the turn dies: just after the user
        // message, then after every *complete* tool round (assistant tool calls plus all of their
        // results). A failure rolls back to it rather than discarding the whole turn — the rounds
        // already paid for, and any files they changed, stay in the conversation so the next
        // prompt continues from them instead of asking the model about work it cannot see.
        let mut safe_len = start_len + 1;
        // Complete tool rounds committed to `history` (for the "what survived" note).
        let mut rounds = 0usize;
        let turn_start = Instant::now();

        'step: loop {
            if cancel.load(Ordering::Relaxed) {
                end_turn(&mut history, safe_len, rounds, &tx, NoteKind::Info, "cancelled".into());
                return Ok((history, last_usage, None));
            }

            // ---- stream one assistant turn -----------------------------------
            let mut request_messages: Vec<Value> =
                vec![json!({ "role": "system", "content": cfg.system_prompt })];
            request_messages.extend_from_slice(&history);
            let tools_spec = self.tools.openai_specs();

            // Live context metering: every model call (including tool rounds inside one
            // user turn) refreshes the UI's prompt-size estimate. Without this the bar
            // only counted streamed deltas and badly under-reported agentic turns.
            let prompt_estimate = estimate_history_tokens(&request_messages);
            let _ = tx.send(AgentEvent::ContextEstimate(prompt_estimate));

            let llm = crate::lock_unpoisoned(&self.llm).clone();
            let mut src = match llm
                .chat_stream(
                    &cfg.model,
                    &request_messages,
                    &tools_spec,
                    &cfg.params,
                    cfg.reasoning_effort,
                )
                .await
            {
                Ok(src) => src,
                Err(e) => {
                    // Transport-level failure (connect refused/timed out, TLS, send — no HTTP
                    // answer to this request exists): an identical retry may succeed while a
                    // server restarts or a VPN link comes back. An HTTP status rejection is the
                    // server's deliberate verdict on this exact request; retrying cannot change
                    // it, so those still fail immediately.
                    if !is_transient_transport_error(&e) || attempt + 1 >= STREAM_MAX_ATTEMPTS {
                        log_call_failure(
                            "connect",
                            samples.len() + 1,
                            turn_start.elapsed(),
                            prompt_estimate,
                            &format!("{e:#}"),
                        );
                        end_turn(
                            &mut history,
                            safe_len,
                            rounds,
                            &tx,
                            NoteKind::Error,
                            format!("connection failed: {e:#}"),
                        );
                        return Ok((history, last_usage, None));
                    }
                    attempt += 1;
                    let retrying = wait_to_retry(
                        &tx,
                        "connection failed",
                        &format!("{e:#}"),
                        attempt,
                        STREAM_MAX_ATTEMPTS,
                        retry_backoff(attempt),
                        &cancel,
                    )
                    .await;
                    if !retrying {
                        end_turn(
                            &mut history,
                            safe_len,
                            rounds,
                            &tx,
                            NoteKind::Info,
                            "cancelled".into(),
                        );
                        return Ok((history, last_usage, None));
                    }
                    continue 'step;
                }
            };

            let Call {
                turn,
                mut sample,
                chunks,
                stream_err,
            } = drain_call(&mut src, &tx, &cancel).await;
            sample.seal(turn.usage.map(|(_, c)| c));
            let deltas = sample.deltas; // the sample moves into `samples`; the budget needs it after
            samples.push(sample);

            if let Some(err) = stream_err {
                match retry_stream(&tx, &cancel, &err, deltas, &mut attempt).await {
                    Retry::Again => continue 'step,
                    Retry::Cancelled => {
                        end_turn(
                            &mut history,
                            safe_len,
                            rounds,
                            &tx,
                            NoteKind::Info,
                            "cancelled".into(),
                        );
                        return Ok((history, last_usage, None));
                    }
                    Retry::GiveUp => {
                        log_call_failure(
                            "stream",
                            samples.len(),
                            turn_start.elapsed(),
                            prompt_estimate,
                            &format!("{err} ({chunks} chunks, {deltas} generated deltas)"),
                        );
                        end_turn(
                            &mut history,
                            safe_len,
                            rounds,
                            &tx,
                            NoteKind::Error,
                            format!("stream failed: {}{}", err, lost_link_hint(&err)),
                        );
                        return Ok((history, last_usage, None));
                    }
                }
            }

            attempt = 0; // this model call completed — the next one gets a fresh retry budget

            if cancel.load(Ordering::Relaxed) {
                // Keep any partial assistant text so it is sent on the next turn and the
                // model can finish what it started; in-flight tool-call fragments are
                // dropped (their JSON may be incomplete).
                if !turn.content.is_empty() || !turn.reasoning.is_empty() {
                    history.push(assistant_msg(&turn));
                }
                let _ = tx.send(AgentEvent::Note(
                    NoteKind::Info,
                    format!("cancelled{}", kept_hint(rounds)),
                ));
                return Ok((history, last_usage, None));
            }

            last_usage = turn.usage.or(last_usage);

            // ---- branch: tools or final text ----------------------------------
            if turn.wants_tools() {
                let cancelled = self.run_tool_round(&turn, &mut history, &tx, &cancel).await;
                if cancelled {
                    // The round is incomplete (an assistant tool-call message whose results never
                    // all arrived — strict servers reject that), so it rolls back with the rest.
                    end_turn(
                        &mut history,
                        safe_len,
                        rounds,
                        &tx,
                        NoteKind::Info,
                        "cancelled".into(),
                    );
                    return Ok((history, last_usage, None));
                }
                safe_len = history.len(); // this round is complete and durable
                rounds += 1;
                continue; // next step: model sees the tool results
            }

            // ---- final text ----------------------------------------------------
            history.push(assistant_msg(&turn));
            let timing = turn_timing(&samples);
            return Ok((history, last_usage, timing));
        }
    }

    /// Run every tool call one assistant message asked for and append their results to `history`.
    /// Returns `true` when Esc stopped it part-way — then the round is incomplete and the caller
    /// must roll back rather than keep it.
    async fn run_tool_round(
        &self,
        turn: &AssistantTurn,
        history: &mut Vec<Value>,
        tx: &UnboundedSender<AgentEvent>,
        cancel: &Arc<AtomicBool>,
    ) -> bool {
        // Record the assistant message with its tool calls; reasoning is attached and carried
        // forward for the next step (DeepSeek requires it back). Only named calls are echoed —
        // placeholder parts would break strict servers.
        history.push(assistant_msg_with_calls(turn));

        let calls_owned: Vec<(String, String, String)> = turn
            .real_tool_calls()
            .iter()
            .map(|t| (t.id.clone(), t.name.clone(), t.arguments.clone()))
            .collect();
        for (call_id, call_name, call_args) in &calls_owned {
            if cancel.load(Ordering::Relaxed) {
                return true;
            }
            let args_preview: String = call_args.chars().take(140).collect();
            let _ = tx.send(AgentEvent::ToolStart {
                name: call_name.clone(),
                args_preview,
            });

            let outcome = match serde_json::from_str::<Value>(call_args) {
                Ok(args) => self.tools.run_with_cancel(call_name, &args, cancel.clone()).await,
                Err(e) => crate::tools::ToolOutcome {
                    ok: false,
                    output: format!("error: tool arguments are not valid JSON ({e})"),
                    diff: None,
                    summary: String::new(),
                    lsp_before: None,
                },
            };

            let _ = tx.send(AgentEvent::ToolDone {
                ok: outcome.ok,
                summary: if outcome.summary.is_empty() {
                    first_line(&outcome.output)
                } else {
                    outcome.summary.clone()
                },
                diff: outcome.diff.clone(),
                output: cap_output(&outcome.output),
            });

            history.push(json!({
                "role": "tool",
                "tool_call_id": call_id,
                "content": outcome.output,
            }));
        }
        false
    }

    /// Ask the model how the half-typed prompt `typed` continues, given the tail of `history`.
    /// Returns the raw model text (the caller cleans it). Cheap by construction: a short context,
    /// no tools, no thinking, `SUGGEST_MAX_TOKENS` tokens. Cancel by aborting the task.
    pub async fn complete_prompt(
        &self,
        model: &str,
        history: &[Value],
        typed: &str,
    ) -> Result<String> {
        let tail = &history[history.len().saturating_sub(SUGGEST_CONTEXT_MESSAGES)..];
        let context: Vec<Value> = tail
            .iter()
            .filter(|m| matches!(role_of(m), Some("user") | Some("assistant")))
            .map(|m| {
                let text = m.get("content").and_then(Value::as_str).unwrap_or("");
                json!({ "role": role_of(m).unwrap_or("user"),
                        "content": truncate_chars(text, SUGGEST_CONTEXT_CHARS) })
            })
            .collect();
        let user = format!(
            "Conversation so far:\n{}\nThe user has typed this so far:\n<<<{typed}>>>\nContinue it.",
            render_history_for_summary(&context)
        );
        let messages = vec![
            json!({ "role": "system", "content": SUGGEST_PROMPT }),
            json!({ "role": "user", "content": user }),
        ];
        let params = SamplingParams {
            temperature: 0.2,
            top_p: 1.0,
            top_k: None,
            max_tokens: Some(SUGGEST_MAX_TOKENS),
        };
        let cancel = AtomicBool::new(false);
        let llm = self.llm.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let mut src = llm
            .chat_stream(model, &messages, &[], &params, Some(ReasoningEffort::None_))
            .await?;
        let mut turn = AssistantTurn::default();
        while let Some(ev) = src.next_event(&cancel).await? {
            turn.apply(&ev);
        }
        Ok(turn.content)
    }

    /// Compact `history`: summarize everything older than the recent tail into one message
    /// and return `[summary-user, ack-assistant] ++ tail`. The tail always starts at a
    /// user-message boundary, so no assistant tool call is ever separated from its tool
    /// results. On any failure the original history is returned untouched (with `Err`),
    /// letting the caller decide whether to keep going.
    pub async fn compact(
        &self,
        history: Vec<Value>,
        cfg: &TurnConfig,
    ) -> Result<(Vec<Value>, Option<(u64, u64)>)> {
        let Some(split) = compaction_split(&history, COMPACT_KEEP_TAIL) else {
            return Ok((history, None)); // too short to be worth compacting
        };
        let transcript = render_history_for_summary(&history[..split]);
        let request_messages = vec![
            json!({ "role": "system", "content": COMPACTION_PROMPT }),
            json!({ "role": "user", "content": transcript }),
        ];

        let cancel = Arc::new(AtomicBool::new(false)); // compaction is short; not cancellable via Esc
        let llm = crate::lock_unpoisoned(&self.llm).clone();
        let mut src = llm
            .chat_stream(&cfg.model, &request_messages, &[], &cfg.params, None)
            .await?;
        let mut turn = AssistantTurn::default();
        loop {
            match src.next_event(&cancel).await {
                Ok(Some(ev)) => turn.apply(&ev),
                Ok(None) => break,
                Err(e) => bail!("compaction stream failed: {e:#}"),
            }
        }
        let summary = turn.content.trim();
        if summary.is_empty() {
            bail!("compaction returned an empty summary");
        }

        let mut new_history = vec![json!({
            "role": "user",
            "content": format!(
                "[Context compacted — automatic summary of the earlier conversation]\n{summary}"
            ),
        })];
        // An assistant ack keeps role alternation strict (some servers reject two
        // consecutive user messages) and costs a handful of tokens per request.
        new_history.push(json!({
            "role": "assistant",
            "content": "Understood — I have the summary and will continue from there."
        }));
        new_history.extend_from_slice(&history[split..]);
        Ok((new_history, turn.usage))
    }
}

/// Outcome of deciding what to do about a failed model call.
enum Retry {
    /// Send the request again (the note announcing it has already gone out).
    Again,
    /// Esc interrupted the backoff — end the turn as cancelled.
    Cancelled,
    /// The budget is spent: report the failure and end the turn.
    GiveUp,
}

/// Retry a failed stream, or give up on it. A retry restarts the request from scratch, so whatever
/// the attempt already showed is discarded first (`StreamReset`) — safe because tools have not run
/// for this call and history is untouched, whether the link died during prefill or mid-answer.
///
/// The budget grows when the attempt had already produced a real answer (see [`attempt_budget`]):
/// losing most of a long generation to one hiccup is worth more tries than failing to connect at
/// all, because each restart costs the model its whole output — and those late drops are exactly
/// what ended long agentic turns before.
async fn retry_stream(
    tx: &UnboundedSender<AgentEvent>,
    cancel: &AtomicBool,
    err: &str,
    deltas: u64,
    attempt: &mut usize,
) -> Retry {
    let budget = attempt_budget(deltas);
    if *attempt + 1 >= budget {
        return Retry::GiveUp;
    }
    let _ = tx.send(AgentEvent::StreamReset);
    *attempt += 1;
    let delay = retry_backoff(*attempt);
    let retrying = wait_to_retry(tx, "stream failed", err, *attempt, budget, delay, cancel).await;
    if retrying {
        Retry::Again
    } else {
        Retry::Cancelled
    }
}

/// Suffix for a link that died silently: os error 110/104 means the OS only just noticed (VPN drop,
/// sleep, Wi-Fi switch), which is not a server or model failure and worth saying so.
fn lost_link_hint(err: &str) -> &'static str {
    if err.contains("os error 110") || err.contains("os error 104") {
        " — connection lost (network dropped; retry the prompt)"
    } else {
        ""
    }
}

/// What one model call produced: its assembled answer, decode accounting for it, how far the
/// stream got, and the failure that ended it (`None` when it ran to completion — including a
/// stream cut short without `[DONE]`, which counts as a failure too; see [`drain_call`]).
struct Call {
    turn: AssistantTurn,
    sample: DecodeSample,
    /// SSE events received, generated or not.
    chunks: usize,
    stream_err: Option<String>,
}

/// Read one response to the end, forwarding tokens and reasoning as they arrive. A stream that
/// stops at EOF with no `[DONE]` *and* no finish reason is reported as a failure rather than an
/// answer: the server closed mid-generation (context limit reached, worker recycled, proxy
/// timeout), and accepting it would commit a half-written reply — or a tool call whose JSON never
/// arrived — as though the model had finished. Cancellation is not a failure; the caller checks
/// the cancel flag itself.
async fn drain_call(
    src: &mut crate::openai::EventSource,
    tx: &UnboundedSender<AgentEvent>,
    cancel: &AtomicBool,
) -> Call {
    let mut turn = AssistantTurn::default();
    // Decode accounting for this model call (see [`DecodeSample`]).
    let mut sample = DecodeSample::default();
    let mut chunks = 0usize;
    let mut stream_err = None;
    loop {
        match src.next_event(cancel).await {
            Ok(Some(ev)) => {
                chunks += 1;
                if is_generated(&ev) {
                    sample.record(Instant::now());
                }
                match &ev {
                    ChunkEvent::Token(t) => {
                        let _ = tx.send(AgentEvent::Token(t.clone()));
                    }
                    ChunkEvent::Reasoning(t) => {
                        let _ = tx.send(AgentEvent::Reasoning(t.clone()));
                    }
                    _ => {}
                }
                turn.apply(&ev);
            }
            Ok(None) => break, // [DONE] / EOF / cancel — told apart below
            Err(e) => {
                stream_err = Some(format!("{e:#}"));
                break;
            }
        }
    }
    // no [DONE], no finish reason: the server stopped talking mid-answer
    let cut_short = stream_err.is_none()
        && src.end() == crate::openai::StreamEnd::Eof
        && turn.finish_reason.is_none();
    if cut_short {
        stream_err = Some("server closed the connection before finishing".to_string());
    }
    Call {
        turn,
        sample,
        chunks,
        stream_err,
    }
}

/// True when a `chat_stream` failure happened at the transport layer — connect refused or
/// timed out, TLS handshake, send failure — meaning no HTTP answer to this request exists
/// and an identical retry may succeed. Detection: only transport failures carry a
/// `reqwest::Error` in their chain; an HTTP status rejection is a plain message built from
/// the server's deliberate answer, so it never matches and is never retried.
fn is_transient_transport_error(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.is::<reqwest::Error>())
}

/// End a turn: roll the conversation back to its last safe point (the `safe_len` bookkeeping in
/// [`Agent::run_turn`]) and report `note`, suffixed with how much of the turn survived when any
/// did. The history handed back is always one the server will accept — it never ends inside a
/// tool round — so the user can continue instead of repeating the whole prompt.
fn end_turn(
    history: &mut Vec<Value>,
    safe_len: usize,
    rounds: usize,
    tx: &UnboundedSender<AgentEvent>,
    kind: NoteKind,
    msg: String,
) {
    history.truncate(safe_len);
    let _ = tx.send(AgentEvent::Note(kind, format!("{msg}{}", kept_hint(rounds))));
}

/// " — 3 tool rounds done and kept; send `continue` to pick up from there", or nothing when the
/// turn had committed no round yet.
fn kept_hint(rounds: usize) -> String {
    if rounds == 0 {
        return String::new();
    }
    let plural = if rounds == 1 { "round" } else { "rounds" };
    format!(" — {rounds} tool {plural} done and kept; send `continue` to pick up from there")
}

/// One line per failed model call, with the context that makes a report diagnosable: which call
/// in the turn it was, how long the turn had been running, how far the stream got, and how big the
/// prompt was (an oversized context is what makes a server drop a connection mid-generation).
fn log_call_failure(
    phase: &str,
    call_no: usize,
    turn_elapsed: Duration,
    prompt_tokens: u64,
    detail: &str,
) {
    tracing::warn!(
        phase,
        call_no,
        ?turn_elapsed,
        prompt_tokens,
        "model call failed: {detail}"
    );
}

/// How many tries one model call gets, given how far the failed attempt had got. A call that had
/// already streamed a real answer earns [`STREAM_MAX_ATTEMPTS_LATE`]; anything else (nothing
/// generated: connect failure, dead prefill) keeps the smaller [`STREAM_MAX_ATTEMPTS`].
fn attempt_budget(deltas: u64) -> usize {
    if deltas >= LATE_DROP_DELTAS {
        STREAM_MAX_ATTEMPTS_LATE
    } else {
        STREAM_MAX_ATTEMPTS
    }
}

/// Longest wait between retries. The doubling below would otherwise reach 8 s on the late-drop
/// budget, which is longer than a user should stare at a stalled turn without Esc being the
/// obvious way out.
const RETRY_BACKOFF_MAX: Duration = Duration::from_secs(4);

/// Backoff before retry `attempt` (1-based): 1 s, then 2 s, capped — long enough for a restarting
/// server or a re-established link, short enough that the UI never feels hung. No jitter: there is
/// exactly one client per server here, so nothing to desynchronize.
fn retry_backoff(attempt: usize) -> Duration {
    Duration::from_secs(1u64 << attempt.saturating_sub(1)).min(RETRY_BACKOFF_MAX)
}

/// Announce an imminent retry as an Info note and sleep out the backoff, re-checking
/// `cancel` every 100 ms so Esc interrupts the wait. Returns `false` when cancelled —
/// callers must then end the turn on the cancelled path instead of retrying again.
async fn wait_to_retry(
    tx: &UnboundedSender<AgentEvent>,
    what: &str,
    detail: &str,
    attempt: usize,
    budget: usize,
    delay: Duration,
    cancel: &AtomicBool,
) -> bool {
    let _ = tx.send(AgentEvent::Note(
        NoteKind::Info,
        format!(
            "{what} ({detail}) — retry {attempt}/{} in {}s",
            budget.saturating_sub(1),
            delay.as_secs()
        ),
    ));
    sleep_cancellable(delay, cancel).await
}

/// Sleep `delay` while polling `cancel` every 100 ms (Esc must interrupt a backoff wait);
/// `false` if the flag was seen set.
async fn sleep_cancellable(delay: Duration, cancel: &AtomicBool) -> bool {
    let mut left = delay;
    while !left.is_zero() {
        if cancel.load(Ordering::Relaxed) {
            return false;
        }
        let nap = left.min(Duration::from_millis(100));
        tokio::time::sleep(nap).await;
        left = left.saturating_sub(nap);
    }
    !cancel.load(Ordering::Relaxed)
}

/// Split point for compaction: index where the kept tail starts. The tail is at least
/// `keep_tail` messages, extended *backward* to the nearest preceding user-message
/// boundary so tool results are never orphaned from their assistant call and the tail
/// always begins at a clean conversation turn. `None` when there is nothing meaningful
/// to summarize (short history or no user boundary with enough prefix).
pub fn compaction_split(history: &[Value], keep_tail: usize) -> Option<usize> {
    let n = history.len();
    if n <= keep_tail + 2 {
        return None; // everything fits in the tail anyway
    }
    // Start from the earliest acceptable tail position and walk backward to find a
    // user-message boundary. This guarantees the tail includes at least `keep_tail`
    // messages *and* starts at a clean turn, even when the last few messages are all
    // tool/assistant (no user message near the end).
    let mut start = (n - keep_tail).min(n.saturating_sub(1));
    while start > 2 && role_of(&history[start]) != Some("user") {
        start -= 1;
    }
    if start < 2 || role_of(history.get(start).unwrap_or(&Value::Null)) != Some("user") {
        return None; // no user boundary found with enough prefix to summarize
    }
    Some(start)
}

fn role_of(m: &Value) -> Option<&str> {
    m.get("role").and_then(Value::as_str)
}

/// Render messages as plain text for the summarizer. Tool outputs are truncated per
/// message and the whole transcript is capped, so the summary request itself stays small.
pub fn render_history_for_summary(history: &[Value]) -> String {
    let mut out = String::new();
    for m in history {
        match role_of(m) {
            Some("user") | Some("assistant") => {
                let label = if role_of(m) == Some("user") {
                    "USER"
                } else {
                    "ASSISTANT"
                };
                let content = m.get("content").and_then(Value::as_str).unwrap_or("");
                out.push_str(&format!("{label}: {content}\n"));
                if let Some(calls) = m.get("tool_calls").and_then(Value::as_array) {
                    for c in calls {
                        let name = c
                            .pointer("/function/name")
                            .and_then(Value::as_str)
                            .unwrap_or("?");
                        let args = c
                            .pointer("/function/arguments")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        out.push_str(&format!(
                            "  [tool call] {name} {}\n",
                            truncate_chars(args, 200)
                        ));
                    }
                }
            }
            Some("tool") => {
                let content = m.get("content").and_then(Value::as_str).unwrap_or("");
                out.push_str(&format!("TOOL RESULT: {}\n", truncate_chars(content, 500)));
            }
            _ => {} // system / unknown roles are not part of the conversation
        }
    }
    if out.chars().count() > SUMMARY_INPUT_CAP {
        // Keep the most recent content (the oldest is the least relevant). Walk backward
        // by chars so the slice never lands mid-UTF-8-sequence.
        let start = match out.char_indices().rev().nth(SUMMARY_INPUT_CAP - 1) {
            Some((i, _)) => i,
            None => 0,
        };
        out = format!("...(earlier context truncated)...\n{}", &out[start..]);
    }
    out
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    format!("{}…", s.chars().take(max).collect::<String>())
}

/// True for events that carry model output: the answer, its thinking, and tool-call arguments.
/// Usage and finish-reason markers are protocol chatter around the generation — they neither count
/// as work nor move the decode clock (the usage chunk in particular arrives *after* the last token).
fn is_generated(ev: &ChunkEvent) -> bool {
    matches!(
        ev,
        ChunkEvent::Token(_) | ChunkEvent::Reasoning(_) | ChunkEvent::ToolCallDelta { .. }
    )
}

/// One model call's contribution to a turn's throughput figure.
#[derive(Debug, Default)]
struct DecodeSample {
    /// Deltas that carried model output — the fallback token count (see [`turn_timing`]).
    deltas: u64,
    first: Option<Instant>,
    last: Option<Instant>,
    /// The server's exact completion-token count for this call, when it reported one.
    usage_tokens: Option<u64>,
}

impl DecodeSample {
    /// Record one generated delta at `now`: the window opens on the first and closes on the last,
    /// so prefill before the first token and everything after the stream ends stay out of it.
    fn record(&mut self, now: Instant) {
        self.first.get_or_insert(now);
        self.last = Some(now);
        self.deltas += 1;
    }

    /// Attach the server's usage figure and note — in the log, not the UI — how far counted deltas
    /// are from it. One SSE delta is not always one token (servers batch them), so the fallback
    /// path's error is measured rather than assumed.
    fn seal(&mut self, usage_tokens: Option<u64>) {
        self.usage_tokens = usage_tokens;
        if let Some(exact) = usage_tokens {
            log_delta_drift(self.deltas, exact);
        }
    }

    /// Seconds spent generating this call's output.
    fn secs(&self) -> f64 {
        match (self.first, self.last) {
            (Some(t0), Some(t1)) => t1.saturating_duration_since(t0).as_secs_f64(),
            _ => 0.0,
        }
    }

    /// True when this call actually produced output: a stream that only reported a finish reason
    /// (or died right after connecting) cost no generation time and must not enter the figure.
    fn generated(&self) -> bool {
        self.deltas > 0
    }
}

/// Log when counted deltas and the server's exact count disagree by more than ~15%: that is the
/// fallback path (no usage reported) being wrong by that factor, worth knowing per provider.
fn log_delta_drift(deltas: u64, exact: u64) {
    if deltas == 0 || exact == 0 {
        return;
    }
    let ratio = exact as f64 / deltas as f64;
    if (ratio - 1.0).abs() > 0.15 {
        tracing::info!(deltas, exact, ratio, "streamed deltas differ from server token count");
    }
}

/// `(generated_tokens, decode_secs)` for a whole turn, or `None` when nothing was generated.
///
/// The figure stays in **one unit**: the server's exact token counts when every generating call
/// reported usage, counted deltas otherwise. Summing exact tokens and delta counts together would
/// give a number that is neither — and both count thinking as generated work, so a reasoning model
/// is not penalised for the time it spends thinking. Calls that generated nothing are left out of
/// both halves.
fn turn_timing(samples: &[DecodeSample]) -> Option<(u64, f64)> {
    let generating: Vec<&DecodeSample> = samples.iter().filter(|s| s.generated()).collect();
    if generating.is_empty() {
        return None;
    }
    let secs: f64 = generating.iter().map(|s| s.secs()).sum();
    if secs <= 0.0 {
        return None;
    }
    let counted: u64 = generating.iter().map(|s| s.deltas).sum();
    let mut exact = 0u64;
    for s in &generating {
        match s.usage_tokens {
            Some(n) => exact += n,
            None => {
                exact = 0; // one call without usage drops the whole figure to counted deltas
                break;
            }
        }
    }
    // Exact when every call reported it and it is non-zero; deltas are the consistent fallback.
    let tokens = if exact > 0 { exact } else { counted };
    (tokens > 0).then_some((tokens, secs))
}

/// Rough token estimate for a history (no server round-trip): ~4 chars per token plus a
/// small per-message overhead. Used before the first usage report and after compaction,
/// where the summarizer's own usage no longer describes the new context size.
pub fn estimate_history_tokens(history: &[Value]) -> u64 {
    let mut chars = 0usize;
    for m in history {
        if let Some(s) = m.get("content").and_then(Value::as_str) {
            chars += s.chars().count();
        }
        if let Some(calls) = m.get("tool_calls").and_then(Value::as_array) {
            for c in calls {
                if let Some(a) = c.pointer("/function/arguments").and_then(Value::as_str) {
                    chars += a.chars().count();
                }
            }
        }
    }
    chars as u64 / 4 + history.len() as u64
}

/// Build an assistant history entry (no tool calls), attaching `reasoning_content` when
/// the model streamed reasoning (required back by DeepSeek-style servers on
/// tool-carrying requests; harmless — ignored — for others). Tool-carrying turns use
/// [`assistant_msg_with_calls`] instead.
fn assistant_msg(turn: &AssistantTurn) -> Value {
    let mut msg = json!({
        "role": "assistant",
        "content": if turn.content.is_empty() { Value::Null } else { Value::String(turn.content.clone()) },
    });
    if !turn.reasoning.is_empty() {
        msg["reasoning_content"] = json!(turn.reasoning);
    }
    msg
}

/// Assistant entry carrying the accumulated (named, id-assigned) tool calls plus any
/// streamed reasoning — see `assistant_msg` for the reasoning note.
fn assistant_msg_with_calls(turn: &AssistantTurn) -> Value {
    let calls_json: Vec<Value> = turn
        .real_tool_calls()
        .iter()
        .map(|t| {
            json!({
                "id": t.id,
                "type": "function",
                "function": { "name": t.name, "arguments": t.arguments }
            })
        })
        .collect();
    let mut msg = assistant_msg(turn);
    msg["tool_calls"] = Value::Array(calls_json);
    msg
}

/// Most of a tool's output the UI keeps for display (the model still sees all of it).
const OUTPUT_KEEP_CHARS: usize = 8_000;

/// Marker appended when [`cap_output`] actually cut something, so the UI never shows a
/// silently-truncated blob that looks like complete output.
const TRUNCATION_MARKER: &str = "\n… [output truncated]";

/// `s` cut to `OUTPUT_KEEP_CHARS` on a char boundary; a truncation marker is appended
/// when content was actually dropped.
pub(crate) fn cap_output(s: &str) -> String {
    if s.chars().count() <= OUTPUT_KEEP_CHARS {
        return s.to_string();
    }
    let mut out: String = s.chars().take(OUTPUT_KEEP_CHARS).collect();
    out.push_str(TRUNCATION_MARKER);
    out
}

/// First line of a tool output, capped — used for transcript summaries and for
/// rebuilding them from persisted history.
pub(crate) fn first_line(s: &str) -> String {
    s.lines().next().unwrap_or("").chars().take(100).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::AtomicUsize;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    // ---- decode-throughput accounting -------------------------------------------------

    /// One generated delta recorded `at` seconds after the test's zero instant.
    fn sample_at(zero: Instant, secs: f64) -> DecodeSample {
        let mut s = DecodeSample::default();
        s.record(zero + Duration::from_secs_f64(secs));
        s
    }

    #[test]
    fn only_generated_deltas_open_and_close_the_window() {
        // prefill before the first token and the usage chunk after the last one are not generation:
        // a sample that never saw a generated delta contributes no time at all
        let empty = DecodeSample::default();
        assert!(!empty.generated());
        assert_eq!(empty.secs(), 0.0);

        let zero = Instant::now();
        let mut s = sample_at(zero, 1.0);
        s.record(zero + Duration::from_secs_f64(3.0));
        assert!(s.generated());
        assert!((s.secs() - 2.0).abs() < 1e-6, "{}", s.secs());

        // protocol chatter is not model output
        assert!(!is_generated(&ChunkEvent::Done { finish_reason: Some("stop".into()), usage: None }));
        assert!(is_generated(&ChunkEvent::Token("hi".into())));
        assert!(is_generated(&ChunkEvent::Reasoning("hm".into())));
        assert!(is_generated(&ChunkEvent::ToolCallDelta { index: 0, id: None, name: None, arguments: "{}".into() }));
    }

    #[test]
    fn calls_that_generated_nothing_are_left_out_of_both_halves() {
        let zero = Instant::now();
        let mut quiet = DecodeSample::default();
        quiet.seal(Some(500)); // a call that only reported usage generated nothing measurable
        let mut loud = sample_at(zero, 0.0);
        loud.record(zero + Duration::from_secs_f64(2.0));
        let timing = turn_timing(&[quiet, loud]).expect("timing");
        assert_eq!(timing.0, 2, "the silent call's 500 tokens must not enter the count");
        assert!((timing.1 - 2.0).abs() < 1e-6);
        // nothing generated at all → no figure rather than a divide-by-zero or a made-up rate
        assert_eq!(turn_timing(&[]), None);
        assert_eq!(turn_timing(&[DecodeSample::default()]), None);
    }

    #[test]
    fn exact_tokens_are_used_only_when_every_call_reports_them() {
        let zero = Instant::now();
        let mut a = sample_at(zero, 0.0);
        a.record(zero + Duration::from_secs_f64(2.0));
        a.seal(Some(100)); // exact count differs wildly from the delta count on purpose

        // both calls reported usage → exact tokens win over counted deltas
        let mut b = sample_at(zero, 2.0);
        b.record(zero + Duration::from_secs_f64(4.0));
        b.seal(Some(50));
        let (tokens, secs) = turn_timing(&[a, b]).expect("timing");
        assert_eq!(tokens, 150, "exact counts must not be mixed with delta counts");
        assert!((secs - 4.0).abs() < 1e-6);

        // one call without usage → the whole figure falls back to counted deltas (one unit)
        let mut a2 = sample_at(zero, 0.0);
        a2.record(zero + Duration::from_secs_f64(2.0));
        a2.seal(Some(100));
        let c = sample_at(zero, 2.0);
        let (tokens2, _) = turn_timing(&[a2, c]).expect("timing");
        assert_eq!(tokens2, 3, "mixed units are worse than a consistent approximation");
    }

    #[test]
    fn a_usage_report_of_zero_falls_back_to_counted_deltas() {
        let zero = Instant::now();
        let mut s = sample_at(zero, 0.0);
        s.record(zero + Duration::from_secs_f64(1.0));
        s.seal(Some(0)); // server reported nothing usable
        let (tokens, _) = turn_timing(&[s]).expect("timing");
        assert_eq!(tokens, 2, "two deltas were recorded");
    }

    fn user(s: &str) -> Value {
        json!({ "role": "user", "content": s })
    }
    fn assistant_tool_call(id: &str) -> Value {
        json!({
            "role": "assistant",
            "content": null,
            "tool_calls": [{ "id": id, "type": "function",
                "function": { "name": "read", "arguments": "{\"path\":\"a.rs\"}" } }]
        })
    }
    fn tool_result(id: &str) -> Value {
        json!({ "role": "tool", "tool_call_id": id, "content": "file contents here" })
    }

    #[test]
    fn split_returns_none_for_short_histories() {
        let h = vec![user("a"), user("b")];
        assert_eq!(compaction_split(&h, COMPACT_KEEP_TAIL), None);
        // keep_tail + 2 messages is still "everything fits"
        let h: Vec<Value> = (0..COMPACT_KEEP_TAIL + 2)
            .map(|i| user(&i.to_string()))
            .collect();
        assert_eq!(compaction_split(&h, COMPACT_KEEP_TAIL), None);
    }

    #[test]
    fn split_moves_backward_to_a_user_boundary() {
        // Layout (keep_tail = 6): u0..u3, [call,result], u4..u7 → n=10, naive tail start
        // is index 4 — the assistant tool call. The split must move *backward* to the
        // nearest preceding user message so the kept tail starts at a clean turn boundary.
        let mut h: Vec<Value> = (0..4).map(|i| user(&format!("u{i}"))).collect();
        h.push(assistant_tool_call("c1"));
        h.push(tool_result("c1"));
        for i in 4..8 {
            h.push(user(&format!("u{i}")));
        }
        assert_eq!(h.len(), 10);
        let split = compaction_split(&h, COMPACT_KEEP_TAIL).expect("a split");
        // Backward from index 4: history[4] is assistant (tool call), history[3] is u3 → split=3
        assert_eq!(split, 3);
        assert_eq!(role_of(&h[split]), Some("user"));
    }

    #[test]
    fn split_finds_user_boundary_when_tail_has_none() {
        // The bug that caused auto-compaction to never fire: last messages are all
        // tool/assistant with no user near the end. Backward scan must still find one.
        let mut h = vec![user("start"), user("second")];
        for i in 0..8 {
            h.push(assistant_tool_call(&format!("c{i}")));
            h.push(tool_result(&format!("c{i}")));
        }
        // n=18, keep_tail=6 → naive start=12 (tool result). Walk backward: indices 12..2
        // are all tool/assistant until index 1 ("second"). Split should be 1... but that's <2.
        // Actually index 0 is "start", index 1 is "second". start must be >=2, so None.
        // Add more user messages at the front to make a valid split possible.
        let mut h2 = vec![user("a"), user("b"), user("c")];
        for i in 0..8 {
            h2.push(assistant_tool_call(&format!("c{i}")));
            h2.push(tool_result(&format!("c{i}")));
        }
        // n=19, keep_tail=6 → naive start=13. Backward: 13(tool),12(assist),...,3(user "c").
        let split =
            compaction_split(&h2, COMPACT_KEEP_TAIL).expect("split found via backward scan");
        assert_eq!(role_of(&h2[split]), Some("user"));
        assert!(split >= 2);
    }

    #[test]
    fn split_never_orphans_a_tool_result() {
        // history: user, [call,result] x N — every possible tail start keeps pairs whole.
        let mut h = vec![user("start")];
        for i in 0..6 {
            h.push(assistant_tool_call(&format!("c{i}")));
            h.push(tool_result(&format!("c{i}")));
        }
        if let Some(split) = compaction_split(&h, COMPACT_KEEP_TAIL) {
            assert_eq!(role_of(&h[split]), Some("user"));
        }
    }

    #[test]
    fn summary_render_covers_roles_and_truncates() {
        let h = vec![
            user("fix the bug in src/main.rs"),
            json!({ "role": "assistant", "content": "on it", "reasoning_content": "hidden" }),
            assistant_tool_call("c1"),
            tool_result("c1"),
        ];
        let text = render_history_for_summary(&h);
        assert!(text.contains("USER: fix the bug in src/main.rs"));
        assert!(text.contains("ASSISTANT: on it"));
        assert!(text.contains("[tool call] read"));
        assert!(text.contains("TOOL RESULT: file contents here"));
        // reasoning is chain-of-thought, not conversation — kept out of the summary input
        assert!(!text.contains("hidden"));

        let long = user(&"x".repeat(2000));
        let text = render_history_for_summary(&[long]);
        assert!(text.len() < 3000); // content itself is not truncated for user messages,
        // but tool results are — sanity-check the cap path below.
    }

    #[test]
    fn summary_input_is_capped() {
        let big: Vec<Value> = (0..200).map(|_| user(&"y".repeat(1000))).collect();
        let text = render_history_for_summary(&big);
        assert!(text.chars().count() <= SUMMARY_INPUT_CAP + 64);
    }

    #[test]
    fn estimate_tokens_scales_with_content() {
        assert_eq!(estimate_history_tokens(&[]), 0);
        let small = vec![user("hello")];
        let big = vec![user(&"z".repeat(4000))];
        let e_small = estimate_history_tokens(&small);
        let e_big = estimate_history_tokens(&big);
        assert!(e_big > e_small * 10);
        // ~4 chars/token + 1 per message
        assert_eq!(e_small, 5 / 4 + 1);
    }

    #[test]
    fn cap_output_keeps_a_bounded_prefix_on_char_boundaries() {
        assert_eq!(cap_output("short"), "short");
        let long = "é".repeat(OUTPUT_KEEP_CHARS + 50);
        let capped = cap_output(&long);
        // prefix preserved on a char boundary, plus the truncation marker
        assert_eq!(
            capped.chars().count(),
            OUTPUT_KEEP_CHARS + TRUNCATION_MARKER.chars().count()
        );
        assert!(capped.ends_with(TRUNCATION_MARKER));
    }

    #[test]
    fn truncate_chars_marks_cuts() {
        assert_eq!(truncate_chars("abc", 5), "abc");
        assert_eq!(truncate_chars("abcdef", 3), "abc…");
    }

    // ---- retry integration harness -------------------------------------------
    //
    // Tiny TCP servers playing a failing/flaky OpenAI-compatible endpoint on 127.0.0.1,
    // so the whole run_turn path (connect → SSE parse → abort/recover) runs offline.

    fn test_cfg() -> TurnConfig {
        TurnConfig {
            model: "m".into(),
            params: SamplingParams {
                temperature: 0.2,
                top_p: 0.95,
                top_k: None,
                max_tokens: None,
            },
            system_prompt: "sys".into(),
            reasoning_effort: None,
        }
    }

    fn has_note(notes: &[(NoteKind, String)], kind: NoteKind, substr: &str) -> bool {
        notes.iter().any(|(k, t)| *k == kind && t.contains(substr))
    }

    /// Run one turn against `url` and collect the notes the UI would have shown.
    async fn drive(
        url: &str,
        tag: &str,
        cancel: Arc<AtomicBool>,
    ) -> (Vec<Value>, Vec<(NoteKind, String)>) {
        let root = std::env::temp_dir().join(format!("re-test-agent-retry-{tag}"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let agent = Agent::new(
            LlmClient::new(url, ""),
            Arc::new(Registry::new(root.clone(), &[])),
        );
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (history, _usage, _timing) = agent
            .run_turn(vec![], "go", &test_cfg(), tx, cancel)
            .await
            .unwrap();
        let mut notes = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let AgentEvent::Note(kind, text) = ev {
                notes.push((kind, text));
            }
        }
        std::fs::remove_dir_all(&root).ok();
        (history, notes)
    }

    /// Read one HTTP request (headers + Content-Length body) off the socket and discard it.
    async fn read_request(sock: &mut tokio::net::TcpStream) {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            let n = sock.read(&mut chunk).await.unwrap_or(0);
            if n == 0 {
                return;
            }
            buf.extend_from_slice(&chunk[..n]);
            let text = String::from_utf8_lossy(&buf).to_string();
            if let Some(split) = text.find("\r\n\r\n") {
                let len = text[..split]
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .and_then(|v| v.trim().parse::<usize>().ok())
                    })
                    .unwrap_or(0);
                if text.len() >= split + 4 + len {
                    return;
                }
            }
        }
    }

    const SSE_HEAD: &str =
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";

    fn sse_answer(content: &str) -> String {
        format!(
            "data: {{\"choices\":[{{\"delta\":{{\"content\":\"{content}\"}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n"
        )
    }

    /// First `fail_first` connections are dropped without any answer (transport-level
    /// failure); later ones reply with a canned finished SSE stream. Counts connections.
    async fn flaky_server(fail_first: usize, answer: &'static str) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let conns = Arc::new(AtomicUsize::new(0));
        let counter = conns.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                if counter.fetch_add(1, Ordering::Relaxed) < fail_first {
                    drop(sock); // closed before any response → reqwest transport error
                    continue;
                }
                tokio::spawn(async move {
                    read_request(&mut sock).await;
                    let _ = sock
                        .write_all(format!("{SSE_HEAD}{}", sse_answer(answer)).as_bytes())
                        .await;
                    let _ = sock.shutdown().await;
                });
            }
        });
        (url, conns)
    }

    /// Holds each connection open for `hold`, then drops it without answering — a
    /// cancel-settable window for the backoff test. Counts nothing by design.
    async fn slow_drop_server(hold: Duration) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                tokio::spawn(async move {
                    read_request(&mut sock).await;
                    tokio::time::sleep(hold).await;
                    drop(sock);
                });
            }
        });
        url
    }

    /// Answers every request with `code` and a small JSON body. Counts connections.
    async fn status_server(code: u16) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let conns = Arc::new(AtomicUsize::new(0));
        let counter = conns.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                counter.fetch_add(1, Ordering::Relaxed);
                tokio::spawn(async move {
                    read_request(&mut sock).await;
                    let body = br#"{"error":"no"}"#;
                    let head = format!(
                        "HTTP/1.1 {code} Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(body).await;
                    let _ = sock.shutdown().await;
                });
            }
        });
        (url, conns)
    }

    /// First `truncate_first` connections send one complete token delta then hang up mid-body
    /// (declared Content-Length far larger than what was written): the client parses the
    /// token, then hits a stream error. Later connections answer with a canned finished SSE
    /// stream. Counts connections.
    async fn truncate_then_server(
        truncate_first: usize,
        answer: &'static str,
    ) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let conns = Arc::new(AtomicUsize::new(0));
        let counter = conns.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let truncate = counter.fetch_add(1, Ordering::Relaxed) < truncate_first;
                tokio::spawn(async move {
                    read_request(&mut sock).await;
                    if truncate {
                        let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 4096\r\nConnection: close\r\n\r\n";
                        let _ = sock.write_all(head.as_bytes()).await;
                        let _ = sock
                            .write_all(br#"data: {"choices":[{"delta":{"content":"partial"}}]}"#)
                            .await;
                        let _ = sock.write_all(b"\n\n").await;
                    } else {
                        let _ = sock
                            .write_all(format!("{SSE_HEAD}{}", sse_answer(answer)).as_bytes())
                            .await;
                    }
                    let _ = sock.shutdown().await;
                });
            }
        });
        (url, conns)
    }

    #[tokio::test]
    async fn transient_connect_failure_is_retried_and_the_turn_recovers() {
        let (url, conns) = flaky_server(1, "Hello").await;
        let (history, notes) = drive(&url, "recover", Arc::new(AtomicBool::new(false))).await;
        assert_eq!(
            conns.load(Ordering::Relaxed),
            2,
            "one failed attempt + one retry"
        );
        assert_eq!(
            history
                .last()
                .and_then(|m| m.get("content"))
                .and_then(Value::as_str),
            Some("Hello")
        );
        assert!(has_note(&notes, NoteKind::Info, "retry"), "{notes:?}");
        assert!(notes.iter().all(|(k, _)| *k == NoteKind::Info), "{notes:?}");
    }

    #[tokio::test]
    async fn http_rejection_is_final_and_never_retried() {
        let (url, conns) = status_server(400).await;
        let (history, notes) = drive(&url, "http400", Arc::new(AtomicBool::new(false))).await;
        assert_eq!(
            conns.load(Ordering::Relaxed),
            1,
            "a 4xx verdict must not be re-sent"
        );
        assert!(has_note(&notes, NoteKind::Error, "HTTP 400"), "{notes:?}");
        // the turn rolls back to just the user message — no dangling assistant entry
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].get("role").and_then(Value::as_str), Some("user"));
    }

    #[tokio::test]
    async fn mid_stream_failures_exhaust_the_budget_then_surface() {
        // Every attempt shows a token then dies: still retried (StreamReset clears the shown
        // text each time), but bounded — after the budget the failure surfaces as before.
        let (url, conns) = truncate_then_server(usize::MAX, "never").await;
        let (history, notes) = drive(
            &url,
            "midstream-exhausted",
            Arc::new(AtomicBool::new(false)),
        )
        .await;
        assert_eq!(conns.load(Ordering::Relaxed), STREAM_MAX_ATTEMPTS);
        assert!(
            has_note(&notes, NoteKind::Error, "stream failed"),
            "{notes:?}"
        );
        let retries: Vec<_> = notes
            .iter()
            .filter(|(k, t)| *k == NoteKind::Info && t.contains("retry"))
            .collect();
        assert_eq!(retries.len(), STREAM_MAX_ATTEMPTS - 1, "{notes:?}");
        assert_eq!(history.len(), 1); // rolled back to the user message
    }

    #[tokio::test]
    async fn mid_stream_failure_is_retried_and_the_answer_completes() {
        // The disconnect happens *after* a token was shown: the retry still recovers, and
        // history carries exactly the fresh answer — no duplicated "partial" prefix.
        let (url, conns) = truncate_then_server(1, "Hello").await;
        let (history, notes) =
            drive(&url, "midstream-recover", Arc::new(AtomicBool::new(false))).await;
        assert_eq!(conns.load(Ordering::Relaxed), 2);
        assert_eq!(
            history
                .last()
                .and_then(|m| m.get("content"))
                .and_then(Value::as_str),
            Some("Hello")
        );
        assert!(has_note(&notes, NoteKind::Info, "retry"), "{notes:?}");
        assert!(notes.iter().all(|(k, _)| *k == NoteKind::Info), "{notes:?}");
    }

    #[tokio::test]
    async fn stream_reset_precedes_the_retry_note() {
        // Ordering is the whole point: the UI must clear the shown partial text *before* the
        // retry announcement, or the retried answer would render below a stale duplicate.
        let (url, _conns) = truncate_then_server(1, "Hello").await;
        let root = std::env::temp_dir().join("re-test-agent-retry-order");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let agent = Agent::new(
            LlmClient::new(&url, ""),
            Arc::new(Registry::new(root.clone(), &[])),
        );
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        agent
            .run_turn(
                vec![],
                "go",
                &test_cfg(),
                tx,
                Arc::new(AtomicBool::new(false)),
            )
            .await
            .unwrap();
        let mut evs = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            evs.push(ev);
        }
        std::fs::remove_dir_all(&root).ok();
        let reset_at = evs
            .iter()
            .position(|e| matches!(e, AgentEvent::StreamReset));
        let note_at = evs
            .iter()
            .position(|e| matches!(e, AgentEvent::Note(NoteKind::Info, t) if t.contains("retry")));
        let (reset_at, note_at) = (
            reset_at.expect("a StreamReset"),
            note_at.expect("a retry note"),
        );
        assert!(reset_at < note_at, "reset at {reset_at}, note at {note_at}");
    }

    #[tokio::test]
    async fn retries_are_bounded_then_the_failure_surfaces() {
        let (url, conns) = flaky_server(usize::MAX, "never").await;
        let (history, notes) = drive(&url, "exhausted", Arc::new(AtomicBool::new(false))).await;
        assert_eq!(conns.load(Ordering::Relaxed), STREAM_MAX_ATTEMPTS);
        let retries: Vec<_> = notes
            .iter()
            .filter(|(k, t)| *k == NoteKind::Info && t.contains("retry"))
            .collect();
        assert_eq!(retries.len(), STREAM_MAX_ATTEMPTS - 1, "{notes:?}");
        assert!(
            has_note(&notes, NoteKind::Error, "cannot reach"),
            "{notes:?}"
        );
        assert_eq!(history.len(), 1);
    }

    #[tokio::test]
    async fn cancel_during_retry_backoff_ends_the_turn_as_cancelled() {
        // The server holds the connection 200 ms then drops it; Esc lands at 50 ms — while
        // the request is still in flight, hence definitely set by the time the backoff wait
        // starts. The wait must abort as a cancellation: no retry, no error note.
        let url = slow_drop_server(Duration::from_millis(200)).await;
        let cancel = Arc::new(AtomicBool::new(false));
        let setter = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            setter.store(true, Ordering::Relaxed);
        });
        let (history, notes) = drive(&url, "cancel-backoff", cancel).await;
        assert_eq!(history.len(), 1, "rolled back to the user message");
        assert!(has_note(&notes, NoteKind::Info, "retry"), "{notes:?}");
        assert!(has_note(&notes, NoteKind::Info, "cancelled"), "{notes:?}");
        assert!(notes.iter().all(|(k, _)| *k == NoteKind::Info), "{notes:?}");
    }

    #[test]
    fn retry_backoff_doubles_per_attempt() {
        assert_eq!(retry_backoff(1), Duration::from_secs(1));
        assert_eq!(retry_backoff(2), Duration::from_secs(2));
    }

    #[tokio::test]
    async fn transport_classification_sees_reqwest_errors_only() {
        // A real connect failure (nothing listens on port 1) carries reqwest::Error.
        let llm = LlmClient::new("http://127.0.0.1:1", "");
        let err = match llm
            .chat_stream(
                "m",
                &[json!({"role": "user", "content": "x"})],
                &[],
                &test_cfg().params,
                None,
            )
            .await
        {
            Ok(_) => panic!("connecting to port 1 must fail"),
            Err(e) => e,
        };
        assert!(is_transient_transport_error(&err), "{err:#}");
        // An HTTP-status rejection is a plain message — never retried.
        let plain = anyhow::anyhow!("chat request failed: HTTP 400: no");
        assert!(!is_transient_transport_error(&plain));
    }

    /// Answers with a finished tool-call turn (`search`, which needs no network), then hangs up
    /// mid-stream on every later connection. Counts connections. Used to prove that a turn which
    /// dies *after* committing work keeps that work instead of rolling the whole thing back.
    async fn tool_then_dead_server() -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let conns = Arc::new(AtomicUsize::new(0));
        let counter = conns.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let first = counter.fetch_add(1, Ordering::Relaxed) == 0;
                tokio::spawn(async move {
                    read_request(&mut sock).await;
                    if !first {
                        drop(sock); // no answer at all: a connect-phase transport failure
                        return;
                    }
                    let body = concat!(
                        r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"search","arguments":""}}]},"index":0}]}"#, "\n\n",
                        r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"pattern\":\"fn main\"}"}}]}}]}"#, "\n\n",
                        r#"data: {"choices":[{"delta":{},"finish_reason":"tool_calls"}],"index":0}"#, "\n\n",
                        "data: [DONE]\n\n"
                    );
                    let _ = sock
                        .write_all(format!("{SSE_HEAD}{body}").as_bytes())
                        .await;
                    let _ = sock.shutdown().await;
                });
            }
        });
        (url, conns)
    }

    /// Streams `deltas` content chunks and then hangs up mid-body — a drop late in a real answer.
    async fn late_drop_server(deltas: usize) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let conns = Arc::new(AtomicUsize::new(0));
        let counter = conns.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                counter.fetch_add(1, Ordering::Relaxed);
                tokio::spawn(async move {
                    read_request(&mut sock).await;
                    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 65536\r\nConnection: close\r\n\r\n";
                    let _ = sock.write_all(head.as_bytes()).await;
                    for i in 0..deltas {
                        let chunk = format!(
                            "data: {{\"choices\":[{{\"delta\":{{\"content\":\"tok{i}\"}}}}]}}\n\n"
                        );
                        if sock.write_all(chunk.as_bytes()).await.is_err() {
                            return;
                        }
                    }
                    let _ = sock.shutdown().await;
                });
            }
        });
        (url, conns)
    }

    /// Streams `deltas` content chunks and then closes the body cleanly — no `[DONE]`, no finish
    /// reason. What a server does when it hits its context limit or recycles a worker mid-answer:
    /// nothing looks broken, the answer simply stops.
    async fn cut_short_server(deltas: usize) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let conns = Arc::new(AtomicUsize::new(0));
        let counter = conns.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                counter.fetch_add(1, Ordering::Relaxed);
                tokio::spawn(async move {
                    read_request(&mut sock).await;
                    let mut out = String::from(SSE_HEAD);
                    for i in 0..deltas {
                        out.push_str(&format!(
                            "data: {{\"choices\":[{{\"delta\":{{\"content\":\"tok{i}\"}}}}]}}\n\n"
                        ));
                    }
                    let _ = sock.write_all(out.as_bytes()).await;
                    let _ = sock.shutdown().await; // clean EOF, no [DONE]
                });
            }
        });
        (url, conns)
    }

    #[tokio::test]
    async fn a_stream_cut_short_without_done_is_not_taken_for_a_finished_answer() {
        // The server closes mid-answer with nothing wrong at the HTTP level. Accepting that would
        // commit "tok0tok1tok2" as the model's reply and end the turn looking normal — so it fails
        // like a dropped stream instead, and nothing partial reaches history.
        let (url, conns) = cut_short_server(3).await;
        let (history, notes) = drive(&url, "cut-short", Arc::new(AtomicBool::new(false))).await;

        assert_eq!(conns.load(Ordering::Relaxed), STREAM_MAX_ATTEMPTS);
        assert!(
            has_note(&notes, NoteKind::Error, "closed the connection before finishing"),
            "{notes:?}"
        );
        assert_eq!(history.len(), 1, "the truncated answer must not be committed");
    }

    #[test]
    fn a_late_drop_earns_more_tries_than_a_call_that_never_answered() {
        assert_eq!(attempt_budget(0), STREAM_MAX_ATTEMPTS);
        assert_eq!(attempt_budget(LATE_DROP_DELTAS - 1), STREAM_MAX_ATTEMPTS);
        assert_eq!(attempt_budget(LATE_DROP_DELTAS), STREAM_MAX_ATTEMPTS_LATE);
    }

    #[tokio::test]
    async fn a_failed_turn_keeps_the_tool_rounds_it_already_finished() {
        // The turn commits one tool round, then the server stops answering. The round is real work
        // (the tool ran), so it stays in the conversation and the user is told they can continue —
        // rolling it back would ask the model about edits it can no longer see.
        let (url, _conns) = tool_then_dead_server().await;
        let (history, notes) = drive(&url, "keeps-rounds", Arc::new(AtomicBool::new(false))).await;

        assert_eq!(
            history.len(),
            3,
            "user message + assistant tool call + its result: {history:?}"
        );
        assert_eq!(history[0].get("role").and_then(Value::as_str), Some("user"));
        assert_eq!(
            history[1]
                .get("tool_calls")
                .and_then(Value::as_array)
                .map(|c| c.len()),
            Some(1),
            "the assistant message that asked for the tool is kept"
        );
        // Never left mid-round: history ends with a complete round, which is what a server accepts.
        assert_eq!(history[2].get("role").and_then(Value::as_str), Some("tool"));
        // The server stopped answering entirely, so this is the connect-phase failure — same rule,
        // same rollback target.
        assert!(has_note(&notes, NoteKind::Error, "connection failed"), "{notes:?}");
        assert!(
            has_note(&notes, NoteKind::Error, "1 tool round done and kept"),
            "the note must say what survived: {notes:?}"
        );
    }

    #[tokio::test]
    async fn a_late_drop_is_retried_past_the_ordinary_budget() {
        // Every attempt streams a real answer before dying: worth more tries than a call that never
        // produced anything, so the turn spends the whole late budget (1 s + 2 s + 4 s of waiting)
        // instead of giving up after two retries. Costs real time; it locks the policy this fix is
        // about, and `a_late_drop_earns_more_tries_than_a_call_that_never_answered` covers the rule
        // itself without the waits.
        let (url, conns) = late_drop_server((LATE_DROP_DELTAS as usize) + 8).await;
        let (history, notes) = drive(
            &url,
            "late-drop-budget",
            Arc::new(AtomicBool::new(false)),
        )
        .await;

        assert_eq!(
            conns.load(Ordering::Relaxed),
            STREAM_MAX_ATTEMPTS_LATE,
            "a late drop gets the larger budget"
        );
        let retries: Vec<_> = notes
            .iter()
            .filter(|(k, t)| *k == NoteKind::Info && t.contains("retry"))
            .collect();
        assert_eq!(retries.len(), STREAM_MAX_ATTEMPTS_LATE - 1, "{notes:?}");
        assert!(has_note(&notes, NoteKind::Error, "stream failed"), "{notes:?}");
        // Nothing was committed in this turn (no tool round), so history is just the prompt.
        assert_eq!(history.len(), 1);
    }

    #[test]
    fn retry_backoff_is_capped() {
        assert_eq!(retry_backoff(1), Duration::from_secs(1));
        assert_eq!(retry_backoff(2), Duration::from_secs(2));
        assert_eq!(retry_backoff(3), RETRY_BACKOFF_MAX);
        assert_eq!(retry_backoff(9), RETRY_BACKOFF_MAX, "never unbounded");
    }

    #[tokio::test]
    async fn sleep_cancellable_honours_the_flag() {
        let cancel = AtomicBool::new(false);
        let started = Instant::now();
        assert!(sleep_cancellable(Duration::from_millis(120), &cancel).await);
        assert!(started.elapsed() >= Duration::from_millis(100));

        cancel.store(true, Ordering::Relaxed);
        let started = Instant::now();
        assert!(!sleep_cancellable(Duration::from_secs(30), &cancel).await);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "must notice the flag promptly"
        );
    }
}
