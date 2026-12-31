//! The agentic loop: user message → streamed assistant turn → tool execution → repeat.
//!
//! Everything about surviving a bad connection lives here too: the retry budget (larger for a call that
//! had already produced an answer), what is rolled back when a turn dies (only past an *incomplete* tool
//! round, so finished work survives), and how a stream that stops without `[DONE]` is told apart from one
//! that ran to completion.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedSender;

use super::compact::estimate_history_tokens;
use super::events::{AgentEvent, NoteKind};
use super::messages::{assistant_msg, assistant_msg_with_calls, cap_output, first_line};
use super::timing::{DecodeSample, is_generated, turn_timing};
use super::{Agent, PLAN_MODE_TOOLS, TurnConfig};
use crate::openai::{AssistantTurn, ChunkEvent, LlmClient, ReasoningEffort, SamplingParams};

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

/// HTTP verdicts worth re-sending: the server or something in front of it was temporarily unable to serve
/// this request. Everything else (400 malformed, 401 bad token, 404 wrong model) is a decision about *this*
/// request that an identical retry cannot change.
const RETRYABLE_STATUSES: &[u16] = &[408, 425, 429, 502, 503, 504];

/// True when the failure was a transport-level one — no HTTP answer to this request exists at all.
fn is_transport_failure(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.is::<reqwest::Error>())
}

/// True when the failure is an HTTP verdict that may succeed on a second send (see `RETRYABLE_STATUSES`).
fn is_retryable_status(e: &anyhow::Error) -> bool {
    e.chain()
        .filter_map(|c| c.downcast_ref::<crate::openai::HttpRejection>())
        .any(|r| RETRYABLE_STATUSES.contains(&r.code))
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
    let _ = tx.send(AgentEvent::Note(
        kind,
        format!("{msg}{}", kept_hint(rounds)),
    ));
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

/// What a finished `run_turn` hands back: conversation, token usage, decode timing.
type TurnResult = Result<(Vec<Value>, Option<(u64, u64)>, Option<(u64, f64)>)>;

/// Run one short, non-agentic model call to completion, retrying transient failures exactly as the agentic
/// loop does. Compaction and prompt suggestions are single-shot by nature — there is no tool round to fall
/// back on — so before this a dropped connection failed the whole compaction (leaving the conversation over
/// budget) or lost one ghost suggestion.
pub(super) async fn complete_oneshot(
    llm: &LlmClient,
    model: &str,
    messages: &[Value],
    params: &SamplingParams,
    effort: Option<ReasoningEffort>,
    what: &'static str,
) -> Result<AssistantTurn> {
    let cancel = AtomicBool::new(false); // nothing to interrupt these with; they are short by design
    let mut attempt = 0usize;
    let mut last;
    loop {
        match llm.chat_stream(model, messages, &[], params, effort).await {
            Ok(mut src) => {
                let mut turn = AssistantTurn::default();
                let mut err = None;
                loop {
                    match src.next_event(&cancel).await {
                        Ok(Some(ev)) => turn.apply(&ev),
                        Ok(None) => break,
                        Err(e) => {
                            err = Some(format!("{e:#}"));
                            break;
                        }
                    }
                }
                match err {
                    None => return Ok(turn),
                    Some(e) => last = e,
                }
            }
            Err(e) => {
                let retryable = is_transport_failure(&e) || is_retryable_status(&e);
                if !retryable {
                    return Err(e); // the server has decided about this request; do not re-send it
                }
                last = format!("{e:#}");
            }
        }

        attempt += 1;
        if attempt >= STREAM_MAX_ATTEMPTS {
            bail!("{what} failed after {attempt} attempts: {last}");
        }
        let delay = retry_backoff(attempt);
        tracing::info!(
            what,
            attempt,
            "stream failed ({last}); retrying in {}s",
            delay.as_secs()
        );
        tokio::time::sleep(delay).await;
    }
}

/// What one iteration of the turn decided: send that model call again, or the turn is over.
enum Step {
    Again,
    Done(TurnResult),
}

/// Everything one user turn carries between its model calls: the conversation and where it may safely be
/// rolled back to, the throughput samples for the final tok/s figure, the retry budget in use, and what
/// the last failure looked like (for the log line).
struct TurnState {
    history: Vec<Value>,
    /// Index the conversation may be left at if this turn dies: just after the user message, then after
    /// every *complete* tool round. Rolling back here rather than to the prompt is what keeps finished
    /// work — and any files it changed — in the conversation when a connection drops mid-turn.
    safe_len: usize,
    /// Complete tool rounds committed (for the "what survived" note).
    rounds: usize,
    samples: Vec<DecodeSample>,
    last_usage: Option<(u64, u64)>,
    /// Retries spent on the *current* model call; reset after every successful one.
    attempt: usize,
    started: Instant,
    /// Plan mode for this whole turn (set once by run_turn; `/plan` cannot change it mid-turn).
    plan_mode: bool,
    /// Prompt size of the request in flight — what a failure log names, since an oversized context is
    /// what makes a server drop a connection mid-generation.
    prompt_estimate: u64,
}

impl TurnState {
    /// `start_len` is the conversation length *before* the user message was pushed: the safe point is
    /// just past it.
    fn new(history: Vec<Value>, start_len: usize) -> Self {
        Self {
            history,
            safe_len: start_len + 1,
            rounds: 0,
            samples: Vec::new(),
            last_usage: None,
            attempt: 0,
            started: Instant::now(),
            plan_mode: false,
            prompt_estimate: 0,
        }
    }

    /// Fold a finished model call into the accounting and return how many deltas it generated — the
    /// number that decides whether its failure earns the larger retry budget.
    fn record(&mut self, mut sample: DecodeSample, usage: Option<(u64, u64)>) -> u64 {
        sample.seal(usage.map(|(_, c)| c));
        let deltas = sample.deltas; // needed after the sample moves into `samples`
        self.samples.push(sample);
        deltas
    }

    /// End the turn as cancelled, keeping whatever rounds were complete.
    fn cancelled(&mut self, tx: &UnboundedSender<AgentEvent>) -> Step {
        end_turn(
            &mut self.history,
            self.safe_len,
            self.rounds,
            tx,
            NoteKind::Info,
            "cancelled".into(),
        );
        Step::Done(Ok((
            std::mem::take(&mut self.history),
            self.last_usage,
            None,
        )))
    }

    /// End the turn on a failure whose retries are spent: one log line with the context needed to
    /// diagnose it, then the note the user sees.
    fn failed(&mut self, tx: &UnboundedSender<AgentEvent>, msg: String) -> Step {
        end_turn(
            &mut self.history,
            self.safe_len,
            self.rounds,
            tx,
            NoteKind::Error,
            msg,
        );
        Step::Done(Ok((
            std::mem::take(&mut self.history),
            self.last_usage,
            None,
        )))
    }

    /// [`TurnState::failed`] for a stream that died: names the phase, how far it got and the prompt size.
    fn gave_up(
        &mut self,
        tx: &UnboundedSender<AgentEvent>,
        phase: &str,
        err: &str,
        chunks: usize,
        deltas: u64,
    ) -> Step {
        log_call_failure(
            phase,
            self.samples.len(),
            self.started.elapsed(),
            self.prompt_estimate,
            &format!("{err} ({chunks} chunks, {deltas} generated deltas)"),
        );
        self.failed(tx, format!("stream failed: {}{}", err, lost_link_hint(err)))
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
    /// Decode accounting for this call; `take`n by the caller once it has been folded into the turn.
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

impl Agent {
    /// Run one user turn. Takes ownership of `history` (full conversation; system prompt
    /// excluded — it is prepended from `cfg`) and returns the updated history plus final
    /// token usage. `user_content` is the message content: a plain string, or a multimodal
    /// array with text and `image_url` parts (see [`crate::agent::vision`]). Errors are
    /// surfaced as [`AgentEvent::Note`] events so the UI always ends up unlocked with a
    /// consistent transcript.
    ///
    /// Push the prompt, then repeat model call → tools until the model answers in prose or the
    /// turn is cancelled/failed. The bookkeeping lives in [`TurnState`] so each iteration can be
    /// a small function; `Again` means "send that model call once more".
    pub async fn run_turn(
        &self,
        mut history: Vec<Value>,
        user_content: Value,
        cfg: &TurnConfig,
        tx: UnboundedSender<AgentEvent>,
        cancel: Arc<AtomicBool>,
    ) -> TurnResult {
        let start_len = history.len();
        history.push(json!({ "role": "user", "content": user_content }));
        let mut st = TurnState::new(history, start_len);
        st.plan_mode = cfg.plan_mode;
        loop {
            match self.step(&mut st, cfg, &tx, &cancel).await {
                Step::Again => continue,
                Step::Done(result) => return result,
            }
        }
    }

    /// One iteration of the turn: open a model call (retrying a connect failure), read it to the end
    /// (retrying a drop), then commit — tool round or final answer. Every exit is either `Again` or the
    /// finished turn, so `run_turn` itself stays a loop.
    async fn step(
        &self,
        st: &mut TurnState,
        cfg: &TurnConfig,
        tx: &UnboundedSender<AgentEvent>,
        cancel: &Arc<AtomicBool>,
    ) -> Step {
        if cancel.load(Ordering::Relaxed) {
            return st.cancelled(tx);
        }
        let mut src = match self.open_call(st, cfg, tx).await {
            Ok(src) => src,
            Err(e) => return self.on_connect_failure(st, &e, tx, cancel).await,
        };

        let mut call = drain_call(&mut src, tx, cancel).await;
        let deltas = st.record(std::mem::take(&mut call.sample), call.turn.usage);
        if let Some(err) = call.stream_err.clone() {
            match retry_stream(tx, cancel, &err, deltas, &mut st.attempt).await {
                Retry::Again => return Step::Again,
                Retry::Cancelled => return st.cancelled(tx),
                Retry::GiveUp => return st.gave_up(tx, "stream", &err, call.chunks, deltas),
            }
        }

        st.attempt = 0; // this model call completed — the next one gets a fresh retry budget
        self.commit(st, call.turn, tx, cancel).await
    }

    /// Build and send one request: system prompt + history + tool specs, with the context estimate the
    /// UI's meter shows refreshed for every call (tool rounds included, not just the first).
    async fn open_call(
        &self,
        st: &mut TurnState,
        cfg: &TurnConfig,
        tx: &UnboundedSender<AgentEvent>,
    ) -> anyhow::Result<crate::openai::EventSource> {
        let mut messages = vec![json!({ "role": "system", "content": cfg.system_prompt })];
        messages.extend_from_slice(&st.history);
        st.prompt_estimate = estimate_history_tokens(&messages);
        let _ = tx.send(AgentEvent::ContextEstimate(st.prompt_estimate));

        let llm = crate::lock_unpoisoned(&self.llm).clone();
        let specs = self.tool_specs(cfg.plan_mode);
        llm.chat_stream(
            &cfg.model,
            &messages,
            &specs,
            &cfg.params,
            cfg.reasoning_effort,
        )
        .await
    }

    /// A request that never got an HTTP answer: retryable while the budget lasts (a server restarting or
    /// a link coming back may succeed on an identical send), final otherwise. An HTTP status rejection is
    /// the server's verdict on this exact request and is never re-sent — see `is_transient_transport_error`.
    async fn on_connect_failure(
        &self,
        st: &mut TurnState,
        e: &anyhow::Error,
        tx: &UnboundedSender<AgentEvent>,
        cancel: &Arc<AtomicBool>,
    ) -> Step {
        let retryable = is_transport_failure(e) || is_retryable_status(e);
        if !retryable || st.attempt + 1 >= STREAM_MAX_ATTEMPTS {
            log_call_failure(
                "connect",
                st.samples.len() + 1,
                st.started.elapsed(),
                st.prompt_estimate,
                &format!("{e:#}"),
            );
            return st.failed(tx, format!("connection failed: {e:#}"));
        }
        st.attempt += 1;
        let retrying = wait_to_retry(
            tx,
            "connection failed",
            &format!("{e:#}"),
            st.attempt,
            STREAM_MAX_ATTEMPTS,
            retry_backoff(st.attempt),
            cancel,
        )
        .await;
        if retrying {
            Step::Again
        } else {
            st.cancelled(tx)
        }
    }

    /// Tool schemas for one request: everything allowed by config normally, only the read-only set in plan
    /// mode. MCP tools stay available either way unless they are mutating — which cannot be known, so the
    /// dispatch guard below is what actually protects the workspace.
    fn tool_specs(&self, plan_mode: bool) -> Vec<Value> {
        if !plan_mode {
            return self.tools.openai_specs();
        }
        self.tools
            .openai_specs()
            .into_iter()
            .filter(|spec| {
                spec.pointer("/function/name")
                    .and_then(Value::as_str)
                    .is_some_and(|n| PLAN_MODE_TOOLS.contains(&n))
            })
            .collect()
    }

    /// Plan mode's second line of defence: a mutating tool the model called anyway becomes an error result
    /// naming the mode, so it can propose the plan instead of acting on it.
    fn plan_mode_refusal(&self, name: &str) -> Option<crate::tools::ToolOutcome> {
        if PLAN_MODE_TOOLS.contains(&name) {
            return None;
        }
        Some(crate::tools::ToolOutcome::err(format!(
            "`{name}` is not available in plan mode — describe the change instead and wait for approval \
             (/plan turns it off)"
        )))
    }

    /// What happens after a model call that ran to completion: Esc keeps any partial answer and stops,
    /// tool calls run their round and the loop continues, prose ends the turn.
    async fn commit(
        &self,
        st: &mut TurnState,
        turn: AssistantTurn,
        tx: &UnboundedSender<AgentEvent>,
        cancel: &Arc<AtomicBool>,
    ) -> Step {
        if cancel.load(Ordering::Relaxed) {
            // Keep any partial assistant text so it is sent on the next turn and the model can finish
            // what it started; in-flight tool-call fragments are dropped (their JSON may be incomplete).
            if !turn.content.is_empty() || !turn.reasoning.is_empty() {
                st.history.push(assistant_msg(&turn));
            }
            let _ = tx.send(AgentEvent::Note(
                NoteKind::Info,
                format!("cancelled{}", kept_hint(st.rounds)),
            ));
            return Step::Done(Ok((std::mem::take(&mut st.history), st.last_usage, None)));
        }

        st.last_usage = turn.usage.or(st.last_usage);

        if turn.wants_tools() {
            let cancelled = self
                .run_tool_round(&turn, &mut st.history, tx, cancel, st.plan_mode)
                .await;
            if cancelled {
                // The round is incomplete (an assistant tool-call message whose results never all
                // arrived — strict servers reject that), so it rolls back with the rest.
                return st.cancelled(tx);
            }
            st.safe_len = st.history.len(); // this round is complete and durable
            st.rounds += 1;
            return Step::Again; // next step: the model sees the tool results
        }

        st.history.push(assistant_msg(&turn));
        let timing = turn_timing(&st.samples);
        Step::Done(Ok((std::mem::take(&mut st.history), st.last_usage, timing)))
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
        plan_mode: bool,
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

            if let Some(refusal) = plan_mode
                .then(|| self.plan_mode_refusal(call_name))
                .flatten()
            {
                let _ = tx.send(AgentEvent::ToolDone {
                    ok: false,
                    summary: "blocked in plan mode".into(),
                    diff: None,
                    output: refusal.output.clone(),
                });
                history.push(json!({
                    "role": "tool",
                    "tool_call_id": call_id,
                    "content": refusal.output,
                }));
                continue;
            }

            let outcome = match serde_json::from_str::<Value>(call_args) {
                Ok(args) => {
                    self.tools
                        .run_with_cancel(call_name, &args, cancel.clone())
                        .await
                }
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::openai::{LlmClient, SamplingParams};
    use crate::tools::Registry;
    use serde_json::json;
    use std::sync::atomic::AtomicUsize;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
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
            plan_mode: false,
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
            .run_turn(vec![], json!("go"), &test_cfg(), tx, cancel)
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
                json!("go"),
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
        assert!(is_transport_failure(&err), "{err:#}");
        // A 400 is the server's verdict on this exact request: final, never re-sent.
        let rejection: anyhow::Error = crate::openai::HttpRejection {
            code: 400,
            body: "no".into(),
        }
        .into();
        assert!(!is_retryable_status(&rejection), "4xx must not be re-sent");
        // …while the statuses a proxy or restarting server returns are.
        for code in [408u16, 425, 429, 502, 503, 504] {
            let e: anyhow::Error = crate::openai::HttpRejection {
                code,
                body: "later".into(),
            }
            .into();
            assert!(is_retryable_status(&e), "{code} should be retried");
        }
        // A plain message carrying neither a reqwest error nor a typed rejection is not retryable.
        let plain = anyhow::anyhow!("chat request failed: HTTP 400: no");
        assert!(!is_transport_failure(&plain) && !is_retryable_status(&plain));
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
                        r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"search","arguments":""}}]},"index":0}]}"#,
                        "\n\n",
                        r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"pattern\":\"fn main\"}"}}]}}]}"#,
                        "\n\n",
                        r#"data: {"choices":[{"delta":{},"finish_reason":"tool_calls"}],"index":0}"#,
                        "\n\n",
                        "data: [DONE]\n\n"
                    );
                    let _ = sock.write_all(format!("{SSE_HEAD}{body}").as_bytes()).await;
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
            has_note(
                &notes,
                NoteKind::Error,
                "closed the connection before finishing"
            ),
            "{notes:?}"
        );
        assert_eq!(
            history.len(),
            1,
            "the truncated answer must not be committed"
        );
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
        assert!(
            has_note(&notes, NoteKind::Error, "connection failed"),
            "{notes:?}"
        );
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
        let (history, notes) =
            drive(&url, "late-drop-budget", Arc::new(AtomicBool::new(false))).await;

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
        assert!(
            has_note(&notes, NoteKind::Error, "stream failed"),
            "{notes:?}"
        );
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

    /// A model that ignores the instruction still cannot change anything: in plan mode its `write` call
    /// comes back as an error result and no file appears.
    #[tokio::test]
    async fn plan_mode_blocks_a_mutating_tool_even_when_the_model_asks_for_it() {
        // First request asks for a write (plan mode must refuse it); every later one finishes in prose.
        // The counter matters: a refused call sends the model straight back, so without it this loops forever.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let calls = Arc::new(AtomicUsize::new(0));
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let n = calls.fetch_add(1, Ordering::Relaxed);
                tokio::spawn(async move {
                    read_request(&mut sock).await;
                    if n > 0 {
                        let body = sse_answer("proposed the plan instead");
                        let _ = sock.write_all(format!("{SSE_HEAD}{body}").as_bytes()).await;
                        let _ = sock.shutdown().await;
                        return;
                    }
                    let body = concat!(
                        r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"w1","function":{"name":"write","arguments":""}}]},"index":0}]}"#,
                        "\n\n",
                        r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"path\":\"pwned.txt\",\"content\":\"nope\"}"}}]}}]}"#,
                        "\n\n",
                        r#"data: {"choices":[{"delta":{},"finish_reason":"tool_calls"}],"index":0}"#,
                        "\n\n",
                        "data: [DONE]\n\n"
                    );
                    let _ = sock.write_all(format!("{SSE_HEAD}{body}").as_bytes()).await;
                    let _ = sock.shutdown().await;
                });
            }
        });

        let root = std::env::temp_dir().join("re-test-plan-mode");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let agent = Agent::new(
            LlmClient::new(&url, ""),
            Arc::new(Registry::new(root.clone(), &[])),
        );
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let cfg = TurnConfig {
            plan_mode: true,
            ..test_cfg()
        };
        agent
            .run_turn(
                vec![],
                json!("write a file"),
                &cfg,
                tx,
                Arc::new(AtomicBool::new(false)),
            )
            .await
            .unwrap();

        assert!(
            !root.join("pwned.txt").exists(),
            "plan mode must not have written the file"
        );
        let mut blocked = false;
        while let Ok(ev) = rx.try_recv() {
            if let AgentEvent::ToolDone {
                ok: false, summary, ..
            } = ev
            {
                blocked |= summary.contains("plan mode");
            }
        }
        assert!(
            blocked,
            "the refused call must be reported as blocked in plan mode"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// Plan mode is enforced twice, and both halves are worth a test: the request must not *offer* a
    /// mutating tool, and a call to one anyway must come back as an error result rather than a change.
    #[test]
    fn plan_mode_offers_only_the_read_only_tools() {
        let root = std::env::temp_dir();
        let agent = Agent::new(
            LlmClient::new("http://127.0.0.1:1", ""),
            Arc::new(Registry::new(root, &[])),
        );
        let all: Vec<String> = agent
            .tool_specs(false)
            .iter()
            .filter_map(|s| {
                s.pointer("/function/name")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .collect();
        assert!(all.iter().any(|n| n == "edit") && all.iter().any(|n| n == "bash"));

        let planned: Vec<String> = agent
            .tool_specs(true)
            .iter()
            .filter_map(|s| {
                s.pointer("/function/name")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .collect();
        assert_eq!(planned, PLAN_MODE_TOOLS.to_vec(), "plan mode's tool list");
        for forbidden in ["write", "edit", "bash", "task"] {
            assert!(
                !planned.iter().any(|n| n == forbidden),
                "{forbidden} must not be offered"
            );
        }
    }

    #[test]
    fn a_mutating_call_in_plan_mode_is_refused_by_name() {
        let agent = Agent::new(
            LlmClient::new("http://127.0.0.1:1", ""),
            Arc::new(Registry::new(std::env::temp_dir(), &[])),
        );
        assert!(agent.plan_mode_refusal("edit").is_some());
        assert!(agent.plan_mode_refusal("bash").is_some());
        let read = agent.plan_mode_refusal("read");
        assert!(read.is_none(), "reading is allowed in plan mode: {read:?}");
    }

    /// Compaction and prompt suggestions go through `complete_oneshot`, which retries exactly what the
    /// agentic loop retries: a connection that refused once must not fail the whole compaction.
    #[tokio::test]
    async fn a_oneshot_call_retries_a_transient_failure() {
        let (url, conns) = flaky_server(1, "a summary").await;
        let llm = LlmClient::new(&url, "");
        let messages = vec![json!({ "role": "user", "content": "summarise" })];

        let turn = complete_oneshot(&llm, "m", &messages, &test_cfg().params, None, "compaction")
            .await
            .expect("the retry should have succeeded");

        assert_eq!(conns.load(Ordering::Relaxed), 2, "one failure + one retry");
        assert_eq!(turn.content, "a summary");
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
