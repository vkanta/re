//! The bash tool: shell command execution with timeout, output caps and a one-line summary.

use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;

use super::fsops::arg_str;
use super::lsp_report::FileStamp;
use super::{cap, first_line_capped, first_nonempty, Registry, ToolOutcome};

pub(super) const BASH_DEFAULT_TIMEOUT_SECS: u64 = 60;
pub(super) const BASH_MAX_TIMEOUT_SECS: u64 = 300;
const BASH_STREAM_CAP_CHARS: usize = 8_000; // per-stream cap, before the global OUTPUT_CAP_CHARS

impl Registry {
    /// Run a shell command in the workspace root. Async-native rather than spawn_blocking:
    /// `timeout` + `kill_on_drop` manage the child process directly.
    pub(super) async fn run_bash(&self, args: &Value) -> ToolOutcome {
        let command = match arg_str(args, "command") {
            Ok(c) => c.to_string(),
            Err(e) => return ToolOutcome::err(format!("{e:#}")),
        };
        if command.trim().is_empty() {
            return ToolOutcome::err("command is empty");
        }
        let timeout_secs = args
            .get("timeout")
            .and_then(Value::as_u64)
            .unwrap_or(BASH_DEFAULT_TIMEOUT_SECS)
            .clamp(1, BASH_MAX_TIMEOUT_SECS);

        // Snapshot file mtimes BEFORE spawning so we can tell afterwards which files the
        // command touched (edits via sed/awk/tee/etc. bypass the write/edit tools and would
        // never reach a language server otherwise). Best effort: fs errors just mean no refresh.
        // Skipped without a language server: nothing would consume it. The walk is synchronous
        // file I/O, so it runs on the blocking pool; on this current-thread runtime it would
        // otherwise stall key handling for as long as the walk takes.
        let before = if self.lsp.is_some() {
            Some(self.snapshot_blocking().await)
        } else {
            None
        };

        let child = match shell_command(&command)
            .current_dir(&self.root)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
        {
            Ok(c) => c,
            Err(e) => return ToolOutcome::err(format!("failed to start shell: {e}")),
        };

        match tokio::time::timeout(Duration::from_secs(timeout_secs), child.wait_with_output()).await
        {
            Err(_) => ToolOutcome {
                ok: false,
                output: format!("error: command timed out after {}s", timeout_secs),
                diff: None,
                summary: format!("bash timed out ({}s)", timeout_secs),
                lsp_before: None,
            },
            Ok(Err(e)) => ToolOutcome::err(format!("shell failed: {e}")),
            Ok(Ok(out)) => finished_outcome(out, before),
        }
    }
}

/// Unix: /bin/sh -c. Windows: powershell.exe (5.1 ships with the OS; pwsh is not assumed).
/// -NoProfile keeps startup fast and profile side effects out.
fn shell_command(command: &str) -> tokio::process::Command {
    if cfg!(windows) {
        let mut c = tokio::process::Command::new("powershell.exe");
        c.arg("-NoProfile").arg("-Command").arg(command);
        c
    } else {
        let mut c = tokio::process::Command::new("/bin/sh");
        c.arg("-c").arg(command);
        c
    }
}

/// The command finished: exit code, capped streams and the one-line summary.
fn finished_outcome(out: std::process::Output, before: Option<FileStamp>) -> ToolOutcome {
    let code = out.status.code().unwrap_or(-1);
    let stdout = cap_stream(&String::from_utf8_lossy(&out.stdout));
    let stderr = cap_stream(&String::from_utf8_lossy(&out.stderr));
    let mut parts = vec![format!("exit code: {code}")];
    if !stdout.is_empty() {
        parts.push(format!("stdout:\n{stdout}"));
    }
    if !stderr.is_empty() {
        parts.push(format!("stderr:\n{stderr}"));
    }
    if parts.len() == 1 {
        parts.push("(no output)".into());
    }
    ToolOutcome {
        lsp_before: before,
        ok: code == 0,
        output: cap(&parts.join("\n")),
        diff: None,
        summary: bash_summary(code, &stdout, &stderr),
    }
}

/// Trim trailing newlines and cap one shell stream for the model.
fn cap_stream(s: &str) -> String {
    let t = s.trim_end_matches('\n');
    if t.chars().count() <= BASH_STREAM_CAP_CHARS {
        t.to_string()
    } else {
        let head: String = t.chars().take(BASH_STREAM_CAP_CHARS).collect();
        format!("{head}\n… [truncated at {} chars]", BASH_STREAM_CAP_CHARS)
    }
}

/// One-line transcript summary for a bash call.
fn bash_summary(code: i32, stdout: &str, stderr: &str) -> String {
    if code == 0 {
        match first_nonempty(stdout) {
            "" => "(no output)".into(),
            l => first_line_capped(l, 60),
        }
    } else {
        let detail = first_nonempty(stderr);
        if detail.is_empty() {
            format!("exit {code}")
        } else {
            format!("exit {code}: {}", first_line_capped(detail, 50))
        }
    }
}
