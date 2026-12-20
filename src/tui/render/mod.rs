//! Rendering for all views. All layout math is done here; state mutation happens only in
//! the event loop, except for the transcript's render cache (`App::rendered`).
//!
//! One module per screen area: `main_view` (transcript + sidebar body + bars), `sidebar`,
//! `blocks`, `input_box`, `gauges`/`status` (pure meter and status-bar math), the picker
//! overlays in `pickers`, and the full-screen `overlays`/`settings`/`help`.

use std::io;

use ratatui::DefaultTerminal;
use ratatui::buffer::Buffer;
use ratatui::text::Line;
use ratatui::widgets::{Paragraph, Widget, Wrap};

use crate::tui::{App, View};

#[cfg(test)]
mod bench;
mod blocks;
mod gauges;
mod help;
mod input_box;
mod main_view;
mod overlays;
mod pickers;
mod settings;
mod sidebar;
mod status;
#[cfg(test)]
pub(crate) mod testkit;

use help::draw_help;
use main_view::draw_main;
use overlays::{draw_diff, draw_prompt_editor};
use pickers::{draw_history_search, draw_login, draw_models, draw_sessions};
use settings::draw_settings;

pub fn draw(term: &mut DefaultTerminal, app: &mut App) -> io::Result<()> {
    term.draw(|f| render_view(f, app))?;
    Ok(())
}

/// One frame for whatever view is showing. Split out from [`draw`] so tests can drive the same code
/// through any backend (`TestBackend` in `bench.rs`) instead of a real terminal.
pub(super) fn render_view(f: &mut ratatui::Frame, app: &mut App) {
    match &app.view {
        View::Main => draw_main(f, app),
        View::Settings(st) => draw_settings(f, app, st),
        View::PromptEditor(st) => draw_prompt_editor(f, app, st),
        View::Diff(st) => draw_diff(f, app, st),
        View::Models(st) => draw_models(f, app, st),
        View::Sessions(st) => draw_sessions(f, app, st),
        View::Login(st) => draw_login(f, app, st),
        View::HistorySearch(st) => draw_history_search(f, app, st),
        View::Help => draw_help(f, app),
    }
}

/// Measure how many visual lines `lines` occupy when word-wrapped to `width`.
/// Renders into an off-screen buffer (exact, including unicode widths).
fn measure_lines(lines: &[Line<'static>], width: u16) -> usize {
    if lines.is_empty() || width == 0 {
        return 0;
    }
    let mut cap = (lines.len() * 2 + 4).min(512);
    loop {
        let area = ratatui::layout::Rect::new(0, 0, width, cap as u16);
        let mut buf = Buffer::empty(area);
        Paragraph::new(lines.to_vec())
            .wrap(Wrap { trim: false })
            .render(area, &mut buf);
        // A row counts if any cell holds a non-space symbol (background paint ignored).
        match (0..cap).rev().find(|&y| {
            (0..width).any(|x| buf.cell((x, y as u16)).is_some_and(|c| c.symbol() != " "))
        }) {
            None => return 0,
            Some(y) if y + 1 < cap => return y + 1,
            Some(_) if cap >= 512 => return cap, // content beyond the cap; approximate
            _ => cap = (cap * 2).min(512),
        }
    }
}

/// Below this width the sidebar would leave the transcript too narrow to read, so it hides
/// itself (the title bar then carries the essentials: model, thinking level, context).
const SIDEBAR_MIN_WIDTH: u16 = 90;

fn sidebar_visible(enabled: bool, width: u16) -> bool {
    enabled && width >= SIDEBAR_MIN_WIDTH
}

/// The activity label to show under server `name`: only while it is alive (a dead server is
/// not working) and only when it reported some.
fn lsp_activity_of<'a>(
    activity: &'a [(String, String)],
    name: &str,
    alive: bool,
) -> Option<&'a str> {
    if !alive {
        return None;
    }
    activity
        .iter()
        .find(|(n, l)| n == name && !l.is_empty())
        .map(|(_, l)| l.as_str())
}

/// The thinking level as shown next to the model. Always a value: `None` (field not sent, the
/// server's default applies) reads "auto", so the marker never vanishes from the header or sidebar.
fn effort_label(app: &App) -> &'static str {
    app.reasoning_effort.map_or("auto", |e| e.short())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lsp_activity_is_shown_only_for_a_live_server_that_reported_some() {
        // Activity display is generic across servers (see AGENTS.md): any live server whose
        // label is non-empty shows its `↻ <label>` line, rust-analyzer or not.
        let act = vec![
            (
                "rust-analyzer".to_string(),
                "cargo check 3/10 30%".to_string(),
            ),
            ("pyright".to_string(), String::new()),
            ("tsserver".to_string(), "Indexing 40%".to_string()),
        ];
        assert_eq!(
            lsp_activity_of(&act, "rust-analyzer", true),
            Some("cargo check 3/10 30%")
        );
        assert_eq!(
            lsp_activity_of(&act, "rust-analyzer", false),
            None,
            "a dead server is not working"
        );
        assert_eq!(
            lsp_activity_of(&act, "pyright", true),
            None,
            "an empty label is nothing"
        );
        assert_eq!(
            lsp_activity_of(&act, "tsserver", true),
            Some("Indexing 40%"),
            "any server's activity shows"
        );
        assert_eq!(lsp_activity_of(&act, "gopls", true), None);
        assert_eq!(lsp_activity_of(&[], "rust-analyzer", true), None);
    }

    #[test]
    fn sidebar_hides_below_the_minimum_width_or_when_disabled() {
        assert!(sidebar_visible(true, 90));
        assert!(!sidebar_visible(true, 89));
        assert!(!sidebar_visible(false, 200));
    }
}
