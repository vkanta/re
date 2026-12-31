//! Rebuilding the transcript from persisted session history (used on resume).

use serde_json::Value;

use super::{Block, ToolStatus, mention};

/// Rebuild transcript blocks from persisted history (used on resume). Display state is
/// derived, never stored: tool status comes from the `error:` prefix convention that
/// tools use for failed outcomes.
/// Rebuild transcript blocks from persisted history (used on resume). Display state is derived, never
/// stored: tool status comes from the `error:` prefix convention tools use for failed outcomes.
pub fn replay_history(history: &[Value]) -> Vec<Block> {
    let mut out: Vec<Block> = Vec::new();
    // Tool calls awaiting their result, in protocol order (block index, call id).
    let mut pending: Vec<(usize, String)> = Vec::new();
    for m in history {
        match m.get("role").and_then(Value::as_str) {
            Some("user") => push_user(m, &mut out),
            Some("assistant") => push_assistant(m, &mut out, &mut pending),
            Some("tool") => fill_tool_result(m, out.as_mut_slice(), &mut pending),
            _ => {}
        }
    }
    mark_interrupted(out.as_mut_slice(), pending);
    out
}

/// A user message: the prompt as shown (with `@file` mentions stripped) plus a footer listing what was
/// attached, when anything was. Multimodal content contributes its text part; image parts are counted
/// and named in the footer (their bytes stay out of the transcript).
fn push_user(m: &Value, out: &mut Vec<Block>) {
    // Plain strings behave exactly as before; multimodal arrays contribute their text parts only
    // (the `[image]` marker of `content_text` would duplicate what the footer reports).
    let s = match m.get("content") {
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(serde_json::Value::Array(parts)) => parts
            .iter()
            .filter(|p| p.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => return,
    };
    let images = m
        .get("content")
        .and_then(Value::as_array)
        .map(|parts| {
            parts
                .iter()
                .filter(|p| crate::agent::vision::is_image_part(p))
                .count()
        })
        .unwrap_or(0);
    let (shown, paths) = mention::split(&s);
    out.push(Block::User(shown.to_string()));
    let mut footer = String::new();
    if !paths.is_empty() {
        footer.push_str(&format!("attached {}", paths.join(" · ")));
    }
    if images > 0 {
        if !footer.is_empty() {
            footer.push_str(" · ");
        }
        footer.push_str(&format!("{images} image{} sent", if images == 1 { "" } else { "s" }));
    }
    if !footer.is_empty() {
        out.push(Block::Footer(footer));
    }
}

/// An assistant message: its thinking (if any), its text, then one running tool row per call it asked for.
fn push_assistant(m: &Value, out: &mut Vec<Block>, pending: &mut Vec<(usize, String)>) {
    if let Some(r) = m
        .get("reasoning_content")
        .and_then(Value::as_str)
        .filter(|r| !r.is_empty())
    {
        out.push(Block::Thinking {
            text: r.to_string(),
        });
    }
    // null content = a pure tool-call message; nothing to show for it.
    if let Some(Value::String(s)) = m
        .get("content")
        .filter(|c| !c.as_str().unwrap_or("").is_empty())
    {
        out.push(Block::Assistant { text: s.clone() });
    }
    for c in m
        .get("tool_calls")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let name = c
            .pointer("/function/name")
            .and_then(Value::as_str)
            .unwrap_or("?");
        let args = c
            .pointer("/function/arguments")
            .and_then(Value::as_str)
            .unwrap_or("");
        out.push(Block::Tool {
            name: name.to_string(),
            args_preview: args.chars().take(140).collect(),
            summary: String::new(),
            status: ToolStatus::Running,
            diff: None,
            diff_stats: None,
            output: String::new(),
        });
        let id = c
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        pending.push((out.len() - 1, id));
    }
}

/// A tool result: fill the row its call opened — capped output, one-line summary, and success or failure
/// from the `error:` prefix. An unmatched id (history that lost the call) is ignored.
fn fill_tool_result(m: &Value, out: &mut [Block], pending: &mut Vec<(usize, String)>) {
    let id = m.get("tool_call_id").and_then(Value::as_str).unwrap_or("");
    let Some(pos) = pending.iter().position(|(_, pid)| pid == id) else {
        return;
    };
    let (bi, _) = pending.remove(pos);
    let content = m.get("content").and_then(Value::as_str).unwrap_or("");
    let Some(Block::Tool {
        status,
        summary,
        output,
        ..
    }) = out.get_mut(bi)
    else {
        return;
    };
    *output = crate::agent::cap_output(content);
    *status = if content.starts_with("error:") {
        ToolStatus::Failed
    } else {
        ToolStatus::Success
    };
    *summary = crate::agent::first_line(content);
}

/// Defensive: a consistent history never leaves calls without results, but mark them interrupted rather
/// than "running" forever if one does.
fn mark_interrupted(out: &mut [Block], pending: Vec<(usize, String)>) {
    for (bi, _) in pending {
        if let Some(Block::Tool {
            status, summary, ..
        }) = out.get_mut(bi)
        {
            *status = ToolStatus::Failed;
            *summary = "interrupted".into();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tool_call_msg(id: &str, name: &str, args: &str) -> Value {
        json!({
            "role": "assistant",
            "content": null,
            "tool_calls": [{
                "id": id,
                "type": "function",
                "function": { "name": name, "arguments": args }
            }]
        })
    }

    #[test]
    fn replay_user_and_assistant_text() {
        let h = vec![
            json!({ "role": "user", "content": "fix it" }),
            json!({ "role": "assistant", "content": "done" }),
        ];
        let b = replay_history(&h);
        assert_eq!(b.len(), 2);
        assert!(matches!(&b[0], Block::User(t) if t == "fix it"));
        assert!(matches!(&b[1], Block::Assistant { text } if text == "done"));
    }
    #[test]
    fn replay_hides_attached_file_bodies_and_lists_their_paths() {
        let content = "explain @a.rs\n\n<attached_files>\n<file path=\"a.rs\">\nfn a() {}\n</file>\n</attached_files>";
        let blocks = replay_history(&[json!({ "role": "user", "content": content })]);
        assert!(
            matches!(&blocks[0], Block::User(t) if t == "explain @a.rs"),
            "{blocks:?}"
        );
        assert!(
            matches!(&blocks[1], Block::Footer(t) if t == "attached a.rs"),
            "{blocks:?}"
        );
        assert_eq!(blocks.len(), 2);
    }
    #[test]
    fn replay_renders_multimodal_user_messages_without_their_image_bytes() {
        let h = vec![json!({
            "role": "user",
            "content": [
                { "type": "text", "text": "describe @a.rs" },
                { "type": "image_url", "image_url": { "url": "data:image/png;base64,AAAA" } }
            ]
        })];
        let blocks = replay_history(&h);
        assert!(
            matches!(&blocks[0], Block::User(t) if t == "describe @a.rs"),
            "{blocks:?}"
        );
        assert!(
            matches!(&blocks[1], Block::Footer(t) if t.contains("1 image sent")),
            "{blocks:?}"
        );
        // The base64 blob must never reach the transcript.
        assert!(!format!("{blocks:?}").contains("AAAA"));
    }

    #[test]
    fn replay_reasoning_becomes_thinking_block() {
        let h = vec![json!({
            "role": "assistant",
            "content": "answer",
            "reasoning_content": "hmm"
        })];
        let b = replay_history(&h);
        assert!(matches!(&b[0], Block::Thinking { text } if text == "hmm"));
        assert!(matches!(&b[1], Block::Assistant { .. }));
    }
    #[test]
    fn replay_tool_round_trip_statuses() {
        let h = vec![
            json!({ "role": "user", "content": "go" }),
            tool_call_msg("c1", "read", r#"{"path":"a.txt"}"#),
            json!({ "role": "tool", "tool_call_id": "c1", "content": "line one\nline two" }),
            tool_call_msg("c2", "bash", r#"{"command":"false"}"#),
            json!({ "role": "tool", "tool_call_id": "c2", "content": "error: exit 1" }),
        ];
        let b = replay_history(&h);
        // user + tool(read) + tool(bash): the null-content assistant messages show nothing.
        assert_eq!(b.len(), 3);
        match &b[1] {
            Block::Tool {
                name,
                status,
                summary,
                ..
            } => {
                assert_eq!(name, "read");
                assert_eq!(*status, ToolStatus::Success);
                assert_eq!(summary, "line one"); // first line only
            }
            other => panic!("expected tool block, got {other:?}"),
        }
        match &b[2] {
            Block::Tool {
                name,
                status,
                summary,
                ..
            } => {
                assert_eq!(name, "bash");
                assert_eq!(*status, ToolStatus::Failed); // error: prefix convention
                assert_eq!(summary, "error: exit 1");
            }
            other => panic!("expected tool block, got {other:?}"),
        }
    }
    #[test]
    fn replay_dangling_tool_call_is_marked_interrupted() {
        let h = vec![tool_call_msg("c1", "read", r#"{"path":"a.txt"}"#)];
        let b = replay_history(&h);
        match &b[0] {
            Block::Tool {
                status, summary, ..
            } => {
                assert_eq!(*status, ToolStatus::Failed);
                assert_eq!(summary, "interrupted");
            }
            other => panic!("expected tool block, got {other:?}"),
        }
    }
    #[test]
    fn replay_ignores_unknown_roles() {
        let h = vec![json!({ "role": "system", "content": "x" })];
        assert!(replay_history(&h).is_empty());
    }
}
