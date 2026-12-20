//! Help overlay: the key/slash-command reference and its scrolling viewport.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block as WBlock, Borders, Fill, Paragraph, Wrap};

use super::measure_lines;
use crate::tui::App;
use crate::tui::theme::Theme;

// ---------------------------------------------------------------------------
// Help view
// ---------------------------------------------------------------------------

/// Help content: `(section, [(keys, what)])`. One place, so the overlay and its tests agree.
const HELP_SECTIONS: &[(&str, &[(&str, &str)])] = &[
    (
        "Sending",
        &[
            (
                "enter",
                "send; while a turn runs it queues up to 3 (alt+↑ pulls the newest back)",
            ),
            (
                "ctrl+j",
                "newline in the input (long lines wrap by themselves)",
            ),
            (
                "esc · ctrl+c",
                "cancel the running turn (and drop queued prompts)",
            ),
            (
                "ctrl+c",
                "idle: clear the draft (↑ recalls it); twice on an empty input quits",
            ),
            (
                "tab",
                "complete /commands, @files and src/paths; tab accepts, ↑↓ select, esc closes",
            ),
            (
                "@path",
                "attach a workspace file: @ then a name; its text is sent with the message",
            ),
        ],
    ),
    (
        "History",
        &[
            (
                "↑ / ↓",
                "on the first/last row: recall earlier prompts; ↓ returns to your draft",
            ),
            (
                "ctrl+r",
                "search past prompts: type words, ↑↓ select, enter uses, del removes",
            ),
        ],
    ),
    (
        "Editing",
        &[
            ("ctrl+a / ctrl+e", "line start / end"),
            ("ctrl+u / ctrl+k", "delete to line start / end"),
            ("ctrl+w · alt+d", "delete word back / forward"),
            ("alt+b/f · ctrl+←/→", "move by word"),
            (
                "arrows · home · end",
                "move the caret (↑↓ follow wrapped rows)",
            ),
            ("backspace · delete", "edit (ctrl+h is backspace)"),
        ],
    ),
    (
        "Transcript",
        &[
            ("pgup / pgdn", "scroll (re-pins to the bottom)"),
            (
                "ctrl+↑/↓ · ctrl+home/end",
                "scroll a line · jump to top / bottom",
            ),
            ("alt+pgup / alt+pgdn", "previous / next prompt"),
            (
                "alt+e",
                "show / fold tool output (first 40 lines of each result)",
            ),
            (
                "alt+t",
                "show / fold thinking blocks (finished ones fold to one line)",
            ),
            ("ctrl+d", "open the next file-edit diff"),
        ],
    ),
    (
        "Model & session",
        &[
            (
                "ctrl+t · shift+tab",
                "cycle thinking level: off → minimal → low → medium → high → xhigh",
            ),
            (
                "ctrl+l",
                "model picker — pin a model or switch back to auto-detect",
            ),
            ("ctrl+o", "sessions: resume / new / delete"),
            ("ctrl+s", "settings: server, sampling, theme, system prompt"),
        ],
    ),
    (
        "Commands",
        &[
            (
                "/clear",
                "clear the screen (the conversation stays in context)",
            ),
            (
                "/continue",
                "resume after a failed or cancelled turn — finished work is kept",
            ),
            (
                "/compact",
                "summarize older context now to free space (auto-compaction waits for the threshold)",
            ),
            (
                "/plan /build",
                "plan mode on/off: read-only turns that propose changes, then back to building",
            ),
            (
                "/login",
                "GitHub accounts: who is logged in, log in to github.com or a GHE tenant, log out",
            ),
            ("/help /history /models", "same as F1 · ctrl+r · ctrl+l"),
            ("/sessions /settings", "same as ctrl+o · ctrl+s"),
            ("/diff /thinking /quit", "same as ctrl+d · ctrl+t · ctrl+q"),
            (
                "/usage:on /usage:off",
                "Copilot premium-request usage bar after the session id: used [=====     ] limit",
            ),
            (
                "/model-suggestions:on /model-suggestions:off",
                "the model continues your prompt as you type (sends it and recent messages to the model); Tab or → accepts",
            ),
        ],
    ),
    (
        "App",
        &[
            ("F1", "this help"),
            ("ctrl+q", "quit"),
            (
                "in pickers",
                "models: enter pin · a auto · r refresh; diff: esc/q close, arrows/pgup/pgdn scroll",
            ),
            (
                "context meter",
                "sidebar CONTEXT: tokens vs window; │ = auto-compact threshold ([context] in config.toml)",
            ),
        ],
    ),
];

/// Flatten `HELP_SECTIONS` into display lines: a bold heading, then `keys  description` rows.
fn help_lines(theme: &Theme) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for (i, (title, rows)) in HELP_SECTIONS.iter().enumerate() {
        if i > 0 {
            lines.push(Line::default());
        }
        lines.push(Line::from(Span::styled(
            title.to_string(),
            theme
                .base()
                .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
        )));
        for (k, v) in rows.iter() {
            lines.push(Line::from(vec![
                Span::styled(
                    format!("  {k:<26}"),
                    theme.accent_style().add_modifier(Modifier::BOLD),
                ),
                Span::styled(v.to_string(), theme.base()),
            ]));
        }
    }
    lines
}

/// Rows the help text occupies once word-wrapped to `width`.
fn help_total_rows(lines: &[Line<'static>], width: u16) -> usize {
    measure_lines(lines, width.max(1))
}

pub(super) fn draw_help(f: &mut Frame, app: &mut App) {
    let theme = Theme::by_name(&app.cfg.ui.theme);
    if theme.bg != Color::Reset {
        f.render_widget(Fill::new(" ").style(theme.base()), f.area());
    }
    let area = f.area();
    f.render_widget(
        WBlock::default()
            .borders(Borders::ALL)
            .border_style(theme.border_style())
            .title(" help ")
            .style(theme.base()),
        area,
    );
    let inner = Rect::new(
        area.x + 1,
        area.y + 1,
        area.width.saturating_sub(2),
        area.height.saturating_sub(2),
    );
    let body_h = inner.height.saturating_sub(2) as usize; // blank + footer
    let lines = help_lines(&theme);
    let total = help_total_rows(&lines, inner.width);
    let max_scroll = total.saturating_sub(body_h);
    app.help_scroll = app.help_scroll.min(max_scroll);
    let body = Rect::new(inner.x, inner.y, inner.width, body_h as u16);
    f.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((app.help_scroll as u16, 0)),
        body,
    );
    let footer = if max_scroll == 0 {
        "any key closes".to_string()
    } else {
        format!(
            "↑↓ pgup/pgdn scroll · esc closes   ({}/{})",
            app.help_scroll + 1,
            max_scroll + 1
        )
    };
    f.render_widget(
        Line::from(Span::styled(footer, theme.muted_style())),
        Rect::new(
            inner.x,
            inner.y + inner.height.saturating_sub(1),
            inner.width,
            1,
        ),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_documents_every_global_chord_and_slash_command() {
        let text: String = HELP_SECTIONS
            .iter()
            .flat_map(|(_, rows)| rows.iter().map(|(k, v)| format!("{k} {v}")))
            .collect::<Vec<_>>()
            .join("\n");
        // chords bound in `main_keys` / the Alt block / the history overlay
        for chord in [
            "ctrl+j",
            "ctrl+c",
            "ctrl+r",
            "ctrl+a",
            "ctrl+e",
            "ctrl+u",
            "ctrl+k",
            "ctrl+w",
            "ctrl+t",
            "ctrl+l",
            "ctrl+o",
            "ctrl+s",
            "ctrl+d",
            "ctrl+q",
            "shift+tab",
            "alt+d",
            "alt+b",
            "alt+e",
            "alt+t",
            "alt+pgup",
            "alt+↑",
            "ctrl+home",
            "F1",
            "tab",
            "pgup",
        ] {
            assert!(text.contains(chord), "help is missing {chord}");
        }
        // every slash command appears (they share rows, so look for the bare name)
        for (name, _) in crate::tui::complete::SLASH_COMMANDS {
            assert!(
                text.contains(&format!("/{name}")),
                "help is missing /{name}"
            );
        }
    }

    #[test]
    fn help_rows_are_unique_and_sections_are_not_empty() {
        let mut keys: Vec<&str> = Vec::new();
        for (title, rows) in HELP_SECTIONS {
            assert!(!rows.is_empty(), "{title}");
            for (k, _) in rows.iter() {
                if *k != "ctrl+c" && *k != "esc · ctrl+c" {
                    assert!(!keys.contains(k), "duplicate help row {k}");
                }
                keys.push(k);
            }
        }
    }

    #[test]
    fn help_scrolls_when_the_terminal_is_shorter_than_the_text() {
        let theme = Theme::by_name("dark");
        let lines = help_lines(&theme);
        let tall = help_total_rows(&lines, 100);
        assert!(
            tall > 20,
            "help is long enough to need scrolling on a small terminal: {tall}"
        );
        assert!(
            help_total_rows(&lines, 40) > tall,
            "narrower terminals wrap to more rows"
        );
    }
}
