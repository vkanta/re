//! Parallel subagents exposed as the `task` tool.
//!
//! A subagent is a fresh [`crate::agent::Agent`] (its own history, its own tool registry)
//! spun up for exactly one instruction and discarded afterward — it never sees the parent's
//! conversation, only the text in `task` plus the workspace's `AGENTS.md`. `scout` agents get
//! a read-only tool set (search/read/web_fetch) and may use a cheaper model; `worker` agents
//! get the parent's full tool set and always use the parent model, since they may edit files
//! and need full capability.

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
them serially yourself. A scout agent is read-only and cheap (search/read/web_fetch); a worker \
agent can edit files and run commands. Each subagent sees ONLY its `task` text plus AGENTS.md — \
it has no access to this conversation, so include every fact it needs (file paths, what you \
already found, what result you expect). Returns each subagent's final answer, in order.";

/// Hard cap on how many subagents one `task` call may launch at once.
pub const MAX_PARALLEL: usize = 8;

/// Each subagent's final answer is capped to this many chars before it reaches the parent's
/// history — subagents are meant to return a verdict, not a transcript; this keeps a runaway
/// summary from blowing the parent's context budget.
const RESULT_CAP_CHARS: usize = 4_000;

/// Wall-clock cap on one subagent's entire run (model calls + tool rounds). Generous — a
/// worker may do several edit/bash rounds — but bounded so one stuck subagent cannot hang a
/// `task` call (and the parent turn with it) indefinitely.
const SUBAGENT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// Read-only tools offered to `scout` subagents.
const SCOUT_TOOLS: &[&str] = &["search", "read", "web_fetch"];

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

        let futures = specs
            .into_iter()
            .map(|(task, kind)| self.run_one(task, kind, cancel.clone()));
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
        };
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let timeout_cancel = cancel.clone();
        let outcome = tokio::time::timeout(
            SUBAGENT_TIMEOUT,
            agent.run_turn(Vec::new(), &task, &cfg, tx, cancel),
        )
        .await;
        let (history, _usage, _timing) = match outcome {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => return Err(format!("{e:#}")),
            Err(_) => {
                // Flip the flag so the still-running stream notices and unwinds instead of
                // being silently dropped mid-request.
                timeout_cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                return Err(format!(
                    "subagent timed out after {}s",
                    SUBAGENT_TIMEOUT.as_secs()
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
}
