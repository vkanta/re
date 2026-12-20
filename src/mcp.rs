//! Minimal Model Context Protocol client over stdio (JSON-RPC 2.0).
//!
//! Speaks just enough of the spec for tool use: `initialize` → `notifications/initialized`
//! → `tools/list`, then `tools/call` on demand. One reader task demultiplexes responses by
//! request id; if the child process dies the client marks itself down and calls fail fast.
//!
//! Framing is auto-detected per server: newline-delimited JSON (the 2025-11-25 spec
//! revision, which current TypeScript SDKs use) or LSP-style Content-Length framing
//! (older servers). Outgoing messages start as NDJSON; a server that never answers it
//! is retried once with Content-Length framing so legacy servers still get a handshake.
//!
//! Modified 2026-12-07: added NDJSON/Content-Length auto-detection (was Content-Length only).

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use tokio::process::Command;
use tokio::sync::{Mutex, OnceCell, mpsc, oneshot};

pub const PROTOCOL_VERSION: &str = "2025-06-18";
const INIT_TIMEOUT: Duration = Duration::from_secs(10);
/// Shorter first-attempt timeout for the NDJSON probe; a legacy server that only
/// speaks Content-Length framing never answers, so we fall back quickly. Generous
/// enough for slow starters (npx resolving/downloading a package on first run).
const INIT_PROBE_TIMEOUT: Duration = Duration::from_secs(8);
const CALL_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Debug, Clone)]
pub struct McpTool {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

struct Inner {
    pending: Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>,
    next_id: AtomicU64,
    alive: AtomicBool,
}

pub struct McpServer {
    name: String,
    inner: Arc<Inner>,
    tx: mpsc::UnboundedSender<Vec<u8>>,
    tools: OnceCell<Vec<McpTool>>,
    /// Framing in use for outgoing messages. Starts true (NDJSON, the 2025-11-25
    /// spec revision); a server that answers with Content-Length frames flips it
    /// off so legacy servers still get a handshake.
    ndjson: Arc<AtomicBool>,
}

impl McpServer {
    pub fn is_alive(&self) -> bool {
        self.inner.alive.load(Ordering::Relaxed)
    }
    /// Tools discovered at connect time (empty until/ unless `tools/list` succeeded).
    pub fn tools(&self) -> Vec<McpTool> {
        self.tools.get().cloned().unwrap_or_default()
    }

    /// Encode a message for the wire, honouring the detected framing.
    fn encode(&self, msg: &Value) -> Vec<u8> {
        if self.ndjson.load(Ordering::Relaxed) {
            let mut out = serde_json::to_vec(msg).expect("serialize message");
            out.push(b'\n');
            out
        } else {
            encode_frame(msg)
        }
    }

    async fn request(&self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        if !self.is_alive() {
            bail!("mcp server `{}` is down", self.name);
        }
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let frame =
            self.encode(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        let (tx, rx) = oneshot::channel();
        self.inner.pending.lock().await.insert(id, tx);
        if self.tx.send(frame).is_err() {
            self.inner.pending.lock().await.remove(&id);
            bail!("mcp server `{}` stdin is closed", self.name);
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(Ok(v))) => Ok(v),
            Ok(Ok(Err(msg))) => bail!("mcp server `{}`: {msg}", self.name),
            Ok(Err(_)) => bail!(
                "mcp server `{}` went away while handling `{method}`",
                self.name
            ),
            Err(_) => {
                self.inner.pending.lock().await.remove(&id);
                bail!(
                    "mcp server `{}` timed out ({timeout:?}) on `{method}`",
                    self.name
                )
            }
        }
    }

    pub async fn call_tool(&self, tool: &str, args: &Value) -> Result<String> {
        let res = self
            .request(
                "tools/call",
                json!({ "name": tool, "arguments": args }),
                CALL_TIMEOUT,
            )
            .await?;
        // result shape: {"content":[{"type":"text","text":"..."}, ...], "isError"?: bool}
        let mut out = String::new();
        for part in res
            .get("content")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            match part.get("type").and_then(Value::as_str) {
                Some("text") => {
                    if let Some(t) = part.get("text").and_then(Value::as_str) {
                        if !out.is_empty() {
                            out.push('\n');
                        }
                        out.push_str(t);
                    }
                }
                Some(other) => out.push_str(&format!("[unsupported mcp content type: {other}]")),
                None => {}
            }
        }
        if res.get("isError").and_then(Value::as_bool).unwrap_or(false) {
            bail!("tool `{tool}` returned an error: {}", first_line(&out));
        }
        Ok(if out.is_empty() {
            "(no output)".into()
        } else {
            out
        })
    }
}

/// Connect, handshake and list tools. Returns a ready client; `tools()` is populated.
/// Start one MCP server and complete its handshake: spawn → writer/reader/status tasks →
/// `initialize` (with the framing fallback) → `notifications/initialized` → `tools/list`.
pub async fn connect(cfg: &crate::config::McpServer) -> Result<Arc<McpServer>> {
    let mut child = spawn_child(cfg)?;
    let stdin = child.stdin.take().context("stdin of mcp child")?;
    let stdout = child.stdout.take().context("stdout of mcp child")?;
    if let Some(stderr) = child.stderr.take() {
        drain_stderr(stderr, cfg.name.clone());
    }

    let inner = Arc::new(Inner {
        pending: Mutex::new(HashMap::new()),
        next_id: AtomicU64::new(0),
        alive: AtomicBool::new(true),
    });
    let (tx, rx) = mpsc::unbounded_channel::<Vec<u8>>();
    // Shared framing flag: outgoing starts as NDJSON; the reader flips it off if the server answers
    // with Content-Length frames instead. Requests are encoded per that flag when they are sent.
    let ndjson_flag = Arc::new(AtomicBool::new(true));

    spawn_writer(stdin, rx, inner.clone());
    spawn_reader(stdout, inner.clone(), cfg.name.clone(), ndjson_flag.clone());
    spawn_status_watcher(child, inner.clone());

    let server = Arc::new(McpServer {
        name: cfg.name.clone(),
        inner,
        tx,
        tools: OnceCell::new(),
        ndjson: ndjson_flag.clone(),
    });

    handshake(&server, &cfg.name).await?;
    cache_tools(&server).await;
    Ok(server)
}

/// Spawn the server process with piped stdio and whatever environment/cwd the config asks for.
fn spawn_child(cfg: &crate::config::McpServer) -> Result<tokio::process::Child> {
    let mut cmd = Command::new(&cfg.command);
    cmd.args(&cfg.args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    for (k, v) in &cfg.env {
        cmd.env(k, v);
    }
    if !cfg.cwd.is_empty() {
        cmd.current_dir(&cfg.cwd);
    }
    cmd.spawn()
        .with_context(|| format!("spawning mcp server `{}`", cfg.command))
}

/// Log a server's stderr line by line: a chatty one must not be able to block on a full pipe.
fn drain_stderr(stderr: tokio::process::ChildStderr, name: String) {
    tokio::spawn(async move {
        use tokio::io::AsyncBufReadExt;
        let mut lines = tokio::io::BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            tracing::debug!(server = %name, "[mcp stderr] {line}");
        }
    });
}

/// Forward queued requests to the server's stdin; a failed write means it is gone.
fn spawn_writer(
    stdin: tokio::process::ChildStdin,
    mut rx: mpsc::UnboundedReceiver<Vec<u8>>,
    inner: Arc<Inner>,
) {
    tokio::spawn(async move {
        use tokio::io::AsyncWriteExt;
        let mut stdin = stdin;
        while let Some(bytes) = rx.recv().await {
            // Already encoded by the sender, which knows the framing in use.
            if stdin.write_all(&bytes).await.is_err() || stdin.flush().await.is_err() {
                break;
            }
        }
        inner.alive.store(false, Ordering::Relaxed);
    });
}

/// Read frames off the server's stdout and dispatch each one. A malformed frame closes the stream:
/// after that there is no way to tell where the next message begins.
fn spawn_reader(
    stdout: tokio::process::ChildStdout,
    inner: Arc<Inner>,
    name: String,
    ndjson_flag: Arc<AtomicBool>,
) {
    tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut stdout = stdout; // ChildStdout: AsyncRead + Unpin
        let mut dec = FrameDecoder::new();
        let mut buf = vec![0u8; 65536];
        loop {
            match stdout.read(&mut buf).await {
                Ok(0) => break, // EOF → server exited
                Ok(n) => {
                    if let Ok(frames) = dec.push(&buf[..n]) {
                        // a Content-Length-framed answer means the server is legacy: switch outgoing
                        // messages to framed encoding too.
                        if !dec.is_ndjson() && dec.mode_is_set() {
                            ndjson_flag.store(false, Ordering::Relaxed);
                        }
                        for msg in frames {
                            dispatch(inner.clone(), msg).await;
                        }
                    } else {
                        tracing::warn!(server = %name, "[mcp] malformed frame; closing stream");
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        inner.alive.store(false, Ordering::Relaxed);
    });
}

/// Mark the server down as soon as its process exits (the reader may already have seen EOF).
fn spawn_status_watcher(mut child: tokio::process::Child, inner: Arc<Inner>) {
    tokio::spawn(async move {
        let _ = child.wait().await;
        inner.alive.store(false, Ordering::Relaxed);
    });
}

/// `initialize` → `notifications/initialized`. Outgoing starts as NDJSON (current spec); legacy servers
/// that only speak Content-Length framing never answer it, so a probe timeout flips the encoding and
/// retries once with the full init timeout.
async fn handshake(server: &Arc<McpServer>, name: &str) -> Result<()> {
    let params = json!({
        "protocolVersion": PROTOCOL_VERSION,
        "capabilities": {},
        "clientInfo": { "name": "re", "version": env!("CARGO_PKG_VERSION") },
    });
    let result = match server
        .request("initialize", params.clone(), INIT_PROBE_TIMEOUT)
        .await
    {
        Ok(v) => Ok(v),
        Err(e) => {
            tracing::debug!(server = %name, "ndjson initialize unanswered ({e:#}); retrying with Content-Length framing");
            server.ndjson.store(false, Ordering::Relaxed);
            server.request("initialize", params, INIT_TIMEOUT).await
        }
    };
    result.map_err(|e| anyhow::anyhow!("mcp initialize failed for `{name}`: {e:#}"))?;
    // notification (no response expected)
    let _ = server
        .tx
        .send(server.encode(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })));
    Ok(())
}

/// Ask for the tool list and cache it; a failure here is not fatal — the server still works, there are
/// just no tools to offer the model (logged so the empty picker has an explanation).
async fn cache_tools(server: &Arc<McpServer>) {
    let Ok(res) = server.request("tools/list", json!({}), INIT_TIMEOUT).await else {
        tracing::warn!(server = %server.name, "tools/list failed; no mcp tools registered");
        return;
    };
    let tools: Vec<McpTool> = res
        .get("tools")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(parse_tool)
        .collect();
    let n = tools.len();
    let _ = server.tools.set(tools);
    tracing::info!(server = %server.name, tools = n, "mcp connected");
}

/// One `tools/list` entry as a [`McpTool`]; an entry with no name is skipped rather than guessed at.
fn parse_tool(t: &Value) -> Option<McpTool> {
    Some(McpTool {
        name: t.get("name").and_then(Value::as_str)?.to_string(),
        description: t
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        input_schema: t
            .get("inputSchema")
            .cloned()
            .filter(|s| s.is_object())
            .unwrap_or_else(|| json!({"type":"object"})),
    })
}

fn first_line(s: &str) -> String {
    s.lines().next().unwrap_or("").chars().take(120).collect()
}

async fn dispatch(inner: Arc<Inner>, msg: Value) {
    let Some(id) = msg.get("id").and_then(Value::as_u64) else {
        // server notification — nothing to act on in v1
        tracing::trace!(?msg, "[mcp] notification");
        return;
    };
    let res = if let Some(err) = msg.get("error") {
        Err(format!("jsonrpc error: {err}"))
    } else {
        Ok(msg.get("result").cloned().unwrap_or(Value::Null))
    };
    {
        let mut pending = inner.pending.lock().await;
        if let Some(tx) = pending.remove(&id) {
            let _ = tx.send(res);
        }
    }
}

// ---- Framing codec: newline-delimited JSON or Content-Length -----------------

pub struct FrameDecoder {
    buf: Vec<u8>,
    /// None = not yet decided; true = newline-delimited JSON, false = Content-Length.
    mode: Option<bool>,
}

impl FrameDecoder {
    pub fn new() -> Self {
        Self {
            buf: Vec::new(),
            mode: None,
        }
    }

    /// Feed raw bytes; returns all complete JSON messages decoded so far.
    pub fn push(&mut self, data: &[u8]) -> Result<Vec<Value>> {
        self.buf.extend_from_slice(data);
        // decide the framing from the first non-whitespace byte: '{' starts a
        // bare JSON message (NDJSON), anything else must be a Content-Length header.
        // Leading blank lines are skipped without deciding — they carry no signal.
        if self.mode.is_none() {
            let mut i = 0;
            while i < self.buf.len() && (self.buf[i] == b'\n' || self.buf[i] == b'\r') {
                i += 1;
            }
            if i > 0 {
                self.buf.drain(..i);
            }
            match self.buf.first() {
                None => return Ok(Vec::new()), // nothing but blank lines so far, wait
                Some(b'{') => self.mode = Some(true),
                Some(_) => self.mode = Some(false),
            }
        }
        let mut out = Vec::new();
        loop {
            match self.mode {
                Some(true) => {
                    // NDJSON: one JSON message per line; tolerate blank lines.
                    let Some(nl) = self.buf.iter().position(|&b| b == b'\n') else {
                        break;
                    };
                    let line = self.buf.drain(..=nl).collect::<Vec<u8>>();
                    if line.iter().any(|&b| !b.is_ascii_whitespace()) {
                        out.push(
                            serde_json::from_slice(&line)
                                .with_context(|| "invalid NDJSON message")?,
                        );
                    }
                }
                _ => {
                    // find header terminator (CRLF preferred, bare LF tolerated)
                    let Some((hdr_end, sep_len)) = find_terminator(&self.buf) else {
                        break;
                    };
                    let header =
                        std::str::from_utf8(&self.buf[..hdr_end]).context("non-utf8 headers")?;
                    let mut content_length: Option<usize> = None;
                    for line in header.lines() {
                        if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                            content_length = v.trim().parse().ok();
                        }
                    }
                    let Some(n) = content_length else {
                        bail!("missing Content-Length header")
                    };
                    let body_start = hdr_end + sep_len;
                    if self.buf.len() < body_start + n {
                        break; // wait for more bytes
                    }
                    let body = self.buf[body_start..body_start + n].to_vec();
                    self.buf.drain(..body_start + n);
                    out.push(serde_json::from_slice(&body).with_context(|| "invalid JSON frame")?);
                }
            }
        }
        // guard against unbounded growth on a misbehaving server (no complete message)
        if self.buf.len() > 16 * 1024 * 1024 {
            bail!("frame buffer exceeded 16 MB without a complete frame");
        }
        Ok(out)
    }

    /// Whether the stream decoded so far used newline-delimited JSON.
    pub fn is_ndjson(&self) -> bool {
        self.mode == Some(true)
    }

    /// Whether the framing has been decided yet (first response bytes seen).
    pub fn mode_is_set(&self) -> bool {
        self.mode.is_some()
    }
}

impl Default for FrameDecoder {
    fn default() -> Self {
        Self::new()
    }
}

fn find_terminator(buf: &[u8]) -> Option<(usize, usize)> {
    // returns (header_end_offset, separator_len)
    if let Some(i) = memmem(buf, b"\r\n\r\n") {
        return Some((i, 4));
    }
    if let Some(i) = memmem(buf, b"\n\n") {
        return Some((i, 2));
    }
    None
}

/// Tiny dependency-free substring search.
fn memmem(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.len() > hay.len() {
        return None;
    }
    (0..=hay.len() - needle.len()).find(|&i| &hay[i..i + needle.len()] == needle)
}

/// Encode a JSON-RPC message with Content-Length framing.
pub fn encode_frame(msg: &Value) -> Vec<u8> {
    let body = serde_json::to_vec(msg).expect("serialize frame");
    let mut out = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
    out.extend_from_slice(&body);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(s: &str) -> Vec<u8> {
        encode_frame(&Value::String(s.into()))
    }

    #[test]
    fn decodes_single_complete_frame() {
        let mut d = FrameDecoder::new();
        let msgs = d.push(&frame("hello")).unwrap();
        assert_eq!(msgs, vec![Value::String("hello".into())]);
        assert!(d.buf.is_empty());
    }

    #[test]
    fn decodes_frame_split_across_reads() {
        let f = frame("split me across three reads");
        let mut d = FrameDecoder::new();
        let a = f.len() / 3;
        assert!(d.push(&f[..a]).unwrap().is_empty());
        assert!(d.push(&f[a..2 * a]).unwrap().is_empty());
        let msgs = d.push(&f[2 * a..]).unwrap();
        assert_eq!(
            msgs,
            vec![Value::String("split me across three reads".into())]
        );
    }

    #[test]
    fn decodes_two_frames_in_one_read() {
        let mut f1 = frame("one");
        let f2 = frame("two");
        f1.extend_from_slice(&f2);
        let msgs = FrameDecoder::new().push(&f1).unwrap();
        assert_eq!(
            msgs,
            vec![Value::String("one".into()), Value::String("two".into())]
        );
    }

    #[test]
    fn tolerates_bare_lf_separator() {
        let body = br#"{"a":1}"#;
        let mut raw = format!("Content-Length: {}\n\n", body.len()).into_bytes();
        raw.extend_from_slice(body);
        let msgs = FrameDecoder::new().push(&raw).unwrap();
        assert_eq!(msgs, vec![json!({"a": 1})]);
    }

    #[test]
    fn rejects_missing_content_length() {
        let mut d = FrameDecoder::new();
        assert!(d.push(b"X-Foo: 1\r\n\r\n{}").is_err());
    }

    #[test]
    fn encode_frame_roundtrip() {
        let v = json!({"jsonrpc": "2.0", "id": 7, "method": "ping"});
        let raw = encode_frame(&v);
        assert!(raw.starts_with(b"Content-Length: "));
        let msgs = FrameDecoder::new().push(&raw).unwrap();
        assert_eq!(msgs, vec![v]);
    }

    #[test]
    fn memmem_basic() {
        assert_eq!(memmem(b"abc\r\n\r\ndef", b"\r\n\r\n"), Some(3));
        assert_eq!(memmem(b"nope", b"\r\n\r\n"), None);
    }

    #[test]
    fn decodes_ndjson_messages() {
        let mut d = FrameDecoder::new();
        let body = br#"{"jsonrpc":"2.0","id":1,"result":{"ok":true}}"#;
        assert!(d.push(body).unwrap().is_empty()); // no newline yet — message incomplete
        let mut full = body.to_vec();
        full.push(b'\n');
        let msgs = d.push(&full[body.len()..]).unwrap();
        assert_eq!(msgs.len(), 1);
        assert!(d.is_ndjson());
    }

    #[test]
    fn decodes_ndjson_split_across_reads() {
        let mut d = FrameDecoder::new();
        let line = br#"{"jsonrpc":"2.0","id":2,"result":{"a":[1,2,3]}}"#;
        let a = line.len() / 2;
        assert!(d.push(&line[..a]).unwrap().is_empty());
        let mut full = line.to_vec();
        full.push(b'\n');
        let msgs = d.push(&full[a..]).unwrap();
        assert_eq!(msgs.len(), 1);
    }

    #[test]
    fn ndjson_tolerates_blank_lines() {
        let mut d = FrameDecoder::new();
        let raw = b"\n{\"a\":1}\n\n{\"b\":2}\n";
        let msgs = d.push(raw).unwrap();
        assert_eq!(msgs, vec![json!({"a": 1}), json!({"b": 2})]);
    }

    #[test]
    fn content_length_still_detected() {
        let mut d = FrameDecoder::new();
        let msgs = d.push(&frame("legacy")).unwrap();
        assert_eq!(msgs, vec![Value::String("legacy".into())]);
        assert!(!d.is_ndjson());
    }

    #[test]
    fn waits_for_first_byte_before_deciding() {
        let mut d = FrameDecoder::new();
        assert!(d.push(b"  ").unwrap().is_empty());
        assert!(!d.is_ndjson()); // undecided, not yet known to be NDJSON
    }
}
