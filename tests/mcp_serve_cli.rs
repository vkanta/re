//! `re mcp-serve` through the real binary, as an MCP client sees it: JSON-RPC lines on the
//! child's stdin and stdout, and each message answered by a `re exec` turn against a stub
//! OpenAI-compatible server.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

const USAGE: &str =
    "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":3}}\n\n";
const TOKEN: &str = "sk-test-mcp-serve-4711";

struct Dir(PathBuf);

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn temp(tag: &str) -> Dir {
    let d = std::env::temp_dir().join(format!("re-mcp-serve-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("ws")).unwrap();
    std::fs::write(d.join("ws/a.txt"), "error[E0308]: mismatched types\n").unwrap();
    std::fs::write(d.join("config.toml"), "[model]\nname = \"stub-model\"\n").unwrap();
    Dir(d)
}

/// One scripted reply per request, in order; past the end, 500.
enum Reply {
    Sse(String),
    Status(u16),
    Hang,
}

fn text(answer: &str) -> Reply {
    let chunk = json!({"choices":[{"delta":{"content": answer},"finish_reason":"stop"}]});
    Reply::Sse(format!("data: {chunk}\n\n{USAGE}data: [DONE]\n\n"))
}

fn read_call(path: &str) -> Reply {
    let call = json!({"index":0,"id":"call_1","type":"function",
        "function":{"name":"read","arguments": json!({"path": path}).to_string()}});
    let chunk = json!({"choices":[{"delta":{"tool_calls":[call]},"finish_reason":"tool_calls"}]});
    Reply::Sse(format!("data: {chunk}\n\n{USAGE}data: [DONE]\n\n"))
}

/// Request heads seen so far.
type Heads = Arc<Mutex<Vec<String>>>;

fn read_head(sock: &mut std::net::TcpStream) -> String {
    let (mut buf, mut chunk) = (Vec::new(), [0u8; 8192]);
    while let Ok(n) = sock.read(&mut chunk) {
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        let text = String::from_utf8_lossy(&buf).to_string();
        let Some(split) = text.find("\r\n\r\n") else {
            continue;
        };
        let len: usize = text[..split]
            .lines()
            .find_map(|l| {
                let l = l.to_ascii_lowercase();
                l.strip_prefix("content-length:")
                    .map(|v| v.trim().parse().unwrap())
            })
            .unwrap_or(0);
        if buf.len() >= split + 4 + len {
            return text[..split].to_string();
        }
    }
    String::new()
}

fn stub(script: Vec<Reply>) -> (String, Heads) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let heads: Heads = Arc::default();
    let seen = heads.clone();
    std::thread::spawn(move || {
        let mut script = script.into_iter();
        for sock in listener.incoming() {
            let Ok(mut sock) = sock else { return };
            seen.lock().unwrap().push(read_head(&mut sock));
            let reply = match script.next().unwrap_or(Reply::Status(500)) {
                Reply::Sse(s) => format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{s}"
                ),
                Reply::Status(c) => format!(
                    "HTTP/1.1 {c} Error\r\nContent-Length: 4\r\nConnection: close\r\n\r\nboom"
                ),
                Reply::Hang => {
                    std::thread::spawn(move || {
                        std::thread::sleep(std::time::Duration::from_secs(60));
                        drop(sock);
                    });
                    continue;
                }
            };
            let _ = sock.write_all(reply.as_bytes());
        }
    });
    (url, heads)
}

struct Server {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    /// Every line the server wrote, for the no-secrets check.
    seen: Vec<String>,
}

impl Server {
    fn start(dir: &Dir, url: &str, extra: &[&str]) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_re"))
            .current_dir(&dir.0)
            .arg("--config")
            .arg(dir.0.join("config.toml"))
            .arg("mcp-serve")
            .arg("--root")
            .arg(dir.0.join("ws"))
            .args(["--server-url", url])
            .args(extra)
            .env("RE_API_TOKEN", TOKEN)
            .env_remove("RE_LOG")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut s = Self {
            child,
            stdin,
            stdout,
            seen: Vec::new(),
        };
        let init = json!({ "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": { "name": "test", "version": "0" } });
        let r = s.request(0, "initialize", init);
        assert_eq!(r["result"]["protocolVersion"], "2025-06-18");
        s.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
        s
    }

    fn send(&mut self, msg: &Value) {
        writeln!(self.stdin, "{msg}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn request(&mut self, id: u64, method: &str, params: Value) -> Value {
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        let mut line = String::new();
        assert!(
            self.stdout.read_line(&mut line).unwrap() > 0,
            "server closed"
        );
        let v: Value = serde_json::from_str(&line)
            .unwrap_or_else(|e| panic!("stdout line is not JSON ({e}): {line}"));
        self.seen.push(line);
        assert_eq!(v["id"], id, "{v}");
        v
    }

    fn call(&mut self, id: u64, name: &str, args: Value) -> Value {
        let r = self.request(id, "tools/call", json!({ "name": name, "arguments": args }));
        assert_eq!(r["result"]["isError"], false, "{r}");
        r["result"]["structuredContent"].clone()
    }

    /// send_message, then receive until the reply is in.
    fn ask(&mut self, body: &str) -> Value {
        let sent = self.call(10, "send_message", json!({ "to": "re", "body": body }));
        assert_eq!(sent["status"], "pending");
        let id = sent["message_id"].clone();
        for n in 0..6 {
            let got = self.call(
                11 + n,
                "receive",
                json!({ "message_id": id, "wait_seconds": 10 }),
            );
            if got["status"] != "pending" {
                return got;
            }
        }
        panic!("no reply in 60 s");
    }

    /// Close stdin; the server must exit 0 and must never have printed the token.
    fn finish(mut self) {
        drop(self.stdin);
        let status = self.child.wait().unwrap();
        assert!(status.success(), "{status}");
        let mut rest = String::new();
        self.stdout.read_to_string(&mut rest).unwrap();
        assert!(rest.is_empty(), "output after stdin closed: {rest}");
        for l in &self.seen {
            assert!(!l.contains(TOKEN), "the token leaked: {l}");
        }
    }
}

#[test]
fn a_message_is_answered_by_an_exec_turn() {
    let dir = temp("answer");
    let (url, heads) = stub(vec![read_call("a.txt"), text("E0308: the type changed")]);
    let mut s = Server::start(&dir, &url, &[]);
    let tools = s.request(1, "tools/list", json!({}));
    let names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["list_agents", "send_message", "receive", "cancel"]);
    let agents = s.call(2, "list_agents", json!({}));
    assert_eq!(agents["agents"][0]["id"], "re");
    assert_eq!(agents["agents"][0]["state"], "idle");

    let got = s.ask("Why did CI fail?");
    assert_eq!(got["status"], "done", "{got}");
    assert_eq!(got["from"], "re");
    assert_eq!(got["text"], "E0308: the type changed");
    let usage = json!({ "prompt_tokens": 20, "completion_tokens": 6, "calls": 2 });
    assert_eq!(
        got["usage"], usage,
        "two model calls, the read tool in between"
    );
    let heads = heads.lock().unwrap().clone();
    assert_eq!(heads.len(), 2);
    assert!(
        heads[0].contains(&format!("Bearer {TOKEN}")),
        "the worker used the token"
    );
    s.finish();
}

#[test]
fn a_turn_stopped_by_its_step_budget_is_incomplete() {
    let dir = temp("budget");
    let (url, heads) = stub(vec![read_call("a.txt"), text("too late")]);
    let mut s = Server::start(&dir, &url, &["--max-steps", "1"]);
    let got = s.ask("Why did CI fail?");
    assert_eq!(got["status"], "incomplete", "{got}");
    assert_eq!(got["text"], "stopped by the max_steps budget");
    assert_eq!(heads.lock().unwrap().len(), 1, "no second model call");
    s.finish();
}

#[test]
fn a_model_error_is_a_failed_reply() {
    let dir = temp("error");
    let (url, _) = stub(vec![Reply::Status(500)]);
    let mut s = Server::start(&dir, &url, &[]);
    let got = s.ask("hello");
    assert_eq!(got["status"], "failed", "{got}");
    assert!(!got["text"].as_str().unwrap().is_empty());
    s.finish();
}

#[test]
fn a_running_turn_can_be_cancelled() {
    let dir = temp("cancel");
    let (url, _) = stub(vec![Reply::Hang]);
    let mut s = Server::start(&dir, &url, &[]);
    let sent = s.call(
        1,
        "send_message",
        json!({ "to": "re", "body": "x", "wait_seconds": 1 }),
    );
    assert_eq!(sent["status"], "pending");
    let agents = s.call(2, "list_agents", json!({}));
    assert_eq!(agents["agents"][0]["state"], "busy");
    let got = s.call(3, "cancel", json!({ "message_id": sent["message_id"] }));
    assert_eq!(
        (got["status"].clone(), got["text"].clone()),
        (json!("failed"), json!("cancelled"))
    );
    let agents = s.call(4, "list_agents", json!({}));
    assert_eq!(agents["agents"][0]["state"], "idle");
    s.finish();
}

#[test]
fn unknown_tools_and_bad_params_are_errors() {
    let dir = temp("errors");
    let mut s = Server::start(&dir, "http://127.0.0.1:9", &[]);
    let r = s.request(1, "tools/call", json!({ "name": "rm_rf", "arguments": {} }));
    assert_eq!(r["error"]["code"], -32602);
    let r = s.request(
        2,
        "tools/call",
        json!({ "name": "send_message", "arguments": "x" }),
    );
    assert_eq!(r["error"]["code"], -32602);
    let r = s.request(
        3,
        "tools/call",
        json!({ "name": "send_message", "arguments": {} }),
    );
    assert_eq!(r["result"]["isError"], true);
    assert_eq!(
        r["result"]["structuredContent"]["error"],
        "missing argument to"
    );
    s.finish();
}

#[test]
fn bad_flags_stop_the_server_before_it_serves() {
    let dir = temp("flags");
    let out = Command::new(env!("CARGO_BIN_EXE_re"))
        .arg("--config")
        .arg(dir.0.join("config.toml"))
        .args(["mcp-serve", "--tools", "task"])
        .arg("--root")
        .arg(dir.0.join("ws"))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty(), "nothing on the protocol stream");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("task tool"), "{err}");
}
