//! What the agent tells the UI while a turn runs.
//!
//! The event stream is the only channel out of a running turn: tokens, tool progress, notes and the
//! finished history all travel on it, so the TUI never polls the agent.

use serde_json::Value;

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
