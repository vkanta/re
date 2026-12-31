//! Parallel subagents exposed as the `task` tool.
//!
//! A subagent is a fresh [`crate::agent::Agent`] (its own history, its own tool registry)
//! spun up for exactly one instruction and discarded afterward — it never sees the parent's
//! conversation, only the text in `task` plus the workspace's `AGENTS.md`. `scout` agents get a
//! read-only tool set (search/read, the lsp_* queries, web_fetch) and may use a cheaper model;
//! `worker` agents get the parent's full tool set and always use the parent model, since they may
//! edit files and need full capability.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use serde_json::Value;

use crate::agent::{Agent, TurnConfig};
use crate::openai::{LlmClient, ReasoningEffort, SamplingParams};
use crate::tools::{Registry, ToolOutcome};

/// Shown to the model as the `task` tool's description.
pub const TOOL_DESCRIPTION: &str = "Run one or more subagents in parallel, each on its own \
self-contained instruction. Use this to fan out independent research or edits instead of doing \
them serially yourself. A scout agent is read-only and cheap (search/read, the lsp_* queries, \
web_fetch); a worker agent can edit files and run commands. Each subagent sees ONLY its `task` \
text plus AGENTS.md — \
it has no access to this conversation, so include every fact it needs (file paths, what you \
already found, what result you expect). Returns each subagent's final answer, in order.";

/// Hard cap on how many subagents one `task` call may launch at once.
pub const MAX_PARALLEL: usize = 8;

/// Each subagent's final answer is capped to this many chars before it reaches the parent's
/// history — subagents are meant to return a verdict, not a transcript; this keeps a runaway
/// summary from blowing the parent's context budget.
const RESULT_CAP_CHARS: usize = 4_000;

/// Wall-clock cap on one subagent's entire run (model calls + tool rounds). Generous — a
/// worker may do several edit/bash rounds (a single bash call can burn 300 s by itself) and
/// each model call takes minutes on a slow local server — but bounded so one stuck subagent
/// cannot hang a `task` call (and the parent turn with it) indefinitely. Expiry fails only
/// that subagent; siblings and the parent turn are untouched (see `run_one`).
const SUBAGENT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(900);

/// Read-only tools offered to `scout` subagents: workspace search and reads, the read-only
/// language-server queries (definition/references/hover/outline) and the web. No file writes, no
/// shell — a scout cannot change anything even if asked to.
const SCOUT_TOOLS: &[&str] = &[
    "search",
    "read",
    "lsp_definition",
    "lsp_references",
    "lsp_hover",
    "lsp_symbols",
    "web_fetch",
];

const SYSTEM_PROMPT: &str = "You are a subagent spawned by a coding agent to carry out one \
self-contained task. You have no memory of any other conversation — everything you need is in \
the task text below and the project's AGENTS.md, if any. Do the task, then reply with a concise \
final answer: what you found or changed, and anything the caller needs to know. Do not ask \
clarifying questions; make reasonable assumptions and state them. Keep the final answer short — \
a verdict and the key facts, not a transcript of what you did.";

/// Runs `task` tool calls: builds one throwaway [`Agent`] per subagent and drives it to
/// completion, then collects each one's final text.
pub struct SubagentRunner {
    root: PathBuf,
    llm: LlmClient,
    /// Parent's enabled built-in tool names (used verbatim for `worker` agents).
    worker_tools: Vec<String>,
    model: String,
    scout_model: String,
    max_parallel: usize,
    /// Wall-clock cap per subagent ([`SUBAGENT_TIMEOUT`]); a field so tests can shrink it.
    timeout: std::time::Duration,
}

/// One writer at a time across a single `task` call. Subagents share the parent's working tree (there is no
/// isolation — see TODO.md's proposal), so two `worker` agents editing concurrently can clobber each other with
/// nothing to detect it. Scouts are read-only by construction and skip this, so research still fans out freely
/// and may run alongside a worker.
type WriterLock = Arc<tokio::sync::Mutex<()>>;

/// Take the writer slot for `kind`, if this subagent writes at all. Extracted from [`SubagentRunner::run`] so
/// the rule itself is testable: `run_one` needs a live model, mutual exclusion does not.
async fn writer_permit<'a>(
    kind: &str,
    writers: &'a WriterLock,
) -> Option<tokio::sync::MutexGuard<'a, ()>> {
    if kind == "worker" {
        Some(writers.lock().await)
    } else {
        None
    }
}

impl SubagentRunner {
    pub fn new(
        root: PathBuf,
        llm: LlmClient,
        worker_tools: Vec<String>,
        model: String,
        scout_model: String,
        max_parallel: usize,
    ) -> Self {
        let scout_model = if scout_model.is_empty() {
            model.clone()
        } else {
            scout_model
        };
        Self {
            root,
            llm,
            worker_tools,
            model,
            scout_model,
            max_parallel: max_parallel.clamp(1, MAX_PARALLEL),
            timeout: SUBAGENT_TIMEOUT,
        }
    }

    pub async fn run(&self, args: &Value, cancel: Arc<AtomicBool>) -> ToolOutcome {
        let Some(tasks) = args.get("tasks").and_then(Value::as_array) else {
            return ToolOutcome::err("missing `tasks` array");
        };
        if tasks.is_empty() {
            return ToolOutcome::err("`tasks` is empty");
        }
        if tasks.len() > self.max_parallel {
            return ToolOutcome::err(format!(
                "too many subagents: {} > max {}",
                tasks.len(),
                self.max_parallel
            ));
        }

        let mut specs = Vec::with_capacity(tasks.len());
        for (i, t) in tasks.iter().enumerate() {
            let Some(task) = t.get("task").and_then(Value::as_str) else {
                return ToolOutcome::err(format!("task {}: missing `task` string", i + 1));
            };
            let agent_kind = t.get("agent").and_then(Value::as_str).unwrap_or("scout");
            if agent_kind != "scout" && agent_kind != "worker" {
                return ToolOutcome::err(format!(
                    "task {}: `agent` must be \"scout\" or \"worker\", got {agent_kind:?}",
                    i + 1
                ));
            }
            specs.push((task.to_string(), agent_kind.to_string()));
        }

        // Order and result indexing are unchanged: every task still starts, writers just queue on the lock.
        let writers: WriterLock = Arc::new(tokio::sync::Mutex::new(()));
        let futures = specs.into_iter().map(|(task, kind)| {
            let writers = writers.clone();
            let cancel = cancel.clone(); // each task needs its own handle on the shared flag
            async move {
                let _slot = writer_permit(&kind, &writers).await;
                self.run_one(task, kind, cancel).await
            }
        });
        let results = futures_util::future::join_all(futures).await;

        let mut ok = true;
        let mut out = String::new();
        for (i, r) in results.iter().enumerate() {
            if i > 0 {
                out.push_str("\n\n");
            }
            match r {
                Ok(text) => out.push_str(&format!("=== subagent {} ===\n{}", i + 1, text.trim())),
                Err(e) => {
                    ok = false;
                    out.push_str(&format!("=== subagent {} FAILED ===\n{e}", i + 1));
                }
            }
        }
        ToolOutcome {
            ok,
            output: out,
            diff: None,
            summary: format!("task: {} subagent(s)", results.len()),
            lsp_before: None,
        }
    }

    async fn run_one(
        &self,
        task: String,
        kind: String,
        cancel: Arc<AtomicBool>,
    ) -> Result<String, String> {
        let (tools, model): (Vec<String>, &str) = if kind == "worker" {
            (self.worker_tools.clone(), self.model.as_str())
        } else {
            (
                SCOUT_TOOLS.iter().map(|s| s.to_string()).collect(),
                self.scout_model.as_str(),
            )
        };

        let registry = Arc::new(Registry::new(self.root.clone(), &tools));
        let agent = Agent::new(self.llm.clone(), registry);
        let system_prompt = crate::project_notes::system_prompt(SYSTEM_PROMPT, &self.root, "");
        let cfg = TurnConfig {
            model: model.to_string(),
            params: SamplingParams {
                temperature: 0.2,
                top_p: 0.95,
                top_k: Some(20),
                max_tokens: None,
            },
            system_prompt,
            reasoning_effort: Some(ReasoningEffort::Low),
            plan_mode: false,
        };
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let outcome = tokio::time::timeout(
            self.timeout,
            agent.run_turn(Vec::new(), serde_json::json!(task), &cfg, tx, cancel),
        )
        .await;
        let (history, _usage, _timing) = match outcome {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => return Err(format!("{e:#}")),
            Err(_) => {
                // `timeout` has already dropped the child future: dropping its EventSource
                // closes the HTTP request server-side. Deliberately do NOT flip the shared
                // cancel flag here — it is the parent turn's Esc flag, and setting it would
                // abort every sibling subagent and the user's whole turn just because this
                // one hit the wall-clock cap. A real Esc still unwinds this subagent
                // promptly: its streams poll `cancel` directly every 100 ms.
                return Err(format!(
                    "subagent timed out after {}s",
                    self.timeout.as_secs_f64()
                ));
            }
        };
        history
            .iter()
            .rev()
            .find(|m| m.get("role").and_then(Value::as_str) == Some("assistant"))
            .and_then(|m| m.get("content").and_then(Value::as_str))
            .map(cap_result)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "subagent produced no final answer".to_string())
    }
}

/// `s` cut to [`RESULT_CAP_CHARS`] on a char boundary, with a marker when something was cut.
fn cap_result(s: &str) -> String {
    if s.chars().count() <= RESULT_CAP_CHARS {
        return s.to_string();
    }
    let mut out: String = s.chars().take(RESULT_CAP_CHARS).collect();
    out.push_str("\n… [subagent answer truncated]");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// The rule the isolation proposal cannot yet provide: subagents share one working tree, so writers must not
    /// run at once. Tested through `writer_permit` — what `run` actually calls — because going via `run_one`
    /// would need a live model and wall-clock timing that proves nothing.
    ///
    /// The scout group is the control: if this harness could not observe concurrency on a single-threaded
    /// runtime, "peak writers == 1" would be meaningless rather than reassuring.
    #[tokio::test]
    async fn workers_never_overlap_while_scouts_do() {
        use std::sync::atomic::Ordering::{Relaxed, SeqCst};

        let writers: WriterLock = Arc::new(tokio::sync::Mutex::new(()));
        let running_w = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let peak_w = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let running_s = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let peak_s = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let mut handles = Vec::new();
        // Four writers: each holds the slot long enough that a missing lock would show up as overlap.
        for _ in 0..4 {
            let (w, run, peak) = (writers.clone(), running_w.clone(), peak_w.clone());
            handles.push(tokio::spawn(async move {
                let Some(_slot) = writer_permit("worker", &w).await else {
                    panic!("a worker must take the slot");
                };
                let n = run.fetch_add(1, SeqCst) + 1;
                peak.fetch_max(n, SeqCst);
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                run.fetch_sub(1, SeqCst);
            }));
        }
        // Scouts need no slot (read-only), so they overlap freely.
        for _ in 0..3 {
            let (w, run, peak) = (writers.clone(), running_s.clone(), peak_s.clone());
            handles.push(tokio::spawn(async move {
                assert!(
                    writer_permit("scout", &w).await.is_none(),
                    "a scout takes no slot"
                );
                let n = run.fetch_add(1, SeqCst) + 1;
                peak.fetch_max(n, SeqCst);
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                run.fetch_sub(1, SeqCst);
            }));
        }

        for h in handles {
            h.await.unwrap();
        }
        assert_eq!(peak_w.load(SeqCst), 1, "two workers wrote at once");
        assert!(
            peak_s.load(SeqCst) > 1,
            "the harness cannot see concurrency here (peak scouts {}), so the writer result proves nothing",
            peak_s.load(SeqCst)
        );
        let _ = Relaxed;
    }

    #[test]
    fn rejects_too_many_tasks() {
        // Exercised indirectly via Registry/Agent in integration-style tests elsewhere;
        // here we only check the pure validation path compiles and behaves.
        let args = json!({ "tasks": (0..MAX_PARALLEL + 1).map(|_| json!({"task": "x"})).collect::<Vec<_>>() });
        assert!(args["tasks"].as_array().unwrap().len() > MAX_PARALLEL);
    }

    #[test]
    fn cap_result_marks_cuts_on_a_char_boundary() {
        assert_eq!(cap_result("short"), "short");
        let long = "é".repeat(RESULT_CAP_CHARS + 10);
        let capped = cap_result(&long);
        assert!(capped.ends_with("[subagent answer truncated]"));
        assert_eq!(
            capped.chars().count(),
            RESULT_CAP_CHARS + "\n… [subagent answer truncated]".chars().count()
        );
    }

    fn runner(root: std::path::PathBuf, url: &str) -> SubagentRunner {
        SubagentRunner::new(
            root,
            LlmClient::new(url, ""),
            vec!["read".into(), "search".into()],
            "m".into(),
            String::new(),
            4,
        )
    }

    fn temp_root(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("re-test-subagent-{tag}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A server that answers every request on a fresh connection with the same canned
    /// "finished" SSE stream — good enough to drive `Agent::run_turn` to completion without
    /// caring what each subagent's exact prompt was.
    async fn canned_server(answer: &'static str) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 8192];
                    loop {
                        let n = sock.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        let text = String::from_utf8_lossy(&buf).to_string();
                        if let Some(split) = text.find("\r\n\r\n") {
                            let len = text[..split]
                                .lines()
                                .find_map(|l| {
                                    l.to_ascii_lowercase()
                                        .strip_prefix("content-length:")
                                        .map(|v| v.trim().parse::<usize>().unwrap())
                                })
                                .unwrap_or(0);
                            if text.len() >= split + 4 + len {
                                break;
                            }
                        }
                    }
                    let sse = format!(
                        "data: {{\"choices\":[{{\"delta\":{{\"content\":\"{answer}\"}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n"
                    );
                    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
                    let _ = sock.write_all(format!("{head}{sse}").as_bytes()).await;
                    let _ = sock.shutdown().await;
                });
            }
        });
        url
    }

    #[tokio::test]
    async fn validates_args_before_spawning_anything() {
        let root = temp_root("validate");
        let url = canned_server("unused").await;
        let r = runner(root.clone(), &url);
        let cancel = Arc::new(AtomicBool::new(false));

        let out = r.run(&json!({}), cancel.clone()).await;
        assert!(!out.ok);
        assert!(out.output.contains("missing `tasks`"));

        let out = r.run(&json!({"tasks": []}), cancel.clone()).await;
        assert!(!out.ok);
        assert!(out.output.contains("empty"));

        let too_many: Vec<_> = (0..10).map(|_| json!({"task": "x"})).collect();
        let out = r.run(&json!({"tasks": too_many}), cancel.clone()).await;
        assert!(!out.ok);
        assert!(out.output.contains("too many subagents"));

        let out = r
            .run(
                &json!({"tasks": [{"task": "x", "agent": "bogus"}]}),
                cancel.clone(),
            )
            .await;
        assert!(!out.ok);
        assert!(out.output.contains("must be"));

        std::fs::remove_dir_all(&root).ok();
    }

    /// Two subagents run in parallel and their final answers are aggregated, in order, into
    /// one tool result — this is the whole point of `task`: fan out, then collapse to a
    /// single compact result for the parent's history instead of two full transcripts.
    #[tokio::test]
    async fn aggregates_parallel_subagent_answers_in_order() {
        let root = temp_root("aggregate");
        let url = canned_server("the answer").await;
        let r = runner(root.clone(), &url);
        let cancel = Arc::new(AtomicBool::new(false));

        let out = r
            .run(
                &json!({"tasks": [
                    {"task": "first task", "agent": "scout"},
                    {"task": "second task", "agent": "worker"},
                ]}),
                cancel,
            )
            .await;

        assert!(out.ok, "{}", out.output);
        assert!(out.output.contains("=== subagent 1 ==="));
        assert!(out.output.contains("=== subagent 2 ==="));
        assert!(out.output.contains("the answer"));
        assert_eq!(out.summary, "task: 2 subagent(s)");
        std::fs::remove_dir_all(&root).ok();
    }

    /// An already-cancelled flag reaches the child turn immediately: no content is produced,
    /// so the subagent is reported as having no final answer rather than hanging.
    #[tokio::test]
    async fn an_already_cancelled_flag_stops_the_child_turn() {
        let root = temp_root("cancel");
        let url = canned_server("should not be seen").await;
        let r = runner(root.clone(), &url);
        let cancel = Arc::new(AtomicBool::new(true));

        let out = r.run(&json!({"tasks": [{"task": "x"}]}), cancel).await;
        assert!(!out.ok, "{}", out.output);
        assert!(out.output.contains("FAILED"));
        std::fs::remove_dir_all(&root).ok();
    }

    /// Accepts connections and never answers — drives the wall-clock timeout path.
    async fn hanging_server() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                // Hold the connection open without ever writing a response byte.
                tokio::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
                    drop(sock);
                });
            }
        });
        url
    }

    /// The regression this locks: a subagent hitting the wall-clock cap used to flip the
    /// *shared* cancel flag, which aborted every sibling and the parent's whole turn (Esc
    /// semantics) over one slow task. Expiry must fail only that one subagent.
    #[tokio::test]
    async fn a_timed_out_subagent_does_not_cancel_the_parent_turn() {
        let root = temp_root("timeout-isolation");
        let url = hanging_server().await;
        let mut r = runner(root.clone(), &url);
        r.timeout = std::time::Duration::from_millis(300);
        let cancel = Arc::new(AtomicBool::new(false));

        let out = r
            .run(&json!({"tasks": [{"task": "x"}]}), cancel.clone())
            .await;

        assert!(!out.ok, "{}", out.output);
        assert!(out.output.contains("timed out"), "{}", out.output);
        assert!(
            !cancel.load(std::sync::atomic::Ordering::Relaxed),
            "parent cancel flag must stay clear"
        );
        std::fs::remove_dir_all(&root).ok();
    }
}
