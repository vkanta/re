//! `re exec --model-channel stdio`: the real binary, with this test as the parent.

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

use serde_json::{Value, json};

fn dir(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("re-exec-channel-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("ws")).unwrap();
    std::fs::write(d.join("config.toml"), "").unwrap();
    std::fs::write(d.join("prompt.txt"), "say hello").unwrap();
    d
}

fn re(d: &std::path::Path, extra: &[&str]) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_re"));
    c.arg("--config").arg(d.join("config.toml")).arg("exec");
    c.args(extra);
    c
}

const ANSWER: &str = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hello\"},\"finish_reason\":\"stop\"}]}\n\n\
data: {\"choices\":[],\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":1}}\n\ndata: [DONE]\n\n";

#[test]
fn requests_go_out_on_stdout_answers_come_in_on_stdin_and_the_final_record_comes_last() {
    let d = dir("ok");
    let events = d.join("events.jsonl");
    let mut child = re(&d, &["--model-channel", "stdio", "--model", "relay"])
        .arg("--events")
        .arg(&events)
        .arg("--file")
        .arg(d.join("prompt.txt"))
        .arg("--root")
        .arg(d.join("ws"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();

    let req: Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
    assert_eq!(
        (req["type"].as_str(), req["v"].as_u64(), req["id"].as_u64()),
        (Some("request"), Some(1), Some(1))
    );
    assert_eq!(req["body"]["model"], "relay");
    assert!(req["body"]["messages"].to_string().contains("say hello"));
    let resp = json!({"type": "response", "v": 1, "id": 1, "status": 200, "body": ANSWER});
    writeln!(stdin, "{resp}").unwrap();

    let fin: Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
    assert_eq!(
        (fin["type"].as_str(), fin["v"].as_u64()),
        (Some("final"), Some(1))
    );
    assert_eq!(fin["record"]["status"], "answered", "{fin}");
    assert_eq!(fin["record"]["answer"], "hello");
    assert!(lines.next().is_none(), "nothing after the final record");
    assert_eq!(child.wait().unwrap().code(), Some(0));

    let ev = std::fs::read_to_string(&events).unwrap();
    assert!(
        ev.lines().next().unwrap().contains("\"type\":\"start\""),
        "{ev}"
    );
    assert!(
        ev.lines().last().unwrap().contains("\"type\":\"final\""),
        "{ev}"
    );
}

#[test]
fn an_error_status_from_the_parent_ends_the_turn_as_an_error() {
    let d = dir("err");
    let mut child = re(&d, &["--model-channel", "stdio", "--prompt", "x"])
        .arg("--events")
        .arg(d.join("e.jsonl"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    lines.next().unwrap().unwrap();
    let resp = json!({"type": "response", "v": 1, "id": 1, "status": 429, "body": "limit"});
    writeln!(stdin, "{resp}").unwrap();
    let fin: Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
    assert_eq!(fin["record"]["status"], "error");
    assert!(
        fin["record"]["error"]
            .as_str()
            .unwrap()
            .contains("HTTP 429"),
        "{fin}"
    );
    assert_eq!(child.wait().unwrap().code(), Some(1));
}

#[test]
fn the_channel_refuses_flags_that_would_mix_it_with_other_traffic() {
    let d = dir("args");
    let e = d.join("e.jsonl");
    let e = e.to_str().unwrap();
    for (args, why) in [
        (
            vec!["--model-channel", "stdio", "--prompt", "x"],
            "--events",
        ),
        (
            vec!["--model-channel", "stdio", "--events", e],
            "--prompt or --file",
        ),
        (
            vec!["--model-channel", "stdio", "--events", e, "--file", "-"],
            "--prompt or --file",
        ),
        (
            vec![
                "--model-channel",
                "stdio",
                "--events",
                e,
                "--prompt",
                "x",
                "--server-url",
                "http://127.0.0.1:9",
            ],
            "drop --provider",
        ),
    ] {
        let out = re(&d, &args).stdin(Stdio::null()).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        let text = String::from_utf8_lossy(&out.stdout).to_string()
            + &std::fs::read_to_string(e).unwrap_or_default();
        assert!(text.contains(why), "{args:?}: {text}");
    }
}

#[test]
fn a_stop_while_a_request_waits_for_its_answer_still_sends_the_final_record() {
    let d = dir("stop");
    let mut child = re(&d, &["--model-channel", "stdio", "--prompt", "x"])
        .arg("--events")
        .arg(d.join("e.jsonl"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _stdin = child.stdin.take().unwrap(); // held open, never answered
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let req: Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
    assert_eq!(req["type"], "request");
    let killed = Command::new("/bin/kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    let fin: Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
    assert_eq!(fin["type"], "final", "{fin}");
    assert_eq!(fin["record"]["budget"], "stopped", "{fin}");
    assert_eq!(child.wait().unwrap().code(), Some(3));
}
