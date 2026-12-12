//! Tests for `re exec`, against a scripted stub model server that records every request.

use super::*;
use std::sync::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// One scripted answer from the stub, per request in order.
#[derive(Clone)]
enum Reply {
    Sse(String),
    Status(u16),
    Hang,
}

fn usage_chunk(prompt: u64, completion: u64) -> String {
    format!(
        "data: {{\"choices\":[],\"usage\":{{\"prompt_tokens\":{prompt},\"completion_tokens\":{completion}}}}}\n\n"
    )
}

fn text(answer: &str, usage: (u64, u64)) -> Reply {
    Reply::Sse(format!(
        "data: {}\n\n{}data: [DONE]\n\n",
        json!({"choices":[{"delta":{"content": answer},"finish_reason":"stop"}]}),
        usage_chunk(usage.0, usage.1),
    ))
}

fn tool_call(name: &str, args: Value, usage: (u64, u64)) -> Reply {
    let call = json!({"index":0,"id":"call_1","type":"function",
        "function":{"name": name, "arguments": args.to_string()}});
    Reply::Sse(format!(
        "data: {}\n\n{}data: [DONE]\n\n",
        json!({"choices":[{"delta":{"tool_calls":[call]},"finish_reason":"tool_calls"}]}),
        usage_chunk(usage.0, usage.1),
    ))
}

struct Stub {
    url: String,
    bodies: Arc<Mutex<Vec<String>>>,
    heads: Arc<Mutex<Vec<String>>>,
}

impl Stub {
    fn requests(&self) -> Vec<String> {
        self.bodies.lock().unwrap().clone()
    }

    /// Request heads (request line and headers), in arrival order.
    fn heads(&self) -> Vec<String> {
        self.heads.lock().unwrap().clone()
    }
}

async fn read_request(sock: &mut tokio::net::TcpStream) -> (String, String) {
    let (mut buf, mut chunk) = (Vec::new(), [0u8; 8192]);
    loop {
        let n = sock.read(&mut chunk).await.unwrap_or(0);
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        let text = String::from_utf8_lossy(&buf).to_string();
        let Some(split) = text.find("\r\n\r\n") else {
            continue;
        };
        let len = text[..split]
            .lines()
            .find_map(|l| {
                l.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .map(|v| v.trim().parse().unwrap())
            })
            .unwrap_or(0usize);
        if buf.len() >= split + 4 + len {
            return (text[..split].to_string(), text[split + 4..].to_string());
        }
    }
    (String::new(), String::new())
}

/// Serves `script` one reply per request; requests past the end get a 500.
async fn stub(script: Vec<Reply>) -> Stub {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let seen = bodies.clone();
    let heads = Arc::new(Mutex::new(Vec::new()));
    let seen_heads = heads.clone();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let (head, body) = read_request(&mut sock).await;
            seen_heads.lock().unwrap().push(head);
            let n = {
                let mut b = seen.lock().unwrap();
                b.push(body);
                b.len() - 1
            };
            let reply = script.get(n).cloned().unwrap_or(Reply::Status(500));
            tokio::spawn(async move {
                let head = match &reply {
                    Reply::Sse(_) => "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n".to_string(),
                    Reply::Status(s) => format!("HTTP/1.1 {s} Error\r\nContent-Length: 4\r\nConnection: close\r\n\r\nboom"),
                    Reply::Hang => return tokio::time::sleep(Duration::from_secs(600)).await,
                };
                let sse = if let Reply::Sse(s) = &reply {
                    s.as_str()
                } else {
                    ""
                };
                let _ = sock.write_all(format!("{head}{sse}").as_bytes()).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    Stub { url, bodies, heads }
}

struct Ws {
    base: PathBuf,
    root: PathBuf,
    config: PathBuf,
}

impl Drop for Ws {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

/// A workspace with `a.txt`, a secret next to it (outside), and a hermetic config file.
fn ws(tag: &str) -> Ws {
    let base = std::env::temp_dir().join(format!("re-exec-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let root = base.join("ws");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("a.txt"), "error[E0308]: mismatched types\n").unwrap();
    std::fs::write(base.join("secret.txt"), "TOPSECRET-4711\n").unwrap();
    let config = base.join("config.toml");
    std::fs::write(&config, "[model]\nname = \"stub-model\"\n").unwrap();
    Ws { base, root, config }
}

fn args(w: &Ws, url: &str) -> ExecArgs {
    ExecArgs {
        prompt: Some("Why did CI fail?".into()),
        file: None,
        tools: vec!["read".into(), "search".into()],
        provider: None,
        root: Some(w.root.clone()),
        model: None,
        server_url: Some(url.into()),
        require_https: false,
        system: None,
        max_steps: 20,
        max_tokens: None,
        timeout: 10,
        model_channel: None,
        events: None,
    }
}

/// Run exec; check the output contract (every line JSON, exactly one final record, last,
/// carrying the exit code) and return (exit code, events, final record).
async fn exec(a: ExecArgs, w: &Ws) -> (i32, Vec<Value>, Value) {
    let mut buf = Vec::new();
    let code = run(a, Some(w.config.clone()), &mut buf).await;
    let lines: Vec<Value> = String::from_utf8(buf)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("not JSON ({e}): {l}")))
        .collect();
    let finals = lines.iter().filter(|v| v["type"] == "final").count();
    assert_eq!(finals, 1, "exactly one final record: {lines:#?}");
    let last = lines.last().unwrap().clone();
    assert_eq!(last["type"], "final", "final record is last");
    assert_eq!(last["exit_code"], code);
    (code, lines, last)
}

fn of_type<'a>(events: &'a [Value], t: &str) -> Vec<&'a Value> {
    events.iter().filter(|v| v["type"] == t).collect()
}

#[tokio::test]
async fn a_plain_answer_exits_zero_with_usage() {
    let w = ws("answer");
    let s = stub(vec![text("the type changed", (12, 3))]).await;
    let (code, ev, fin) = exec(args(&w, &s.url), &w).await;
    assert_eq!(code, EXIT_ANSWERED);
    assert_eq!(fin["status"], "answered");
    assert_eq!(fin["answer"], "the type changed");
    assert_eq!(fin["model"], "stub-model");
    assert_eq!(
        fin["usage"],
        json!({"prompt_tokens":12,"completion_tokens":3,"calls":1})
    );
    assert_eq!(ev[0]["type"], "start");
    assert_eq!(ev[0]["tools"], json!(["search", "read"]));
    assert_eq!(s.requests().len(), 1);
    // The model is told exactly the tools of this run, and that it runs headless.
    let body: Value = serde_json::from_str(&s.requests()[0]).unwrap();
    let system = body["messages"][0]["content"].as_str().unwrap();
    assert!(
        system.starts_with("You are re, running headless"),
        "{system}"
    );
    assert!(
        system.contains("- read: ") && system.contains("- search: "),
        "{system}"
    );
    assert!(
        !system.contains("bash"),
        "bash offered but not allowed:\n{system}"
    );
}

#[tokio::test]
async fn usage_is_summed_over_a_tool_round() {
    let w = ws("toolround");
    let s = stub(vec![
        tool_call("read", json!({"path":"a.txt"}), (10, 5)),
        text("E0308", (20, 7)),
    ])
    .await;
    let (code, ev, fin) = exec(args(&w, &s.url), &w).await;
    assert_eq!(code, EXIT_ANSWERED);
    assert_eq!(
        fin["usage"],
        json!({"prompt_tokens":30,"completion_tokens":12,"calls":2})
    );
    assert_eq!(fin["steps"], 2);
    let done = of_type(&ev, "tool_done");
    assert_eq!(done.len(), 1);
    assert_eq!(done[0]["ok"], true);
    assert!(
        s.requests()[1].contains("mismatched types"),
        "tool result went back to the model"
    );
}

#[tokio::test]
async fn a_tool_outside_the_allowlist_is_refused_and_exits_four() {
    let w = ws("refused");
    let s = stub(vec![
        tool_call("bash", json!({"command":"cat ../secret.txt"}), (5, 5)),
        text("ok", (5, 5)),
    ])
    .await;
    let (code, ev, fin) = exec(args(&w, &s.url), &w).await;
    assert_eq!(code, EXIT_REFUSED);
    assert_eq!(fin["status"], "refused");
    assert_eq!(fin["answer"], "ok", "the answer is still reported");
    assert_eq!(fin["refused_calls"], 1);
    assert_eq!(of_type(&ev, "tool_refused")[0]["name"], "bash");
    let second = &s.requests()[1];
    assert!(
        second.contains("not enabled") && !second.contains("TOPSECRET"),
        "{second}"
    );
}

#[tokio::test]
async fn a_path_outside_the_workspace_never_reaches_the_model() {
    let w = ws("confined");
    let outside = w.base.join("secret.txt");
    let s = stub(vec![
        tool_call("read", json!({"path": outside.to_str().unwrap()}), (5, 5)),
        tool_call("read", json!({"path": "../secret.txt"}), (5, 5)),
        text("done", (5, 5)),
    ])
    .await;
    let (code, ev, _) = exec(args(&w, &s.url), &w).await;
    assert_eq!(
        code, EXIT_ANSWERED,
        "read is allowed; the path is what is refused"
    );
    assert!(of_type(&ev, "tool_done").iter().all(|d| d["ok"] == false));
    let reqs = s.requests();
    assert_eq!(reqs.len(), 3);
    assert!(
        reqs.iter().all(|r| !r.contains("TOPSECRET")),
        "secret leaked into a request"
    );
    assert!(reqs[1].contains("not inside the workspace"));
}

#[tokio::test]
async fn the_step_limit_stops_before_the_next_model_call() {
    let w = ws("steps");
    let s = stub(vec![
        tool_call("read", json!({"path":"a.txt"}), (5, 5)),
        text("late", (5, 5)),
    ])
    .await;
    let mut a = args(&w, &s.url);
    a.max_steps = 1;
    let (code, ev, fin) = exec(a, &w).await;
    assert_eq!(code, EXIT_BUDGET);
    assert_eq!(fin["status"], "budget");
    assert_eq!(fin["budget"], "max_steps");
    assert!(fin["answer"].is_null());
    assert_eq!(of_type(&ev, "budget")[0]["limit"], 1);
    assert_eq!(s.requests().len(), 1, "call 2 must never be sent");
}

#[tokio::test]
async fn the_token_limit_stops_the_turn() {
    let w = ws("tokens");
    let s = stub(vec![
        tool_call("read", json!({"path":"a.txt"}), (40, 5)),
        text("late", (5, 5)),
    ])
    .await;
    let mut a = args(&w, &s.url);
    a.max_tokens = Some(30);
    let (code, _, fin) = exec(a, &w).await;
    assert_eq!(code, EXIT_BUDGET);
    assert_eq!(fin["budget"], "max_tokens");
    assert_eq!(fin["usage"]["prompt_tokens"], 40);
    assert_eq!(
        s.requests().len(),
        1,
        "checked after each call: call 2 must not be sent"
    );
}

/// The agent enforces the token budget itself, before each call. Nobody reads its events
/// here, so a check that lived only in the event consumer would let call 2 through.
#[tokio::test]
async fn the_agent_sends_no_call_past_its_token_budget() {
    let w = ws("agent-tokens");
    let s = stub(vec![
        tool_call("read", json!({"path":"a.txt"}), (40, 5)),
        text("late", (5, 5)),
    ])
    .await;
    let tools = Registry::confined(w.root.clone(), &["read".to_string()]);
    let mut agent = Agent::new(LlmClient::new(&s.url, ""), Arc::new(tools));
    agent.set_max_tokens(Some(30));
    let turn = TurnConfig {
        model: "m".into(),
        params: SamplingParams {
            temperature: 0.0,
            top_p: 1.0,
            top_k: None,
            max_tokens: None,
        },
        system_prompt: String::new(),
        reasoning_effort: None,
    };
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let cancel = Arc::new(AtomicBool::new(false));
    agent
        .run_turn(Vec::new(), "go", &turn, tx, cancel)
        .await
        .unwrap();
    assert_eq!(s.requests().len(), 1, "call 2 was sent past the budget");
    let mut limited = false;
    while let Ok(ev) = rx.try_recv() {
        limited |= matches!(ev, AgentEvent::TokenLimit(30));
    }
    assert!(limited, "the turn must end with TokenLimit");
}

#[tokio::test]
async fn the_timeout_stops_a_hanging_server() {
    let w = ws("timeout");
    let s = stub(vec![Reply::Hang]).await;
    let mut a = args(&w, &s.url);
    a.timeout = 1;
    let t0 = Instant::now();
    let (code, _, fin) = exec(a, &w).await;
    assert_eq!(code, EXIT_BUDGET);
    assert_eq!(fin["budget"], "timeout");
    assert!(
        t0.elapsed() < CANCEL_GRACE + Duration::from_secs(3),
        "{:?}",
        t0.elapsed()
    );
}

#[tokio::test]
async fn a_stop_request_ends_the_turn_with_a_final_record() {
    let w = ws("stop");
    let s = stub(vec![Reply::Hang]).await;
    let a = args(&w, &s.url);
    let t0 = Instant::now();
    let stop = tokio::time::sleep(Duration::from_millis(200));
    let mut buf = Vec::new();
    let code = run_until(a, Some(w.config.clone()), &mut buf, stop).await;
    let lines: Vec<Value> = String::from_utf8(buf)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let fin = lines.last().unwrap();
    assert_eq!((code, fin["type"].as_str()), (EXIT_BUDGET, Some("final")));
    assert_eq!(fin["budget"], "stopped");
    assert_eq!(of_type(&lines, "budget")[0]["reason"], "stopped");
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "stopped within the poll interval, not the grace: {:?}",
        t0.elapsed()
    );
}

#[tokio::test]
async fn a_server_error_exits_one_with_the_reason() {
    let w = ws("error");
    let s = stub(vec![Reply::Status(500)]).await;
    let (code, _, fin) = exec(args(&w, &s.url), &w).await;
    assert_eq!(code, EXIT_ERROR);
    assert_eq!(fin["status"], "error");
    assert!(fin["answer"].is_null());
    assert!(!fin["error"].as_str().unwrap().is_empty());
}

type Change = Box<dyn Fn(&mut ExecArgs)>;

#[tokio::test]
async fn bad_arguments_exit_two_with_one_final_record() {
    let w = ws("badargs");
    let url = "http://127.0.0.1:9"; // never contacted
    let cases: Vec<(&str, Change)> = vec![
        ("unknown tool", Box::new(|a| a.tools = vec!["rm_rf".into()])),
        ("task tool", Box::new(|a| a.tools = vec!["task".into()])),
        ("empty prompt", Box::new(|a| a.prompt = Some("  \n".into()))),
        (
            "missing root",
            Box::new(|a| a.root = Some("/nonexistent/re-exec-root".into())),
        ),
        (
            "plain http to the LAN",
            Box::new(|a| {
                a.server_url = Some("http://10.0.0.1:1234".into());
                a.require_https = true;
            }),
        ),
    ];
    for (name, change) in cases {
        let mut a = args(&w, url);
        change(&mut a);
        let (code, ev, fin) = exec(a, &w).await;
        assert_eq!(code, EXIT_BAD_ARGS, "{name}");
        assert_eq!(ev.len(), 1, "{name}: only the final record");
        assert_eq!(fin["status"], "bad_args", "{name}");
        assert!(!fin["error"].as_str().unwrap().is_empty(), "{name}");
    }
}

#[tokio::test]
async fn no_model_anywhere_is_a_bad_argument() {
    let w = ws("nomodel");
    std::fs::write(&w.config, "").unwrap();
    let (code, _, fin) = exec(args(&w, "http://127.0.0.1:9"), &w).await;
    assert_eq!(code, EXIT_BAD_ARGS);
    assert!(fin["error"].as_str().unwrap().contains("no model"));
}

#[test]
fn url_rules() {
    for ok in [
        "https://api.example.com",
        "http://127.0.0.1:1234",
        "http://localhost/v1",
        "http://[::1]:8080",
    ] {
        assert!(check_url(ok, true).is_ok(), "{ok}");
    }
    for lan in ["http://10.0.0.1:1234", "http://example.com"] {
        assert!(
            check_url(lan, false).is_ok(),
            "{lan} without --require-https"
        );
        assert!(check_url(lan, true).is_err(), "{lan} with --require-https");
    }
    assert!(check_url("http://localhost.evil.com", true).is_err());
    // The host is what the HTTP client connects to, not the text before the first ':'.
    for sneaky in [
        "http://127.0.0.1:1@evil.com/",
        "http://localhost@evil.com",
        "http://[::1]@evil.com",
    ] {
        assert!(check_url(sneaky, true).is_err(), "{sneaky}");
    }
    // Credentials in the URL are refused outright: the token belongs in $RE_API_TOKEN.
    assert!(check_url("https://user:pw@api.example.com", false).is_err());
    assert!(
        check_url("http://127.0.0.2:8080", true).is_ok(),
        "all of 127/8 is loopback"
    );
    assert!(check_url("ftp://x", false).is_err());
}

#[test]
fn the_final_answer_is_the_last_assistant_text_only() {
    assert_eq!(
        final_answer(&[json!({"role":"assistant","content":" hi "})]),
        Some("hi".into())
    );
    assert_eq!(final_answer(&[json!({"role":"user","content":"hi"})]), None);
    assert_eq!(
        final_answer(&[json!({"role":"assistant","content":"   "})]),
        None
    );
    let call = json!({"role":"assistant","content":"x","tool_calls":[{"id":"1"}]});
    assert_eq!(final_answer(&[call]), None);
}
// ---- run record (Tally), event by event: each test pins one missed mutant ----

fn tally(max_tokens: Option<u64>) -> Tally {
    Tally::new(vec!["read".into()], max_tokens, "m".into())
}

#[test]
fn an_allowed_tool_start_is_recorded_as_such() {
    let mut t = tally(None);
    let ev = AgentEvent::ToolStart {
        name: "read".into(),
        args_preview: "{\"path\":\"a\"}".into(),
    };
    let v = t.on_event(ev).expect("a record");
    assert_eq!(
        (v["type"].as_str(), v["name"].as_str()),
        (Some("tool_start"), Some("read"))
    );
    assert_eq!(t.refused, 0);
}

#[test]
fn notes_keep_their_level_and_only_errors_count_as_errors() {
    let mut t = tally(None);
    let e = t
        .on_event(AgentEvent::Note(NoteKind::Error, "boom".into()))
        .unwrap();
    let i = t
        .on_event(AgentEvent::Note(NoteKind::Info, "fyi".into()))
        .unwrap();
    assert_eq!(
        (e["level"].as_str(), e["text"].as_str()),
        (Some("error"), Some("boom"))
    );
    assert_eq!(i["level"], "info");
    assert_eq!(t.errors, vec!["boom".to_string()]);
}

#[test]
fn usage_is_summed_and_the_token_limit_is_inclusive() {
    let mut t = tally(Some(30));
    t.on_event(AgentEvent::Usage {
        prompt: 10,
        completion: 5,
    });
    t.on_event(AgentEvent::Usage {
        prompt: 10,
        completion: 5,
    });
    assert_eq!((t.prompt_tokens, t.completion_tokens, t.calls), (20, 10, 2));
    assert_eq!(t.budget, None, "exactly at the limit is still within it");
    t.on_event(AgentEvent::Usage {
        prompt: 1,
        completion: 0,
    });
    assert_eq!(t.budget.as_deref(), Some("max_tokens"));
}

#[test]
fn an_answered_run_carries_no_error() {
    let history = vec![json!({"role":"assistant","content":"done"})];
    let o = tally(None).into_outcome(&history);
    assert_eq!((o.status, o.error), ("answered", None));
    let o = tally(None).into_outcome(&[]);
    assert_eq!(o.error.as_deref(), Some("the model gave no answer"));
}

// ---- config and prompt sources ----

#[test]
fn a_missing_default_config_means_defaults_and_an_explicit_one_must_exist() {
    let w = ws("cfgsrc");
    let missing = w.base.join("nope.toml");
    let cfg = load_config_from(None, Ok(missing.clone())).unwrap();
    assert_eq!(cfg.model.name, crate::config::Config::default().model.name);
    assert!(load_config_from(None, Err(anyhow::anyhow!("no HOME"))).is_ok());
    let e = load_config_from(Some(&missing), Ok(w.config.clone()))
        .unwrap_err()
        .to_string();
    assert!(e.contains("not found"), "{e}");
    let found = load_config_from(None, Ok(w.config.clone())).unwrap();
    assert_eq!(found.model.name, "stub-model");
}

#[test]
fn the_prompt_comes_from_the_flag_a_file_or_stdin() {
    let w = ws("promptsrc");
    let file = w.base.join("prompt.txt");
    std::fs::write(&file, "from the file").unwrap();
    let mut a = args(&w, "unused");
    let mut stdin = std::io::Cursor::new(b"from stdin".to_vec());
    assert_eq!(
        read_prompt_from(&a, &mut stdin).unwrap(),
        "Why did CI fail?"
    );

    a.prompt = None;
    a.file = Some(file);
    let mut stdin = std::io::Cursor::new(b"from stdin".to_vec());
    assert_eq!(read_prompt_from(&a, &mut stdin).unwrap(), "from the file");

    a.file = Some("-".into());
    let mut stdin = std::io::Cursor::new(b"from stdin".to_vec());
    assert_eq!(read_prompt_from(&a, &mut stdin).unwrap(), "from stdin");

    a.file = None;
    let mut empty = std::io::Cursor::new(b"  \n".to_vec());
    assert!(
        read_prompt_from(&a, &mut empty)
            .unwrap_err()
            .to_string()
            .contains("empty prompt")
    );
}

#[test]
fn a_user_or_a_password_alone_is_refused_in_the_url() {
    for u in ["http://user@127.0.0.1:1/", "http://:pw@127.0.0.1:1/"] {
        let e = check_url(u, false).unwrap_err().to_string();
        assert!(e.contains("must not carry credentials"), "{u}: {e}");
    }
}

#[test]
fn a_failed_turn_reports_its_reason() {
    let mut t = tally(None);
    t.fail("agent task failed: boom".into());
    let o = t.into_outcome(&[]);
    assert_eq!(
        (o.status, o.error.as_deref()),
        ("error", Some("agent task failed: boom"))
    );
}

/// `[model]` sets the optional sampling fields; `[[provider]]` entries point at `url`.
fn provider_config(w: &Ws, url: &str, providers: &str) {
    let cfg = format!(
        "[model]\nname = \"stub-model\"\ntop_k = 40\nreasoning_effort = \"low\"\n\n{}",
        providers.replace("URL", url)
    );
    std::fs::write(&w.config, cfg).unwrap();
}

fn with_provider(w: &Ws, name: &str) -> ExecArgs {
    let mut a = args(w, "unused");
    a.server_url = None;
    a.provider = Some(name.into());
    a
}

#[tokio::test]
async fn a_provider_sends_only_the_fields_it_declares() {
    let w = ws("prov-caps");
    let s = stub(vec![text("ok", (5, 1)), text("ok", (5, 1))]).await;
    provider_config(
        &w,
        &s.url,
        "[[provider]]\nname = \"strict\"\nurl = \"URL\"\nmodel = \"p-model\"\n\
         stream_usage = false\ntop_k = false\nreasoning_effort = false\n\n\
         [[provider]]\nname = \"loose\"\nurl = \"URL\"\n",
    );
    let (code, _, fin) = exec(with_provider(&w, "strict"), &w).await;
    assert_eq!(code, EXIT_ANSWERED, "{fin}");
    assert_eq!(
        fin["model"], "p-model",
        "the provider's model beats [model] name"
    );
    // Control: a provider with default flags sends all three, so the check above can fail.
    let (code, _, fin) = exec(with_provider(&w, "loose"), &w).await;
    assert_eq!(code, EXIT_ANSWERED, "{fin}");
    assert_eq!(
        fin["model"], "stub-model",
        "no provider model: [model] name"
    );
    let reqs: Vec<Value> = s
        .requests()
        .iter()
        .map(|r| serde_json::from_str(r).unwrap())
        .collect();
    for field in ["top_k", "reasoning_effort", "stream_options"] {
        assert!(
            reqs[0].get(field).is_none(),
            "strict sent {field}: {}",
            reqs[0]
        );
        assert!(
            reqs[1].get(field).is_some(),
            "loose did not send {field}: {}",
            reqs[1]
        );
    }
}

#[tokio::test]
async fn provider_selection_errors_are_bad_arguments() {
    let w = ws("prov-bad");
    let cases = [
        (
            "[[provider]]\nname = \"a\"\nurl = \"URL\"\n",
            "b",
            "no provider named b (configured: a)",
        ),
        (
            "[[provider]]\nname = \"a\"\nurl = \"URL\"\n\n[[provider]]\nname = \"a\"\nurl = \"URL\"\n",
            "a",
            "provider a is defined twice",
        ),
        (
            "[[provider]]\nname = \"a\"\nurl = \"URL\"\ntoken_env = \"RE_TEST_UNSET_TOKEN_93\"\n",
            "a",
            "$RE_TEST_UNSET_TOKEN_93 is not set",
        ),
        (
            "[[provider]]\nname = \"a\"\nurl = \"URL\"\ntools = false\n",
            "a",
            "does not support tools",
        ),
        (
            "[[provider]]\nname = \"a\"\nurl = \"http://example.com\"\n",
            "a",
            "--require-https",
        ),
    ];
    for (providers, name, want) in cases {
        provider_config(&w, "http://127.0.0.1:9", providers);
        let mut a = with_provider(&w, name);
        a.require_https = true;
        let (code, _, fin) = exec(a, &w).await;
        assert_eq!(code, EXIT_BAD_ARGS, "{name}: {fin}");
        let err = fin["error"].as_str().unwrap_or_default();
        assert!(err.contains(want), "want {want:?}, got {err:?}");
    }
}

#[tokio::test]
async fn a_token_file_reaches_the_server_and_never_the_run_record() {
    let w = ws("prov-tokfile");
    let key = w.base.join("key-dir-7731").join("mistral.key");
    std::fs::create_dir_all(key.parent().unwrap()).unwrap();
    std::fs::write(&key, "sk-from-file-5521\n").unwrap();
    let s = stub(vec![text("ok", (5, 1))]).await;
    let entry = format!(
        "[[provider]]\nname = \"m\"\nurl = \"URL\"\ntoken_file = \"{}\"\n",
        key.display()
    );
    provider_config(&w, &s.url, &entry);
    let mut buf = Vec::new();
    let code = run(with_provider(&w, "m"), Some(w.config.clone()), &mut buf).await;
    let record = String::from_utf8(buf).unwrap();
    assert_eq!(code, EXIT_ANSWERED, "{record}");
    assert!(
        s.heads()[0]
            .lines()
            .any(|l| l.eq_ignore_ascii_case("authorization: Bearer sk-from-file-5521")),
        "{:?}",
        s.heads()
    );
    for secret in ["sk-from-file-5521", "key-dir-7731", "mistral.key"] {
        assert!(
            !record.contains(secret),
            "{secret} in the run record:\n{record}"
        );
    }
    // A missing file: bad arguments, a message a person can act on, and still no path.
    std::fs::remove_file(&key).unwrap();
    let (code, ev, fin) = exec(with_provider(&w, "m"), &w).await;
    assert_eq!(code, EXIT_BAD_ARGS, "{fin}");
    let err = fin["error"].as_str().unwrap_or_default();
    assert!(
        err.starts_with("provider m: cannot read token_file: "),
        "{err}"
    );
    let all = serde_json::to_string(&ev).unwrap();
    assert!(
        !all.contains("key-dir-7731"),
        "path in the run record: {all}"
    );
}

// ---- a turn that stops before an answer keeps its finished rounds, and continues ----------

fn plain_turn() -> TurnConfig {
    TurnConfig {
        model: "m".into(),
        params: SamplingParams {
            temperature: 0.0,
            top_p: 1.0,
            top_k: None,
            max_tokens: None,
        },
        system_prompt: String::new(),
        reasoning_effort: None,
    }
}

fn roles(history: &[Value]) -> Vec<&str> {
    history
        .iter()
        .map(|m| m["role"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn a_failed_model_call_keeps_the_finished_rounds_and_continue_resumes() {
    let w = ws("resume");
    let s = stub(vec![
        tool_call("read", json!({"path":"a.txt"}), (10, 2)),
        Reply::Status(429),
        text("the answer", (20, 3)),
    ])
    .await;
    let tools = Registry::confined(w.root.clone(), &["read".to_string()]);
    let agent = Agent::new(LlmClient::new(&s.url, ""), Arc::new(tools));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let (history, _, _) = agent
        .run_turn(Vec::new(), "go", &plain_turn(), tx.clone(), cancel.clone())
        .await
        .unwrap();
    assert_eq!(roles(&history), ["user", "assistant", "tool"]);
    assert!(crate::agent::unanswered(&history));
    let mut checkpoints = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        if let AgentEvent::Checkpoint(h) = ev {
            checkpoints.push(h);
        }
    }
    assert_eq!(
        checkpoints,
        vec![history.clone()],
        "one checkpoint per finished round"
    );

    let (history, _, _) = agent
        .continue_turn(history, &plain_turn(), tx, cancel)
        .await
        .unwrap();
    assert_eq!(roles(&history), ["user", "assistant", "tool", "assistant"]);
    assert_eq!(history[3]["content"], "the answer");
    let resumed = &s.requests()[2];
    assert_eq!(
        resumed.matches("\"role\":\"user\"").count(),
        1,
        "no new user message"
    );
    assert!(
        resumed.contains("\"role\":\"tool\""),
        "the kept round is sent"
    );
}

#[tokio::test]
async fn an_answered_turn_cannot_be_continued() {
    let w = ws("resume-done");
    let s = stub(vec![]).await;
    let tools = Registry::confined(w.root.clone(), &[]);
    let agent = Agent::new(LlmClient::new(&s.url, ""), Arc::new(tools));
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let done = vec![
        json!({"role":"user","content":"q"}),
        json!({"role":"assistant","content":"a"}),
    ];
    let e = agent
        .continue_turn(done, &plain_turn(), tx, Arc::new(AtomicBool::new(false)))
        .await
        .unwrap_err();
    assert!(e.to_string().contains("nothing to continue"), "{e}");
    assert!(s.requests().is_empty());
}

#[tokio::test]
async fn a_new_message_after_a_stopped_round_closes_it_first() {
    let w = ws("resume-close");
    let s = stub(vec![text("ok", (1, 1))]).await;
    let tools = Registry::confined(w.root.clone(), &[]);
    let agent = Agent::new(LlmClient::new(&s.url, ""), Arc::new(tools));
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let stopped = vec![
        json!({"role":"user","content":"q"}),
        json!({"role":"assistant","content":null,"tool_calls":[{"id":"c","type":"function",
            "function":{"name":"read","arguments":"{}"}}]}),
        json!({"role":"tool","tool_call_id":"c","content":"x"}),
    ];
    let (history, _, _) = agent
        .run_turn(
            stopped,
            "next",
            &plain_turn(),
            tx,
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .unwrap();
    assert_eq!(
        roles(&history),
        [
            "user",
            "assistant",
            "tool",
            "assistant",
            "user",
            "assistant"
        ]
    );
    assert_eq!(history[3]["content"], crate::agent::UNANSWERED_NOTE);
}
