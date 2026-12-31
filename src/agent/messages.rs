//! History entries and output capping shared by the turn loop and the transcript.

use serde_json::{Value, json};

use crate::openai::AssistantTurn;

/// Build an assistant history entry (no tool calls), attaching `reasoning_content` when
/// the model streamed reasoning (required back by DeepSeek-style servers on
/// tool-carrying requests; harmless — ignored — for others). Tool-carrying turns use
/// [`assistant_msg_with_calls`] instead.
pub(super) fn assistant_msg(turn: &AssistantTurn) -> Value {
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
pub(super) fn assistant_msg_with_calls(turn: &AssistantTurn) -> Value {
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

/// The readable text of a message's `content`, whichever shape it has: a plain string as-is, or a
/// multimodal array with its text parts joined and each image replaced by an `[image]` marker (so
/// summaries and titles say an image was there instead of dropping it silently). Non-string,
/// non-array content yields `""`.
pub fn content_text(m: &Value) -> String {
    match m.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .map(|p| match p.get("type").and_then(Value::as_str) {
                Some("text") => p.get("text").and_then(Value::as_str).unwrap_or("").to_string(),
                _ => "[image]".to_string(),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Most of a tool's output the UI keeps for display (the model still sees all of it).
const OUTPUT_KEEP_CHARS: usize = 8_000;

/// Marker appended when [`cap_output`] actually cut something, so the UI never shows a
/// silently-truncated blob that looks like complete output.
const TRUNCATION_MARKER: &str = "\n… [output truncated]";

/// `s` cut to `OUTPUT_KEEP_CHARS` on a char boundary; a truncation marker is appended
/// when content was actually dropped.
pub fn cap_output(s: &str) -> String {
    if s.chars().count() <= OUTPUT_KEEP_CHARS {
        return s.to_string();
    }
    let mut out: String = s.chars().take(OUTPUT_KEEP_CHARS).collect();
    out.push_str(TRUNCATION_MARKER);
    out
}

/// First line of a tool output, capped — used for transcript summaries and for
/// rebuilding them from persisted history.
pub fn first_line(s: &str) -> String {
    s.lines().next().unwrap_or("").chars().take(100).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn content_text_handles_strings_and_multimodal_arrays() {
        assert_eq!(content_text(&json!({"role":"user","content":"hi"})), "hi");
        let mm = json!({
            "role": "user",
            "content": [
                { "type": "text", "text": "look:" },
                { "type": "image_url", "image_url": { "url": "data:image/png;base64,AA==" } }
            ]
        });
        assert_eq!(content_text(&mm), "look:\n[image]");
        assert_eq!(content_text(&json!({"role":"user"})), "");
    }
}
