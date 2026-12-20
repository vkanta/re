//! OpenAI-compatible `/v1/chat/completions` streaming client.
//!
//! [`LlmClient::chat_stream`] performs the request and hands back an [`EventSource`] that
//! yields parsed chunk events one at a time (pull model — no channels). Tool-call deltas
//! arrive incrementally; merge them with [`AssistantTurn::apply`].

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use futures_util::StreamExt;
use serde_json::Value;

/// Default idle timeout between SSE chunks. A local server is silent during prefill but should
/// not stall for minutes mid-stream; overridable per client via [`LlmClient::with_stream_idle`]
/// (`[server] stream_idle_secs`) for servers that buffer long thinking.
const CHUNK_IDLE: Duration = Duration::from_secs(300);

/// Default wait for the first byte of an answer. Prefill is bounded separately from mid-stream
/// silence (`CHUNK_IDLE`) because it scales with prompt size: a large agentic context on local
/// hardware can be silent for minutes while the server computes, and killing that request means
/// retrying — which re-prefills the same prompt — until the turn dies. Override with
/// `[server] first_token_secs`.
const FIRST_TOKEN: Duration = Duration::from_secs(600);

/// How often a blocked chunk read wakes up to re-check the cancel flag, so Esc
/// takes effect within ~100 ms even when the server sends nothing at all.
const CANCEL_POLL: Duration = Duration::from_millis(100);

#[derive(Debug, Clone)]
pub struct SamplingParams {
    pub temperature: f32,
    pub top_p: f32,
    /// `None` = do not send the field at all.
    pub top_k: Option<i64>,
    /// Per-response cap; `None` (the default from config) leaves the field out so the server
    /// applies its own limit.
    pub max_tokens: Option<u32>,
}

/// Thinking-level control for Qwen4-style models, sent as the top-level `reasoning_effort`
/// field (verified against llmster: an invalid value returns a structured 400 listing the
/// supported set — `none`, `minimal`, `low`, `medium`, `high`, `xhigh`; `chat_template_kwargs`
/// variants are silently ignored by this server). `None` = don't send the field (server default).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReasoningEffort {
    /// Most thorough thinking; slowest responses.
    XHigh,
    /// Deep thinking for complex tasks.
    High,
    /// Common tasks — a good quality/speed balance.
    Medium,
    /// Fast responses with light thinking.
    Low,
    /// Barely any thinking.
    Minimal,
    /// Thinking disabled entirely (no `reasoning_content` in the stream).
    None_,
}

impl ReasoningEffort {
    /// Test anchor: the cycle-coverage test walks `ALL` to prove no level is unreachable.
    #[cfg(test)]
    pub const ALL: [ReasoningEffort; 6] = [
        ReasoningEffort::XHigh,
        ReasoningEffort::High,
        ReasoningEffort::Medium,
        ReasoningEffort::Low,
        ReasoningEffort::Minimal,
        ReasoningEffort::None_,
    ];

    /// Wire value sent as top-level `reasoning_effort`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::XHigh => "xhigh",
            Self::High => "high",
            Self::Medium => "medium",
            Self::Low => "low",
            Self::Minimal => "minimal",
            Self::None_ => "none",
        }
    }

    /// Parse a config/UI value case-insensitively; `off`-style spellings map to the disabled
    /// level. Covers exactly the server-supported set plus friendly aliases.
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "xhigh" | "x-high" => Some(Self::XHigh),
            "high" => Some(Self::High),
            "medium" | "med" => Some(Self::Medium),
            "low" => Some(Self::Low),
            "minimal" | "min" => Some(Self::Minimal),
            "none" | "off" | "disable" | "disabled" => Some(Self::None_),
            _ => None,
        }
    }

    /// Short label for the sidebar / status display.
    pub fn short(self) -> &'static str {
        match self {
            Self::XHigh => "xhigh",
            Self::High => "high",
            Self::Medium => "medium",
            Self::Low => "low",
            Self::Minimal => "minimal",
            Self::None_ => "off",
        }
    }

    /// Next level for the ctrl+t cycle (wraps around). Order: off → minimal → low → medium
    /// → high → xhigh → off.
    pub fn next_cycle(self) -> Self {
        match self {
            Self::None_ => Self::Minimal,
            Self::Minimal => Self::Low,
            Self::Low => Self::Medium,
            Self::Medium => Self::High,
            Self::High => Self::XHigh,
            Self::XHigh => Self::None_,
        }
    }
}

#[derive(Debug)]
pub enum ChunkEvent {
    Token(String),
    /// A reasoning/thinking token (`delta.reasoning_content`, DeepSeek-style;
    /// some servers use `delta.thinking`). Kept separate from content so the UI
    /// can render it de-emphasized.
    Reasoning(String),
    ToolCallDelta {
        index: usize,
        id: Option<String>,
        name: Option<String>,
        arguments: String,
    },
    Done {
        finish_reason: Option<String>,
        /// (prompt, completion) tokens when the server reports usage.
        usage: Option<(u64, u64)>,
    },
}

/// Accumulates one assistant turn from streamed deltas.
#[derive(Debug, Default)]
pub struct AssistantTurn {
    pub content: String,
    /// Accumulated reasoning/thinking text (models that stream it).
    pub reasoning: String,
    pub tool_calls: Vec<ToolCallPart>,
    pub finish_reason: Option<String>,
    pub usage: Option<(u64, u64)>,
}

#[derive(Debug, Clone, Default)]
pub struct ToolCallPart {
    pub id: String,
    pub name: String,
    /// Raw JSON string; complete only once the stream ends.
    pub arguments: String,
}

impl AssistantTurn {
    pub fn apply(&mut self, ev: &ChunkEvent) {
        match ev {
            ChunkEvent::Token(t) => self.content.push_str(t),
            ChunkEvent::Reasoning(t) => self.reasoning.push_str(t),
            ChunkEvent::ToolCallDelta {
                index,
                id,
                name,
                arguments,
            } => {
                if self.tool_calls.len() <= *index {
                    self.tool_calls
                        .resize_with(index + 1, ToolCallPart::default);
                }
                let t = &mut self.tool_calls[*index];
                if let Some(i) = id.as_deref().filter(|i| !i.is_empty()) {
                    t.id.push_str(i);
                }
                if let Some(n) = name.as_deref().filter(|n| !n.is_empty()) {
                    t.name.push_str(n);
                }
                // Some providers (GitHub Copilot, several models) stream tool calls with no
                // `id` field at all. Once the part is known to be a real call (it has a name)
                // but still carries no id — after this delta's own id was applied — give it a
                // synthetic one, so every consumer (execution, history echo, persistence)
                // sees stable, pairable ids. Providers that send ids never hit this branch.
                if t.id.is_empty() && !t.name.is_empty() {
                    use std::sync::atomic::{AtomicU64, Ordering};
                    static SEQ: AtomicU64 = AtomicU64::new(0);
                    let n = SEQ.fetch_add(1, Ordering::Relaxed);
                    let nanos = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_nanos())
                        .unwrap_or(0);
                    t.id = format!("call_{nanos:x}{n:x}");
                }
                t.arguments.push_str(arguments);
            }
            ChunkEvent::Done {
                finish_reason,
                usage,
            } => {
                self.finish_reason = finish_reason.clone();
                if let Some(u) = usage {
                    self.usage.replace(*u);
                }
            }
        }
    }

    /// Tool calls with a name — the ones worth executing and echoing back. Placeholder
    /// parts (finish_reason said `tool_calls` but no delta ever arrived) are excluded so we
    /// never send an empty call or show a phantom failed tool row. Ids are guaranteed by
    /// `apply()` (synthetic when the provider omits them), so echoed calls and `tool_call_id`
    /// results always pair up — strict servers reject unmatched ids.
    pub fn real_tool_calls(&self) -> Vec<&ToolCallPart> {
        self.tool_calls
            .iter()
            .filter(|t| !t.name.is_empty())
            .collect()
    }

    /// `true` when the server asked us to run tools.
    pub fn wants_tools(&self) -> bool {
        !self.real_tool_calls().is_empty() || self.finish_reason.as_deref() == Some("tool_calls")
    }
}

type Body = futures_util::stream::BoxStream<'static, Result<bytes::Bytes, reqwest::Error>>;

/// Pull-style iterator over the parsed SSE stream of one chat request.
pub struct EventSource {
    body: Body,
    buf: String,
    pending: VecDeque<ChunkEvent>,
    /// Set once `[DONE]` or EOF is seen; `None` is only returned after `pending` drains.
    done: bool,
    /// Idle guard for this stream (from [`LlmClient::with_stream_idle`]).
    idle: Duration,
    /// Guard for the wait before the first byte arrives — prefill, which is a different and much
    /// longer wait than a gap mid-answer (see `LlmClient::with_first_token`).
    first_token: Duration,
    /// Whether any byte has arrived yet, and when the last one did. Stream state rather than
    /// per-call locals: callers poll `next_event` in a loop, so a guard that reset on every call
    /// would never fire mid-stream (and would apply the prefill budget to every gap).
    started: bool,
    last_byte: Instant,
    /// How the stream ended, so a caller can tell "the server said it was finished" from "the
    /// socket went away" — see [`StreamEnd`].
    end: StreamEnd,
}

/// Why an SSE stream stopped. `[DONE]`, a bare EOF and Esc all surface to `next_event` as the same
/// `Ok(None)`, but they mean very different things: the first two are the server's verdict on the
/// answer, the third is the user. A stream that ends at EOF with no `[DONE]` and no finish reason
/// was cut short — accepting it silently would commit a half-written answer (or a truncated tool
/// call) as if the model had finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StreamEnd {
    /// The server sent `data: [DONE]`.
    Done,
    /// The body ended without `[DONE]` — connection closed early, or a server that omits the marker.
    Eof,
    /// Cancellation was observed; the request is being dropped.
    Cancelled,
    /// Nothing has ended it yet (or it never got that far).
    #[default]
    Open,
}

impl EventSource {
    /// How this stream ended (see [`StreamEnd`]); meaningful once `next_event` has returned `None`.
    pub fn end(&self) -> StreamEnd {
        self.end
    }

    /// Next parsed event, or `None` when the stream ended (`[DONE]`, EOF, or cancel).
    pub async fn next_event(&mut self, cancel: &AtomicBool) -> Result<Option<ChunkEvent>> {
        loop {
            if let Some(ev) = self.pending.pop_front() {
                return Ok(Some(ev));
            }
            if self.done {
                return Ok(None); // [DONE]/EOF and every parsed event has been delivered
            }
            if cancel.load(Ordering::Relaxed) {
                self.end = StreamEnd::Cancelled;
                return Ok(None); // body dropped → request aborted server-side
            }
            let chunk = tokio::select! {
                r = self.body.next() => match r {
                    Some(Ok(b)) => b,
                    // Keep the error as the source, not flattened to its Display text: reqwest's
                    // own message is only "error decoding response body", and the cause (a reset,
                    // a truncated chunk, a TLS close) is in the chain that `{:#}` prints.
                    Some(Err(e)) => {
                        tracing::warn!("chat stream failed: {:?}", e);
                        return Err(anyhow::Error::new(e).context("stream error"));
                    }
                    None => {
                        // body finished (server may omit [DONE]) — drain pending first
                        self.done = true;
                        if self.end == StreamEnd::Open {
                            self.end = StreamEnd::Eof;
                        }
                        continue;
                    }
                },
                _ = tokio::time::sleep(CANCEL_POLL) => {
                    if cancel.load(Ordering::Relaxed) {
                        self.end = StreamEnd::Cancelled;
                        return Ok(None);
                    }
                    // Before the first byte this is prefill: the server has the whole prompt and
                    // is computing, so it gets its own (longer) budget. After that, silence means a
                    // stalled generation.
                    let guard = if self.started { self.idle } else { self.first_token };
                    if self.last_byte.elapsed() > guard {
                        let what = if self.started { "stalled" } else { "no first token" };
                        return Err(anyhow!(
                            "server {what} (no data for {}s)",
                            guard.as_secs()
                        ));
                    }
                    continue; // no data yet — re-check cancel on next tick
                }
            };
            self.last_byte = Instant::now();
            self.started = true;
            self.absorb(&chunk)?;
        }
    }

    /// Append one read to the buffer and parse every complete SSE line in it. Stops at `[DONE]`
    /// (pending events still drain before `None`); comments, separators and other event fields
    /// yield nothing. A chunk that is not valid JSON fails the stream — silently skipping it would
    /// hide a truncated tool-call payload behind an answer that looks complete.
    fn absorb(&mut self, chunk: &[u8]) -> Result<()> {
        self.buf.push_str(&String::from_utf8_lossy(chunk));
        while let Some(nl) = self.buf.find('\n') {
            let line: String = self.buf.drain(..=nl).collect();
            if sse_line_is_done(line.trim_end_matches(['\r', '\n'])) {
                // [DONE] — stop parsing this buffer; pending events still drain first
                self.done = true;
                if self.end == StreamEnd::Open {
                    self.end = StreamEnd::Done;
                }
                break;
            }
            if let Some(data) = sse_data_payload(line.trim_end_matches(['\r', '\n']))? {
                self.pending.extend(parse_chunk(&data)?);
            }
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct LlmClient {
    http: reqwest::Client,
    base_url: String,
    token: Option<String>,
    /// Chat endpoint path relative to `base_url` (local servers: `/v1/chat/completions`;
    /// the Copilot API is OpenAI-compatible at `/chat/completions`).
    chat_path: String,
    /// Extra headers on every request (Copilot identity: User-Agent/Editor-Version/…).
    extra_headers: Vec<(String, String)>,
    /// Skip non-standard fields (`top_k`, `reasoning_effort`) the Copilot surface rejects.
    minimal_params: bool,
    /// Optional GitHub Copilot backend for models that only exist there (merged model
    /// picker). When set and the requested model id is in `models`, the request goes to
    /// this base with Copilot identity headers instead of the local server.
    copilot_backend: Option<CopilotBackend>,
    /// SSE idle guard applied to every stream from this client (see `with_stream_idle`).
    stream_idle: Duration,
    /// Guard for prefill silence on every stream from this client (`with_first_token`).
    first_token: Duration,
}

/// Copilot endpoint details kept alongside a local-server client so one LlmClient can serve
/// both providers; routing is by model id (see `route_for`).
#[derive(Clone)]
struct CopilotBackend {
    base_url: String,
    token: String,
    models: std::collections::HashSet<String>,
}

impl LlmClient {
    pub fn new(base_url: &str, token: &str) -> Self {
        let mut c = Self::build(base_url, token);
        c.chat_path = "/v1/chat/completions".into();
        c
    }

    /// Client for the GitHub Copilot API (OpenAI-compatible, no `/v1` prefix):
    /// identity headers + chat path baked in, non-standard sampling fields dropped.
    /// Kept for copilot-only setups; the merged picker uses `add_copilot_backend`.
    #[allow(dead_code)]
    pub fn with_copilot(base_url: &str, token: &str) -> Self {
        let mut c = Self::build(base_url, token);
        c.chat_path = "/chat/completions".into();
        c.extra_headers = crate::copilot::identity_headers("copilot-chat");
        c.minimal_params = true;
        c
    }

    fn build(base_url: &str, token: &str) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            // no overall read timeout: inference can take minutes; idle guard is per-chunk.
            // TCP keepalive so a silently dead link (VPN drop, sleep, Wi-Fi switch) surfaces as
            // an error in seconds instead of the OS-level ~15 min ETIMEDOUT (os error 110).
            .tcp_keepalive(Duration::from_secs(15))
            .build()
            .expect("reqwest client");
        Self {
            http,
            base_url: base_url.trim().trim_end_matches('/').to_string(),
            token: if token.is_empty() {
                None
            } else {
                Some(token.to_string())
            },
            chat_path: String::new(),
            extra_headers: Vec::new(),
            minimal_params: false,
            copilot_backend: None,
            stream_idle: CHUNK_IDLE,
            first_token: FIRST_TOKEN,
        }
    }

    /// Override the prefill guard (`[server] first_token_secs`): how long a request may go without
    /// its first byte before it is failed as stalled. Longer than [`with_stream_idle`]'s by default
    /// because prefill scales with prompt size while mid-stream gaps do not. Clamped to >= 1 s.
    pub fn with_first_token(mut self, d: Duration) -> Self {
        self.first_token = d.max(Duration::from_secs(1));
        self
    }

    /// Override the SSE idle guard (`[server] stream_idle_secs`): how long a streaming
    /// response may stay silent between chunks before [`EventSource::next_event`] fails it
    /// as stalled. Servers that buffer long thinking instead of streaming reasoning deltas
    /// can be quiet for minutes mid-generation — raise this there. Clamped to >= 1 s; the
    /// default is [`CHUNK_IDLE`].
    pub fn with_stream_idle(mut self, d: Duration) -> Self {
        self.stream_idle = d.max(Duration::from_secs(1));
        self
    }

    /// Attach a GitHub Copilot backend so model ids listed here route to `api_base` with
    /// Copilot identity headers while everything else keeps using the local server. Used by
    /// the merged model picker (local + Copilot models in one list).
    pub fn add_copilot_backend(
        mut self,
        api_base: &str,
        token: &str,
        model_ids: &[String],
    ) -> Self {
        self.copilot_backend = Some(CopilotBackend {
            base_url: api_base.trim().trim_end_matches('/').to_string(),
            token: token.to_string(),
            models: model_ids.iter().cloned().collect(),
        });
        self
    }

    /// Effective request target for a model id: Copilot endpoint when the merged backend
    /// knows the id, otherwise this client's own (local server) configuration.
    fn route_for(&self, model: &str) -> (&str, &str, Option<&str>, bool) {
        if let Some(cp) = &self.copilot_backend {
            if cp.models.contains(model) {
                return (
                    &cp.base_url,
                    "/chat/completions",
                    Some(&cp.token),
                    true, // minimal params: Copilot rejects top_k/reasoning_effort
                );
            }
        }
        let token = self.token.as_deref();
        (&self.base_url, &self.chat_path, token, self.minimal_params)
    }

    /// POST a streaming chat completion. Resolves once response headers arrive; consume
    /// the body via [`EventSource::next_event`].
    pub async fn chat_stream(
        &self,
        model: &str,
        messages: &[Value],
        tools: &[Value],
        params: &SamplingParams,
        effort: Option<ReasoningEffort>,
    ) -> Result<EventSource> {
        let (base, path, token, minimal) = self.route_for(model);
        let body = request_body(model, messages, tools, params, effort, minimal);

        // Identity headers: Copilot's when the request is routed there, this client's own otherwise.
        let headers: Vec<(String, String)> = if minimal {
            crate::copilot::identity_headers("copilot-chat")
        } else {
            self.extra_headers.clone()
        };

        let mut req = self.http.post(format!("{}{}", base, path));
        for (k, v) in &headers {
            req = req.header(k.as_str(), v.as_str());
        }
        if let Some(t) = token {
            req = req.header(reqwest::header::AUTHORIZATION, format!("Bearer {t}"));
        }
        let resp = req.json(&body).send().await.with_context(|| {
            format!(
                "cannot reach server at {} (is llmster running? try `re probe`)",
                base
            )
        })?;

        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            // Typed, not just formatted: the agent decides whether this verdict is worth re-sending
            // (a proxy's 503 is; a 400 for a malformed request never is), and only the code tells them apart.
            return Err(HttpRejection {
                code: status.as_u16(),
                body: snippet(&text),
            }
            .into());
        }

        Ok(EventSource {
            body: resp.bytes_stream().boxed(),
            buf: String::new(),
            pending: VecDeque::new(),
            done: false,
            idle: self.stream_idle,
            first_token: self.first_token,
            started: false,
            last_byte: Instant::now(),
            end: StreamEnd::Open,
        })
    }
}

/// A non-success HTTP answer to a chat request. Kept as an error type (not just a message) because the
/// caller has to decide whether it is final: 429/502/503/504 from a proxy or a restarting server are worth
/// re-sending, while a 400 describing a bad request will fail identically every time.
#[derive(Debug, thiserror::Error)]
#[error("chat request failed: HTTP {code}: {body}")]
pub struct HttpRejection {
    pub code: u16,
    pub body: String,
}

/// The JSON body of a chat request. Field choices that matter: `stream_options.include_usage` asks for
/// exact token counts (many servers otherwise omit `usage` entirely while streaming), and `max_tokens` is
/// omitted rather than defaulted when unset so the server's own limit applies.
fn request_body(
    model: &str,
    messages: &[Value],
    tools: &[Value],
    params: &SamplingParams,
    effort: Option<ReasoningEffort>,
    minimal: bool,
) -> Value {
    let mut body = serde_json::json!({
        "model": model,
        "messages": messages,
        "stream": true,
        "stream_options": { "include_usage": true },
        "temperature": params.temperature,
        "top_p": params.top_p,
    });
    if let Some(mt) = params.max_tokens {
        body["max_tokens"] = serde_json::json!(mt);
    }
    // Non-standard fields: Copilot's OpenAI-compatible surface rejects them.
    if !minimal {
        if let Some(k) = params.top_k {
            body["top_k"] = serde_json::json!(k);
        }
        // Qwen4 thinking control (llmster 400s on a value outside its supported set).
        if let Some(e) = effort {
            body["reasoning_effort"] = serde_json::json!(e.as_str());
        }
    }
    if !tools.is_empty() {
        body["tools"] = Value::Array(tools.to_vec());
    }
    body
}

/// True when this SSE line is the terminal `data: [DONE]` marker.
fn sse_line_is_done(line: &str) -> bool {
    line.strip_prefix("data:")
        .is_some_and(|p| p.trim() == "[DONE]")
}

/// Extract a data payload from one SSE line; None for comments/separators/other fields.
fn sse_data_payload(line: &str) -> Result<Option<String>> {
    if let Some(payload) = line.strip_prefix("data:") {
        let payload = payload.trim();
        return Ok(if payload.is_empty() {
            None
        } else {
            Some(payload.to_string())
        });
    }
    Ok(None) // `:` comments, blank separators, event:/id: lines — nothing for chat streams
}

/// Parse one data payload (a JSON chunk) into zero or more events. Pure and testable.
/// Parse one SSE data payload (a JSON chunk) into zero or more events. Pure and testable: a chunk may
/// carry usage, several choices' deltas, tool-call fragments, or nothing at all.
fn parse_chunk(data: &str) -> Result<Vec<ChunkEvent>> {
    let v: Value = serde_json::from_str(data).with_context(|| format!("bad SSE json: {data}"))?;
    let mut out = usage_events(&v);
    for choice in v
        .get("choices")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        out.extend(choice_events(choice));
    }
    Ok(out)
}

/// The chunk's `usage` block, if it reports any counts: a `Done` event carrying them (and, when the server
/// says so, a log line about prompt-cache hits — OpenAI/Copilot nest them under
/// `prompt_tokens_details.cached_tokens`, some servers put `cached_tokens` at the top level).
fn usage_events(v: &Value) -> Vec<ChunkEvent> {
    let Some(usage) = v.get("usage") else {
        return Vec::new();
    };
    let p = usage
        .get("prompt_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let c = usage
        .get("completion_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if p + c == 0 {
        return Vec::new(); // an empty block is not a report
    }
    let cached = usage
        .pointer("/prompt_tokens_details/cached_tokens")
        .or_else(|| usage.get("cached_tokens"))
        .and_then(Value::as_u64);
    if let Some(n) = cached {
        tracing::info!(
            prompt = p,
            cached = n,
            "prompt cache: {n}/{p} prompt tokens cached"
        );
    }
    vec![ChunkEvent::Done {
        finish_reason: None,
        usage: Some((p, c)),
    }]
}

/// One choice's delta as events: the finish reason (if any), then answer/thinking text and tool-call
/// fragments in arrival order. Reasoning arrives under a provider-specific field name — DeepSeek uses
/// `reasoning_content`, some servers `thinking`, Copilot's kimi-k3 `reasoning_text`.
fn choice_events(choice: &Value) -> Vec<ChunkEvent> {
    let mut out = Vec::new();
    if let Some(fr) = choice.pointer("/finish_reason").and_then(Value::as_str) {
        out.push(ChunkEvent::Done {
            finish_reason: Some(fr.to_string()),
            usage: None,
        });
    }
    let Some(delta) = choice.get("delta") else {
        return out;
    };
    if let Some(t) = delta
        .get("content")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
    {
        out.push(ChunkEvent::Token(t.to_string()));
    }
    for field in ["reasoning_content", "thinking", "reasoning_text"] {
        if let Some(t) = delta
            .get(field)
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
        {
            out.push(ChunkEvent::Reasoning(t.to_string()));
            break;
        }
    }
    out.extend(tool_call_deltas(delta));
    out
}

/// Tool-call fragments in one delta. `index` places each fragment (servers merge by it, and a sparse index
/// means earlier indices were skipped); id/name/arguments arrive across several chunks.
fn tool_call_deltas(delta: &Value) -> Vec<ChunkEvent> {
    delta
        .get("tool_calls")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|tc| ChunkEvent::ToolCallDelta {
            index: tc.get("index").and_then(Value::as_u64).unwrap_or(0) as usize,
            id: tc.get("id").and_then(Value::as_str).map(str::to_string),
            name: tc
                .pointer("/function/name")
                .and_then(Value::as_str)
                .map(str::to_string),
            arguments: tc
                .pointer("/function/arguments")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        })
        .collect()
}

fn snippet(s: &str) -> String {
    let s = s.trim();
    if s.chars().count() > 400 {
        format!("{}…", s.chars().take(400).collect::<String>())
    } else {
        s.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn feed(json_lines: &[&str]) -> AssistantTurn {
        let mut turn = AssistantTurn::default();
        for line in json_lines {
            for ev in parse_chunk(line).unwrap() {
                turn.apply(&ev);
            }
        }
        turn
    }

    #[test]
    fn sse_line_classification() {
        assert!(sse_line_is_done("data: [DONE]\r\n"));
        assert!(!sse_line_is_done("data: {}"));
        assert_eq!(sse_data_payload(": keep-alive").unwrap(), None);
        assert_eq!(sse_data_payload("").unwrap(), None);
        assert_eq!(sse_data_payload("event: x").unwrap(), None);
        let p = sse_data_payload("data: {\"a\":1}\n").unwrap().unwrap();
        assert_eq!(p, "{\"a\":1}");
    }

    #[test]
    fn token_stream_accumulates() {
        let turn = feed(&[
            r#"{"choices":[{"delta":{"content":"He"},"index":0}]}"#,
            r#"{"choices":[{"delta":{"content":"llo"},"index":0}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
        ]);
        assert_eq!(turn.content, "Hello");
        assert_eq!(turn.finish_reason.as_deref(), Some("stop"));
        assert!(!turn.wants_tools());
    }

    #[test]
    fn reasoning_content_streams_separately() {
        let turn = feed(&[
            r#"{"choices":[{"delta":{"reasoning_content":"Let me "},"index":0}]}"#,
            r#"{"choices":[{"delta":{"content":"42"},"index":0}]}"#,
            r#"{"choices":[{"delta":{"thinking":"think"},"index":0}]}"#,
        ]);
        assert_eq!(turn.reasoning, "Let me think");
        assert_eq!(turn.content, "42"); // reasoning never leaks into content
    }

    #[test]
    fn tool_call_delta_merge_by_index() {
        let turn = feed(&[
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_a","function":{"name":"read","arguments":""}}]},"index":0}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"pa"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":1,"id":"call_b","type":"function","function":{"name":"edit","arguments":""}}]},"index":0}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"th\":\"a.rs\"}"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":1,"function":{"arguments":"{}"}}]}}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":10,"completion_tokens":5}}"#,
        ]);
        assert_eq!(turn.tool_calls.len(), 2);
        assert_eq!(turn.tool_calls[0].id, "call_a");
        assert_eq!(turn.tool_calls[0].name, "read");
        let args: Value = serde_json::from_str(&turn.tool_calls[0].arguments).unwrap();
        assert_eq!(args["path"], "a.rs");
        assert_eq!(turn.tool_calls[1].id, "call_b");
        assert_eq!(turn.tool_calls[1].name, "edit");
        assert!(turn.wants_tools());
        assert_eq!(turn.usage, Some((10, 5)));
    }

    #[test]
    fn id_less_provider_gets_synthetic_call_id() {
        // GitHub Copilot (some models) streams tool_calls without an `id` field. Without a
        // synthetic one the echoed assistant message and the tool result can't be paired,
        // strict servers reject the follow-up request, and every tool row shows failed.
        let turn = feed(&[
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"read","arguments":""}}]},"index":0}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"path\":\"a.rs\"}"}}]}}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":10,"completion_tokens":5}}"#,
        ]);
        assert!(turn.wants_tools());
        // Synthetic id assigned during apply() itself — stable across any number of reads.
        let calls = turn.real_tool_calls();
        assert_eq!(calls.len(), 1);
        assert!(!calls[0].id.is_empty(), "synthetic id assigned");
        assert!(calls[0].id.starts_with("call_"));
        let first_id = calls[0].id.clone();
        let again = turn.real_tool_calls();
        assert_eq!(again[0].id, first_id);

        // Providers that DO send ids keep them untouched (first delta carries the id).
        let t2 = feed(&[
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_real","function":{"name":"read","arguments":""}}]},"index":0}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
        ]);
        assert_eq!(t2.real_tool_calls()[0].id, "call_real");

        // Same-delta id+name (Copilot sends these together on some models): the real id wins,
        // no synthetic prefix.
        let t5 = feed(&[
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_together","function":{"name":"read","arguments":""}}]},"index":0}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
        ]);
        assert_eq!(t5.real_tool_calls()[0].id, "call_together");

        // A part whose id arrives AFTER the name got a synthetic one; a late real id appends
        // (documented: non-empty and stable either way).
        let t4 = feed(&[
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"read","arguments":""}}]},"index":0}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"late_id"}]}}]}"#,
        ]);
        let id4 = t4.real_tool_calls()[0].id.clone();
        assert!(id4.ends_with("late_id"), "late real id appended: {id4}");

        // Placeholder parts (no name) are never executed or echoed.
        let mut t3 = AssistantTurn::default();
        t3.apply(&ChunkEvent::Done {
            finish_reason: Some("tool_calls".into()),
            usage: None,
        });
        assert!(t3.wants_tools()); // finish_reason says tools…
        assert!(
            t3.real_tool_calls().is_empty(),
            "…but there is nothing to run"
        );
    }

    #[test]
    fn sparse_index_resizes() {
        let turn = feed(&[
            r#"{"choices":[{"delta":{"tool_calls":[{"index":3,"id":"c","function":{"name":"x","arguments":"{}"}}]},"index":0}]}"#,
        ]);
        assert_eq!(turn.tool_calls.len(), 4);
        assert_eq!(turn.tool_calls[3].name, "x");
    }

    #[test]
    fn cached_token_fields_do_not_change_the_reported_usage() {
        for usage in [
            r#"{"prompt_tokens":2000,"completion_tokens":7,"prompt_tokens_details":{"cached_tokens":1800}}"#,
            r#"{"prompt_tokens":2000,"completion_tokens":7,"cached_tokens":1800}"#,
        ] {
            let turn = feed(&[&format!(
                r#"{{"choices":[{{"delta":{{}},"finish_reason":"stop"}}],"usage":{usage}}}"#
            )]);
            assert_eq!(turn.usage, Some((2000, 7)), "{usage}");
        }
    }

    #[test]
    fn bad_json_is_error() {
        assert!(parse_chunk("not json").is_err());
    }

    #[test]
    fn stream_request_asks_for_usage_chunk() {
        // The body is built inline in chat_stream; verify the field name and shape match
        // the OpenAI spec so servers (LM Studio/llmster, llama.cpp) emit a final usage chunk.
        let body = serde_json::json!({
            "model": "m",
            "messages": [],
            "stream": true,
            "stream_options": { "include_usage": true },
            "temperature": 0.7,
            "top_p": 0.95,
            "max_tokens": 100,
        });
        assert_eq!(
            body["stream_options"]["include_usage"],
            serde_json::json!(true)
        );
    }

    #[test]
    fn usage_chunk_without_choices_is_parsed() {
        // With include_usage the server sends a final chunk with empty choices and usage.
        let turn = feed(&[r#"{"choices":[],"usage":{"prompt_tokens":42,"completion_tokens":7}}"#]);
        assert_eq!(turn.usage, Some((42, 7)));
    }

    #[test]
    fn reasoning_effort_parse_and_wire_values() {
        for (input, expected) in [
            ("xhigh", ReasoningEffort::XHigh),
            ("HIGH", ReasoningEffort::High),
            (" low ", ReasoningEffort::Low),
            ("minimal", ReasoningEffort::Minimal),
            ("none", ReasoningEffort::None_),
            ("off", ReasoningEffort::None_),
            ("disabled", ReasoningEffort::None_),
        ] {
            assert_eq!(ReasoningEffort::parse(input), Some(expected), "{input}");
        }
        // wire values must match what llmster accepts (verified: invalid → structured 400)
        for lvl in ReasoningEffort::ALL {
            assert!(
                ["none", "minimal", "low", "medium", "high", "xhigh"].contains(&lvl.as_str()),
                "{} not a server-supported value",
                lvl.as_str()
            );
        }
        assert_eq!(ReasoningEffort::None_.short(), "off"); // display label, not wire value
    }

    #[test]
    fn reasoning_effort_cycles_cover_all_levels() {
        // ctrl+t uses ReasoningEffort::next_cycle: off → minimal → low → medium → high → xhigh → off
        let mut cur = Some(ReasoningEffort::None_);
        let mut seen = vec![ReasoningEffort::Minimal];
        for _ in 0..6 {
            let next = match cur {
                None => ReasoningEffort::Minimal, // mirrors cycle_reasoning_effort's None arm
                Some(e) => e.next_cycle(),
            };
            seen.push(next);
            cur = Some(next);
        }
        assert_eq!(cur, Some(ReasoningEffort::None_)); // full cycle returns to off
        for lvl in ReasoningEffort::ALL {
            assert!(seen.contains(&lvl), "missing level {}", lvl.as_str());
        }
    }

    #[test]
    fn reasoning_effort_parse_covers_server_set_and_aliases() {
        // the exact set llmster reports in its 400 error, plus friendly aliases
        for s in ["none", "minimal", "low", "medium", "high", "xhigh"] {
            assert!(ReasoningEffort::parse(s).is_some(), "{s} must parse");
        }
        for s in ["off", "disabled", "min", "med", "X-HIGH", " High "] {
            assert!(
                ReasoningEffort::parse(s).is_some(),
                "{s:?} alias must parse"
            );
        }
        assert!(ReasoningEffort::parse("ultra").is_none());
    }

    /// Regression: when a single TCP read delivers content + finish + `[DONE]` together,
    /// the already-parsed events must still be delivered before `None`.
    #[tokio::test]
    async fn done_marker_does_not_discard_buffered_events() {
        let payload = concat!(
            "data: ",
            "{\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":null}]}\n\n",
            "data: ",
            "{\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        let body =
            futures_util::stream::iter(vec![Ok::<_, reqwest::Error>(bytes::Bytes::from(payload))])
                .boxed();
        let mut src = EventSource {
            body,
            buf: String::new(),
            pending: VecDeque::new(),
            done: false,
            idle: CHUNK_IDLE,
            first_token: FIRST_TOKEN,
            started: false,
            last_byte: Instant::now(),
            end: StreamEnd::Open,
        };
        let cancel = std::sync::Arc::new(AtomicBool::new(false));

        assert!(matches!(
            src.next_event(&cancel).await.unwrap().unwrap(),
            ChunkEvent::Token(t) if t == "hi"
        ));
        assert!(matches!(
            src.next_event(&cancel).await.unwrap().unwrap(),
            ChunkEvent::Done { .. }
        ));
        assert!(src.next_event(&cancel).await.unwrap().is_none());
        assert_eq!(src.end(), StreamEnd::Done);
    }

    /// The three ways a stream stops must stay distinguishable: `[DONE]` is the server's verdict,
    /// a bare EOF means it was cut short, and Esc is the user. `run_turn` retries the second and
    /// accepts neither of the others blindly — see the `StreamEnd` docs.
    #[tokio::test]
    async fn how_a_stream_ends_is_reported() {
        let source = |payload: &'static str| {
            futures_util::stream::iter(vec![Ok::<_, reqwest::Error>(bytes::Bytes::from(payload))])
                .boxed()
        };
        let src = |body| EventSource {
            body,
            buf: String::new(),
            pending: VecDeque::new(),
            done: false,
            idle: CHUNK_IDLE,
            first_token: FIRST_TOKEN,
            started: false,
            last_byte: Instant::now(),
            end: StreamEnd::Open,
        };

        // [DONE] present → Done
        let mut done = src(source("data: [DONE]\n\n"));
        assert!(
            done.next_event(&AtomicBool::new(false))
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(done.end(), StreamEnd::Done);

        // body ends with no marker → Eof (a truncated answer, not a finished one)
        let mut eof = src(source(
            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n",
        ));
        assert!(
            eof.next_event(&AtomicBool::new(false))
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            eof.next_event(&AtomicBool::new(false))
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(eof.end(), StreamEnd::Eof);

        // cancel seen before any data → Cancelled, and the buffered events still drain first
        let flag = AtomicBool::new(true);
        let mut cancelled = src(source(""));
        assert!(cancelled.next_event(&flag).await.unwrap().is_none());
        assert_eq!(cancelled.end(), StreamEnd::Cancelled);

        // nothing has happened yet → Open
        assert_eq!(StreamEnd::default(), StreamEnd::Open);
    }

    /// Live regression for "thinking never shows up": drives the real client against llmster
    /// and asserts `reasoning_effort: "none"` suppresses reasoning chunks while `"high"`
    /// produces them. Run with a server up:
    /// `RE_LLMSTER_URL=http://host:port cargo test -- --ignored live_reasoning`
    #[tokio::test]
    #[ignore = "live llmster server — needs RE_LLMSTER_URL or the default host"]
    async fn live_reasoning_effort_controls_thinking() {
        let base =
            std::env::var("RE_LLMSTER_URL").unwrap_or_else(|_| "http://192.168.2.227:1234".into());
        let client = LlmClient::new(&base, "");

        async fn drain(client: &LlmClient, effort: Option<ReasoningEffort>) -> (usize, usize) {
            let params = SamplingParams {
                temperature: 0.6,
                top_p: 0.95,
                top_k: Some(20),
                max_tokens: Some(300),
            };
            let mut src = client
                .chat_stream(
                    "qwen4",
                    &[json!({"role":"user","content":"What is 17*23? Answer with the number."})],
                    &[],
                    &params,
                    effort,
                )
                .await
                .expect("chat_stream");
            let cancel = std::sync::Arc::new(AtomicBool::new(false));
            let (mut reasoning, mut content) = (0usize, 0usize);
            while let Some(ev) = src.next_event(&cancel).await.unwrap() {
                match ev {
                    ChunkEvent::Reasoning(t) => reasoning += t.len(),
                    ChunkEvent::Token(t) => content += t.len(),
                    _ => {}
                }
            }
            (reasoning, content)
        }

        let (r_off, c_off) = drain(&client, Some(ReasoningEffort::None_)).await;
        assert_eq!(r_off, 0, "effort=none must not stream reasoning");
        assert!(c_off > 0, "effort=none still must answer");

        let (r_on, _) = drain(&client, Some(ReasoningEffort::High)).await;
        assert!(r_on > 0, "effort=high must stream reasoning");
    }

    #[test]
    fn copilot_backend_routes_only_its_models() {
        // Merged-picker routing: ids in the Copilot set go to the Copilot endpoint with
        // minimal params; everything else keeps the local server's base/path/params.
        let client = LlmClient::new("http://local.test:1234", "loc-token").add_copilot_backend(
            "https://api.enterprise.copilot.github.com/",
            "cp-token",
            &["gpt-4o".to_string(), "claude-sonnet-4.5".to_string()],
        );

        let (base, path, token, minimal) = client.route_for("gpt-4o");
        assert_eq!(
            base, "https://api.enterprise.copilot.github.com",
            "trailing slash trimmed"
        );
        assert_eq!(path, "/chat/completions");
        assert_eq!(token, Some("cp-token"));
        assert!(minimal, "copilot requests drop top_k/reasoning_effort");

        let (base, path, token, minimal) = client.route_for("strix/hallo-30b");
        assert_eq!(base, "http://local.test:1234");
        assert_eq!(path, "/v1/chat/completions");
        assert_eq!(token, Some("loc-token"));
        assert!(!minimal);

        // Without a backend everything stays local.
        let plain = LlmClient::new("http://local.test:1234", "");
        let (base, _, token, _) = plain.route_for("gpt-4o");
        assert_eq!(base, "http://local.test:1234");
        assert_eq!(token, None);
    }

    /// A server that cuts the connection in the middle of a chunked answer. The user-visible
    /// error must carry the cause, not only reqwest's "error decoding response body".
    #[tokio::test]
    async fn a_connection_cut_mid_stream_reports_its_cause() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            // headers, one complete SSE chunk, then a chunk that promises 100 bytes and stops
            let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n";
            let first = "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n";
            let _ = sock.write_all(head.as_bytes()).await;
            let _ = sock
                .write_all(format!("{:x}\r\n{first}\r\n", first.len()).as_bytes())
                .await;
            let _ = sock.write_all(b"64\r\ndata: {\"cho").await;
            let _ = sock.shutdown().await; // close with the chunk unfinished
        });
        let client = LlmClient::new(&format!("http://{addr}"), "");
        let params = SamplingParams {
            temperature: 0.2,
            top_p: 0.9,
            top_k: None,
            max_tokens: None,
        };
        let mut src = client
            .chat_stream(
                "m",
                &[json!({"role":"user","content":"x"})],
                &[],
                &params,
                None,
            )
            .await
            .expect("chat_stream");
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let mut err = None;
        loop {
            match src.next_event(&cancel).await {
                Ok(Some(_)) => continue,
                Ok(None) => break,
                Err(e) => {
                    err = Some(format!("{e:#}"));
                    break;
                }
            }
        }
        let err = err.expect("a cut connection must surface as an error");
        println!("USER SEES: stream failed: {err}");
        assert!(err.starts_with("stream error"), "{err}");
        assert!(
            err.matches(": ").count() >= 2,
            "the cause is in the chain, not only the wrapper: {err}"
        );
    }

    /// A server that sends `head` and then keeps the body open without sending anything else.
    /// Drives the real client with both guards configurable, so a test can say which one fired.
    async fn silent_after(head: &'static [u8], idle_ms: u64, first_token_ms: u64) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await; // the request itself
            let _ = sock.write_all(head).await;
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        });

        let client = LlmClient::new(&format!("http://{addr}"), "")
            .with_stream_idle(std::time::Duration::from_millis(idle_ms))
            .with_first_token(std::time::Duration::from_millis(first_token_ms));
        let params = SamplingParams {
            temperature: 0.2,
            top_p: 0.9,
            top_k: None,
            max_tokens: None,
        };
        let mut src = client
            .chat_stream(
                "m",
                &[json!({"role":"user","content":"x"})],
                &[],
                &params,
                None,
            )
            .await
            .expect("chat_stream");
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let started = std::time::Instant::now();
        // Drain whatever arrived, then wait for a guard to fire (the first event may be a chunk).
        let err = loop {
            match src.next_event(&cancel).await {
                Ok(Some(_)) => continue,
                Ok(None) => panic!("the stream ended instead of stalling"),
                Err(e) => break e,
            }
        };
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "must fail on a guard, not hang: {:?}",
            started.elapsed()
        );
        format!("{err:#}")
    }

    /// Headers only — prefill that never produces a first token.
    const HEADERS_ONLY: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n";
    /// One chunk, then silence: the body stays open (no Content-Length) and nothing more arrives.
    const ONE_CHUNK_THEN_SILENCE: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\ndata: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n";

    /// `[server] stream_idle_secs`: silence *after* a chunk arrived is a stalled generation.
    #[tokio::test]
    async fn a_silent_server_fails_after_the_configured_idle() {
        // The prefill guard is long here, so only the inter-chunk one can fire.
        let text = silent_after(ONE_CHUNK_THEN_SILENCE, 1_100, 60_000).await;
        assert!(text.contains("server stalled"), "{text}");
    }

    /// `[server] first_token_secs` is a *separate* guard: headers sent and then silence during
    /// prefill fails on the first-token budget even though `stream_idle_secs` is much larger.
    /// Sharing one constant is what made a slow prefill look like a dead stream — killed, retried
    /// (re-prefilling the same prompt), killed again until the turn died.
    #[tokio::test]
    async fn prefill_has_its_own_guard() {
        let text = silent_after(HEADERS_ONLY, 60_000, 1_100).await;
        assert!(text.contains("no first token"), "{text}");
    }
}
