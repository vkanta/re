//! Settings overlay: the editable field list and its hint line.

use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block as WBlock, Borders, Fill, Paragraph, Wrap};
use ratatui::Frame;

use crate::tui::theme::Theme;
use crate::tui::{App, SettingsState, SETTINGS_FIELDS, SETTINGS_HINTS, SETTINGS_SECTIONS};

// ---------------------------------------------------------------------------
// Settings view
// ---------------------------------------------------------------------------

pub(super) fn draw_settings(f: &mut Frame, app: &App, st: &SettingsState) {
    let theme = Theme::by_name(&app.cfg.ui.theme);
    if theme.bg != Color::Reset {
        f.render_widget(Fill::new(" ").style(theme.base()), f.area());
    }
    let area = f.area();
    let lines = settings_lines(st, &app.cfg.system.prompt, app.status_msg.as_ref(), &theme);
    f.render_widget(
        WBlock::default()
            .borders(Borders::ALL)
            .border_style(theme.border_style())
            .title(" settings ")
            .style(theme.base()),
        area,
    );
    let inner = Rect::new(
        area.x + 1,
        area.y + 1,
        area.width.saturating_sub(2),
        area.height.saturating_sub(2),
    );
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}

/// Every line of the settings page: titled sections of `label  value` rows, the prompt row, a
/// hint for the selected row and the save footer. Kept to 20 lines so the page, with its border,
/// fits a 24-row terminal.
fn settings_lines(
    st: &SettingsState,
    prompt: &str,
    status: Option<&(String, crate::tui::MsgKind)>,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let mut lines = field_rows(st, theme);
    lines.push(prompt_row(st, prompt, theme));
    lines.push(Line::default());
    // What the selected row accepts.
    let hint = SETTINGS_HINTS.get(st.sel).copied().unwrap_or("enter opens the system prompt editor");
    lines.push(Line::from(Span::styled(format!("  {hint}"), theme.muted_style())));
    lines.push(save_footer(status, theme));
    lines
}

/// One row per config field, grouped under their section titles.
fn field_rows(st: &SettingsState, theme: &Theme) -> Vec<Line<'static>> {
    let mut lines: Vec<Line<'static>> = Vec::new();
    for (i, label) in SETTINGS_FIELDS.iter().enumerate() {
        if let Some(title) = SETTINGS_SECTIONS[i] {
            if i > 0 {
                lines.push(Line::default());
            }
            lines.push(Line::from(Span::styled(
                format!("  {title}"),
                theme.accent_style().add_modifier(Modifier::BOLD),
            )));
        }
        let sel = st.sel == i;
        let marker_style = if sel {
            theme.accent_style().add_modifier(Modifier::BOLD)
        } else {
            theme.muted_style()
        };
        let label_style = if sel {
            theme.base().add_modifier(Modifier::UNDERLINED)
        } else {
            theme.base()
        };
        lines.push(Line::from(vec![
            Span::styled(format!("{} ", if sel { "→" } else { "  " }), marker_style),
            Span::styled(format!("{label:<28}"), label_style),
            Span::styled(st.edits[i].clone(), theme.base()),
        ]));
    }
    lines
}

/// The prompt pseudo-row (last section): enter opens the multi-line system-prompt editor.
fn prompt_row(st: &SettingsState, prompt: &str, theme: &Theme) -> Line<'static> {
    let sel = st.sel == crate::tui::PROMPT_ROW;
    let preview: String = prompt.chars().take(60).collect();
    Line::from(vec![
        Span::styled(
            format!("{} ", if sel { "→" } else { "  " }),
            theme.accent_style(),
        ),
        Span::styled(
            "[system] prompt",
            if sel {
                theme.base().add_modifier(Modifier::UNDERLINED)
            } else {
                theme.base()
            },
        ),
        Span::styled(
            format!(" → enter to edit · {preview}…"),
            theme.muted_style(),
        ),
    ])
}

/// Save/validate feedback lands in status_msg; the settings box covers the main status bar, so
/// mirror it into the footer or Ctrl+S would look like a no-op.
fn save_footer(status: Option<&(String, crate::tui::MsgKind)>, theme: &Theme) -> Line<'static> {
    match status {
        Some((msg, kind)) => {
            let style = match kind {
                crate::tui::MsgKind::Error => theme.base().fg(theme.error),
                _ => theme.muted_style(),
            };
            Line::from(vec![
                Span::styled("ctrl+s save & apply · esc discard   ", theme.muted_style()),
                Span::styled(msg.clone(), style),
            ])
        }
        None => Line::from(Span::styled(
            "ctrl+s save & apply · esc discard",
            theme.muted_style(),
        )),
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    fn settings_state(sel: usize) -> SettingsState {
        let mut st = SettingsState { sel, ..Default::default() };
        for (i, v) in ["http://a:1", "", "0.7", "0.8", "20", "auto", "on", "auto", "2", "dark"].iter().enumerate() {
            st.edits[i] = v.to_string();
        }
        st
    }

    fn page_text(sel: usize) -> Vec<String> {
        let lines = settings_lines(&settings_state(sel), "be brief", None, &Theme::by_name("dark"));
        lines.iter().map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect()).collect()
    }

    #[test]
    fn settings_page_fits_a_24_row_terminal_and_groups_the_compaction_rows() {
        let text = page_text(0);
        assert!(text.len() + 2 <= 24, "{} lines + border must fit 24 rows:\n{}", text.len(), text.join("\n"));
        let at = |needle: &str| text.iter().position(|l| l.contains(needle)).unwrap_or_else(|| panic!("no {needle}"));
        assert_eq!(at("context.threshold"), at("context.auto_compact") + 1, "adjacent rows");
        assert!(text[at("context.auto_compact") - 1].contains("Context"), "under a Context heading");
        assert!(text[at("context.threshold")].contains("auto"));
        for h in ["Server", "Model", "Context", "UI & prompt"] {
            assert!(text.iter().any(|l| l.trim() == h), "heading {h}");
        }
    }

    #[test]
    fn settings_hint_follows_the_selected_row() {
        let hint = |sel| page_text(sel).iter().rev().nth(1).unwrap().trim().to_string();
        assert!(hint(crate::tui::settings::F_THRESHOLD).contains("75%"), "{}", hint(crate::tui::settings::F_THRESHOLD));
        assert!(hint(crate::tui::settings::F_AUTO_COMPACT).contains("toggles"));
        assert!(hint(crate::tui::PROMPT_ROW).contains("prompt editor"));
        assert_eq!(crate::tui::SETTINGS_HINTS.len(), SETTINGS_FIELDS.len());
        assert_eq!(crate::tui::SETTINGS_SECTIONS.len(), SETTINGS_FIELDS.len());
    }
}
