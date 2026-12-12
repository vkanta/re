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
    app.block_heights.clear();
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
    app.block_heights.clear();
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
