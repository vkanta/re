//! Context compaction: summarise everything older than the recent tail into one message.
//!
//! The split always moves to a user-message boundary so no assistant tool call is separated from its
//! results (a server rejects that shape), and any failure leaves the original history untouched — a
//! failed compaction must never lose the conversation.

use anyhow::{Result, bail};
use serde_json::{Value, json};

use super::{Agent, TurnConfig};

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

/// Upper bound on the transcript fed to the summarizer (chars). Older content beyond this
/// is dropped from the summary request itself (it is being discarded anyway).
const SUMMARY_INPUT_CAP: usize = 60_000;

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

pub(super) fn role_of(m: &Value) -> Option<&str> {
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
                // Multimodal content renders its text parts with `[image]` markers, so the
                // summarizer knows an image was there without ever seeing its bytes.
                let content = super::messages::content_text(m);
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

pub(super) fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    format!("{}…", s.chars().take(max).collect::<String>())
}

/// Rough token cost attributed to one attached image in [`estimate_history_tokens`]. base64 bytes
/// are not tokens; real vision encoders spend anywhere from ~100 to well over 1k per image, so this
/// is a middle-of-the-road figure that keeps the context meter from wildly under-reporting.
const IMAGE_TOKEN_ESTIMATE: u64 = 1_000;

/// Rough token estimate for a history (no server round-trip): ~4 chars per token plus a
/// small per-message overhead. Used before the first usage report and after compaction,
/// where the summarizer's own usage no longer describes the new context size. Multimodal
/// messages count their text parts by chars and each image at [`IMAGE_TOKEN_ESTIMATE`].
pub fn estimate_history_tokens(history: &[Value]) -> u64 {
    let mut chars = 0usize;
    let mut images = 0u64;
    for m in history {
        match m.get("content") {
            Some(serde_json::Value::String(s)) => chars += s.chars().count(),
            Some(serde_json::Value::Array(parts)) => {
                for p in parts {
                    if super::vision::is_image_part(p) {
                        images += 1;
                    } else if let Some(t) = p.get("text").and_then(Value::as_str) {
                        chars += t.chars().count();
                    }
                }
            }
            _ => {}
        }
        if let Some(calls) = m.get("tool_calls").and_then(Value::as_array) {
            for c in calls {
                if let Some(a) = c.pointer("/function/arguments").and_then(Value::as_str) {
                    chars += a.chars().count();
                }
            }
        }
    }
    chars as u64 / 4 + history.len() as u64 + images * IMAGE_TOKEN_ESTIMATE
}

impl Agent {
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

        // Retried like any other model call: a blip here used to fail the whole compaction and leave the
        // conversation over budget with no way back but /compact again.
        let llm = crate::lock_unpoisoned(&self.llm).clone();
        let turn = super::turn::complete_oneshot(
            &llm,
            &cfg.model,
            &request_messages,
            &cfg.params,
            None,
            "compaction",
        )
        .await?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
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
    fn multimodal_content_counts_text_and_a_fixed_cost_per_image() {
        let with_image = vec![json!({
            "role": "user",
            "content": [
                { "type": "text", "text": "hello" },
                { "type": "image_url", "image_url": { "url": "data:image/png;base64,".to_string() + &"A".repeat(100_000) } }
            ]
        })];
        // The base64 blob must not be counted as text — only the fixed per-image estimate plus the
        // 5-char text part.
        assert_eq!(estimate_history_tokens(&with_image), 5 / 4 + 1 + IMAGE_TOKEN_ESTIMATE);
        // And the summarizer sees a marker, never the bytes.
        let text = render_history_for_summary(&with_image);
        assert!(text.contains("[image]"), "{text}");
        assert!(!text.contains("AAAA"), "{text}");
    }

    #[test]
    fn truncate_chars_marks_cuts() {
        assert_eq!(truncate_chars("abc", 5), "abc");
        assert_eq!(truncate_chars("abcdef", 3), "abc…");
    }
}
