//! Full-screen-ish overlays: the multi-line prompt editor and the diff viewer.

use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block as WBlock, Borders, Fill, Paragraph};
use ratatui::Frame;

use crate::tui::theme::Theme;
use crate::tui::{App, Block, DiffState, PromptEditState};

// ---------------------------------------------------------------------------
// Prompt editor view
// ---------------------------------------------------------------------------

pub(super) fn draw_prompt_editor(f: &mut Frame, app: &App, st: &PromptEditState) {
    let theme = Theme::by_name(&app.cfg.ui.theme);
    if theme.bg != Color::Reset {
        f.render_widget(Fill::new(" ").style(theme.base()), f.area());
    }
    let area = f.area();
    let inner_h = (area.height.saturating_sub(2)) as usize;
    let start = st.editor.row.saturating_sub(inner_h / 2);
    let mut lines: Vec<Line<'static>> = vec![];
    for r in start..(start + inner_h).min(st.editor.lines.len()) {
        let line = st.editor.lines[r].clone();
        let is_caret_row = r == st.editor.row;
        let col = if is_caret_row { st.editor.col } else { 0 };
        let width = area.width.saturating_sub(2) as usize;
        let shift = col.saturating_sub(width).saturating_sub(1);
        let chars: Vec<char> = line.chars().collect();
        let mut spans = vec![];
        for (i, ch) in chars.iter().enumerate() {
            if i < shift {
                continue;
            }
            let at_caret = is_caret_row && i == st.editor.col;
            spans.push(Span::styled(
                ch.to_string(),
                theme.base().patch(if at_caret {
                    Modifier::REVERSED
                } else {
                    Modifier::empty()
                }),
            ));
        }
        if is_caret_row && st.editor.col == chars.len() {
            spans.push(Span::styled(
                " ",
                theme.base().add_modifier(Modifier::REVERSED),
            ));
        }
        lines.push(Line::from(spans));
    }
    f.render_widget(
        WBlock::default()
            .borders(Borders::ALL)
            .border_style(theme.border_style())
            .title(" system prompt — esc back to settings ")
            .style(theme.base()),
        area,
    );
    let inner = Rect::new(
        area.x + 1,
        area.y + 1,
        area.width.saturating_sub(2),
        area.height.saturating_sub(2),
    );
    f.render_widget(Paragraph::new(lines), inner);
}

// ---------------------------------------------------------------------------
// Diff viewer
// ---------------------------------------------------------------------------

pub(super) fn draw_diff(f: &mut Frame, app: &App, st: &DiffState) {
    let theme = Theme::by_name(&app.cfg.ui.theme);
    if theme.bg != Color::Reset {
        f.render_widget(Fill::new(" ").style(theme.base()), f.area());
    }
    let area = f.area();

    let (title, diff_text): (String, Option<String>) = match app.transcript.get(st.block_idx) {
        Some(Block::Tool {
            name,
            args_preview,
            diff,
            ..
        }) => (format!("diff — {name} {args_preview}"), diff.clone()),
        _ => ("diff".to_string(), None),
    };

    let mut lines: Vec<Line<'static>> = vec![];
    if let Some(d) = &diff_text {
        for l in d.lines() {
            let style = if l.starts_with('+') {
                theme.base().fg(theme.success)
            } else if l.starts_with('-') {
                theme.base().fg(theme.error)
            } else if l.starts_with("@@") {
                theme.base().fg(theme.info).add_modifier(Modifier::BOLD)
            } else {
                theme.muted_style()
            };
            lines.push(Line::from(Span::styled(l.to_string(), style)));
        }
    } else {
        lines.push(Line::from(Span::styled(
            "no diff available",
            theme.muted_style(),
        )));
    }

    let inner_h = area.height.saturating_sub(2) as usize;
    let max_off = lines.len().saturating_sub(inner_h);
    let offset = st.scroll.min(max_off);
    let visible: Vec<Line<'static>> = lines.iter().skip(offset).take(inner_h).cloned().collect();

    f.render_widget(
        WBlock::default()
            .borders(Borders::ALL)
            .border_style(theme.border_style())
            .title(title)
            .style(theme.base()),
        area,
    );
    let inner = Rect::new(
        area.x + 1,
        area.y + 1,
        area.width.saturating_sub(2),
        area.height.saturating_sub(2),
    );
    f.render_widget(Paragraph::new(visible), inner);
}
