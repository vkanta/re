//! `re worker TASK`: the real binary runs a real `re exec` under a fake zwinger (no
//! confinement; tests/worker_zwinger.rs covers that) against a stub model server.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use serde_json::Value;

const FAKE_ZWINGER: &str = "#!/bin/sh\n\
if [ \"$1\" = check ]; then\n\
  echo '{\"schema\":\"zwinger-check/1\",\"result\":\"ok\",\"refusal\":null,\"requires\":[{\"access\":\"write\",\"path\":\"w\",\"allowed\":true}]}'\n\
  exit 0\n\
fi\n\
shift 3\n\
exec \"$@\"\n";

const ANSWER: &str = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Finding: x\"},\"finish_reason\":\"stop\"}]}\n\n\
data: {\"choices\":[],\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":2}}\n\ndata: [DONE]\n\n";

fn git(dir: &Path, args: &[&str]) {
    let ok = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .status()
        .unwrap();
    assert!(ok.success(), "git {args:?}");
}

/// A stub model server on a std thread: records each request and answers with ANSWER.
fn stub() -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    std::thread::spawn(move || {
        for sock in listener.incoming() {
            let mut sock = sock.unwrap();
            let (mut buf, mut chunk) = (Vec::new(), [0u8; 8192]);
            loop {
                let n = sock.read(&mut chunk).unwrap_or(0);
                buf.extend_from_slice(&chunk[..n]);
                let text = String::from_utf8_lossy(&buf).to_string();
                let done = text.find("\r\n\r\n").is_some_and(|i| {
                    let len = text[..i]
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    buf.len() >= i + 4 + len
                });
                if n == 0 || done {
                    break;
                }
            }
            log.lock()
                .unwrap()
                .push(String::from_utf8_lossy(&buf).to_string());
            let head =
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
            let _ = sock.write_all(format!("{head}{ANSWER}").as_bytes());
        }
    });
    (url, seen)
}

fn setup(tag: &str, url: &str) -> PathBuf {
    let base = std::env::temp_dir().join(format!("re-wcli-e2e-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let repo = base.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(base.join("workers")).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    for (k, v) in [
        ("user.name", "t"),
        ("user.email", "t@example.invalid"),
        ("commit.gpgsign", "false"),
    ] {
        git(&repo, &["config", k, v]);
    }
    std::fs::write(repo.join("a.txt"), "one\n").unwrap();
    git(&repo, &["add", "a.txt"]);
    git(&repo, &["commit", "-q", "-m", "first"]);
    let zw = base.join("zwinger");
    std::fs::write(&zw, FAKE_ZWINGER).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&zw, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::fs::write(base.join("prompt.md"), "why is CI red?").unwrap();
    std::fs::write(
        base.join("config.yaml"),
        format!(
            "provider:\n  - name: stub\n    url: {url}\n    model: stub-model\n\
             \x20   token_env: RE_TEST_STUB_TOKEN\n    top_k: false\n    reasoning_effort: false\n"
        ),
    )
    .unwrap();
    let task = format!(
        "name: {tag}\nrepo: {:?}\nworkers_dir: {:?}\nprompt_file: prompt.md\n\
         provider: stub\nzwinger: {:?}\ntools: [read]\nmax_requests: 3\n",
        repo,
        base.join("workers"),
        zw
    );
    std::fs::write(base.join("task.yaml"), task).unwrap();
    base
}

fn worker(base: &Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_re"))
        .current_dir(base)
        .arg("--config")
        .arg(base.join("config.yaml"))
        .arg("worker")
        .arg(base.join("task.yaml"))
        .env("RE_TEST_STUB_TOKEN", "stub-token-parent-only")
        .output()
        .unwrap()
}

#[test]
fn a_task_file_runs_a_worker_and_its_report_is_printed_as_json() {
    let (url, seen) = stub();
    let base = setup("ok", &url);
    let out = worker(&base);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["status"], "done", "{report}");
    assert_eq!(report["answer"], "Finding: x", "{report}");
    assert_eq!(
        (report["forwarded"].as_u64(), report["refused"].as_u64()),
        (Some(1), Some(0))
    );
    let req = seen.lock().unwrap()[0].clone();
    assert!(
        req.to_ascii_lowercase()
            .contains("authorization: bearer stub-token-parent-only"),
        "{req}"
    );
    assert!(req.contains("\"model\":\"stub-model\""), "{req}");
    assert!(
        !req.contains("top_k") && !req.contains("reasoning_effort"),
        "the provider's caps apply: {req}"
    );
    assert!(
        !base.join("re").exists(),
        "stdout is the report; logs go to stderr, not a log file"
    );
    let events = std::fs::read_to_string(base.join("workers/ok.d/out/events.jsonl")).unwrap();
    assert!(!events.contains("stub-token-parent-only"), "{events}");
}

#[test]
fn an_unusable_task_file_exits_2_and_prints_no_report() {
    let base = setup("bad", "http://127.0.0.1:9");
    std::fs::write(base.join("task.yaml"), "name: bad\n").unwrap();
    let out = worker(&base);
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("missing field"));
}

#[test]
fn the_parent_reaches_the_provider_through_https_proxy() {
    let proxy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy_url = format!("http://{}", proxy.local_addr().unwrap());
    let first = Arc::new(Mutex::new(String::new()));
    let log = first.clone();
    std::thread::spawn(move || {
        for sock in proxy.incoming() {
            let mut sock = sock.unwrap();
            let mut buf = [0u8; 1024];
            let n = sock.read(&mut buf).unwrap_or(0);
            let text = String::from_utf8_lossy(&buf[..n]).to_string();
            log.lock()
                .unwrap()
                .push_str(text.lines().next().unwrap_or(""));
            let _ = sock.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n");
        }
    });
    let base = setup("proxy", "https://api.provider.invalid");
    let out = Command::new(env!("CARGO_BIN_EXE_re"))
        .arg("--config")
        .arg(base.join("config.yaml"))
        .arg("worker")
        .arg(base.join("task.yaml"))
        .env("RE_TEST_STUB_TOKEN", "t")
        .env("HTTPS_PROXY", &proxy_url)
        .env_remove("NO_PROXY")
        .env_remove("no_proxy")
        .output()
        .unwrap();
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["status"], "failed", "the proxy refused: {report}");
    assert_eq!(
        first.lock().unwrap().as_str(),
        "CONNECT api.provider.invalid:443 HTTP/1.1"
    );
}
