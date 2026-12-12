//! Run one confined worker to the end and report what it left.
//!
//! The parent adds a worktree, writes and checks a zwinger profile, and starts
//! `zwinger run PROFILE -- re exec --model-channel stdio ...` with a cleaned environment. The
//! worker holds no token and has no network; its only writable place is its worktree. It
//! reaches the model through the parent over its stdin and stdout ([`super::host`]), and a
//! break of that protocol gets it killed. Each message counts as progress; time spent waiting
//! on the provider does not count against it. After `no_progress` with no message, the parent
//! sends SIGTERM (re exec then sends its final record with budget "stopped"); after `grace`
//! more, it kills the process group. Whatever happened, the parent commits the worktree,
//! removes it, and returns a [`Report`] naming the branch and the status.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::Serialize;
use serde_json::Value;
use tokio::io::BufReader;
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::time::Instant;

use super::host::{End, Host, Upstream, Violation, WORKER_MODEL};
use super::meter::Cost;
use super::profile::{self, ProfileSpec};
use super::worktree::{self, Worktree};

/// What one worker is asked to do, and with what limits.
pub struct Spec {
    /// Branch- and path-safe name (see [`worktree::valid_name`]).
    pub name: String,
    pub repo: PathBuf,
    /// The commit-ish the worktree starts from.
    pub base: String,
    /// Where worktrees and worker directories go; outside the repository.
    pub workers_dir: PathBuf,
    pub prompt: String,
    pub tools: Vec<String>,
    pub max_steps: u32,
    pub max_tokens: Option<u64>,
    /// re exec's own wall-clock limit.
    pub timeout: Duration,
    /// Longest silence before the worker is asked to stop.
    pub no_progress: Duration,
    /// How long a stop request has before the process is killed.
    pub grace: Duration,
    pub zwinger: PathBuf,
    pub re_bin: PathBuf,
    pub upstream: Upstream,
    /// Files the worker must never read, such as the provider's token file; denied by its profile.
    pub secrets: Vec<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// The worker answered.
    Done,
    /// It stopped on a budget, a timeout or a stop request; its partial work is committed.
    Incomplete,
    /// It failed, or never got going; anything it wrote is still committed for inspection.
    Failed,
}

/// The worker's result as the parent hands it on.
#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub name: String,
    pub status: Status,
    /// The branch holding the worker's commit; `None` when it changed nothing.
    pub branch: Option<String>,
    pub commit: Option<String>,
    pub stat: String,
    pub answer: Option<String>,
    pub error: Option<String>,
    pub exit_code: Option<i32>,
    /// Why the parent stopped the worker, if it did.
    pub stopped: Option<String>,
    /// Model requests the parent forwarded, and protocol violations it refused.
    pub forwarded: u64,
    pub refused: u64,
    /// The worktree, left as it is when a process of the session may still run in it (zwinger
    /// exit 75, or zwinger ended by a signal): the parent ran no git on it.
    pub left_worktree: Option<PathBuf>,
    /// Tokens and cost the parent metered, when the run had a cost cap.
    pub cost: Option<Cost>,
}

/// Map re exec's final record (or its absence) to a status.
pub fn status_of(last: Option<&Value>) -> Status {
    match last.and_then(|v| v["status"].as_str()) {
        Some("answered") | Some("refused") => Status::Done,
        Some("budget") => Status::Incomplete,
        _ => Status::Failed,
    }
}

/// Environment the worker gets: nothing inherited but a fixed PATH and the locale.
pub fn worker_env(home: &Path) -> Vec<(String, String)> {
    let mut env = vec![
        ("PATH".into(), "/usr/bin:/bin:/usr/sbin:/sbin".into()),
        ("HOME".into(), home.display().to_string()),
    ];
    if let Ok(lang) = std::env::var("LANG") {
        env.push(("LANG".into(), lang));
    }
    env
}

/// Run the worker described by `spec` to the end.
pub async fn run(spec: &Spec) -> Result<Report> {
    let mut host = Host::new(spec.upstream.clone())?;
    let wt = Worktree::create(&spec.repo, &spec.workers_dir, &spec.name, &spec.base).await?;
    let dir = spec.workers_dir.join(format!("{}.d", spec.name));
    std::fs::create_dir(&dir).context("worker: cannot create its directory")?;
    let dir = dir.canonicalize()?;
    let outcome = match prepare(spec, &wt, &dir).await {
        Ok(profile) => {
            let at = Place {
                wt: &wt,
                dir: &dir,
                profile: &profile,
            };
            supervise(spec, &at, &mut host).await
        }
        Err(e) => Outcome::failed(e.to_string()),
    };
    let mut report = finish(spec, &wt, outcome).await?;
    report.forwarded = host.forwarded;
    report.refused = host.refused;
    report.cost = host.meter.as_ref().map(|m| m.cost());
    Ok(capped(report))
}

/// A run the cost cap stopped is incomplete, not failed: its work so far is committed. A
/// worktree left without git stays failed.
fn capped(mut report: Report) -> Report {
    let cap_hit = report.cost.as_ref().is_some_and(|c| c.spent.is_some());
    if cap_hit && report.status == Status::Failed && report.left_worktree.is_none() {
        report.status = Status::Incomplete;
        report.stopped.get_or_insert_with(|| "cost cap".into());
    }
    report
}

/// Write the config, the prompt and the profile; zwinger must confirm that the worktree and
/// the output directory are writable.
async fn prepare(spec: &Spec, wt: &Worktree, dir: &Path) -> Result<PathBuf> {
    std::fs::write(dir.join("config.toml"), "")?;
    let out = out_dir(dir);
    std::fs::create_dir(&out).context("worker: cannot create its output directory")?;
    std::fs::write(dir.join("prompt.txt"), &spec.prompt)?;
    let reads = vec![spec.re_bin.canonicalize()?, dir.to_path_buf()];
    let git_dir = worktree::git_dir(&wt.repo).await?;
    let text = profile::render(&ProfileSpec {
        worktree: &wt.path,
        git_dir: &git_dir,
        reads,
        out: &out,
        deny: spec.secrets.clone(),
    })?;
    let path = profile::write(dir, &text)?;
    let want = [
        format!("write:{}", wt.path.display()),
        format!("write:{}", out.display()),
    ];
    profile::check(&spec.zwinger, &path, &want)
        .await?
        .verdict()?;
    Ok(path)
}

/// What the supervised process produced.
#[derive(Default)]
struct Outcome {
    last: Option<Value>,
    exit_code: Option<i32>,
    stopped: Option<String>,
    error: Option<String>,
    /// Why git must not touch the worktree: a process of the session may still run in it.
    untrusted: Option<String>,
}

impl Outcome {
    fn failed(error: String) -> Self {
        Self {
            error: Some(error),
            ..Self::default()
        }
    }
}

/// The worker's output directory: written by the worker (its events), read by the parent.
fn out_dir(dir: &Path) -> PathBuf {
    dir.join("out")
}

fn exec_args(spec: &Spec, wt: &Worktree, dir: &Path) -> Vec<String> {
    let file = |n: &str| dir.join(n).display().to_string();
    let mut a: Vec<String> = vec!["--config".into(), file("config.toml"), "exec".into()];
    a.extend(["--model-channel".into(), "stdio".into()]);
    a.extend(["--file".into(), file("prompt.txt")]);
    let events = out_dir(dir).join("events.jsonl");
    a.extend(["--events".into(), events.display().to_string()]);
    a.extend(["--model".into(), WORKER_MODEL.into()]);
    a.extend(["--root".into(), wt.path.display().to_string()]);
    a.extend(["--max-steps".into(), spec.max_steps.to_string()]);
    a.extend(["--timeout".into(), spec.timeout.as_secs().to_string()]);
    if let Some(t) = spec.max_tokens {
        a.extend(["--max-tokens".into(), t.to_string()]);
    }
    if !spec.tools.is_empty() {
        a.extend(["--tools".into(), spec.tools.join(",")]);
    }
    a
}

/// Where the worker runs: its worktree, its directory and its profile.
struct Place<'a> {
    wt: &'a Worktree,
    dir: &'a Path,
    profile: &'a Path,
}

async fn supervise(spec: &Spec, at: &Place<'_>, host: &mut Host) -> Outcome {
    match spawn(spec, at).await {
        Ok((group, io)) => {
            let limits = Limits {
                no_progress: spec.no_progress,
                grace: spec.grace,
                // re exec stops itself at its timeout; the parent holds it to that, plus grace.
                until: Instant::now() + spec.timeout + spec.grace,
            };
            watch(group, io, host, limits).await
        }
        Err(e) => Outcome::failed(e.to_string()),
    }
}

/// The worker and the keeper that leads its process group. The keeper (`/bin/sleep`) is
/// reaped last, so the group id cannot be reused while the parent still signals it.
struct Group {
    child: Child,
    keeper: Child,
    pgid: u32,
    /// The copy of the worker's stderr into its log.
    log: tokio::task::JoinHandle<()>,
}

async fn spawn(spec: &Spec, at: &Place<'_>) -> Result<(Group, (ChildStdout, ChildStdin))> {
    let log = tokio::fs::File::create(at.dir.join("stderr.log")).await?;
    let keeper = Command::new("/bin/sleep")
        .arg("86400")
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
        .context("worker: cannot start the group keeper")?;
    let pgid = keeper.id().context("worker: keeper has no pid")?;
    let mut child = Command::new(&spec.zwinger)
        .arg("run")
        .arg(at.profile)
        .arg("--")
        .arg(&spec.re_bin)
        .args(exec_args(spec, at.wt, at.dir))
        .env_clear()
        .envs(worker_env(at.dir))
        .current_dir(&at.wt.path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .process_group(pgid as i32)
        .spawn()
        .context("worker: cannot start zwinger")?;
    let err = child.stderr.take().context("worker: no stderr")?;
    let log = tokio::spawn(keep_log(err, log, MAX_STDERR_LOG));
    let stdin = child.stdin.take().context("worker: no stdin")?;
    let out = child.stdout.take().context("worker: no stdout")?;
    Ok((
        Group {
            child,
            keeper,
            pgid,
            log,
        },
        (out, stdin),
    ))
}

/// How long the parent lets a worker run.
struct Limits {
    no_progress: Duration,
    grace: Duration,
    /// The end of the worker's time, enforced by the parent whatever the worker does.
    until: Instant,
}

/// Serve the worker until it ends. Silence for `no_progress`, or reaching `until`, sends
/// SIGTERM, and `grace` after that the group is killed. A protocol violation kills it at once.
async fn watch(
    mut g: Group,
    io: (ChildStdout, ChildStdin),
    host: &mut Host,
    limits: Limits,
) -> Outcome {
    let Limits {
        no_progress,
        grace,
        until,
    } = limits;
    let (out, mut input) = io;
    let mut reader = BufReader::new(out);
    let mut o = Outcome::default();
    let mut end = host
        .serve(&mut reader, &mut input, no_progress, Some(until))
        .await;
    if end == Ok(End::Silent) {
        host.stop_sent();
        o.stopped = Some(if Instant::now() >= until {
            "past its time limit".into()
        } else {
            format!("no progress for {} s", no_progress.as_secs())
        });
        signal_group(g.pgid, libc::SIGTERM);
        let deadline = Some(Instant::now() + grace);
        end = host.serve(&mut reader, &mut input, grace, deadline).await;
        if end == Ok(End::Silent) {
            signal_group(g.pgid, libc::SIGKILL);
            o.error = Some("killed after the stop grace period".into());
        }
    }
    match end {
        Ok(End::Final(record)) => o.last = Some(record),
        Err(Violation(why)) => {
            signal_group(g.pgid, libc::SIGKILL);
            o.error = Some(format!("killed for breaking the model channel: {why}"));
        }
        Ok(_) => {}
    }
    drop(input);
    // A worker that lingers after its final record gets the grace period, then the kill.
    let status = match tokio::time::timeout(grace, g.child.wait()).await {
        Ok(s) => s,
        Err(_) => {
            signal_group(g.pgid, libc::SIGKILL);
            let _ = g.child.start_kill();
            match tokio::time::timeout(grace, g.child.wait()).await {
                Ok(s) => s,
                Err(_) => Err(std::io::Error::other("zwinger did not exit after SIGKILL")),
            }
        }
    };
    o.untrusted = match &status {
        Ok(s) => session_left(s),
        Err(e) => Some(format!("the parent could not wait for zwinger: {e}")),
    };
    o.exit_code = status.ok().and_then(|s| s.code());
    // Anything the worker left in its group goes too, before the parent commits. The keeper
    // is still unreaped, so the group id is still this group's.
    signal_group(g.pgid, libc::SIGKILL);
    let _ = g.keeper.start_kill();
    let _ = tokio::time::timeout(grace, g.keeper.wait()).await;
    // The log is complete once every holder of the pipe is gone; a stray one gets the grace.
    let _ = tokio::time::timeout(grace, g.log).await;
    o
}

/// zwinger exits 75 when it could not end every process of the session. If it exits 75, or
/// itself ends by a signal, a process may still be writing in the worktree, so it is untrusted.
fn session_left(s: &std::process::ExitStatus) -> Option<String> {
    use std::os::unix::process::ExitStatusExt;
    match (s.code(), s.signal()) {
        (Some(75), _) => {
            Some("zwinger could not end every process of the session (exit 75)".into())
        }
        (None, Some(sig)) => Some(format!("zwinger ended by signal {sig}")),
        (None, None) => Some("zwinger ended without an exit code".into()),
        _ => None,
    }
}

/// The most of a worker's stderr kept in `stderr.log`; the rest is read and dropped, so a
/// worker can neither fill the disk nor block on a full pipe.
const MAX_STDERR_LOG: u64 = 1 << 20;

/// Copy `from` into `log` up to `max` bytes, then drain it to its end.
async fn keep_log<R: tokio::io::AsyncRead + Unpin>(
    mut from: R,
    mut log: tokio::fs::File,
    max: u64,
) {
    use tokio::io::AsyncReadExt;
    let _ = tokio::io::copy(&mut (&mut from).take(max), &mut log).await;
    let _ = tokio::io::copy(&mut from, &mut tokio::io::sink()).await;
}

/// Signal the worker's whole process group (the keeper leads it). A group that is already
/// gone (ESRCH) is fine; any other failure is logged, because the group may still run.
fn signal_group(pgid: u32, sig: libc::c_int) {
    let Ok(pgid) = libc::pid_t::try_from(pgid) else {
        tracing::error!(pgid, "worker: process group id out of range; not signalled");
        return;
    };
    // SAFETY: killpg only sends a signal; pgid is the keeper's, which is not reaped yet.
    if unsafe { libc::killpg(pgid, sig) } != 0 {
        let e = std::io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::ESRCH) {
            tracing::error!(pgid, sig, error = %e, "worker: cannot signal the process group");
        }
    }
}

/// Commit what the worker left, remove its worktree, and build the report.
async fn finish(spec: &Spec, wt: &Worktree, o: Outcome) -> Result<Report> {
    if let Some(why) = &o.untrusted {
        return Ok(left_as_is(spec, wt, &o, why));
    }
    // No final record means Failed, whatever error the parent recorded.
    let status = status_of(o.last.as_ref());
    let first = spec.prompt.lines().next().unwrap_or("").chars().take(72);
    let message = format!(
        "re worker {}: {:?}\n\n{}",
        spec.name,
        status,
        first.collect::<String>()
    );
    let c = wt.commit(&message).await?;
    wt.remove(c.sha.is_some()).await?;
    let field = |k: &str| {
        o.last
            .as_ref()
            .and_then(|v| v[k].as_str())
            .map(String::from)
    };
    Ok(Report {
        name: spec.name.clone(),
        status,
        branch: c.sha.as_ref().map(|_| wt.branch.clone()),
        commit: c.sha,
        stat: c.stat,
        answer: field("answer"),
        error: o.error.or_else(|| field("error")),
        exit_code: o.exit_code,
        stopped: o.stopped,
        forwarded: 0,
        refused: 0,
        left_worktree: None,
        cost: None,
    })
}

/// The report when git must not touch the worktree: Failed, no branch, the worktree named.
fn left_as_is(spec: &Spec, wt: &Worktree, o: &Outcome, why: &str) -> Report {
    let error = match &o.error {
        Some(e) => format!("{e}; worktree left without git: {why}"),
        None => format!("worktree left without git: {why}"),
    };
    Report {
        name: spec.name.clone(),
        status: Status::Failed,
        branch: None,
        commit: None,
        stat: String::new(),
        answer: o
            .last
            .as_ref()
            .and_then(|v| v["answer"].as_str())
            .map(String::from),
        error: Some(error),
        exit_code: o.exit_code,
        stopped: o.stopped.clone(),
        forwarded: 0,
        refused: 0,
        left_worktree: Some(wt.path.clone()),
        cost: None,
    }
}

#[cfg(test)]
#[path = "run_tests.rs"]
mod tests;
