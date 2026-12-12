//! The settings page (ctrl+s): field table, key handling and save. Also owns the system-prompt
//! editor opened from its last row — both edit `[system].prompt` / `Config` and land back here.

use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent};

use crate::config::{CompactThreshold, Config};

use super::app::{App, MsgKind, PromptEditState, SettingsState, View};
use super::editor::Editor;
use super::keys::{Action, is_printable};

pub const SETTINGS_FIELDS: [&str; 10] = [
    "server.url",
    "server.api_token",
    "model.temperature",
    "model.top_p",
    "model.top_k (off = none)",
    "model.max_tokens",
    "context.auto_compact (←/→)",
    "context.threshold",
    "agent.max_parallel",
    "ui.theme (←/→ toggles)",
];

/// One line of help under the page for the selected row (same order as `SETTINGS_FIELDS`).
pub const SETTINGS_HINTS: [&str; 10] = [
    "base URL of the OpenAI-compatible server",
    "bearer token sent to the server (leave empty for none)",
    "sampling temperature, a number",
    "nucleus sampling, a number",
    "a number, or `off` to stop sending it",
    "`auto` = no per-response cap, budget from the model's window; or a number of tokens",
    "summarize older messages automatically when the context fills up (←/→ toggles)",
    "`auto` = 75% of the model's context window; or a custom fraction like 0.50 / 50%",
    "most `task`-tool subagents that may run at once, 1-8",
    "dark or light (←/→ toggles)",
];

/// Section heading shown above a field (`None` = same section as the row above).
pub const SETTINGS_SECTIONS: [Option<&str>; 10] = [
    Some("Server"),
    None,
    Some("Model"),
    None,
    None,
    None,
    Some("Context"),
    None,
    None,
    Some("UI & prompt"),
];

/// Field indices into `SETTINGS_FIELDS` / `SettingsState::edits`.
pub(crate) const F_AUTO_COMPACT: usize = 6;
pub(crate) const F_THRESHOLD: usize = 7;
const F_MAX_PARALLEL: usize = 8;
const F_THEME: usize = 9;
/// The `[system] prompt` pseudo-row sits after the text fields.
pub const PROMPT_ROW: usize = SETTINGS_FIELDS.len();

fn on_off(on: bool) -> &'static str {
    if on { "on" } else { "off" }
}

pub(crate) fn open_settings(app: &mut App) {
    let st = SettingsState {
        sel: 0,
        edits: [
            app.cfg.server.url.clone(),
            app.cfg.server.api_token.clone(),
            format!("{}", app.cfg.model.temperature),
            format!("{}", app.cfg.model.top_p),
            match app.cfg.model.top_k {
                Some(k) => k.to_string(),
                None => "off".into(),
            },
            match app.cfg.model.max_tokens {
                Some(v) => v.to_string(),
                None => "auto".into(),
            },
            on_off(app.cfg.context.auto_compact).into(),
            app.cfg.context.threshold.label(),
            app.cfg.agent.max_parallel.to_string(),
            app.cfg.ui.theme.clone(),
        ],
    };
    app.view = View::Settings(st);
}

pub(crate) fn settings_keys(app: &mut App, k: KeyEvent, ctrl: bool) -> Result<Action> {
    if ctrl && matches!(k.code, KeyCode::Char('s')) {
        save_settings(app);
        return Ok(Action::Continue);
    }
    // Keys that switch views must run without holding a borrow of app.view.
    if settings_view_key(app, k) {
        return Ok(Action::Continue);
    }
    let View::Settings(st) = &mut app.view else {
        return Ok(Action::Continue);
    };
    edit_setting_field(st, k);
    Ok(Action::Continue)
}

/// Esc closes the page; Enter on the prompt row opens the system-prompt editor. True when one
/// of them handled the key (the caller must not also edit a field).
fn settings_view_key(app: &mut App, k: KeyEvent) -> bool {
    match k.code {
        KeyCode::Esc => {
            app.view = View::Main;
            true
        }
        KeyCode::Enter if matches!(&app.view, View::Settings(s) if s.sel == PROMPT_ROW) => {
            open_prompt_editor(app);
            true
        }
        _ => false,
    }
}

fn open_prompt_editor(app: &mut App) {
    let editor = Editor {
        lines: app
            .cfg
            .system
            .prompt
            .split('\n')
            .map(|s| s.to_string())
            .collect(),
        ..Editor::default()
    };
    app.view = View::PromptEditor(PromptEditState {
        editor,
        scroll_row: 0,
    });
}

/// Navigation and field editing for the selected row. Arrows navigate; every other printable
/// goes into the field, so values containing j or k (tokens, URLs) can be typed. The on/off and
/// theme rows are toggles: typing into them would only make them invalid.
fn edit_setting_field(st: &mut SettingsState, k: KeyEvent) {
    match k.code {
        KeyCode::Up => st.sel = st.sel.saturating_sub(1),
        KeyCode::Down => st.sel = (st.sel + 1).min(PROMPT_ROW),
        KeyCode::Left | KeyCode::Right if st.sel == F_THEME => {
            st.edits[F_THEME] = if st.edits[F_THEME] == "dark" {
                "light"
            } else {
                "dark"
            }
            .into();
        }
        KeyCode::Left | KeyCode::Right if st.sel == F_AUTO_COMPACT => {
            st.edits[F_AUTO_COMPACT] = if st.edits[F_AUTO_COMPACT] == "on" {
                "off"
            } else {
                "on"
            }
            .into();
        }
        KeyCode::Backspace if st.sel < PROMPT_ROW => {
            st.edits[st.sel].pop();
        }
        _ => {}
    }
    if let Some(c) = is_printable(&k) {
        if st.sel < PROMPT_ROW && st.sel != F_AUTO_COMPACT && st.sel != F_THEME {
            st.edits[st.sel].push(c);
        }
    }
}

/// The validated values of a save, in field order.
struct ParsedSettings {
    url: String,
    api_token: String,
    temperature: f32,
    top_p: f32,
    top_k: Option<i64>,
    max_tokens: Option<u32>,
    auto_compact: bool,
    threshold: CompactThreshold,
    max_parallel: usize,
    theme: String,
}

fn save_settings(app: &mut App) {
    let parsed = match &app.view {
        View::Settings(st) => parse_settings(&st.edits),
        _ => return,
    };
    match parsed {
        Ok(p) => apply_settings(app, p),
        Err((field, why)) => app.status_msg = Some((format!("{field}: {why}"), MsgKind::Error)),
    }
}

/// Validate every edited field in order; the first failure names itself and stops the save.
fn parse_settings(e: &[String; SETTINGS_FIELDS.len()]) -> Result<ParsedSettings, (String, String)> {
    let bad = |field: &str, why: String| (field.to_string(), why);
    let url = e[0].trim().to_string();
    if url.is_empty() {
        return Err(bad("server.url", "empty".into()));
    }
    let temperature = parse_required_num::<f32>(&e[2], "model.temperature")?;
    let top_p = parse_required_num::<f32>(&e[3], "model.top_p")?;
    let top_k = parse_optional_num::<i64>(
        &e[4],
        &["", "off", "null"],
        "model.top_k",
        "number or `off`".into(),
    )?;
    // Empty / `auto` leaves the field out of requests and lets re use the window the server
    // reports for the selected model (see `context_budget`).
    let max_tokens = parse_optional_num::<u32>(
        &e[5],
        &["", "auto", "off"],
        "model.max_tokens",
        "number or `auto`".into(),
    )?;
    let auto_compact = match e[F_AUTO_COMPACT].trim().to_lowercase().as_str() {
        "on" | "true" | "yes" => true,
        "off" | "false" | "no" => false,
        _ => return Err(bad("context.auto_compact", "`on` or `off`".into())),
    };
    let threshold =
        CompactThreshold::parse(&e[F_THRESHOLD]).map_err(|why| bad("context.threshold", why))?;
    let max_parallel: usize = match e[F_MAX_PARALLEL].trim().parse() {
        Ok(v) if (1..=crate::tools::subagent::MAX_PARALLEL).contains(&v) => v,
        Ok(_) => {
            return Err(bad(
                "agent.max_parallel",
                format!("must be 1-{}", crate::tools::subagent::MAX_PARALLEL),
            ));
        }
        Err(_) => return Err(bad("agent.max_parallel", "not a number".into())),
    };
    let theme = e[F_THEME].trim().to_lowercase();
    if theme != "dark" && theme != "light" {
        return Err(bad("ui.theme", "`dark` or `light`".into()));
    }
    Ok(ParsedSettings {
        url,
        api_token: e[1].clone(),
        temperature,
        top_p,
        top_k,
        max_tokens,
        auto_compact,
        threshold,
        max_parallel,
        theme,
    })
}

/// `off`-style words mean "leave the field out of requests"; anything else must parse as a number.
fn parse_optional_num<T: std::str::FromStr>(
    raw: &str,
    off_words: &[&str],
    field: &str,
    why: String,
) -> Result<Option<T>, (String, String)> {
    let s = raw.trim().to_lowercase();
    if off_words.contains(&s.as_str()) {
        return Ok(None);
    }
    s.parse::<T>()
        .map(Some)
        .map_err(|_| (field.to_string(), why))
}

/// A field that must parse as a number (no off/empty option).
fn parse_required_num<T: std::str::FromStr>(raw: &str, field: &str) -> Result<T, (String, String)> {
    raw.parse()
        .map_err(|_| (field.to_string(), "not a number".to_string()))
}

fn apply_settings(app: &mut App, p: ParsedSettings) {
    app.cfg.server.url = p.url;
    app.cfg.server.api_token = p.api_token;
    app.cfg.model.temperature = p.temperature;
    app.cfg.model.top_p = p.top_p;
    app.cfg.model.top_k = p.top_k;
    app.cfg.model.max_tokens = p.max_tokens;
    app.cfg.context.auto_compact = p.auto_compact;
    app.cfg.context.threshold = p.threshold;
    app.cfg.agent.max_parallel = p.max_parallel;
    app.cfg.ui.theme = p.theme;

    match Config::save(&app.cfg_path, &app.cfg) {
        Ok(()) => app.status_msg = Some(("settings saved".into(), MsgKind::Info)),
        Err(err) => app.status_msg = Some((format!("save failed: {err:#}"), MsgKind::Error)),
    }
}

pub(crate) fn prompt_editor_keys(app: &mut App, k: KeyEvent) -> Result<Action> {
    if matches!(k.code, KeyCode::Esc) {
        let text = match &app.view {
            View::PromptEditor(st) => st.editor.text(),
            _ => String::new(),
        };
        app.cfg.system.prompt = text;
        open_settings(app); // refill the fields from the config, then land back on the prompt row
        if let View::Settings(st) = &mut app.view {
            st.sel = PROMPT_ROW;
        }
        return Ok(Action::Continue);
    }
    let View::PromptEditor(st) = &mut app.view else {
        return Ok(Action::Continue);
    };
    match k.code {
        KeyCode::Enter | KeyCode::Char('\r') | KeyCode::Char('\n') => {
            st.editor.insert_char('\n');
        }
        KeyCode::Backspace => st.editor.backspace(),
        KeyCode::Delete => st.editor.delete_forward(),
        KeyCode::Left => st.editor.move_left(),
        KeyCode::Right => st.editor.move_right(),
        KeyCode::Home => st.editor.home(),
        KeyCode::End => st.editor.end(),
        KeyCode::Up => {
            st.editor.move_up();
            if st.scroll_row > 0 {
                st.scroll_row -= 1;
            }
        }
        KeyCode::Down => {
            st.editor.move_down();
            st.scroll_row += 1;
        }
        _ => {}
    }
    if let Some(c) = is_printable(&k) {
        st.editor.insert_char(c);
    }
    Ok(Action::Continue)
}
