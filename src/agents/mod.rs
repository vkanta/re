//! Agent messaging: the message shape re uses between a caller and an agent, whatever
//! carries it.
//!
//! An agent has an [`AgentId`]. A caller sends it a [`Message`] (id, from, to, body); the
//! agent answers that message with exactly one [`Reply`] (status done, incomplete or failed,
//! plus text). Between the two the message is [`Delivery::Pending`]; an agent with nothing
//! running or queued is [`AgentState::Idle`].
//!
//! These types and the [`Mailbox`] trait know nothing about transport: the MCP server
//! (`crate::mcp_serve`) is one adapter over a mailbox, in-process subagents, sandboxed
//! workers and a remote swarm are meant to be others. How one turn runs is behind
//! [`local::Worker`]; today that is a `re exec` child ([`exec_worker::ExecWorker`]).
//!
//! The exchange is send, then receive (poll), not one blocking call: a turn on a local
//! model can take minutes, longer than an MCP client waits for one tool call, and a
//! polled reply also survives a caller that gives up and asks again. `receive` waits a
//! bounded time, so a caller polls in a few round trips without busy-looping.

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use serde::Serialize;

pub mod exec_worker;
pub mod local;

/// A boxed future, so [`Mailbox`] stays object-safe on MSRV 1.85.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Who sends or answers: an agent name such as `re`, or the caller (`claude`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct AgentId(pub String);

/// Identifies one message, and the reply to it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct MessageId(pub String);

/// One request to an agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Message {
    pub id: MessageId,
    pub from: AgentId,
    pub to: AgentId,
    pub body: String,
}

/// How a turn ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ReplyStatus {
    /// The agent answered.
    Done,
    /// The agent stopped before it was finished (a budget, a refused tool); `text` says why
    /// and carries any partial answer.
    Incomplete,
    /// No answer: the model, the worker or the request failed, or the message was cancelled.
    Failed,
}

/// Token usage over a turn, as the model server reported it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Usage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    /// Model calls in the turn.
    pub calls: u64,
}

/// The one answer to a [`Message`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Reply {
    /// The message this answers.
    pub id: MessageId,
    pub from: AgentId,
    pub status: ReplyStatus,
    pub text: String,
    pub usage: Usage,
}

/// What a worker returns for one turn; the mailbox adds the ids to make a [`Reply`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnOutcome {
    pub status: ReplyStatus,
    pub text: String,
    pub usage: Usage,
}

impl TurnOutcome {
    pub fn failed(text: impl Into<String>) -> Self {
        Self {
            status: ReplyStatus::Failed,
            text: text.into(),
            usage: Usage::default(),
        }
    }
}

/// Whether an agent is working.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum AgentState {
    Idle,
    /// Running `running` (if any), with `queued` more messages waiting behind it.
    Busy {
        running: Option<MessageId>,
        queued: usize,
    },
}

/// One entry of the agent list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AgentInfo {
    pub id: AgentId,
    pub description: String,
    #[serde(flatten)]
    pub state: AgentState,
}

/// Where a message stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Delivery {
    /// Queued or running; ask again later.
    Pending,
    Replied(Reply),
}

/// Why a send, receive or cancel was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MailError {
    #[error("no agent named {0:?}")]
    UnknownAgent(String),
    #[error("no message with id {0:?}")]
    UnknownMessage(String),
    #[error("empty message body")]
    EmptyBody,
    #[error("agent {0:?} has {1} messages waiting; try again later")]
    QueueFull(String, usize),
}

/// list / send / receive / cancel over some set of agents.
pub trait Mailbox: Send + Sync {
    fn list(&self) -> Vec<AgentInfo>;
    /// Queue `body` for agent `to`; the returned message id is what `receive` takes.
    fn send(&self, from: AgentId, to: &AgentId, body: String) -> Result<Message, MailError>;
    /// The reply to `id` if there is one within `wait`, else `Pending`.
    fn receive(&self, id: &MessageId, wait: Duration)
    -> BoxFuture<'_, Result<Delivery, MailError>>;
    /// Stop `id` (queued or running); it is answered `Failed` with "cancelled". A message
    /// that already has its reply keeps it.
    fn cancel(&self, id: &MessageId) -> Result<Delivery, MailError>;
}
