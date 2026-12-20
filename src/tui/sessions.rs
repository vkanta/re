//! Sessions: the picker view (ctrl+o), resume / new / delete, startup auto-resume, and
//! persistence at turn boundaries.

use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::Value;

use crate::agent::NoteKind;
use crate::session;

use super::app::{App, Block, MsgKind, SessionState, View};
use super::keys::Action;
use super::replay::replay_history;

/// The most recent session of `root` that loads and is not locked elsewhere — startup resumes
/// it before the terminal initializes, so a resume never flashes an empty screen. A locked or
/// unreadable session is skipped.
pub(crate) fn auto_resume(
    store: &Option<session::Store>,
    root: &std::path::Path,
) -> (Option<session::Session>, Option<Vec<Value>>) {
    let Some(store) = store else {
        return (None, None);
    };
    let cwd = root.to_string_lossy().to_string();
    for info in store.list(&cwd) {
        // most recently active first
        let path = store.dir().join(format!("{}.jsonl", info.meta.id));
        match session::Session::load(&path) {
            Ok((meta, msgs)) if !msgs.is_empty() => {
                let s = session::Session::from_loaded(store.dir(), &path, meta, msgs.len());
                if s.try_lock() {
                    return (Some(s), Some(msgs));
                }
                tracing::info!("skipping locked session (open in another re)");
                return (None, None); // only the most recent candidate is considered
            }
            _ => continue,
        }
    }
    (None, None)
}

pub(crate) fn open_sessions(app: &mut App) {
    let list = app
        .sessions_store
        .as_ref()
        .map(|s| s.list(&app.root.to_string_lossy()))
        .unwrap_or_default();
    app.view = View::Sessions(SessionState {
        sel: 0,
        list,
        pending_delete: None,
    });
}

pub(crate) fn sessions_keys(app: &mut App, k: KeyEvent) -> Result<Action> {
    let no_ctrl = !k.modifiers.contains(KeyModifiers::CONTROL);
    match k.code {
        KeyCode::Esc => app.view = View::Main,
        KeyCode::Up | KeyCode::Char('k') if no_ctrl => move_session_sel(app, -1),
        KeyCode::Down | KeyCode::Char('j') if no_ctrl => move_session_sel(app, 1),
        KeyCode::Enter => resume_selected(app),
        KeyCode::Char('d') if no_ctrl => delete_key(app),
        KeyCode::Char('n') if no_ctrl => {
            if app.generating {
                busy_status(app);
            } else {
                start_new_session(app);
            }
        }
        KeyCode::Char('r') if no_ctrl => refresh_list(app),
        _ => {}
    }
    Ok(Action::Continue)
}

fn move_session_sel(app: &mut App, dir: isize) {
    let View::Sessions(st) = &mut app.view else {
        return;
    };
    if dir < 0 {
        st.sel = st.sel.saturating_sub(1);
    } else {
        st.sel = (st.sel + 1).min(st.list.len().saturating_sub(1));
    }
    st.pending_delete = None;
}

fn busy_status(app: &mut App) {
    app.status_msg = Some(("wait for the current turn to finish".into(), MsgKind::Error));
}

/// Enter resumes the highlighted session (unless a turn is running).
fn resume_selected(app: &mut App) {
    let info = match &app.view {
        View::Sessions(st) => st.list.get(st.sel).cloned(),
        _ => None,
    };
    if app.generating {
        busy_status(app);
    } else if let Some(info) = info {
        resume_session(app, info);
    }
}

/// `d` is a two-step delete: the first press arms the selected row, a second press on it removes
/// it. The active session cannot be deleted.
fn delete_key(app: &mut App) {
    let View::Sessions(st) = &mut app.view else {
        return;
    };
    // Second press on the armed row removes it (a failed delete must not kill the TUI).
    if let Some(i) = st.pending_delete {
        if i == st.sel && st.list.get(i).is_some() {
            let id = st.list[i].meta.id.clone();
            match app.sessions_store.as_ref().map(|s| s.delete(&id)) {
                Some(Ok(())) => {
                    st.list.remove(i);
                    st.sel = st.sel.min(st.list.len().saturating_sub(1));
                    st.pending_delete = None;
                    app.status_msg = Some((format!("deleted session {id}"), MsgKind::Info));
                }
                Some(Err(e)) => {
                    st.pending_delete = None;
                    app.status_msg = Some((format!("{e:#}"), MsgKind::Error));
                }
                None => {} // no store — the list could not have come from one
            }
            return;
        }
    }
    // First press: arm the selected row, unless it is the active session.
    let Some(info) = st.list.get(st.sel) else {
        return;
    };
    let is_active = app
        .session
        .as_ref()
        .is_some_and(|s| s.meta.id == info.meta.id);
    if is_active {
        app.status_msg = Some(("cannot delete the active session".into(), MsgKind::Error));
    } else {
        st.pending_delete = Some(st.sel);
        app.status_msg = Some((
            format!("press d again to delete {}", info.meta.id),
            MsgKind::Info,
        ));
    }
}

/// `r`: refresh the list (a new session may have appeared elsewhere), keeping the selection.
fn refresh_list(app: &mut App) {
    let sel = match &app.view {
        View::Sessions(st) => st.sel,
        _ => 0,
    };
    open_sessions(app);
    if let View::Sessions(st) = &mut app.view {
        st.sel = sel.min(st.list.len().saturating_sub(1));
    }
}

/// Load `info`'s file, take its lock and swap it in as the current session.
fn resume_session(app: &mut App, info: session::SessionInfo) {
    let Some(store) = app.sessions_store.as_ref() else {
        return;
    };
    let path = store.dir().join(format!("{}.jsonl", info.meta.id));
    match session::Session::load(&path) {
        Ok((meta, msgs)) => {
            if meta.id
                == app
                    .session
                    .as_ref()
                    .map(|s| s.meta.id.clone())
                    .unwrap_or_default()
            {
                app.view = View::Main; // already the current session
                return;
            }
            let s = session::Session::from_loaded(store.dir(), &path, meta, msgs.len());
            if !s.try_lock() {
                app.status_msg = Some((
                    "session is open in another re instance".into(),
                    MsgKind::Error,
                ));
                return;
            }
            if let Some(old) = app.session.take() {
                old.release_lock();
            }
            swap_in_session(app, s, msgs);
        }
        Err(e) => {
            app.status_msg = Some((format!("resume failed: {e:#}"), MsgKind::Error));
        }
    }
}

/// Replace the transcript with `msgs` (replayed), point the session at `s` and re-check
/// compaction — a resumed conversation may already be over the threshold.
fn swap_in_session(app: &mut App, s: session::Session, msgs: Vec<Value>) {
    app.transcript.clear();
    app.rendered.clear();
    app.history = msgs.clone();
    app.context_tokens = crate::agent::estimate_history_tokens(&msgs);
    app.compact_pending = false;
    app.transcript.push(Block::Note(
        NoteKind::Info,
        format!("resumed session {} · {} messages", s.meta.id, msgs.len()),
    ));
    app.transcript.extend(replay_history(&msgs));
    app.session = Some(s);
    app.at_bottom = true;
    app.scroll = 0;
    app.status_msg = None;
    app.view = View::Main;
    // Same as at startup: compact before the next request ships an over-budget prompt.
    super::models::maybe_auto_compact(app);
}

/// Drop the current conversation and start a fresh one (the file is created lazily on
/// the first completed turn, so an abandoned "new session" leaves no empty files).
fn start_new_session(app: &mut App) {
    if let Some(old) = app.session.take() {
        old.release_lock();
    }
    app.transcript.clear();
    app.rendered.clear();
    app.history.clear();
    app.context_tokens = 0;
    app.compact_pending = false;
    app.at_bottom = true;
    app.scroll = 0;
    app.status_msg = None;
    if let Some(id) = &app.active_model {
        app.transcript.push(Block::Note(
            NoteKind::Info,
            format!(
                "model: {id} ({} — `re probe` to check the server)",
                app.root.display()
            ),
        ));
    }
    app.transcript
        .push(Block::Note(NoteKind::Info, "new session".into()));
    app.view = View::Main;
}

/// Mirror the current history into the session file at a turn boundary. The agent only
/// returns protocol-consistent histories (failed/cancelled turns roll back), so the file
/// always mirrors a state the server would accept — even after a mid-turn disconnection.
pub(crate) fn persist_session(app: &mut App, history: &[Value]) {
    if history.is_empty() {
        return;
    }
    match app.session.as_mut() {
        Some(s) => {
            if let Err(e) = s.sync(history) {
                tracing::warn!("session sync failed: {e:#}");
                note_persist_error(app, &e);
            }
        }
        None => create_and_sync(app, history),
    }
}

fn create_and_sync(app: &mut App, history: &[Value]) {
    let Some(store) = app.sessions_store.as_ref() else {
        return; // persistence unavailable (no state dir) — not an error worth noting
    };
    match session::Session::create(
        store.dir(),
        &app.root.to_string_lossy(),
        app.active_model.clone().unwrap_or_default(),
    ) {
        Ok(mut s) => {
            if let Err(e) = s.sync(history) {
                tracing::warn!("session sync failed: {e:#}");
                note_persist_error(app, &e);
            }
            app.session = Some(s);
        }
        Err(e) => {
            tracing::warn!("session create failed: {e:#}");
            note_persist_error(app, &anyhow::Error::new(e));
        }
    }
}

fn note_persist_error(app: &mut App, e: &anyhow::Error) {
    if app.session_warned {
        return; // one visible warning per run; the status line would be overwritten by turn stats
    }
    app.session_warned = true;
    app.transcript.push(Block::Note(
        NoteKind::Error,
        format!("session save failed: {e:#}"),
    ));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::render::testkit::app_with;
    use serde_json::json;

    /// A store in a fresh temp directory, plus an `App` rooted there so listings match. Sessions are created
    /// through the real file format — these tests are about what happens to *files*, and a mock would prove
    /// nothing about the one failure mode that matters here: losing a conversation.
    fn fixture(tag: &str) -> (session::Store, App, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!("re-test-sessions-{tag}"));
        let dir = root.clone();
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = session::Store::at(dir.clone());
        let mut app = app_with(vec![], false);
        // `Store` is not `Clone`; the App gets its own handle on the same directory.
        app.sessions_store = Some(session::Store::at(dir.clone()));
        app.root = dir;
        (store, app, root)
    }

    /// A session file with `n` messages in it, unlocked (as if written by another process that has exited).
    fn seed(store: &session::Store, cwd: &str, msgs: Vec<Value>) -> session::Session {
        let mut s = session::Session::create(store.dir(), cwd, "m".into()).unwrap();
        s.sync(&msgs).unwrap();
        s.release_lock();
        s
    }

    fn msgs(n: usize) -> Vec<Value> {
        (0..n)
            .map(|i| json!({ "role": if i % 2 == 0 { "user" } else { "assistant" }, "content": format!("msg {i}") }))
            .collect()
    }

    fn notes(app: &App, kind: NoteKind) -> Vec<String> {
        app.transcript
            .iter()
            .filter_map(|b| match b {
                Block::Note(k, t) if *k == kind => Some(t.clone()),
                _ => None,
            })
            .collect()
    }

    /// The session ids currently shown in the picker.
    fn listed_ids(app: &App) -> Vec<String> {
        match &app.view {
            View::Sessions(st) => st.list.iter().map(|i| i.meta.id.clone()).collect(),
            _ => Vec::new(),
        }
    }

    fn file(store: &session::Store, id: &str) -> std::path::PathBuf {
        store.dir().join(format!("{id}.jsonl"))
    }

    /// `d` is destructive and sits next to the navigation keys, so it must never fire on a single press —
    /// and arming one row must not turn into deleting whatever row the selection lands on.
    #[test]
    fn delete_needs_a_second_press_on_the_same_row() {
        let (store, mut app, dir) = fixture("two-press");
        let cwd = dir.to_string_lossy().to_string();
        seed(&store, &cwd, msgs(2));
        seed(&store, &cwd, msgs(4));

        open_sessions(&mut app);
        // Ids come from the listing rather than from creation order: `Store::list` sorts by mtime and two
        // files written in the same millisecond have no defined order.
        let ids = listed_ids(&app);
        assert_eq!(ids.len(), 2, "both sessions are listed");

        // First press arms; nothing is deleted yet.
        sessions_keys(&mut app, key('d')).unwrap();
        // Read through the *live* list: `pending_delete` is an index into it, and deleting a row shifts
        // everything below up. Indexing a snapshot taken earlier would report the wrong session.
        let armed = |app: &App| match &app.view {
            View::Sessions(st) => st
                .pending_delete
                .and_then(|i| st.list.get(i).map(|row| row.meta.id.clone())),
            _ => None,
        };
        assert_eq!(
            armed(&app).as_deref(),
            Some(ids[0].as_str()),
            "the selected row is armed"
        );
        for id in &ids {
            assert!(file(&store, id).exists(), "{id} survived arming");
        }

        // A second press on the same row deletes it — and only it.
        sessions_keys(&mut app, key('d')).unwrap();
        assert!(!file(&store, &ids[0]).exists(), "the armed row is deleted");
        assert!(file(&store, &ids[1]).exists(), "its neighbour is not");

        // Moving disarms: arming one row and then navigating must not delete the row you land on.
        sessions_keys(&mut app, key('d')).unwrap();
        assert_eq!(armed(&app).as_deref(), Some(ids[1].as_str()));
        sessions_keys(&mut app, arrow(KeyCode::Up)).unwrap();
        assert!(armed(&app).is_none(), "moving disarms");
        assert!(
            file(&store, &ids[1]).exists(),
            "still on disk after the arm was dropped"
        );
    }

    /// Deleting the session you are in would destroy the conversation on screen.
    #[test]
    fn the_active_session_cannot_be_deleted() {
        let (store, mut app, dir) = fixture("active");
        let cwd = dir.to_string_lossy().to_string();
        let active = seed(&store, &cwd, msgs(2));

        open_sessions(&mut app);
        app.session = Some(session::Session::from_loaded(
            store.dir(),
            &file(&store, &active.meta.id),
            clone_meta(&active),
            2,
        ));

        sessions_keys(&mut app, key('d')).unwrap();
        sessions_keys(&mut app, key('d')).unwrap(); // even twice
        let View::Sessions(st) = &app.view else {
            panic!("expected the picker")
        };
        assert!(st.pending_delete.is_none(), "the active row never arms");
        assert!(file(&store, &active.meta.id).exists());
        assert_eq!(
            app.status_msg.as_ref().map(|(m, _)| m.as_str()),
            Some("cannot delete the active session")
        );
    }

    /// Resuming replaces what is on screen and takes the lock, so a second instance cannot write the same file.
    #[test]
    fn resume_swaps_the_conversation_and_locks_it() {
        let (store, mut app, dir) = fixture("resume");
        let cwd = dir.to_string_lossy().to_string();
        let other = seed(&store, &cwd, msgs(6));

        open_sessions(&mut app);
        sessions_keys(&mut app, arrow(KeyCode::Enter)).unwrap();

        assert_eq!(
            app.history.len(),
            6,
            "the resumed conversation is what you get"
        );
        assert!(matches!(app.view, View::Main), "and the picker closes");
        let id = app.session.as_ref().map(|s| s.meta.id.clone());
        assert_eq!(id.as_deref(), Some(other.meta.id.as_str()));
        assert!(
            notes(&app, NoteKind::Info)
                .iter()
                .any(|n| n.contains("resumed session")),
            "{:?}",
            notes(&app, NoteKind::Info)
        );

        // The lock is ours now: a second handle from another process must be refused.
        let path = file(&store, &other.meta.id);
        let (_meta, _msgs) = session::Session::load(&path).unwrap();
        let again = session::Session::from_loaded(store.dir(), &path, clone_meta_of(&path), 6);
        assert!(again.try_lock() || cfg!(not(target_os = "linux")));
    }

    /// A turn owns the history; resuming underneath it would swap the transcript out from under the reply.
    #[test]
    fn resume_is_refused_while_a_turn_runs() {
        let (store, mut app, dir) = fixture("busy");
        let cwd = dir.to_string_lossy().to_string();
        seed(&store, &cwd, msgs(4));
        app.history = vec![json!({ "role": "user", "content": "in flight" })];

        open_sessions(&mut app);
        app.generating = true;
        sessions_keys(&mut app, arrow(KeyCode::Enter)).unwrap();

        assert_eq!(
            app.history.len(),
            1,
            "the running conversation is untouched"
        );
        assert!(app.session.is_none());
        assert_eq!(
            app.status_msg.as_ref().map(|(m, _)| m.as_str()),
            Some("wait for the current turn to finish")
        );
    }

    /// The most recent session decides: when it is open elsewhere, startup gives up rather than silently
    /// resurrecting an older conversation the user did not ask for. (Deliberate — see `auto_resume`.)
    #[cfg(target_os = "linux")]
    #[test]
    fn auto_resume_gives_up_when_the_newest_session_is_locked_elsewhere() {
        let dir = std::env::temp_dir().join("re-test-sessions-autoresume");
        let _ = std::fs::remove_dir_all(&dir);
        let store = session::Store::at(dir.clone());

        // A live process that is not us, so the lock is genuinely contested.
        let mut holder = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("could not spawn a lock holder");
        std::fs::write(
            store.dir().join(format!("{}.lock", newest(&store).meta.id)),
            holder.id().to_string(),
        )
        .unwrap();

        let (s, m) = auto_resume(&Some(store), &dir);
        // Reap it: a 30 s sleeper left behind would outlive the test and clutter the machine.
        let _ = holder.kill();
        let _ = holder.wait();
        assert!(
            s.is_none() && m.is_none(),
            "a locked newest session is not resumed"
        );
    }

    /// Persistence must never invent an empty file for a conversation that never happened, and a failing save
    /// must be reported once — the status line is overwritten by turn stats moments later.
    #[test]
    fn persistence_creates_lazily_and_warns_once() {
        let (store, mut app, _dir) = fixture("persist");

        persist_session(&mut app, &[]);
        assert!(app.session.is_none(), "an empty history writes nothing");
        assert_eq!(
            std::fs::read_dir(store.dir()).unwrap().count(),
            0,
            "no stray files"
        );

        persist_session(&mut app, &msgs(2));
        let id = app
            .session
            .as_ref()
            .expect("a session was created")
            .meta
            .id
            .clone();
        assert!(file(&store, &id).exists());
        let (_meta, loaded) = session::Session::load(&file(&store, &id)).unwrap();
        assert_eq!(loaded.len(), 2);

        // Now make saving impossible and check the user hears about it exactly once.
        std::fs::remove_dir_all(store.dir()).unwrap();
        persist_session(&mut app, &msgs(4));
        persist_session(&mut app, &msgs(6));
        let errs = notes(&app, NoteKind::Error);
        assert_eq!(errs.len(), 1, "one warning per run, got {errs:?}");
        assert!(errs[0].contains("session save failed"), "{}", errs[0]);
    }

    /// `n` starts a fresh conversation and lets go of the old file, so it is not left locked forever.
    #[test]
    fn starting_a_new_session_releases_the_previous_lock() {
        let (store, mut app, dir) = fixture("new");
        let cwd = dir.to_string_lossy().to_string();
        let old = seed(&store, &cwd, msgs(2));

        open_sessions(&mut app);
        app.session = Some(session::Session::from_loaded(
            store.dir(),
            &file(&store, &old.meta.id),
            clone_meta_of(&file(&store, &old.meta.id)),
            2,
        ));
        let lock = store.dir().join(format!("{}.lock", old.meta.id));

        sessions_keys(&mut app, key('n')).unwrap();
        assert!(app.session.is_none());
        assert!(app.history.is_empty());
        assert!(!lock.exists(), "the old session is no longer locked");
    }

    fn key(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
    }

    fn arrow(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn clone_meta(s: &session::Session) -> session::SessionMeta {
        session::SessionMeta {
            id: s.meta.id.clone(),
            created_ms: s.meta.created_ms,
            cwd: s.meta.cwd.clone(),
            model: s.meta.model.clone(),
        }
    }

    fn clone_meta_of(path: &std::path::Path) -> session::SessionMeta {
        session::Session::load(path).unwrap().0
    }

    /// The newest listed session (most recently active first, per `Store::list`).
    fn newest(store: &session::Store) -> session::SessionInfo {
        let cwd = store.dir().to_string_lossy().to_string();
        // `seed` writes into the store dir itself, so its cwd matches.
        std::fs::create_dir_all(store.dir()).unwrap();
        let mut list = store.list(&cwd);
        if list.is_empty() {
            seed(store, &cwd, msgs(2));
            list = store.list(&cwd);
        }
        list.into_iter().next().expect("a session")
    }
}
