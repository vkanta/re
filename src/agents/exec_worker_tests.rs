//! Tests for the `re exec` worker: the final-record mapping, and the child process contract
//! with a stand-in script for the binary.

use super::*;
use serde_json::json;

fn fin(code: i32, answer: Option<&str>, error: Option<&str>, budget: Option<&str>) -> Value {
    json!({
        "type": "final", "exit_code": code, "answer": answer, "error": error, "budget": budget,
        "refused_calls": if code == 4 { 2 } else { 0 },
        "usage": { "prompt_tokens": 11, "completion_tokens": 4, "calls": 2 },
    })
}

#[test]
fn each_exit_code_maps_to_a_status() {
    let done = outcome_from_final(&fin(0, Some(" the fix \n"), None, None));
    assert_eq!(
        (done.status, done.text.as_str()),
        (ReplyStatus::Done, "the fix")
    );
    assert_eq!(
        done.usage,
        Usage {
            prompt_tokens: 11,
            completion_tokens: 4,
            calls: 2
        }
    );

    let budget = outcome_from_final(&fin(3, Some("half"), None, Some("max_steps")));
    assert_eq!(budget.status, ReplyStatus::Incomplete);
    assert_eq!(
        budget.text,
        "stopped by the max_steps budget. Partial answer:\nhalf"
    );
    let bare = outcome_from_final(&fin(3, None, None, Some("timeout")));
    assert_eq!(bare.text, "stopped by the timeout budget");

    let refused = outcome_from_final(&fin(4, Some("ok"), None, None));
    assert_eq!(refused.status, ReplyStatus::Incomplete);
    assert!(
        refused.text.starts_with("2 tool call(s)"),
        "{}",
        refused.text
    );

    let error = outcome_from_final(&fin(1, None, Some("HTTP 500"), None));
    assert_eq!(
        (error.status, error.text.as_str()),
        (ReplyStatus::Failed, "HTTP 500")
    );
    let silent = outcome_from_final(&fin(1, None, None, None));
    assert_eq!(silent.text, "the turn failed");
    let bad = outcome_from_final(&fin(2, None, Some("unknown tool(s): x"), None));
    assert_eq!(bad.status, ReplyStatus::Failed);
    assert_eq!(bad.text, "bad request: unknown tool(s): x");
}

#[test]
fn a_run_without_a_final_record_failed() {
    let start = r#"{"type":"start"}"#;
    let out = outcome_from_run(&format!("{start}\nnot json\n"), Some(1));
    assert_eq!(out.status, ReplyStatus::Failed);
    assert_eq!(out.text, "worker exited with code 1 and no final record");
    let killed = outcome_from_run("", None);
    assert_eq!(killed.text, "worker was killed before it answered");
    let ok = outcome_from_run(
        &format!("{start}\n{}\n", fin(0, Some("yes"), None, None)),
        Some(0),
    );
    assert_eq!(ok.text, "yes");
}

#[cfg(unix)]
mod child {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    struct Dir(PathBuf);
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A stand-in `re` binary: a shell script.
    fn script(tag: &str, body: &str) -> (Dir, ExecWorker) {
        let dir = std::env::temp_dir().join(format!("re-worker-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("re");
        std::fs::write(&exe, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let worker = ExecWorker {
            exe,
            config: Some(dir.join("config.toml")),
            exec_args: vec!["--max-steps".into(), "3".into()],
            timeout: Duration::from_secs(30),
        };
        (Dir(dir), worker)
    }

    #[tokio::test]
    async fn the_prompt_goes_in_on_stdin_and_the_flags_on_argv() {
        let (dir, w) = script(
            "argv",
            r#"body=$(cat); printf '{"type":"final","exit_code":0,"answer":"%s | %s"}\n' "$body" "$*""#,
        );
        let out = w.run_turn("fix it".into()).await;
        assert_eq!(out.status, ReplyStatus::Done);
        let cfg = dir.0.join("config.toml");
        let want = format!(
            "fix it | --config {} exec --max-steps 3 --file -",
            cfg.display()
        );
        assert_eq!(out.text, want);
    }

    #[tokio::test]
    async fn a_worker_that_cannot_start_failed() {
        let (_dir, mut w) = script("missing", "exit 0");
        w.exe = w.exe.with_file_name("not-there");
        let out = w.run_turn("x".into()).await;
        assert_eq!(out.status, ReplyStatus::Failed);
        assert!(out.text.starts_with("worker: "), "{}", out.text);
    }

    /// The stand-in no longer runs. It is this test process's own child (`exec sleep` keeps
    /// the pid), so waitpid answers for it: 0 while it runs, its pid once it has exited (and
    /// is now reaped). If tokio reaped it first, waitpid fails and kill(pid, 0) says ESRCH.
    /// No /bin/ps: it is setuid, and sandboxes refuse it.
    fn stopped(pid: &str) -> bool {
        let pid: libc::pid_t = pid.parse().unwrap();
        let mut status = 0;
        // SAFETY: waitpid and kill take plain integers and a valid pointer to a local.
        match unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) } {
            0 => false,
            p if p == pid => true,
            _ => {
                let alive = unsafe { libc::kill(pid, 0) } == 0;
                !alive && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
            }
        }
    }

    #[tokio::test]
    async fn dropping_the_turn_kills_the_child() {
        let (dir, w) = script("kill", "echo $$ > \"$(dirname \"$0\")/pid\"; exec sleep 30");
        let pidfile = dir.0.join("pid");
        let mut turn = Box::pin(w.run_turn("x".into()));
        // Wait until the stand-in has started (a loaded machine may take a while).
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::fs::read_to_string(&pidfile).map_or(true, |p| p.trim().is_empty()) {
            assert!(
                std::time::Instant::now() < deadline,
                "the stand-in never started"
            );
            tokio::select! {
                r = &mut turn => panic!("the stand-in should still be running: {r:?}"),
                _ = tokio::time::sleep(Duration::from_millis(50)) => {}
            }
        }
        drop(turn);
        let pid = std::fs::read_to_string(&pidfile).unwrap();
        let pid = pid.trim();
        let mut ok = false;
        for _ in 0..100 {
            if stopped(pid) {
                ok = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(ok, "child {pid} still running after the turn was dropped");
    }
}

#[tokio::test]
async fn a_busy_executable_is_retried_and_other_errors_are_not() {
    let busy = || std::io::Error::from_raw_os_error(26);
    let mut n = 0;
    let r = spawn_retrying(|| {
        n += 1;
        if n < 3 { Err(busy()) } else { Ok(n) }
    })
    .await;
    assert_eq!(r.unwrap(), 3);
    let mut m = 0;
    let r: std::io::Result<()> = spawn_retrying(|| {
        m += 1;
        Err(std::io::Error::from_raw_os_error(2))
    })
    .await;
    assert!(r.is_err());
    assert_eq!(m, 1, "ENOENT is not retried");
    let mut k = 0;
    let r: std::io::Result<()> = spawn_retrying(|| {
        k += 1;
        Err(busy())
    })
    .await;
    assert!(r.is_err());
    assert_eq!(k, 6, "busy is retried five times, then reported");
}
