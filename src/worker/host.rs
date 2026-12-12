//! The parent's end of the model channel (`crate::channel`): the relay a confined worker
//! talks to over its stdin and stdout.
//!
//! The worker has no network and no socket. It writes chat requests as lines on stdout; this
//! host checks each one, forwards it to the provider with the provider token, and writes the
//! answer back on the worker's stdin.
//!
//! - **The token** is added here, so it never enters the sandbox.
//! - **The model and the endpoint** are fixed when the host is made. A request must name
//!   [`WORKER_MODEL`]; the host replaces it with the real model, drops `n`, and drops each
//!   field the provider does not accept (`top_k`, `reasoning_effort`, `stream_options`).
//! - **Any break of the protocol is a violation**, and the runner kills the worker for it:
//!   - a line that is not a valid message, or carries an unknown field or another version;
//!   - a line over [`MAX_REQUEST_LINE`];
//!   - a request out of order, or a second line while a request is pending;
//!   - a request for another model, or past `max_requests`;
//!   - a worker that does not read its answers.
//! - **A cost cap** ([`Meter`]) is counted from the usage the provider reports. Once it is
//!   reached, each further request gets a 402 from the relay and is not forwarded.
//! - **An upstream failure** is a generic 502 to the worker; the detail goes to the parent's
//!   log only.

use std::time::Duration;

use anyhow::Result;
use futures_util::StreamExt;
use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncWrite};
use tokio::time::{Instant, timeout_at};

use crate::provider::Caps;

use super::meter::Meter;
use super::shape::{self, MAX_OUTPUT_TOKENS};

use crate::channel::{
    self, LineReader, MAX_REQUEST_LINE, MAX_RESPONSE_BODY, ParentMsg, VERSION, WorkerMsg,
};

/// The model name a worker must put in every request; the host swaps in the real one.
pub const WORKER_MODEL: &str = "relay";

/// Where the host forwards to, and what it allows.
#[derive(Clone)]
pub struct Upstream {
    /// The full chat URL.
    pub url: String,
    /// The provider token; empty for none.
    pub token: String,
    /// The model every forwarded request uses.
    pub model: String,
    /// The most requests the host forwards for one worker.
    pub max_requests: u64,
    /// How long one upstream request may take; past it the worker gets a 504.
    pub timeout: Duration,
    /// What the provider accepts: a field it does not is dropped before forwarding.
    pub caps: Caps,
    /// The cost cap, metered from the provider's reported usage; `None` for no cap.
    pub meter: Option<Meter>,
}

/// How a run of [`Host::serve`] ended, when the worker kept to the protocol.
#[derive(Debug, PartialEq)]
pub enum End {
    /// The worker sent its final record.
    Final(Value),
    /// The worker closed stdout without one.
    Eof,
    /// No line within the allowed gap, or the deadline passed.
    Silent,
}

/// A break of the protocol; the worker is killed for it.
#[derive(Debug, PartialEq)]
pub struct Violation(pub String);

/// The relay for one worker.
pub struct Host {
    up: Upstream,
    client: reqwest::Client,
    next_id: u64,
    /// Requests forwarded to the provider.
    pub forwarded: u64,
    /// Requests refused as violations.
    pub refused: u64,
    /// Requests answered 402 by the relay because the cost cap was reached; they count
    /// toward `max_requests` like forwarded ones.
    pub capped: u64,
    /// The cost so far, when the upstream has a cap.
    pub meter: Option<Meter>,
    /// A line read in part, kept across reads that a timeout or a stop cut off.
    lines: LineReader,
    /// Set once the worker was told to stop: from then on only its final record is accepted.
    stopping: bool,
}

impl Host {
    pub fn new(up: Upstream) -> Result<Self> {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .build()?;
        let meter = up.meter.clone();
        Ok(Self {
            up,
            meter,
            client,
            next_id: 1,
            forwarded: 0,
            refused: 0,
            capped: 0,
            lines: LineReader::default(),
            stopping: false,
        })
    }

    /// The worker was told to stop: any further request is a violation.
    pub fn stop_sent(&mut self) {
        self.stopping = true;
    }

    /// Serve the worker until it sends its final record, closes stdout, stays silent for
    /// `gap` (time spent waiting on the provider does not count), or `deadline` passes.
    pub async fn serve<R, W>(
        &mut self,
        r: &mut R,
        w: &mut W,
        gap: Duration,
        deadline: Option<Instant>,
    ) -> Result<End, Violation>
    where
        R: AsyncBufRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let mut lines = std::mem::take(&mut self.lines);
        let end = self.serve_lines(&mut lines, r, w, gap, deadline).await;
        self.lines = lines;
        end
    }

    async fn serve_lines<R, W>(
        &mut self,
        lines: &mut LineReader,
        r: &mut R,
        w: &mut W,
        gap: Duration,
        deadline: Option<Instant>,
    ) -> Result<End, Violation>
    where
        R: AsyncBufRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        loop {
            let by = deadline.map_or(Instant::now() + gap, |d| d.min(Instant::now() + gap));
            let line = match timeout_at(by, lines.read(r, MAX_REQUEST_LINE)).await {
                Err(_) => return Ok(End::Silent),
                Ok(Ok(None)) => return Ok(End::Eof),
                Ok(Ok(Some(line))) => line,
                Ok(Err(e)) => return Err(self.violation(format!("{e:#}"))),
            };
            let body = match channel::parse::<WorkerMsg>(&line) {
                Ok(WorkerMsg::Final { record, .. }) => return Ok(End::Final(record)),
                Ok(WorkerMsg::Request { id, body, .. }) => self.admit(id, body)?,
                Err(e) => return Err(self.violation(format!("{e:#}"))),
            };
            let id = self.next_id - 1;
            let (status, text) = match self.answer(lines, r, body, deadline).await {
                Ok(answer) => answer,
                Err(end) => return end,
            };
            let msg = ParentMsg::Response {
                v: VERSION,
                id,
                status,
                body: text,
            };
            let by = deadline.map_or(Instant::now() + gap, |d| d.min(Instant::now() + gap));
            match timeout_at(by, channel::write_line(w, &msg)).await {
                Ok(Ok(())) => {}
                Err(_) if deadline.is_some_and(|d| Instant::now() >= d) => return Ok(End::Silent),
                _ => return Err(self.violation("the worker does not read its answers".into())),
            }
        }
    }

    /// A line that came while a request was pending: the end of input or the final record (a
    /// stop during a model call) end the session; anything else is a violation.
    fn while_pending(&mut self, extra: Result<Option<Vec<u8>>>) -> Result<End, Violation> {
        match extra {
            Ok(None) => Ok(End::Eof),
            Ok(Some(line)) => match channel::parse::<WorkerMsg>(&line) {
                Ok(WorkerMsg::Final { record, .. }) => Ok(End::Final(record)),
                _ => Err(self.violation("a second line while a request is pending".into())),
            },
            Err(e) => Err(self.violation(format!("{e:#}"))),
        }
    }

    /// The body to forward for request `id`, or the violation it is.
    fn admit(&mut self, id: u64, mut body: Value) -> Result<Value, Violation> {
        if self.stopping {
            return Err(self.violation("a request after the stop".into()));
        }
        if id != self.next_id {
            return Err(self.violation(format!("request {id}, expected {}", self.next_id)));
        }
        let Some(obj) = body.as_object_mut() else {
            return Err(self.violation("a request body that is not a JSON object".into()));
        };
        let model = obj.get("model").and_then(Value::as_str).unwrap_or("");
        if model != WORKER_MODEL {
            return Err(self.violation(format!("a request for model {model:?}")));
        }
        if self.forwarded + self.capped >= self.up.max_requests {
            return Err(self.violation(format!(
                "a request past the limit of {}",
                self.up.max_requests
            )));
        }
        if let Err(why) = shape::check(obj) {
            return Err(self.violation(why));
        }
        obj.insert("model".into(), Value::String(self.up.model.clone()));
        let asked = obj.get("max_tokens").and_then(Value::as_u64);
        let cap = asked.map_or(MAX_OUTPUT_TOKENS, |t| t.min(MAX_OUTPUT_TOKENS));
        obj.insert("max_tokens".into(), Value::from(cap));
        for (allowed, field) in [
            (self.up.caps.top_k, "top_k"),
            (self.up.caps.reasoning_effort, "reasoning_effort"),
            (self.up.caps.stream_usage, "stream_options"),
        ] {
            if !allowed {
                obj.remove(field);
            }
        }
        if let Some(m) = &self.meter {
            metered(obj, m);
        }
        self.next_id += 1;
        self.forwarded += 1;
        Ok(body)
    }

    /// The answer to the admitted request `body`, or how the session ends while it is pending:
    /// a line that came meanwhile, or the deadline. Past the cost cap the relay answers 402
    /// itself; otherwise the provider's answer is charged to the meter.
    async fn answer<R: AsyncBufRead + Unpin>(
        &mut self,
        lines: &mut LineReader,
        r: &mut R,
        body: Value,
        deadline: Option<Instant>,
    ) -> Result<(u16, String), Result<End, Violation>> {
        if self.meter.as_ref().is_some_and(|m| !m.open()) {
            self.forwarded -= 1;
            self.capped += 1;
            return Ok((402, "relay: cost cap reached".to_string()));
        }
        // Biased: a line already waiting is a second line while this request is pending,
        // even when the answer is ready at the same moment.
        let (status, text, whole) = tokio::select! {
            biased;
            extra = lines.read(r, MAX_REQUEST_LINE) => return Err(self.while_pending(extra)),
            () = until(deadline) => return Err(Ok(End::Silent)),
            answer = self.forward(body) => answer,
        };
        if let Some(m) = self.meter.as_mut() {
            m.account(status, &text, whole);
        }
        Ok((status, text))
    }

    fn violation(&mut self, why: String) -> Violation {
        self.refused += 1;
        Violation(why)
    }

    /// [`Self::exchange`], bounded by the upstream timeout as a whole: headers and body. The
    /// flag is false when the relay made the answer itself and no whole body was read.
    async fn forward(&self, body: Value) -> (u16, String, bool) {
        match tokio::time::timeout(self.up.timeout, self.exchange(body)).await {
            Ok(answer) => answer,
            Err(_) => (504, "relay: upstream timed out".into(), false),
        }
    }

    /// POST `body` upstream with the provider token; the status and the whole body back.
    async fn exchange(&self, body: Value) -> (u16, String, bool) {
        let mut req = self.client.post(&self.up.url).json(&body);
        if !self.up.token.is_empty() {
            req = req.bearer_auth(&self.up.token);
        }
        let resp = match req.send().await {
            Ok(resp) => resp,
            Err(e) => {
                tracing::warn!(error = %e.without_url(), "worker host: upstream request failed");
                return (502, "relay: upstream unavailable".into(), false);
            }
        };
        let status = resp.status().as_u16();
        let mut stream = resp.bytes_stream();
        let mut buf = Vec::new();
        while let Some(chunk) = stream.next().await {
            let Ok(chunk) = chunk else {
                return (502, "relay: upstream response cut off".into(), false);
            };
            if buf.len() + chunk.len() > MAX_RESPONSE_BODY {
                return (502, "relay: upstream response too large".into(), false);
            }
            buf.extend_from_slice(&chunk);
        }
        (status, String::from_utf8_lossy(&buf).into_owned(), true)
    }
}

/// What a metered request must carry, whatever the worker sent: a streamed request asks for
/// usage, and no answer may cost more output than the rest of the cap pays for.
fn metered(obj: &mut serde_json::Map<String, Value>, m: &Meter) {
    if obj.get("stream").and_then(Value::as_bool) == Some(true) {
        let opts = serde_json::json!({ "include_usage": true });
        obj.insert("stream_options".into(), opts);
    }
    let Some(room) = m.output_room() else {
        return;
    };
    for field in ["max_tokens", "max_completion_tokens"] {
        let asked = obj.get(field).and_then(Value::as_u64);
        if field == "max_tokens" || obj.contains_key(field) {
            let cut = asked.unwrap_or(u64::MAX).min(room.max(1));
            obj.insert(field.into(), Value::from(cut));
        }
    }
}

/// Resolves at `deadline`, never without one.
async fn until(deadline: Option<Instant>) {
    match deadline {
        Some(d) => tokio::time::sleep_until(d).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
#[path = "host_tests.rs"]
mod tests;
