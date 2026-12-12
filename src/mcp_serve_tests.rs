//! Tests for the MCP adapter, over an in-memory pipe with a scripted worker.

use super::*;
use crate::agents::local::Worker;
use crate::agents::{BoxFuture, ReplyStatus, TurnOutcome, Usage};
use tokio::io::{DuplexStream, Lines, ReadHalf, WriteHalf};

/// Answers every turn with `status` and `echo <body>` at once.
struct Fixed(ReplyStatus);

impl Worker for Fixed {
    fn run_turn(&self, body: String) -> BoxFuture<'static, TurnOutcome> {
        let status = self.0;
        Box::pin(async move {
            TurnOutcome {
                status,
                text: format!("echo {body}"),
                usage: Usage {
                    prompt_tokens: 5,
                    completion_tokens: 1,
                    calls: 1,
                },
            }
        })
    }
}

struct Client {
    w: WriteHalf<DuplexStream>,
    lines: Lines<BufReader<ReadHalf<DuplexStream>>>,
    server: tokio::task::JoinHandle<Result<()>>,
}

fn start(status: ReplyStatus) -> Client {
    let (ours, theirs) = tokio::io::duplex(1 << 16);
    let agents: Arc<dyn Mailbox> = Arc::new(LocalAgents::new(vec![AgentSpec {
        id: AgentId("re".into()),
        description: "stub".into(),
        worker: Arc::new(Fixed(status)),
    }]));
    let (sr, sw) = tokio::io::split(theirs);
    let server = tokio::spawn(serve(sr, sw, agents));
    let (r, w) = tokio::io::split(ours);
    Client {
        w,
        lines: BufReader::new(r).lines(),
        server,
    }
}

impl Client {
    async fn line(&mut self, text: &str) {
        self.w
            .write_all(format!("{text}\n").as_bytes())
            .await
            .unwrap();
    }

    async fn next(&mut self) -> Value {
        let l = tokio::time::timeout(Duration::from_secs(10), self.lines.next_line())
            .await
            .expect("an answer in time")
            .unwrap()
            .expect("server still open");
        serde_json::from_str(&l).unwrap()
    }

    async fn request(&mut self, id: u64, method: &str, params: Value) -> Value {
        let msg = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        self.line(&msg.to_string()).await;
        let resp = self.next().await;
        assert_eq!(resp["id"], id, "{resp}");
        resp
    }

    /// `tools/call` and its structured result; checks the text content mirrors it.
    async fn call(&mut self, id: u64, name: &str, args: Value) -> (bool, Value) {
        let params = json!({ "name": name, "arguments": args });
        let resp = self.request(id, "tools/call", params).await;
        let result = &resp["result"];
        let text = result["content"][0]["text"].as_str().expect("text content");
        let parsed: Value = serde_json::from_str(text).unwrap();
        assert_eq!(parsed, result["structuredContent"]);
        (result["isError"] == true, parsed)
    }
}

#[tokio::test]
async fn initialize_answers_a_known_version_in_kind() {
    let mut c = start(ReplyStatus::Done);
    let r = c
        .request(1, "initialize", json!({ "protocolVersion": "2025-11-25" }))
        .await;
    assert_eq!(r["result"]["protocolVersion"], "2025-11-25");
    assert_eq!(r["result"]["serverInfo"]["name"], "re");
    assert!(r["result"]["capabilities"]["tools"].is_object());
    let r = c
        .request(2, "initialize", json!({ "protocolVersion": "1999-01-01" }))
        .await;
    assert_eq!(r["result"]["protocolVersion"], crate::mcp::PROTOCOL_VERSION);
    let r = c.request(3, "ping", json!({})).await;
    assert_eq!(r["result"], json!({}));
}

#[tokio::test]
async fn tools_list_names_the_four_tools_with_object_schemas() {
    let mut c = start(ReplyStatus::Done);
    let r = c.request(1, "tools/list", json!({})).await;
    let tools = r["result"]["tools"].as_array().unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["list_agents", "send_message", "receive", "cancel"]);
    for t in tools {
        assert_eq!(t["inputSchema"]["type"], "object", "{t}");
    }
}

#[tokio::test]
async fn send_then_receive_gives_the_reply() {
    let mut c = start(ReplyStatus::Done);
    let (err, agents) = c.call(1, "list_agents", json!({})).await;
    assert!(!err);
    assert_eq!(
        agents["agents"],
        json!([{ "id": "re", "description": "stub", "state": "idle" }])
    );
    let (err, sent) = c
        .call(2, "send_message", json!({ "to": "re", "body": "hi" }))
        .await;
    assert!(!err);
    assert_eq!(sent, json!({ "message_id": "m1", "status": "pending" }));
    let (err, got) = c.call(3, "receive", json!({ "message_id": "m1" })).await;
    assert!(!err);
    assert_eq!(
        got,
        json!({ "message_id": "m1", "from": "re", "status": "done", "text": "echo hi",
            "usage": { "prompt_tokens": 5, "completion_tokens": 1, "calls": 1 } })
    );
    let (_, cancelled) = c.call(4, "cancel", json!({ "message_id": "m1" })).await;
    assert_eq!(
        cancelled["status"], "done",
        "an answered message keeps its answer"
    );
}

#[tokio::test]
async fn send_with_a_wait_returns_the_reply_itself() {
    let mut c = start(ReplyStatus::Done);
    let args = json!({ "to": "re", "body": "quick", "wait_seconds": 5 });
    let (_, got) = c.call(1, "send_message", args).await;
    assert_eq!(got["status"], "done");
    assert_eq!(got["text"], "echo quick");
}

#[tokio::test]
async fn failed_and_incomplete_turns_keep_their_status() {
    for (status, want) in [
        (ReplyStatus::Failed, "failed"),
        (ReplyStatus::Incomplete, "incomplete"),
    ] {
        let mut c = start(status);
        let args = json!({ "to": "re", "body": "x", "wait_seconds": 5 });
        let (err, got) = c.call(1, "send_message", args).await;
        assert!(!err, "a failed turn is a reply, not a failed call");
        assert_eq!(got["status"], want);
    }
}

#[tokio::test]
async fn malformed_calls_are_protocol_errors() {
    let mut c = start(ReplyStatus::Done);
    let r = c.request(1, "tools/call", json!({ "name": "rm_rf" })).await;
    assert_eq!(r["error"]["code"], INVALID_PARAMS);
    assert_eq!(r["error"]["message"], "Unknown tool: rm_rf");
    let r = c.request(2, "tools/call", json!({ "arguments": {} })).await;
    assert_eq!(r["error"]["code"], INVALID_PARAMS);
    let r = c
        .request(
            3,
            "tools/call",
            json!({ "name": "receive", "arguments": [1] }),
        )
        .await;
    assert_eq!(r["error"]["code"], INVALID_PARAMS);
    let r = c.request(4, "resources/list", json!({})).await;
    assert_eq!(r["error"]["code"], METHOD_NOT_FOUND);
}

#[tokio::test]
async fn bad_tool_arguments_are_tool_errors_the_model_can_read() {
    let mut c = start(ReplyStatus::Done);
    let cases = [
        (
            "send_message",
            json!({ "to": "re" }),
            "missing argument body",
        ),
        (
            "send_message",
            json!({ "to": 7, "body": "x" }),
            "to must be a string",
        ),
        (
            "send_message",
            json!({ "to": "nobody", "body": "x" }),
            "no agent named \"nobody\"",
        ),
        (
            "send_message",
            json!({ "to": "re", "body": "  " }),
            "empty message body",
        ),
        (
            "receive",
            json!({ "message_id": "m1", "wait_seconds": "soon" }),
            "wait_seconds must be a whole number of seconds",
        ),
        (
            "receive",
            json!({ "message_id": "m42" }),
            "no message with id \"m42\"",
        ),
        ("cancel", json!({}), "missing argument message_id"),
    ];
    for (i, (tool, args, want)) in cases.into_iter().enumerate() {
        let (err, got) = c.call(i as u64 + 1, tool, args).await;
        assert!(err, "{tool}: {got}");
        assert_eq!(got["error"], want);
    }
}

#[tokio::test]
async fn notifications_get_no_answer_and_junk_gets_an_error() {
    let mut c = start(ReplyStatus::Done);
    c.line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
        .await;
    c.line("").await;
    c.line("{not json").await;
    let r = c.next().await;
    assert_eq!(r["error"]["code"], PARSE_ERROR);
    assert_eq!(r["id"], Value::Null);
    c.line(r#"{"jsonrpc":"2.0","id":9,"result":{}}"#).await;
    let r = c.next().await;
    assert_eq!(
        (r["id"].clone(), r["error"]["code"].clone()),
        (json!(9), json!(INVALID_REQUEST))
    );
}

#[tokio::test]
async fn the_server_stops_when_its_input_closes() {
    let Client {
        mut w,
        lines,
        server,
    } = start(ReplyStatus::Done);
    w.shutdown().await.unwrap();
    let done = tokio::time::timeout(Duration::from_secs(5), server).await;
    assert!(done.expect("stopped in time").unwrap().is_ok());
    drop(lines);
}

#[test]
fn waits_are_capped() {
    assert_eq!(wait_arg(&json!({}), 7), Ok(Duration::from_secs(7)));
    let long = json!({ "wait_seconds": 3600 });
    assert_eq!(wait_arg(&long, 0), Ok(Duration::from_secs(MAX_WAIT_SECS)));
    assert!(wait_arg(&json!({ "wait_seconds": -1 }), 0).is_err());
}

fn serve_args(root: &std::path::Path) -> McpServeArgs {
    McpServeArgs {
        name: "re".into(),
        tools: vec!["read".into(), "search".into()],
        root: Some(root.to_path_buf()),
        provider: None,
        model: Some("m".into()),
        server_url: None,
        require_https: true,
        system: None,
        max_steps: 7,
        max_tokens: Some(900),
        timeout: 60,
    }
}

#[test]
fn the_agent_carries_its_budgets_into_every_turn() {
    let root = std::env::temp_dir().canonicalize().unwrap();
    let args = serve_args(&root);
    let tools = args.tools.clone();
    let argv: Vec<String> = exec_args(&args, &tools, root.clone())
        .into_iter()
        .map(|a| a.into_string().unwrap())
        .collect();
    let want = [
        "--root",
        root.to_str().unwrap(),
        "--tools",
        "read,search",
        "--model",
        "m",
        "--max-tokens",
        "900",
        "--require-https",
        "--max-steps",
        "7",
        "--timeout",
        "60",
    ];
    assert_eq!(argv, want);
    let spec = agent_spec(&args, PathBuf::from("re"), None).unwrap();
    assert_eq!(spec.id, AgentId("re".into()));
    assert!(
        spec.description.contains("7 model calls, 900 tokens, 60 s"),
        "{}",
        spec.description
    );
}

#[test]
fn bad_agent_flags_fail_at_start() {
    let root = std::env::temp_dir();
    let mut args = serve_args(&root);
    args.tools = vec!["rm_rf".into()];
    let e = agent_spec(&args, PathBuf::from("re"), None).err().unwrap();
    assert_eq!(e.to_string(), "unknown tool(s): rm_rf");
    let mut args = serve_args(&root.join("re-no-such-root-dir"));
    args.tools.clear();
    assert!(agent_spec(&args, PathBuf::from("re"), None).is_err());
    args.root = Some(root);
    args.name = " ".into();
    assert!(agent_spec(&args, PathBuf::from("re"), None).is_err());
}
