//! The exact shape a worker's request body must have: what re's own client builds, and
//! nothing a provider could act on beyond chat. Anything else is a protocol violation.
//!
//! - Top-level fields: [`ALLOWED_FIELDS`] only, with the types re sends.
//! - Messages: role `system`, `user`, `assistant` or `tool`; keys `role`, `content`,
//!   `tool_calls`, `tool_call_id` and `reasoning_content` only; `content` a string or null.
//!   So no image, file, audio or document part can make the provider fetch a URL.
//! - Tool calls: `{id, type: "function", function: {name, arguments}}`, arguments a string.
//! - Tools: `{type: "function", function: {name, description, parameters}}` only, so no
//!   provider-hosted tool (web search, code interpreter) can be switched on.
//! - `tool_choice`: `auto`, `none` or `required`.

use serde_json::{Map, Value};

/// The only fields a worker's request body may carry.
pub const ALLOWED_FIELDS: &[&str] = &[
    "model",
    "messages",
    "stream",
    "stream_options",
    "temperature",
    "top_p",
    "top_k",
    "max_tokens",
    "reasoning_effort",
    "tools",
    "tool_choice",
];

/// The most completion tokens one forwarded request may ask for; a request without
/// `max_tokens` gets this.
pub const MAX_OUTPUT_TOKENS: u64 = 16_384;

const ROLES: &[&str] = &["system", "user", "assistant", "tool"];
const MESSAGE_KEYS: &[&str] = &[
    "role",
    "content",
    "tool_calls",
    "tool_call_id",
    "reasoning_content",
];

type Check = Result<(), String>;

fn only_keys(o: &Map<String, Value>, allowed: &[&str], what: &str) -> Check {
    match o.keys().find(|k| !allowed.contains(&k.as_str())) {
        Some(k) => Err(format!("{what} with the field {k:?}")),
        None => Ok(()),
    }
}

fn object<'a>(v: &'a Value, what: &str) -> Result<&'a Map<String, Value>, String> {
    v.as_object()
        .ok_or_else(|| format!("{what} that is not an object"))
}

fn is_str(v: Option<&Value>) -> bool {
    v.is_some_and(Value::is_string)
}

/// Check a whole request body.
pub fn check(obj: &Map<String, Value>) -> Check {
    only_keys(obj, ALLOWED_FIELDS, "a request")?;
    for (k, ok) in [
        ("stream", Value::is_boolean as fn(&Value) -> bool),
        ("max_tokens", Value::is_u64),
        ("temperature", Value::is_number),
        ("top_p", Value::is_number),
        ("top_k", Value::is_i64),
        ("reasoning_effort", Value::is_string),
    ] {
        if obj.get(k).is_some_and(|v| !ok(v)) {
            return Err(format!("a request whose {k} has the wrong type"));
        }
    }
    let messages = obj
        .get("messages")
        .and_then(Value::as_array)
        .ok_or("a request without a messages array")?;
    messages.iter().try_for_each(message)?;
    if let Some(tools) = obj.get("tools") {
        let tools = tools
            .as_array()
            .ok_or("a request whose tools is not an array")?;
        tools.iter().try_for_each(tool)?;
    }
    if let Some(c) = obj.get("tool_choice") {
        if !matches!(c.as_str(), Some("auto" | "none" | "required")) {
            return Err("a request with a tool_choice other than auto, none or required".into());
        }
    }
    if let Some(opts) = obj.get("stream_options") {
        let o = object(opts, "stream_options")?;
        only_keys(o, &["include_usage"], "stream_options")?;
    }
    Ok(())
}

fn message(m: &Value) -> Check {
    let o = object(m, "a message")?;
    only_keys(o, MESSAGE_KEYS, "a message")?;
    let role = o.get("role").and_then(Value::as_str).unwrap_or("");
    if !ROLES.contains(&role) {
        return Err(format!("a message with the role {role:?}"));
    }
    if !o
        .get("content")
        .is_none_or(|c| c.is_string() || c.is_null())
    {
        return Err("a message whose content is not text".into());
    }
    for k in ["tool_call_id", "reasoning_content"] {
        if o.get(k).is_some_and(|v| !v.is_string()) {
            return Err(format!("a message whose {k} is not a string"));
        }
    }
    if let Some(calls) = o.get("tool_calls") {
        let calls = calls.as_array().ok_or("tool_calls that is not an array")?;
        calls.iter().try_for_each(tool_call)?;
    }
    Ok(())
}

fn tool_call(c: &Value) -> Check {
    let o = object(c, "a tool call")?;
    only_keys(o, &["id", "type", "function"], "a tool call")?;
    let f = object(
        o.get("function").unwrap_or(&Value::Null),
        "a tool call's function",
    )?;
    only_keys(f, &["name", "arguments"], "a tool call's function")?;
    let typed = o.get("type").and_then(Value::as_str) == Some("function");
    if !typed || !is_str(o.get("id")) || !is_str(f.get("name")) || !is_str(f.get("arguments")) {
        return Err(
            "a tool call not of the form {id, type: function, function: {name, arguments}}".into(),
        );
    }
    Ok(())
}

fn tool(t: &Value) -> Check {
    let o = object(t, "a tool")?;
    only_keys(o, &["type", "function"], "a tool")?;
    if o.get("type").and_then(Value::as_str) != Some("function") {
        return Err("a tool that is not of type function".into());
    }
    let f = object(
        o.get("function").unwrap_or(&Value::Null),
        "a tool's function",
    )?;
    only_keys(
        f,
        &["name", "description", "parameters"],
        "a tool's function",
    )?;
    if !is_str(f.get("name")) {
        return Err("a tool without a name".into());
    }
    Ok(())
}

#[cfg(test)]
#[path = "shape_tests.rs"]
mod tests;
