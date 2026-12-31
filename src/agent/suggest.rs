//! As-you-type prompt continuation: a cheap, short completion of what the user is typing.

use anyhow::Result;
use serde_json::{Value, json};

use super::Agent;
use super::compact::{render_history_for_summary, role_of, truncate_chars};
use crate::openai::{ReasoningEffort, SamplingParams};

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

impl Agent {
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
                // Multimodal messages contribute their text (images become `[image]` markers).
                let text = super::messages::content_text(m);
                json!({ "role": role_of(m).unwrap_or("user"),
                        "content": truncate_chars(&text, SUGGEST_CONTEXT_CHARS) })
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
        // Retried on a transient failure: losing one ghost suggestion to a hiccup is harmless, but the
        // retry costs nothing when the first attempt would have succeeded anyway.
        let llm = crate::lock_unpoisoned(&self.llm).clone();
        let turn = super::turn::complete_oneshot(
            &llm,
            model,
            &messages,
            &params,
            Some(ReasoningEffort::None_),
            "prompt suggestion",
        )
        .await?;
        Ok(turn.content)
    }
}
