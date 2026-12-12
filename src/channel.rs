//! The model channel: how a confined worker reaches its parent's relay without a socket.
//!
//! A worker runs `re exec --model-channel stdio` inside zwinger with `network: none`. It has
//! no socket at all: it writes each chat request as one JSON line on stdout and reads the
//! parent's answer as one JSON line on stdin. At the end it sends its final record the same
//! way. Its events go to a file (`--events`), so stdout carries nothing but this protocol.
//!
//! The framing is strict, because the parent parses it at the trust boundary:
//! - one JSON object per line, with a schema version, [`VERSION`];
//! - unknown fields are refused;
//! - each direction has a hard byte limit per line ([`MAX_REQUEST_LINE`],
//!   [`MAX_RESPONSE_LINE`]);
//! - at most one request is outstanding; ids count up from 1. The final record may come while
//!   a request is outstanding (the worker was stopped during a model call).
//!
//! The parent kills a worker that breaks any of these (see `worker::host`).

use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Stdin, Stdout};
use tokio::sync::Mutex;

/// The protocol version both sides speak.
pub const VERSION: u32 = 1;
/// Longest line a worker may write: a request body of up to 8 MiB plus its envelope.
pub const MAX_REQUEST_LINE: usize = 9 * 1024 * 1024;
/// Longest line the parent writes back: a response body of up to 16 MiB plus its envelope.
pub const MAX_RESPONSE_LINE: usize = 17 * 1024 * 1024;
/// Longest response body the parent passes on.
pub const MAX_RESPONSE_BODY: usize = 16 * 1024 * 1024;

/// What a worker writes on stdout.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum WorkerMsg {
    /// One chat request; `body` is the OpenAI-style request object.
    Request { v: u32, id: u64, body: Value },
    /// The final record of the turn; the last line a worker writes.
    Final { v: u32, record: Value },
}

/// What the parent writes on the worker's stdin.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ParentMsg {
    /// The answer to request `id`: the upstream status and its whole body (an SSE stream for
    /// a streaming request).
    Response {
        v: u32,
        id: u64,
        status: u16,
        body: String,
    },
}

/// Parse one line as `T`, refusing a wrong version. The caller enforces the length limit.
pub fn parse<T: for<'de> Deserialize<'de> + Versioned>(line: &[u8]) -> Result<T> {
    let msg: T = serde_json::from_slice(line).context("not a valid channel message")?;
    if msg.version() != VERSION {
        bail!("channel version {} (expected {VERSION})", msg.version());
    }
    Ok(msg)
}

/// A message that carries the protocol version.
pub trait Versioned {
    fn version(&self) -> u32;
}

impl Versioned for WorkerMsg {
    fn version(&self) -> u32 {
        match self {
            WorkerMsg::Request { v, .. } | WorkerMsg::Final { v, .. } => *v,
        }
    }
}

impl Versioned for ParentMsg {
    fn version(&self) -> u32 {
        match self {
            ParentMsg::Response { v, .. } => *v,
        }
    }
}

/// Read one line of at most `max` bytes, without its newline. `None` at a clean end of input.
/// A longer line, or input that ends inside a line, is an error.
pub async fn read_line<R: AsyncBufReadExt + Unpin>(
    r: &mut R,
    max: usize,
) -> Result<Option<Vec<u8>>> {
    let mut buf = Vec::new();
    let n = (&mut *r)
        .take(max as u64 + 1)
        .read_until(b'\n', &mut buf)
        .await?;
    if n == 0 {
        return Ok(None);
    }
    if buf.last() != Some(&b'\n') {
        if buf.len() > max {
            bail!("line longer than {max} bytes");
        }
        bail!("input ended inside a line");
    }
    buf.pop();
    Ok(Some(buf))
}

/// [`read_line`] that may be cancelled: the bytes of a line read so far stay in `buf`, so a
/// read cut off by a timeout or a `select!` continues where it stopped instead of losing them.
#[derive(Debug, Default)]
pub struct LineReader {
    buf: Vec<u8>,
}

impl LineReader {
    /// The next line without its newline, `None` at the end of input. Errors as
    /// [`read_line`]: a line over `max` bytes, or input that ends inside a line. Cancel-safe.
    pub async fn read<R: AsyncBufReadExt + Unpin>(
        &mut self,
        r: &mut R,
        max: usize,
    ) -> Result<Option<Vec<u8>>> {
        // self.buf never holds a newline: each chunk is taken only up to its first one.
        loop {
            // The only await point; fill_buf is cancel-safe, and what was read before it is
            // already in self.buf.
            let chunk = r.fill_buf().await?;
            if chunk.is_empty() {
                if self.buf.is_empty() {
                    return Ok(None);
                }
                bail!("input ended inside a line");
            }
            let newline = chunk.iter().position(|b| *b == b'\n');
            let take = newline.map_or(chunk.len(), |i| i + 1);
            if self.buf.len() + newline.unwrap_or(take) > max {
                self.buf.clear();
                bail!("line longer than {max} bytes");
            }
            self.buf.extend_from_slice(&chunk[..take]);
            r.consume(take);
            if newline.is_some() {
                self.buf.pop();
                return Ok(Some(std::mem::take(&mut self.buf)));
            }
        }
    }
}

/// The worker's end: requests out on stdout, answers in on stdin, one at a time.
pub struct StdioChannel {
    // Separate locks, so writing the final record never waits behind a pending read. (A stop
    // during a model call cancels the call and so releases both; this is defensive.)
    out: Mutex<Stdout>,
    inp: Mutex<BufReader<Stdin>>,
    next_id: AtomicU64,
}

impl Default for StdioChannel {
    fn default() -> Self {
        Self::new()
    }
}

impl StdioChannel {
    pub fn new() -> Self {
        Self {
            out: Mutex::new(tokio::io::stdout()),
            inp: Mutex::new(BufReader::new(tokio::io::stdin())),
            next_id: AtomicU64::new(1),
        }
    }

    /// Send one request and wait for its answer: the status and the body.
    pub async fn call(&self, body: &Value) -> Result<(u16, String)> {
        let mut inp = self.inp.lock().await;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let msg = WorkerMsg::Request {
            v: VERSION,
            id,
            body: body.clone(),
        };
        write_line(&mut *self.out.lock().await, &msg).await?;
        let line = read_line(&mut *inp, MAX_RESPONSE_LINE)
            .await?
            .context("the parent closed the model channel")?;
        let ParentMsg::Response {
            id: got,
            status,
            body,
            ..
        } = parse::<ParentMsg>(&line)?;
        if got != id {
            bail!("the parent answered request {got}, expected {id}");
        }
        Ok((status, body))
    }

    /// Send the final record. The last message of the turn.
    pub async fn send_final(&self, record: &Value) -> Result<()> {
        let msg = WorkerMsg::Final {
            v: VERSION,
            record: record.clone(),
        };
        write_line(&mut *self.out.lock().await, &msg).await
    }
}

/// Write `msg` as one line and flush it.
pub async fn write_line<W: AsyncWriteExt + Unpin, T: Serialize>(w: &mut W, msg: &T) -> Result<()> {
    let mut line = serde_json::to_vec(msg)?;
    line.push(b'\n');
    w.write_all(&line).await?;
    w.flush().await?;
    Ok(())
}

#[cfg(test)]
#[path = "channel_tests.rs"]
mod tests;
