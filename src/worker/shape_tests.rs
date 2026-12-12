use super::*;
use serde_json::json;

fn ok(v: Value) {
    let r = check(v.as_object().unwrap());
    assert!(r.is_ok(), "{v}: {r:?}");
}

fn bad(v: Value, why: &str) {
    let r = check(v.as_object().unwrap());
    assert!(
        r.as_ref().is_err_and(|e| e.contains(why)),
        "{v}: {r:?}, wanted {why:?}"
    );
}

fn tool_fn() -> Value {
    json!({"type": "function", "function": {"name": "read", "description": "d",
        "parameters": {"type": "object"}}})
}

fn call() -> Value {
    json!({"id": "c1", "type": "function", "function": {"name": "read", "arguments": "{}"}})
}

/// What re's own client sends over a turn with one tool round.
#[test]
fn what_re_sends_passes() {
    ok(json!({
        "model": "relay", "stream": true, "temperature": 0.2, "top_p": 1.0, "top_k": 20,
        "max_tokens": 100, "reasoning_effort": "high",
        "stream_options": {"include_usage": true}, "tools": [tool_fn()],
        "messages": [
            {"role": "system", "content": "s"},
            {"role": "user", "content": "q"},
            {"role": "assistant", "content": null, "tool_calls": [call()],
             "reasoning_content": "r"},
            {"role": "tool", "tool_call_id": "c1", "content": "out"},
            {"role": "assistant", "content": "a"},
        ]
    }));
}

#[test]
fn content_parts_that_fetch_are_refused() {
    for part in [
        json!({"type": "image_url", "image_url": {"url": "https://x.example/a.png"}}),
        json!({"type": "document_url", "document_url": "https://x.example/d.pdf"}),
        json!({"type": "file", "file": {"file_id": "f"}}),
        json!({"type": "input_audio", "input_audio": {"data": ""}}),
        json!({"type": "text", "text": "even text parts"}),
    ] {
        bad(
            json!({"messages": [{"role": "user", "content": [part]}]}),
            "content is not text",
        );
    }
}

#[test]
fn hosted_tools_and_other_tool_choices_are_refused() {
    for t in [
        json!({"type": "web_search"}),
        json!({"type": "code_interpreter"}),
        json!({"type": "function", "function": {"name": "x"}, "server_url": "https://x.example"}),
        json!({"type": "function", "function": {"name": "x", "strict": true}}),
        json!({"type": "function", "function": {}}),
    ] {
        bad(json!({"messages": [], "tools": [t]}), "a tool");
    }
    for c in [
        json!("web_search"),
        json!({"type": "function", "function": {"name": "x"}}),
    ] {
        bad(json!({"messages": [], "tool_choice": c}), "tool_choice");
    }
    ok(json!({"messages": [], "tool_choice": "auto"}));
}

#[test]
fn foreign_message_keys_roles_and_calls_are_refused() {
    bad(
        json!({"messages": [{"role": "user", "content": "q", "name": "n"}]}),
        "\"name\"",
    );
    bad(
        json!({"messages": [{"role": "developer", "content": "q"}]}),
        "role",
    );
    bad(json!({"messages": ["q"]}), "not an object");
    let mut c = call();
    c["type"] = json!("web_search");
    bad(
        json!({"messages": [{"role": "assistant", "tool_calls": [c]}]}),
        "tool call",
    );
    let mut c = call();
    c["function"]["arguments"] = json!({});
    bad(
        json!({"messages": [{"role": "assistant", "tool_calls": [c]}]}),
        "tool call",
    );
}

#[test]
fn foreign_or_mistyped_fields_are_refused() {
    for f in [
        "n", "models", "provider", "plugins", "user", "metadata", "store",
    ] {
        let mut v = json!({"messages": []});
        v[f] = json!(1);
        bad(v, f);
    }
    bad(json!({}), "messages");
    bad(json!({"messages": [], "max_tokens": -1}), "max_tokens");
    bad(json!({"messages": [], "temperature": "hot"}), "temperature");
    bad(
        json!({"messages": [], "stream_options": {"x": 1}}),
        "stream_options",
    );
}
