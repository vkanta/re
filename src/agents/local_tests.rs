//! Tests for the in-process mailbox, with a worker the test releases turn by turn.

use super::*;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use tokio::sync::Semaphore;

/// Each turn waits for one permit, then echoes its body. Counts turns dropped unfinished.
#[derive(Clone)]
struct Gate {
    permits: Arc<Semaphore>,
    started: Arc<Mutex<Vec<String>>>,
    dropped: Arc<AtomicUsize>,
}

impl Default for Gate {
    fn default() -> Self {
        Self {
            permits: Arc::new(Semaphore::new(0)),
            started: Arc::default(),
            dropped: Arc::default(),
        }
    }
}

struct DropFlag(Option<Arc<AtomicUsize>>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        if let Some(n) = self.0.take() {
            n.fetch_add(1, Ordering::SeqCst);
        }
    }
}

impl Worker for Gate {
    fn run_turn(&self, body: String) -> BoxFuture<'static, TurnOutcome> {
        let g = self.clone();
        Box::pin(async move {
            g.started.lock().unwrap().push(body.clone());
            let mut flag = DropFlag(Some(g.dropped.clone()));
            g.permits.acquire().await.unwrap().forget();
            flag.0 = None; // finished: not a drop mid-turn
            TurnOutcome {
                status: ReplyStatus::Done,
                text: format!("echo {body}"),
                usage: Usage {
                    prompt_tokens: 3,
                    completion_tokens: 2,
                    calls: 1,
                },
            }
        })
    }
}

fn agents(gate: &Gate) -> LocalAgents {
    LocalAgents::new(vec![AgentSpec {
        id: AgentId("re".into()),
        description: "test agent".into(),
        worker: Arc::new(gate.clone()),
    }])
}

fn send(a: &LocalAgents, body: &str) -> MessageId {
    a.send(AgentId("me".into()), &AgentId("re".into()), body.into())
        .unwrap()
        .id
}

async fn settle() {
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
}

const NOW: Duration = Duration::ZERO;
const SOON: Duration = Duration::from_secs(5);

#[tokio::test]
async fn a_message_is_pending_until_the_turn_ends_then_replied() {
    let gate = Gate::default();
    let a = agents(&gate);
    let id = send(&a, "hello");
    assert_eq!(id, MessageId("m1".into()));
    assert_eq!(a.receive(&id, NOW).await.unwrap(), Delivery::Pending);
    gate.permits.add_permits(1);
    let Delivery::Replied(r) = a.receive(&id, SOON).await.unwrap() else {
        panic!("no reply");
    };
    assert_eq!(r.id, id);
    assert_eq!(r.from, AgentId("re".into()));
    assert_eq!(r.status, ReplyStatus::Done);
    assert_eq!(r.text, "echo hello");
    assert_eq!(r.usage.calls, 1);
    // A reply can be asked for again.
    assert!(matches!(
        a.receive(&id, NOW).await.unwrap(),
        Delivery::Replied(_)
    ));
}

#[tokio::test]
async fn one_turn_at_a_time_in_order_and_the_state_follows() {
    let gate = Gate::default();
    let a = agents(&gate);
    assert_eq!(a.list()[0].state, AgentState::Idle);
    let first = send(&a, "one");
    let second = send(&a, "two");
    settle().await;
    assert_eq!(*gate.started.lock().unwrap(), vec!["one".to_string()]);
    assert_eq!(
        a.list()[0].state,
        AgentState::Busy {
            running: Some(first.clone()),
            queued: 1
        }
    );
    gate.permits.add_permits(1);
    assert!(matches!(
        a.receive(&first, SOON).await.unwrap(),
        Delivery::Replied(_)
    ));
    settle().await;
    assert_eq!(gate.started.lock().unwrap().len(), 2);
    gate.permits.add_permits(1);
    assert!(matches!(
        a.receive(&second, SOON).await.unwrap(),
        Delivery::Replied(_)
    ));
    assert_eq!(a.list()[0].state, AgentState::Idle);
    assert_eq!(a.list()[0].description, "test agent");
}

#[tokio::test]
async fn bad_addresses_and_bodies_are_refused() {
    let a = agents(&Gate::default());
    let me = AgentId("me".into());
    assert_eq!(
        a.send(me.clone(), &AgentId("nobody".into()), "x".into()),
        Err(MailError::UnknownAgent("nobody".into()))
    );
    assert_eq!(
        a.send(me, &AgentId("re".into()), " \n".into()),
        Err(MailError::EmptyBody)
    );
    let ghost = MessageId("m99".into());
    assert_eq!(
        a.receive(&ghost, NOW).await,
        Err(MailError::UnknownMessage("m99".into()))
    );
    assert_eq!(
        a.cancel(&ghost),
        Err(MailError::UnknownMessage("m99".into()))
    );
}

#[tokio::test]
async fn cancel_stops_the_running_turn_and_answers_failed() {
    let gate = Gate::default();
    let a = agents(&gate);
    let id = send(&a, "long");
    settle().await;
    let Delivery::Replied(r) = a.cancel(&id).unwrap() else {
        panic!("cancel gives the reply");
    };
    assert_eq!(
        (r.status, r.text.as_str()),
        (ReplyStatus::Failed, "cancelled")
    );
    settle().await;
    assert_eq!(
        gate.dropped.load(Ordering::SeqCst),
        1,
        "the turn was dropped"
    );
    assert_eq!(a.list()[0].state, AgentState::Idle);
    // The next message runs: the agent's turn lock was released.
    let next = send(&a, "after");
    gate.permits.add_permits(1);
    let Delivery::Replied(r) = a.receive(&next, SOON).await.unwrap() else {
        panic!("no reply after a cancel");
    };
    assert_eq!(r.status, ReplyStatus::Done);
    // Cancelling an answered message keeps its answer.
    let Delivery::Replied(again) = a.cancel(&next).unwrap() else {
        panic!();
    };
    assert_eq!(again.status, ReplyStatus::Done);
}

#[tokio::test]
async fn a_full_queue_refuses_more() {
    let a = agents(&Gate::default());
    for i in 0..MAX_PENDING {
        send(&a, &format!("q{i}"));
    }
    assert_eq!(
        a.send(
            AgentId("me".into()),
            &AgentId("re".into()),
            "one more".into()
        ),
        Err(MailError::QueueFull("re".into(), MAX_PENDING))
    );
}

#[tokio::test]
async fn only_the_newest_finished_replies_are_kept() {
    let gate = Gate::default();
    let a = agents(&gate);
    gate.permits.add_permits(KEEP_FINISHED + 3);
    let mut ids = Vec::new();
    for i in 0..KEEP_FINISHED + 3 {
        let id = send(&a, &format!("c{i}"));
        a.receive(&id, SOON).await.unwrap();
        ids.push(id);
    }
    assert!(a.receive(&ids[0], NOW).await.is_err(), "oldest forgotten");
    let last = ids.last().unwrap();
    assert!(matches!(
        a.receive(last, NOW).await.unwrap(),
        Delivery::Replied(_)
    ));
}
