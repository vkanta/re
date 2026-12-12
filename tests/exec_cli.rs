//! `re exec` through the real binary: the exit code and the stdout contract must survive
//! the CLI wiring in main.rs, not only the library function.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::{Command, Output};

fn temp(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("re-exec-cli-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("ws")).unwrap();
    d
}

/// Answers one request with a fixed streamed answer, then stops.
fn one_shot_server(answer: &'static str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        let Ok((mut sock, _)) = listener.accept() else {
            return;
        };
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
        while let Ok(n) = sock.read(&mut chunk) {
            buf.extend_from_slice(&chunk[..n]);
            let text = String::from_utf8_lossy(&buf);
            let Some(split) = text.find("\r\n\r\n") else {
                continue;
            };
            let len: usize = text[..split]
                .lines()
                .find_map(|l| {
                    l.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .map(|v| v.trim().parse().unwrap())
                })
                .unwrap_or(0);
            if n == 0 || buf.len() >= split + 4 + len {
                break;
            }
        }
        let sse = format!(
            "data: {{\"choices\":[{{\"delta\":{{\"content\":\"{answer}\"}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n"
        );
        let head =
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
        let _ = sock.write_all(format!("{head}{sse}").as_bytes());
    });
    url
}

fn re_exec(dir: &std::path::Path, extra: &[&str]) -> Output {
    let config = dir.join("config.toml");
    if !config.exists() {
        std::fs::write(&config, "[model]\nname = \"stub-model\"\n").unwrap();
    }
    Command::new(env!("CARGO_BIN_EXE_re"))
        .current_dir(dir)
        .arg("--config")
        .arg(&config)
        .arg("exec")
        .arg("--root")
        .arg(dir.join("ws"))
        .args(extra)
        .env_remove("RE_API_TOKEN")
        .env_remove("RE_LOG")
        .output()
        .unwrap()
}

fn json_lines(out: &Output) -> Vec<serde_json::Value> {
    String::from_utf8(out.stdout.clone())
        .unwrap()
        .lines()
        .map(|l| {
            serde_json::from_str(l).unwrap_or_else(|e| panic!("stdout line is not JSON ({e}): {l}"))
        })
        .collect()
}

#[test]
fn an_answer_exits_zero_and_stdout_is_only_json_lines() {
    let dir = temp("answer");
    let url = one_shot_server("all good");
    let out = re_exec(&dir, &["--server-url", &url, "--prompt", "why?"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let lines = json_lines(&out);
    assert_eq!(lines.first().unwrap()["type"], "start");
    let last = lines.last().unwrap();
    assert_eq!(last["type"], "final");
    assert_eq!(last["answer"], "all good");
    // Logs go to stderr in exec mode, never into the JSON on stdout.
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("re exec: start"),
        "no log line on stderr: {stderr}"
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn bad_arguments_exit_two_with_a_final_record() {
    let dir = temp("bad");
    let out = re_exec(
        &dir,
        &[
            "--server-url",
            "http://127.0.0.1:9",
            "--tools",
            "rm_rf",
            "--prompt",
            "x",
        ],
    );
    assert_eq!(out.status.code(), Some(2));
    let lines = json_lines(&out);
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["status"], "bad_args");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn the_prompt_can_come_from_stdin() {
    let dir = temp("stdin");
    let url = one_shot_server("from stdin");
    let config = dir.join("config.toml");
    std::fs::write(&config, "[model]\nname = \"stub-model\"\n").unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_re"))
        .current_dir(&dir)
        .args([
            "--config",
            config.to_str().unwrap(),
            "exec",
            "--server-url",
            &url,
        ])
        .arg("--root")
        .arg(dir.join("ws"))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"why did it fail?")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(json_lines(&out).last().unwrap()["answer"], "from stdin");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn exec_writes_no_log_file_into_the_working_directory() {
    let dir = temp("nolog");
    let out = re_exec(
        &dir,
        &[
            "--server-url",
            "http://127.0.0.1:9",
            "--tools",
            "rm_rf",
            "--prompt",
            "x",
        ],
    );
    assert_eq!(out.status.code(), Some(2));
    assert!(
        !dir.join("re").exists(),
        "re exec created ./re/ in its working directory"
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// Accepts one request and never answers, so the turn waits until it is stopped.
fn hanging_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        let held = listener.accept();
        std::thread::sleep(std::time::Duration::from_secs(60));
        drop(held);
    });
    url
}

#[cfg(unix)]
#[test]
fn sigterm_still_writes_the_final_record() {
    let dir = temp("sigterm");
    let url = hanging_server();
    let config = dir.join("config.toml");
    std::fs::write(&config, "[model]\nname = \"stub-model\"\n").unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_re"))
        .current_dir(&dir)
        .args([
            "--config",
            config.to_str().unwrap(),
            "exec",
            "--server-url",
            &url,
        ])
        .args(["--prompt", "wait", "--timeout", "30"])
        .arg("--root")
        .arg(dir.join("ws"))
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(800));
    let t0 = std::time::Instant::now();
    let kill = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(kill.success());
    let out = child.wait_with_output().unwrap();
    assert_eq!(
        out.status.code(),
        Some(3),
        "budget exit, not killed by the signal"
    );
    let last = json_lines(&out).last().unwrap().clone();
    assert_eq!(
        (last["type"].as_str(), last["budget"].as_str()),
        (Some("final"), Some("stopped"))
    );
    assert!(
        t0.elapsed() < std::time::Duration::from_secs(8),
        "{:?}",
        t0.elapsed()
    );
    std::fs::remove_dir_all(&dir).ok();
}
