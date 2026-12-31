//! Session persistence: one append-friendly JSONL file per conversation, under
//! `$XDG_STATE_HOME/re/sessions/`.
//!
//! The LLM history (`Vec<Value>` of chat messages) is the single source of truth.
//! After every turn boundary — success, cancel or stream error alike — the UI calls
//! [`Session::sync`] with the current history: if it grew, only the new tail is
//! appended (one line per message); if it shrank (a cancelled/failed turn rolled back),
//! the file is rewritten atomically. A session file therefore always mirrors a state
//! the server would accept — no dangling tool calls survive a crash or disconnection.
//!
//! File format (one JSON object per line):
//! ```text
//! {"v":1,"t":"meta","id":"...","created_ms":...,"cwd":"...","model":"..."}
//! {"v":1,"t":"msg","m":{"role":"user", ...}}
//! {"v":1,"t":"msg","m":{"role":"assistant", ...}}
//! ```
//! A torn final line (process died mid-write) is dropped on load.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde_json::{Value, json};

/// One session file plus its in-memory message count (for incremental sync).
pub struct Session {
    path: PathBuf,
    lock_path: PathBuf,
    pub meta: SessionMeta,
    /// Number of `msg` lines currently on disk.
    count: usize,
}

#[derive(Debug, Clone)]
pub struct SessionMeta {
    pub id: String,
    pub created_ms: u64,
    pub cwd: String,
    /// Model active when the session was created (informational).
    pub model: String,
}

/// A listed session: metadata plus derived display fields.
#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub meta: SessionMeta,
    pub msg_count: usize,
    /// First line of the first user message, truncated (the "title").
    pub title: String,
    /// File mtime in ms — last activity.
    pub updated_ms: u64,
}

/// Directory holding all session files for this machine.
pub struct Store {
    dir: PathBuf,
}

impl Store {
    /// Open (creating if needed) the sessions directory; None when no state dir exists.
    pub fn open() -> Option<Store> {
        let dir = dirs::state_dir()?.join("re").join("sessions");
        std::fs::create_dir_all(&dir).ok()?;
        Some(Store { dir })
    }

    /// All sessions for `cwd`, most recently active first. Corrupt files are skipped.
    pub fn list(&self, cwd: &str) -> Vec<SessionInfo> {
        let mut out = Vec::new();
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return out;
        };
        for e in entries.flatten() {
            let path = e.path();
            if path.extension().and_then(|s| s.to_str()) != Some("jsonl") {
                continue;
            }
            match Session::load(&path) {
                Ok((meta, msgs)) if meta.cwd == cwd => {
                    let updated_ms = e
                        .metadata()
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_millis() as u64)
                        .unwrap_or(meta.created_ms);
                    out.push(SessionInfo {
                        title: derive_title(&msgs),
                        msg_count: msgs.len(),
                        meta,
                        updated_ms,
                    });
                }
                Ok(_) => {} // different cwd
                Err(e) => {
                    tracing::warn!(file = %path.display(), "skipping unreadable session: {e:#}")
                }
            }
        }
        out.sort_by_key(|i| std::cmp::Reverse(i.updated_ms));
        out
    }

    /// Delete a session file (and its lock) by id.
    pub fn delete(&self, id: &str) -> Result<()> {
        let path = self.dir.join(format!("{id}.jsonl"));
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(anyhow::anyhow!("no session with id {id}"));
            }
            Err(e) => return Err(e.into()),
        }
        let _ = std::fs::remove_file(self.dir.join(format!("{id}.lock")));
        Ok(())
    }

    /// A store rooted at an arbitrary directory — tests only, so they never touch the real state dir.
    #[cfg(test)]
    pub(crate) fn at(dir: PathBuf) -> Store {
        std::fs::create_dir_all(&dir).ok();
        Store { dir }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }
}

impl Session {
    /// Create a new session file (meta line only) and take its lock.
    pub fn create(dir: &Path, cwd: &str, model: String) -> io::Result<Session> {
        let id = new_id();
        let meta = SessionMeta {
            id: id.clone(),
            created_ms: now_ms(),
            cwd: cwd.to_string(),
            model,
        };
        let path = dir.join(format!("{id}.jsonl"));
        let line = json!({ "v": 1, "t": "meta", "id": meta.id, "created_ms": meta.created_ms, "cwd": meta.cwd, "model": meta.model });
        std::fs::write(&path, format!("{line}\n"))?;
        let s = Session {
            path: path.clone(),
            lock_path: dir.join(format!("{id}.lock")),
            meta,
            count: 0,
        };
        s.write_lock();
        Ok(s)
    }

    /// Wrap an already-loaded session file for writing (the caller takes the lock).
    pub fn from_loaded(dir: &Path, path: &Path, meta: SessionMeta, count: usize) -> Self {
        let id = meta.id.clone();
        Self {
            path: path.to_path_buf(),
            lock_path: dir.join(format!("{id}.lock")),
            meta,
            count,
        }
    }

    /// Load a session file. A malformed final line (torn write) is dropped; any other
    /// parse failure is an error.
    pub fn load(path: &Path) -> Result<(SessionMeta, Vec<Value>)> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading session {}", path.display()))?;
        let mut lines = text.lines();
        let meta_line = lines.next().context("session file is empty")?;
        let meta: Value = serde_json::from_str(meta_line).context("bad meta line")?;
        if meta.get("t").and_then(Value::as_str) != Some("meta") {
            anyhow::bail!("not a session file (no meta line): {}", path.display());
        }
        let meta = SessionMeta {
            id: meta
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            created_ms: meta.get("created_ms").and_then(Value::as_u64).unwrap_or(0),
            cwd: meta
                .get("cwd")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            model: meta
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        };

        let rest: Vec<&str> = lines.collect();
        let mut msgs = Vec::new();
        for (i, l) in rest.iter().enumerate() {
            if l.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<Value>(l) {
                Ok(v) => {
                    if v.get("t").and_then(Value::as_str) == Some("msg") {
                        if let Some(m) = v.get("m") {
                            msgs.push(m.clone());
                        }
                    }
                }
                Err(_) if i + 1 == rest.len() => {
                    // Torn final line from a crash mid-write: drop it, keep the rest.
                    tracing::warn!(file = %path.display(), "dropping torn final session line");
                }
                Err(e) => anyhow::bail!("corrupt session line {}: {e}", i + 2),
            }
        }
        Ok((meta, msgs))
    }

    /// Re-sync the file to exactly mirror `history`: append the new tail, or rewrite
    /// atomically when it shrank (turn rollback). No-op when already in sync.
    pub fn sync(&mut self, history: &[Value]) -> Result<()> {
        let n = history.len();
        if n == self.count {
            return Ok(());
        }
        if n > self.count {
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&self.path)
                .with_context(|| format!("opening session {}", self.path.display()))?;
            for m in &history[self.count..] {
                let v = json!({ "v": 1, "t": "msg", "m": m });
                writeln!(f, "{v}")?;
            }
            f.flush()?;
        } else {
            // Rollback: rewrite the whole file atomically (tmp + rename).
            let tmp = self.path.with_extension("jsonl.tmp");
            {
                let mut f = std::fs::File::create(&tmp)?;
                let meta = self.meta_line();
                writeln!(f, "{meta}")?;
                for m in history {
                    let v = json!({ "v": 1, "t": "msg", "m": m });
                    writeln!(f, "{v}")?;
                }
                f.flush()?;
            }
            std::fs::rename(&tmp, &self.path)
                .with_context(|| format!("replacing session {}", self.path.display()))?;
        }
        self.count = n;
        Ok(())
    }

    /// Take the pid lock for this session. Returns false when another *live* process
    /// holds it (stale locks from crashes are reclaimed). Re-entrant: a lock we already
    /// hold is ours to keep.
    pub fn try_lock(&self) -> bool {
        if let Ok(s) = std::fs::read_to_string(&self.lock_path) {
            if let Ok(pid) = s.trim().parse::<i32>() {
                if pid == std::process::id() as i32 {
                    return true; // already ours
                }
                if pid_alive(pid) {
                    return false;
                }
            }
        }
        self.write_lock();
        true
    }

    /// Release the lock (best effort).
    pub fn release_lock(&self) {
        let _ = std::fs::remove_file(&self.lock_path);
    }

    fn write_lock(&self) {
        let _ = std::fs::write(&self.lock_path, std::process::id().to_string());
    }

    fn meta_line(&self) -> Value {
        json!({ "v": 1, "t": "meta", "id": self.meta.id, "created_ms": self.meta.created_ms, "cwd": self.meta.cwd, "model": self.meta.model })
    }
}

/// Title for listings: first non-empty line of the first user message, truncated. Multimodal
/// (image-carrying) messages contribute their text part via [`crate::agent::content_text`].
fn derive_title(msgs: &[Value]) -> String {
    let Some(m) = msgs
        .iter()
        .find(|m| m.get("role").and_then(Value::as_str) == Some("user"))
    else {
        return "(empty)".into();
    };
    let text = crate::agent::content_text(m);
    let line = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    truncate_chars(line, 60)
}

/// Truncates to `max` chars, appending an ellipsis when cut.
pub fn truncate_chars(s: &str, max: usize) -> String {
    let mut out = s.chars().take(max).collect::<String>();
    if s.chars().count() > max {
        out.push('…');
    }
    out
}

/// Milliseconds since the Unix epoch (0 when the clock is before it — not in practice).
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// New session id: `<millis>-<nanos^pid-hex>` — sortable, collision-proof in practice.
fn new_id() -> String {
    let d = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    format!(
        "{}-{:06x}",
        d.as_millis(),
        d.subsec_nanos() ^ std::process::id()
    )
}

/// Relative age for display: "just now", "5m ago", "3h ago", "12d ago".
pub fn format_age(updated_ms: u64, now_ms: u64) -> String {
    let s = now_ms.saturating_sub(updated_ms) / 1000;
    if s < 60 {
        "just now".into()
    } else if s < 3600 {
        format!("{}m ago", s / 60)
    } else if s < 86400 {
        format!("{}h ago", s / 3600)
    } else {
        format!("{}d ago", s / 86400)
    }
}

/// Is `pid` a live process? Linux: `/proc/<pid>` exists. Elsewhere: assume stale, so a
/// crashed lock never blocks resume (the cost is two instances *could* interleave on
/// non-Linux — acceptable; the primary platform here is Linux).
fn pid_alive(pid: i32) -> bool {
    #[cfg(target_os = "linux")]
    {
        std::path::Path::new("/proc").join(pid.to_string()).exists()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        false
    }
}

/// Format ms-since-epoch as `YYYY-MM-DDTHH:MMZ` (UTC). Calendar math is Hinnant's
/// civil-from-days algorithm; see tests.
pub fn format_utc_ms(ms: u64) -> String {
    let secs = (ms / 1000) as i64;
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    let (y, mo, d) = civil_from_days(days);
    format!(
        "{y:04}-{mo:02}-{d:02}T{:02}:{:02}Z",
        rem / 3600,
        (rem % 3600) / 60
    )
}

/// Howard Hinnant's `civil_from_days`: days since 1970-01-01 → (year, month 1-12, day).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365; // [0, 399]
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("re-session-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn user_msg(s: &str) -> Value {
        json!({ "role": "user", "content": s })
    }

    #[test]
    fn create_sync_append_and_reload() {
        let dir = tmp_dir("append");
        let mut s = Session::create(&dir, "/w", "model-a".into()).unwrap();
        assert_eq!(s.count, 0);
        s.sync(&[user_msg("hello")]).unwrap();
        s.sync(&[user_msg("hello"), user_msg("again")]).unwrap();
        // No-op when unchanged.
        s.sync(&[user_msg("hello"), user_msg("again")]).unwrap();

        let (meta, msgs) = Session::load(s.path_for_test()).unwrap();
        assert_eq!(meta.cwd, "/w");
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[1]["content"], "again");
    }

    #[test]
    fn sync_shrink_rewrites_without_stale_tail() {
        let dir = tmp_dir("shrink");
        let mut s = Session::create(&dir, "/w", "".into()).unwrap();
        s.sync(&[user_msg("a"), user_msg("b"), user_msg("c")])
            .unwrap();
        // A cancelled turn rolls history back to one message.
        s.sync(&[user_msg("a")]).unwrap();

        let (_, msgs) = Session::load(s.path_for_test()).unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0]["content"], "a");
    }

    #[test]
    fn torn_final_line_is_dropped() {
        let dir = tmp_dir("torn");
        let mut s = Session::create(&dir, "/w", "".into()).unwrap();
        s.sync(&[user_msg("keep")]).unwrap();
        // Simulate a crash mid-write of the next line.
        use std::io::Write as _;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(s.path_for_test())
            .unwrap();
        f.write_all(br#"{"v":1,"t":"msg","m":{"role":"user","conte"#)
            .unwrap();

        let (_, msgs) = Session::load(s.path_for_test()).unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0]["content"], "keep");
    }

    #[test]
    fn list_filters_cwd_and_sorts_desc() {
        let dir = tmp_dir("list");
        let mut a = Session::create(&dir, "/proj/a", "".into()).unwrap();
        a.sync(&[user_msg("alpha")]).unwrap();
        let mut b = Session::create(&dir, "/proj/b", "".into()).unwrap();
        b.sync(&[user_msg("beta")]).unwrap();

        let list_a = Store { dir: dir.clone() }.list("/proj/a");
        assert_eq!(list_a.len(), 1);
        assert_eq!(list_a[0].title, "alpha");
        assert_eq!(list_a[0].msg_count, 1);

        // Deleting removes the file and its lock.
        let id = a.meta.id.clone();
        Store { dir: dir.clone() }.delete(&id).unwrap();
        assert!(Store { dir }.list("/proj/a").is_empty());
    }

    #[test]
    fn lock_blocks_live_pid_and_reclaims_stale() {
        let dir = tmp_dir("lock");
        let s = Session::create(&dir, "/w", "".into()).unwrap();
        assert!(s.try_lock()); // our own pid — still "ours"
        // A stale (dead) pid is reclaimed.
        std::fs::write(s.lock_path_for_test(), "999999").unwrap();
        assert!(!pid_alive(999999));
        assert!(s.try_lock());
    }

    #[test]
    fn format_age_buckets() {
        let now = 30 * 86_400_000u64; // 30 days in ms — big enough for all subtractions below
        assert_eq!(format_age(now - 30_000, now), "just now");
        assert_eq!(format_age(now - 5 * 60_000, now), "5m ago");
        assert_eq!(format_age(now - 3 * 3_600_000, now), "3h ago");
        assert_eq!(format_age(now - 12 * 86_400_000, now), "12d ago");
    }

    #[test]
    fn utc_formatting_anchors() {
        assert_eq!(format_utc_ms(0), "1970-01-01T00:00Z");
        // Anchors verified with `date -u`.
        assert_eq!(format_utc_ms(1_749_990_840_000), "2025-06-15T12:34Z");
        assert_eq!(format_utc_ms(86_340_000), "1970-01-01T23:59Z");
    }

    #[test]
    fn derive_title_takes_first_user_line() {
        let msgs = vec![
            json!({"role":"assistant","content":"hi"}),
            user_msg("  \nfix the login bug\nmore"),
        ];
        assert_eq!(derive_title(&msgs), "fix the login bug");
        assert_eq!(derive_title(&[]), "(empty)");
    }

    // Test-only accessors (fields are private).
    impl Session {
        fn path_for_test(&self) -> &Path {
            &self.path
        }
        fn lock_path_for_test(&self) -> &Path {
            &self.lock_path
        }
    }
}
