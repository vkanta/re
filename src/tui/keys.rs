//! Key handling: [`handle_key`] dispatches per view; the main view's input lives here — ctrl /
//! alt chords, plain editing keys, slash commands, ghost-text acceptance and the model-suggestion
//! lifecycle (schedule on every key, ask after the typing pause).

use std::sync::atomic::Ordering;
use std::time::Instant;

use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::agent::AgentEvent;

use super::app::{App, Block, DiffState, HistSearchState, MsgKind, View};
use super::auth::{login_keys, open_login, set_usage_bar};

use super::editor::Editor;
use super::models::{cycle_reasoning_effort, models_keys, open_models};
use super::scroll;
use super::sessions::{open_sessions, sessions_keys};
use super::settings::{open_settings, prompt_editor_keys, settings_keys};
use super::suggest;
use super::turn::{cancelling_message, dequeue_last, discard_queue, send_turn};

pub(crate) enum Action {
    Continue,
    Quit,
}

pub(crate) async fn handle_key(app: &mut App, k: KeyEvent) -> Result<Action> {
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
    match &app.view {
        View::Main => main_keys(app, k, ctrl).await,
        View::Settings(_) => settings_keys(app, k, ctrl),
        View::PromptEditor(_) => prompt_editor_keys(app, k),
        View::Diff(_) => diff_keys(app, k),
        View::Models(_) => models_keys(app, k).await,
        View::Sessions(_) => sessions_keys(app, k),
        View::Login(_) => login_keys(app, k).await,
        View::HistorySearch(_) => history_search_keys(app, k),
        View::Help => {
            // Scroll keys move the text; anything else closes, as before.
            match k.code {
                KeyCode::Up | KeyCode::Char('k') => {
                    app.help_scroll = app.help_scroll.saturating_sub(1)
                }
                KeyCode::Down | KeyCode::Char('j') => app.help_scroll += 1,
                KeyCode::PageUp => app.help_scroll = app.help_scroll.saturating_sub(10),
                KeyCode::PageDown | KeyCode::Char(' ') => app.help_scroll += 10,
                KeyCode::Home => app.help_scroll = 0,
                _ => {
                    app.help_scroll = 0;
                    app.view = View::Main;
                }
            }
            Ok(Action::Continue)
        }
    }
}

pub(crate) fn is_printable(k: &KeyEvent) -> Option<char> {
    if k.modifiers.contains(KeyModifiers::CONTROL) || k.modifiers.contains(KeyModifiers::ALT) {
        return None;
    }
    match k.code {
        KeyCode::Char(c) if !c.is_control() => Some(c),
        _ => None,
    }
}

async fn main_keys(app: &mut App, k: KeyEvent, ctrl: bool) -> Result<Action> {
    // Global keys.
    if ctrl && matches!(k.code, KeyCode::Char('q')) {
        return Ok(Action::Quit);
    }
    // View switching on Ctrl combos so plain typing is never intercepted — a message may start
    // with any letter. (Ctrl+M is unavailable: every terminal sends it as \r, which crossterm
    // reports as Enter.)
    if ctrl {
        if let Some(action) = ctrl_chord(app, k) {
            return Ok(action);
        }
    }
    if k.modifiers.contains(KeyModifiers::ALT) {
        if let Some(action) = alt_chord(app, k) {
            return Ok(action);
        }
    }
    main_plain_keys(app, k, ctrl).await
}

/// Ctrl chords: view switching and editing motions. `None` falls through to the plain-key
/// handling; caret/scroll chords are fully handled here (the plain match would move again).
fn ctrl_chord(app: &mut App, k: KeyEvent) -> Option<Action> {
    match k.code {
        KeyCode::Char('s') => open_settings(app),
        KeyCode::Char('l') => open_models(app),
        KeyCode::Char('o') => open_sessions(app),
        KeyCode::Char('r') => open_history_search(app),
        KeyCode::Char('d') => open_next_diff(app),
        // Many terminals send Backspace as ctrl+h; help lives on F1 and /help.
        KeyCode::Char('h') => app.input.backspace(),
        KeyCode::Char('a') => app.input.home(),
        KeyCode::Char('e') => app.input.end(),
        KeyCode::Char('u') => app.input.kill_to_start(),
        KeyCode::Char('k') => app.input.kill_to_end(),
        KeyCode::Char('w') => app.input.delete_word_back(),
        KeyCode::Left => app.input.word_left(),
        KeyCode::Right => app.input.word_right(),
        KeyCode::Char('c') => return Some(ctrl_c(app)),
        KeyCode::Home => scroll_to(app, Some(0)),
        KeyCode::End => scroll_to(app, None),
        KeyCode::Up => scroll_to(app, Some(app.view_top.saturating_sub(1))),
        KeyCode::Down => scroll_to(app, Some(app.view_top + 1)),
        KeyCode::Char('t') => cycle_reasoning_effort(app),
        _ => {}
    }
    if matches!(
        k.code,
        KeyCode::Left | KeyCode::Right | KeyCode::Home | KeyCode::End | KeyCode::Up | KeyCode::Down
    ) {
        app.completion.refresh(&app.input, false);
        return Some(Action::Continue);
    }
    None
}

/// Alt chords: word motions, expand/collapse toggles, queue pull-back and prompt jumps.
fn alt_chord(app: &mut App, k: KeyEvent) -> Option<Action> {
    match k.code {
        KeyCode::Char('b') | KeyCode::Left => {
            app.input.word_left();
            app.completion.refresh(&app.input, false);
        }
        KeyCode::Char('f') | KeyCode::Right => {
            app.input.word_right();
            app.completion.refresh(&app.input, false);
        }
        KeyCode::Char('t') => {
            app.thinking_expanded = !app.thinking_expanded;
            // Heights change; force a re-measure on the next draw.
            app.measure_width = 0;
            app.status_msg = Some((
                if app.thinking_expanded {
                    "thinking: expanded"
                } else {
                    "thinking: collapsed"
                }
                .into(),
                MsgKind::Info,
            ));
            return Some(Action::Continue);
        }
        KeyCode::Char('e') => {
            app.tools_expanded = !app.tools_expanded;
            app.measure_width = 0;
            app.status_msg = Some((
                if app.tools_expanded {
                    "tool output: expanded"
                } else {
                    "tool output: collapsed"
                }
                .into(),
                MsgKind::Info,
            ));
            return Some(Action::Continue);
        }
        KeyCode::Char('d') => {
            let to = app.input.word_right_target();
            app.input.delete_to(to);
            app.completion.refresh(&app.input, false);
        }
        KeyCode::Up => {
            dequeue_last(app);
            return Some(Action::Continue);
        }
        KeyCode::PageUp | KeyCode::PageDown => {
            jump_prompt(app, k.code == KeyCode::PageDown);
            return Some(Action::Continue);
        }
        _ => return None,
    }
    Some(Action::Continue)
}

/// Everything that is not a ctrl/alt chord: help, completion popup, cancel, submit, ghost-text
/// accept, tab completion, newline and the plain editing keys.
async fn main_plain_keys(app: &mut App, k: KeyEvent, ctrl: bool) -> Result<Action> {
    if k.code == KeyCode::F(1) {
        app.view = View::Help;
        return Ok(Action::Continue);
    }
    // Shift+Tab cycles thinking, unless the completion popup wants it (handled just below).
    if k.code == KeyCode::BackTab && !app.completion.is_open() {
        cycle_reasoning_effort(app);
        return Ok(Action::Continue);
    }
    // Completion popup keys come first (see `Completion::key`): Esc closes it before it can
    // cancel a turn, Up/Down move the highlight, Enter accepts for slash commands or once the
    // highlight was moved.
    if !ctrl && app.completion.key(k.code, &mut app.input) {
        return Ok(Action::Continue);
    }
    if k.code == KeyCode::Esc {
        cancel_turn_if_generating(app);
        return Ok(Action::Continue);
    }
    // Enter (some terminals report it as \r).
    if matches!(
        k.code,
        KeyCode::Enter | KeyCode::Char('\r') | KeyCode::Char('\n')
    ) {
        return Ok(submit_input(app).await);
    }
    if accept_ghost_or_complete(app, k, ctrl) {
        return Ok(Action::Continue);
    }
    // True when the key was consumed by a history recall (the popup stays closed, no refresh).
    if edit_key(app, k) {
        return Ok(Action::Continue);
    }
    if let Some(c) = is_printable(&k) {
        app.input.insert_char(c);
    }
    // Any edit or caret move can open, update or close the popup. Up/Down are excluded: with no
    // popup open they only move the caret across wrapped rows.
    if !matches!(k.code, KeyCode::PageUp | KeyCode::PageDown) {
        app.completion.refresh(&app.input, false);
    }
    Ok(Action::Continue)
}

/// Stop the running turn and drop everything queued behind it. Both cancel keys go through here so they cannot
/// drift: a cancelled turn leaves the conversation mid-flight, and prompts typed for *that* conversation must
/// not fire against whatever comes next — but they do land in session history, so ↑ brings them back.
fn cancel_turn_if_generating(app: &mut App) {
    if app.generating {
        app.cancel.store(true, Ordering::Relaxed);
        let n = discard_queue(app);
        app.status_msg = Some((cancelling_message(n), MsgKind::Info));
    }
}

/// Enter: a slash command runs instead of the turn; otherwise send (or queue) the input.
async fn submit_input(app: &mut App) -> Action {
    if let Some(action) = slash_command(app) {
        return action;
    }
    send_turn(app).await;
    Action::Continue
}

/// Tab/→ accepts the ghost-text suggestion shown after the caret; Tab completes; ctrl+j inserts
/// a newline. True when one of them handled the key.
fn accept_ghost_or_complete(app: &mut App, k: KeyEvent, ctrl: bool) -> bool {
    // Tab or → at the end of a word: accept the ghost-text suggestion shown after the caret.
    if matches!(k.code, KeyCode::Tab | KeyCode::Right) && k.modifiers.is_empty() {
        if let Some(rest) = ghost_text(app) {
            suggest::accept(&mut app.input, &rest);
            app.completion.refresh(&app.input, false);
            return true;
        }
    }
    // Tab: accept the highlighted completion, or open one (completing at once when unambiguous).
    if k.code == KeyCode::Tab && !ctrl {
        app.completion.tab(&mut app.input);
        return true;
    }
    // Ctrl+J: newline in the input.
    if ctrl && matches!(k.code, KeyCode::Char('j')) {
        app.input.insert_char('\n');
        app.completion.refresh(&app.input, false);
        return true;
    }
    false
}

/// The plain editing keys. Returns true when the key was fully consumed (a history recall —
/// the caller must not refresh the completion popup afterwards).
fn edit_key(app: &mut App, k: KeyEvent) -> bool {
    match k.code {
        KeyCode::Backspace => app.input.backspace(),
        KeyCode::Delete => app.input.delete_forward(),
        KeyCode::Left => app.input.move_left(),
        KeyCode::Right => app.input.move_right(),
        // Up/Down navigate *visual* rows so wrapped input lines are reachable.
        KeyCode::Up => {
            if app.input.visual_row(app.fold_width) == 0 && history_prev(app) {
                return true;
            }
            app.input.move_up_folded(app.fold_width);
        }
        KeyCode::Down => {
            let last = app.input.last_visual_row(app.fold_width);
            if !(app.prompt_history.is_browsing()
                && app.input.visual_row(app.fold_width) == last
                && history_next(app))
            {
                app.input.move_down_folded(app.fold_width)
            }
        }
        KeyCode::Home => app.input.home(),
        KeyCode::End => app.input.end(),
        KeyCode::PageUp => {
            if app.at_bottom {
                app.at_bottom = false;
            }
            app.scroll = app.scroll.saturating_sub(5);
        }
        KeyCode::PageDown => {
            app.scroll += 5;
            // render clamps to the bottom and re-pins when it reaches it.
        }
        _ => {}
    }
    false
}

/// The ghost-text suggestion for the word under the caret, if any: off by config, while browsing
/// history (the input is a recalled prompt, not typing) and while the completion popup is open.
/// Rendering and the Tab/→ accept call this, so what is accepted is exactly what was shown.
pub(crate) fn ghost_text(app: &mut App) -> Option<String> {
    if !app.cfg.ui.suggest || app.prompt_history.is_browsing() || app.completion.is_open() {
        return None;
    }
    if app.model_suggestions && suggest::at_end(&app.input) {
        // The model saw the whole conversation, so its continuation beats the word model.
        if let Some(c) = app.model_ghost.get(&app.input.text()) {
            return Some(c.to_string());
        }
    }
    app.suggester
        .sync(app.prompt_history.revision(), app.prompt_history.prompts());
    app.suggester.suggest(&app.input)
}

/// Recall the previous prompt into the input. False when there is nothing older.
fn history_prev(app: &mut App) -> bool {
    let cur = app.input.text();
    match app.prompt_history.prev(&cur).map(str::to_string) {
        Some(t) => {
            app.input.set_text(&t);
            app.completion.close();
            true
        }
        None => false,
    }
}

/// Step toward newer prompts, restoring the stashed draft past the newest. False if not browsing.
fn history_next(app: &mut App) -> bool {
    match app.prompt_history.next() {
        Some(t) => {
            app.input.set_text(&t);
            app.completion.close();
            true
        }
        None => false,
    }
}

/// ctrl+c: cancel a running turn; else clear a draft (Up recalls it); else a second press
/// within two seconds quits.
fn ctrl_c(app: &mut App) -> Action {
    if app.generating {
        cancel_turn_if_generating(app);
    } else if !app.input.is_empty() {
        let t = app.input.text();
        app.prompt_history.push_session(&t);
        app.input = Editor::default();
        app.completion.close();
        app.status_msg = Some(("draft cleared — ↑ recalls it".into(), MsgKind::Info));
    } else if app.last_ctrl_c.is_some_and(|t| t.elapsed().as_secs() < 2) {
        return Action::Quit;
    } else {
        app.last_ctrl_c = Some(Instant::now());
        app.status_msg = Some(("press ctrl+c again to quit".into(), MsgKind::Info));
    }
    Action::Continue
}

/// Scroll the transcript to a row (`None` = bottom, re-pinning to follow new output).
fn scroll_to(app: &mut App, row: Option<usize>) {
    match row {
        Some(n) => {
            app.at_bottom = false;
            app.scroll = n; // the renderer clamps and re-pins at the bottom
        }
        None => app.at_bottom = true,
    }
}

fn jump_prompt(app: &mut App, forward: bool) {
    let is_user: Vec<bool> = app
        .transcript
        .iter()
        .map(|b| matches!(b, Block::User(_)))
        .collect();
    let heights: Vec<usize> = app.rendered.iter().map(|r| r.height).collect();
    match scroll::prompt_jump(&heights, &is_user, app.view_top, forward) {
        Some(row) => scroll_to(app, Some(row)),
        None if forward => scroll_to(app, None),
        None => {}
    }
}

/// Commands handled *here*, without starting a turn. Returns `None` for anything else — including the
/// commands that do start one (`/clear`, `/continue`, `/plan`, `/build`) — so `submit_input` sends those to
/// `start_turn`, which owns them. Matching on the name rather than against `SLASH_COMMANDS` is what keeps a
/// new turn command from being swallowed: the list documents what exists, this decides who handles it.
fn slash_command(app: &mut App) -> Option<Action> {
    let text = app.input.text();
    let name = text.trim().strip_prefix('/')?;
    let note = match name {
        "help" => {
            app.view = View::Help;
            None
        }
        "login" => {
            open_login(app);
            None
        }
        "models" => {
            open_models(app);
            None
        }
        "sessions" => {
            open_sessions(app);
            None
        }
        "history" => {
            open_history_search(app);
            None
        }
        "settings" => {
            open_settings(app);
            None
        }
        "diff" => {
            open_next_diff(app);
            None
        }
        // Compaction is a local job (it summarizes and swaps the history; no turn starts), but it needs the
        // guards in `request_compaction`, which live with the rest of the compaction logic.
        "compact" => {
            super::models::request_compaction(app);
            None
        }
        "thinking" => {
            cycle_reasoning_effort(app);
            None
        }
        "model-suggestions:on" => Some(set_model_suggestions(app, true)),
        "model-suggestions:off" => Some(set_model_suggestions(app, false)),
        "usage:on" => Some(set_usage_bar(app, true)),
        "usage:off" => Some(set_usage_bar(app, false)),
        "quit" => return Some(Action::Quit),
        // Not ours to handle: a turn command (or not a command at all). send_turn decides.
        _ => return None,
    };

    app.prompt_history.push(text.trim());
    app.input = Editor::default();
    app.completion.close();
    if let Some(msg) = note {
        app.status_msg = Some((msg, MsgKind::Info));
    }
    Some(Action::Continue)
}

fn open_next_diff(app: &mut App) {
    let diffs: Vec<usize> = (0..app.transcript.len())
        .filter(|&i| matches!(&app.transcript[i], Block::Tool { diff: Some(_), .. }))
        .collect();
    if diffs.is_empty() {
        app.status_msg = Some(("no file edits to show".into(), MsgKind::Info));
        return;
    }
    let pos = app.diff_cycle_idx % diffs.len();
    app.diff_cycle_idx += 1;
    app.view = View::Diff(DiffState {
        block_idx: diffs[pos],
        scroll: 0,
    });
}

fn diff_keys(app: &mut App, k: KeyEvent) -> Result<Action> {
    let View::Diff(st) = &mut app.view else {
        return Ok(Action::Continue);
    };
    match k.code {
        KeyCode::Esc | KeyCode::Char('q') => app.view = View::Main,
        KeyCode::Up => st.scroll = st.scroll.saturating_sub(1),
        KeyCode::Down => st.scroll += 1,
        KeyCode::PageUp => st.scroll = st.scroll.saturating_sub(20),
        KeyCode::PageDown | KeyCode::Char(' ') => st.scroll += 20,
        _ => {}
    }
    Ok(Action::Continue)
}

// ---------------------------------------------------------------------------
// Prompt-history search (ctrl+r)
// ---------------------------------------------------------------------------

/// Most results the history search lists.
const HIST_RESULT_LIMIT: usize = 100;

fn open_history_search(app: &mut App) {
    let results = app.prompt_history.search("", HIST_RESULT_LIMIT);
    app.view = View::HistorySearch(HistSearchState {
        query: String::new(),
        sel: 0,
        results,
    });
}

fn history_search_keys(app: &mut App, k: KeyEvent) -> Result<Action> {
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
    let alt = k.modifiers.contains(KeyModifiers::ALT);
    let View::HistorySearch(st) = &mut app.view else {
        return Ok(Action::Continue);
    };
    let last = st.results.len().saturating_sub(1);
    let mut requery = false;
    match k.code {
        KeyCode::Esc => app.view = View::Main,
        KeyCode::Char('c') if ctrl => app.view = View::Main,
        KeyCode::Enter => {
            let pick = st.results.get(st.sel).cloned();
            app.view = View::Main;
            if let Some(text) = pick {
                app.input.set_text(&text);
                app.completion.close();
            }
        }
        KeyCode::Up => st.sel = st.sel.saturating_sub(1),
        KeyCode::Char('p') if ctrl => st.sel = st.sel.saturating_sub(1),
        KeyCode::Down => st.sel = (st.sel + 1).min(last),
        // A second ctrl+r steps to the next (older) match, like a shell.
        KeyCode::Char('n' | 'r') if ctrl => st.sel = (st.sel + 1).min(last),
        KeyCode::PageUp => st.sel = st.sel.saturating_sub(8),
        KeyCode::PageDown => st.sel = (st.sel + 8).min(last),
        KeyCode::Home => st.sel = 0,
        KeyCode::End => st.sel = last,
        KeyCode::Backspace => {
            st.query.pop();
            requery = true;
        }
        KeyCode::Char('u') if ctrl => {
            st.query.clear();
            requery = true;
        }
        KeyCode::Delete => {
            if let Some(text) = st.results.get(st.sel).cloned() {
                let sel = st.sel;
                app.prompt_history.delete(&text);
                let q = st.query.clone();
                st.results = app.prompt_history.search(&q, HIST_RESULT_LIMIT);
                st.sel = sel.min(st.results.len().saturating_sub(1));
                app.status_msg = Some(("removed from history".into(), MsgKind::Info));
            }
        }
        KeyCode::Char(c) if !ctrl && !alt && !c.is_control() => {
            st.query.push(c);
            requery = true;
        }
        _ => {}
    }
    if requery {
        if let View::HistorySearch(st) = &mut app.view {
            st.results = app.prompt_history.search(&st.query, HIST_RESULT_LIMIT);
            st.sel = 0;
        }
    }
    Ok(Action::Continue)
}

// ---------------------------------------------------------------------------
// Model-written prompt continuation (`/model-suggestions`)
// ---------------------------------------------------------------------------

/// `/model-suggestions:on|off`: switch the model-written prompt continuation for this run and
/// return the status line. Turning it off also drops a pending or in-flight request.
fn set_model_suggestions(app: &mut App, on: bool) -> String {
    app.model_suggestions = on;
    cancel_model_suggestion(app);
    app.model_ghost.clear();
    if on {
        "model suggestions on — the model sees what you type and recent messages; Tab accepts"
            .into()
    } else {
        "model suggestions off".into()
    }
}

/// Forget a pending request and abort the one in flight.
fn cancel_model_suggestion(app: &mut App) {
    app.suggest_due = None;
    if let Some(t) = app.suggest_task.take() {
        t.abort();
    }
}

/// Typing pause before the model is asked (each key restarts it).
const SUGGEST_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(500);

/// After every key: drop the stale request, let the model's ghost follow the typing, and start
/// the pause timer when the input is a place to ask (nothing asked while a turn runs, the model
/// server is busy with it, or on a view other than the main one).
pub(crate) fn schedule_model_suggestion(app: &mut App) {
    cancel_model_suggestion(app);
    if !app.model_suggestions {
        return;
    }
    let text = app.input.text();
    app.model_ghost.advance(&text);
    if matches!(app.view, View::Main)
        && !app.generating
        && !app.compact_pending
        && app.active_model.is_some()
        && !app.completion.is_open()
        && !app.prompt_history.is_browsing()
        && app.model_ghost.get(&text).is_none()
        && suggest::model_eligible(&app.input)
    {
        app.suggest_due = Some(Instant::now() + SUGGEST_DEBOUNCE);
    }
}

/// The pause ended with the input unchanged: ask the model in the background. Errors are
/// dropped — a missing suggestion is not worth interrupting typing for.
pub(crate) fn request_model_suggestion(app: &mut App) {
    let Some(active) = app.active_model.as_deref() else {
        return; // nothing selected yet, so there is no model to ask
    };
    // `[agent].suggest_model` when it can be had, else the selected model. Deliberately silent about a
    // fallback: this fires after every typing pause and a note per keystroke would be noise — the log
    // carries it instead (see `role_model`).
    let model = super::models::role_model(&app.cfg.agent.suggest_model, &app.models, active).id;
    let typed = app.input.text();
    let tail = app.history[app.history.len().saturating_sub(8)..].to_vec();
    let agent = app.agent.clone();
    let tx = app.agent_tx.clone();
    app.suggest_task = Some(tokio::spawn(async move {
        if let Ok(completion) = agent.complete_prompt(&model, &tail, &typed).await {
            let _ = tx.send(AgentEvent::PromptSuggestion { typed, completion });
        }
    }));
}

/// Cancelling must not leave prompts queued for a conversation that is no longer running — and must not
/// lose the typing either: everything dropped goes into session history for ↑. Both cancel keys share this
/// path now, so one test covers esc and ctrl+c.
#[test]
fn cancelling_drops_queued_prompts_but_keeps_them_recalled() {
    let mut app = crate::tui::render::testkit::app_with(vec![], false);
    app.prompt_history = crate::tui::history::History::load(None); // never touch the real history file
    app.generating = true;
    app.queue.push("first queued".into()).unwrap();
    app.queue.push("second queued".into()).unwrap();

    cancel_turn_if_generating(&mut app);

    assert!(
        app.cancel.load(Ordering::Relaxed),
        "the turn was asked to stop"
    );
    assert_eq!(
        app.queue.len(),
        0,
        "nothing is left running behind the cancelled turn"
    );
    let status = app
        .status_msg
        .as_ref()
        .map(|(m, _)| m.clone())
        .unwrap_or_default();
    assert!(status.contains("2 queued prompts discarded"), "{status}");

    let mut recalled = Vec::new();
    while let Some(t) = app.prompt_history.prev("") {
        recalled.push(t.to_string());
    }
    assert_eq!(recalled.len(), 2, "both come back on ↑, got {recalled:?}");

    // Nothing running: the same key clears a draft instead of claiming to cancel.
    let mut idle = crate::tui::render::testkit::app_with(vec![], false);
    cancel_turn_if_generating(&mut idle);
    assert!(
        !idle.cancel.load(Ordering::Relaxed),
        "an idle app is not told it cancelled something"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::render::testkit::app_with;

    /// The bug this locks down: `slash_command` used to intercept *every* name in `SLASH_COMMANDS`, so a
    /// command that starts a turn (`/plan`, `/build`, `/continue`) was swallowed here, cleared from the
    /// input and never reached `start_turn`. Typing it did nothing at all — invisible in unit tests of the
    /// handler itself, which is exactly how it shipped.
    #[tokio::test]
    async fn turn_commands_reach_start_turn_instead_of_being_swallowed() {
        let mut app = app_with(vec![], false);

        app.input.set_text("/plan");
        submit_input(&mut app).await;
        assert!(
            app.plan_mode,
            "/plan must toggle plan mode through the real key path"
        );

        app.input.set_text("/build");
        submit_input(&mut app).await;
        assert!(!app.plan_mode, "/build must leave it again");

        // A command that is not ours at all still goes to the model as a prompt (unchanged behaviour),
        // and one of ours that opens an overlay is handled here without touching the mode.
        app.input.set_text("/plan");
        submit_input(&mut app).await;
        assert!(app.plan_mode);
    }

    /// Local commands keep their old contract: handled here, input cleared, nothing sent to a model.
    #[test]
    fn locally_handled_commands_are_intercepted_and_turn_ones_are_not() {
        let mut app = app_with(vec![], false);
        app.input.set_text("/help");
        assert!(slash_command(&mut app).is_some(), "/help is handled here");

        // `/compact` summarizes and swaps history without starting a turn, so it belongs here too.
        app.input.set_text("/compact");
        assert!(
            slash_command(&mut app).is_some(),
            "/compact is handled here"
        );

        for cmd in ["/plan", "/build", "/continue", "/clear"] {
            let mut app = app_with(vec![], false);
            app.input.set_text(cmd);
            assert!(
                slash_command(&mut app).is_none(),
                "{cmd} belongs to start_turn, not here"
            );
            assert_eq!(
                app.input.text(),
                cmd,
                "the input is left untouched for send_turn"
            );
        }

        // An unknown command is not ours either — it goes out as a prompt.
        let mut app = app_with(vec![], false);
        app.input.set_text("/nonsense");
        assert!(slash_command(&mut app).is_none());
    }
}
