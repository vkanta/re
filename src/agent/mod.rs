//! The agent: one user message in, a streamed assistant turn (plus tool rounds) out.
//!
//! Split by concern — `turn` is the loop and everything about surviving a bad connection, `compact` is
//! context summarisation, `suggest` the as-you-type continuation, `timing` the tok/s accounting,
//! `messages` the history entries and output capping, `events` what the UI is told. This file keeps the
//! two public entry types; each area adds its own `impl Agent` block.

// `compact` and `messages` are reachable from the rest of the crate through this facade's re-exports
// below rather than by path, so their items keep the visibility they had before the split.
mod compact;
mod events;
mod messages;
mod suggest;
mod timing;
mod turn;
pub mod vision;

pub use compact::{COMPACT_KEEP_TAIL, compaction_split, estimate_history_tokens};
pub use messages::{cap_output, content_text, first_line};

use std::sync::Arc;

use crate::openai::{LlmClient, ReasoningEffort, SamplingParams};
use crate::tools::Registry;

pub use events::{AgentEvent, NoteKind};

#[derive(Debug, Clone)]
pub struct TurnConfig {
    pub model: String,
    pub params: SamplingParams,
    pub system_prompt: String,
    /// Thinking level for Qwen4-style models; `None` = don't send the field.
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Plan mode (`/plan`): the model may read and search but not change anything — no write/edit/bash/task.
    /// Enforced twice, because a prompt alone is not enforcement: the mutating tools are left out of the
    /// request's tool list *and* refused at dispatch if the model calls one anyway.
    pub plan_mode: bool,
}

/// Tools offered in plan mode: everything that cannot change the workspace or spawn anything that can.
pub const PLAN_MODE_TOOLS: &[&str] = &["search", "read", "web_fetch"];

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
}
