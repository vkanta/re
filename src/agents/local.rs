//! A [`Mailbox`] over agents in this process: each agent runs one turn at a time, in the
//! order messages arrived, through its [`Worker`]. Replies are kept (the newest
//! [`KEEP_FINISHED`]) so a caller can ask for one again.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::sync::watch;
use tokio::task::AbortHandle;

use super::{
    AgentId, AgentInfo, AgentState, BoxFuture, Delivery, MailError, Mailbox, Message, MessageId,
    Reply, ReplyStatus, TurnOutcome, Usage,
};
use crate::lock_unpoisoned;

/// Most messages waiting (queued or running) per agent.
pub const MAX_PENDING: usize = 16;
/// Finished messages kept for `receive`; older ones are forgotten.
pub const KEEP_FINISHED: usize = 256;

/// Runs one turn. The boundary a sandboxed or remote worker replaces.
pub trait Worker: Send + Sync {
    /// Answer `body`. Dropping the returned future must stop the turn (cancellation).
    fn run_turn(&self, body: String) -> BoxFuture<'static, TurnOutcome>;
}

/// An agent to serve: its id, a one-line description for the list, and its worker.
pub struct AgentSpec {
    pub id: AgentId,
    pub description: String,
    pub worker: Arc<dyn Worker>,
}

struct Slot {
    spec: AgentSpec,
    /// Held for the length of a turn: one turn per agent, FIFO (tokio's mutex is fair).
    turn: tokio::sync::Mutex<()>,
}

struct Entry {
    agent: usize,
    running: bool,
    reply: watch::Sender<Option<Reply>>,
    abort: Option<AbortHandle>,
}

#[derive(Default)]
struct State {
    entries: HashMap<MessageId, Entry>,
    /// Message ids, oldest first, for forgetting old finished entries.
    order: VecDeque<MessageId>,
}

struct Inner {
    slots: Vec<Arc<Slot>>,
    state: std::sync::Mutex<State>,
    next: AtomicU64,
}

#[derive(Clone)]
pub struct LocalAgents {
    inner: Arc<Inner>,
}

impl LocalAgents {
    pub fn new(specs: Vec<AgentSpec>) -> Self {
        let slots = specs
            .into_iter()
            .map(|spec| {
                Arc::new(Slot {
                    spec,
                    turn: tokio::sync::Mutex::new(()),
                })
            })
            .collect();
        Self {
            inner: Arc::new(Inner {
                slots,
                state: std::sync::Mutex::new(State::default()),
                next: AtomicU64::new(1),
            }),
        }
    }

    fn slot_of(&self, id: &AgentId) -> Result<usize, MailError> {
        self.inner
            .slots
            .iter()
            .position(|s| &s.spec.id == id)
            .ok_or_else(|| MailError::UnknownAgent(id.0.clone()))
    }

    fn state_of(st: &State, agent: usize) -> AgentState {
        let open = st
            .entries
            .iter()
            .filter(|(_, e)| e.agent == agent && e.reply.borrow().is_none());
        let (mut running, mut queued) = (None, 0);
        for (id, e) in open {
            if e.running {
                running = Some(id.clone());
            } else {
                queued += 1;
            }
        }
        if running.is_none() && queued == 0 {
            AgentState::Idle
        } else {
            AgentState::Busy { running, queued }
        }
    }

    /// Forget the oldest finished entries past [`KEEP_FINISHED`].
    fn trim(st: &mut State) {
        let finished = |st: &State, id: &MessageId| {
            st.entries
                .get(id)
                .is_none_or(|e| e.reply.borrow().is_some())
        };
        let mut done = st.order.iter().filter(|id| finished(st, id)).count();
        let mut i = 0;
        while done > KEEP_FINISHED && i < st.order.len() {
            if finished(st, &st.order[i]) {
                let id = st.order.remove(i).expect("index in range");
                st.entries.remove(&id);
                done -= 1;
            } else {
                i += 1;
            }
        }
    }

    fn spawn_turn(&self, msg: &Message, agent: usize) -> AbortHandle {
        let (inner, id, body) = (self.inner.clone(), msg.id.clone(), msg.body.clone());
        let slot = inner.slots[agent].clone();
        tokio::spawn(async move {
            let _turn = slot.turn.lock().await;
            if let Some(e) = lock_unpoisoned(&inner.state).entries.get_mut(&id) {
                e.running = true;
            }
            let out = slot.spec.worker.run_turn(body).await;
            finish(&inner, &id, &slot.spec.id, out);
        })
        .abort_handle()
    }
}

/// Record the reply to `id` unless it already has one (a cancel got there first).
fn finish(inner: &Inner, id: &MessageId, from: &AgentId, out: TurnOutcome) {
    let mut st = lock_unpoisoned(&inner.state);
    if let Some(e) = st.entries.get_mut(id) {
        e.running = false;
        e.abort = None;
        if e.reply.borrow().is_none() {
            e.reply.send_replace(Some(Reply {
                id: id.clone(),
                from: from.clone(),
                status: out.status,
                text: out.text,
                usage: out.usage,
            }));
        }
    }
    LocalAgents::trim(&mut st);
}

impl Mailbox for LocalAgents {
    fn list(&self) -> Vec<AgentInfo> {
        let st = lock_unpoisoned(&self.inner.state);
        self.inner
            .slots
            .iter()
            .enumerate()
            .map(|(i, s)| AgentInfo {
                id: s.spec.id.clone(),
                description: s.spec.description.clone(),
                state: Self::state_of(&st, i),
            })
            .collect()
    }

    fn send(&self, from: AgentId, to: &AgentId, body: String) -> Result<Message, MailError> {
        let agent = self.slot_of(to)?;
        if body.trim().is_empty() {
            return Err(MailError::EmptyBody);
        }
        let mut st = lock_unpoisoned(&self.inner.state);
        let pending = st
            .entries
            .values()
            .filter(|e| e.agent == agent && e.reply.borrow().is_none())
            .count();
        if pending >= MAX_PENDING {
            return Err(MailError::QueueFull(to.0.clone(), pending));
        }
        let n = self.inner.next.fetch_add(1, Ordering::Relaxed);
        let msg = Message {
            id: MessageId(format!("m{n}")),
            from,
            to: to.clone(),
            body,
        };
        let entry = Entry {
            agent,
            running: false,
            reply: watch::channel(None).0,
            abort: None,
        };
        st.entries.insert(msg.id.clone(), entry);
        st.order.push_back(msg.id.clone());
        // Spawned under the lock: the task's first step takes the same lock, so it cannot
        // finish before its abort handle is stored.
        let abort = self.spawn_turn(&msg, agent);
        if let Some(e) = st.entries.get_mut(&msg.id) {
            e.abort = Some(abort);
        }
        Ok(msg)
    }

    fn receive(
        &self,
        id: &MessageId,
        wait: Duration,
    ) -> BoxFuture<'_, Result<Delivery, MailError>> {
        let id = id.clone();
        Box::pin(async move {
            let mut rx = {
                let st = lock_unpoisoned(&self.inner.state);
                let e = st
                    .entries
                    .get(&id)
                    .ok_or_else(|| MailError::UnknownMessage(id.0.clone()))?;
                e.reply.subscribe()
            };
            let got = tokio::time::timeout(wait, rx.wait_for(Option::is_some)).await;
            match got {
                Ok(Ok(r)) => Ok(Delivery::Replied(r.clone().expect("waited for Some"))),
                Ok(Err(_)) => Err(MailError::UnknownMessage(id.0)), // forgotten meanwhile
                Err(_) => Ok(Delivery::Pending),
            }
        })
    }

    fn cancel(&self, id: &MessageId) -> Result<Delivery, MailError> {
        let mut st = lock_unpoisoned(&self.inner.state);
        let slots = &self.inner.slots;
        let e = st
            .entries
            .get_mut(id)
            .ok_or_else(|| MailError::UnknownMessage(id.0.clone()))?;
        if let Some(r) = e.reply.borrow().clone() {
            return Ok(Delivery::Replied(r));
        }
        if let Some(a) = e.abort.take() {
            a.abort(); // drops the worker's future, which stops the turn
        }
        e.running = false;
        let reply = Reply {
            id: id.clone(),
            from: slots[e.agent].spec.id.clone(),
            status: ReplyStatus::Failed,
            text: "cancelled".into(),
            usage: Usage::default(),
        };
        e.reply.send_replace(Some(reply.clone()));
        Ok(Delivery::Replied(reply))
    }
}

#[cfg(test)]
#[path = "local_tests.rs"]
mod tests;
