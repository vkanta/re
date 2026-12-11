//! The main view: transcript + sidebar body, title bar, status bar, input box and completion
//! popup.

use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block as WBlock, Borders, Fill, Paragraph, Wrap};
use ratatui::Frame;

use super::blocks::block_lines;
use super::gauges::{ctx_used, usage_spans};
use super::input_box::{draw_completion, draw_input_text, input_metrics};
use super::sidebar::{draw_sidebar, sidebar_lines};
use super::status::{phase_of, phase_text, status_line};
use crate::tui::theme::Theme;
use super::{effort_label, measure_lines, sidebar_visible};
use crate::tui::App;

pub(super) fn draw_main(f: &mut Frame, app: &mut App) {
    let theme = Theme::by_name(&app.cfg.ui.theme);
    if theme.bg != Color::Reset {
        f.render_widget(Fill::new(" ").style(theme.base()), f.area());
    }
    let area = f.area();

    let (wrap_w, n_input_lines) = input_metrics(&app.input.lines, area.width, area.height);
    app.fold_width = wrap_w;
    let [title_a, body_a, input_a, status_a] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(n_input_lines + 2), // borders
        Constraint::Length(1),
    ])
    .areas(area);

    f.render_widget(Line::from(title_spans(app, &theme, title_a.width)), title_a);

    // ---- body: transcript (+ optional sidebar) -----------------------------
    let body_chunks = if sidebar_visible(app.cfg.ui.sidebar, area.width) {
        vec![Constraint::Min(10), Constraint::Length(if area.width >= 110 { 36 } else { 30 })]
    } else {
        vec![Constraint::Min(10)]
    };
    let body_areas = Layout::horizontal(body_chunks).split(body_a);
    render_transcript(f, app, body_areas[0], &theme);
    if body_areas.len() > 1 {
        draw_sidebar(f, body_areas[1], sidebar_lines(app, &theme));
    }

    draw_input_box(f, app, input_a, n_input_lines, body_a, &theme);
    render_status_bar(f, app, status_a, &theme);
}

/// The transcript viewport: per-block lines with the height cache, scroll offset handling and
/// the empty-state hint. Mutates the cached heights/scroll because measurement depends on the
/// final area width.
fn render_transcript(f: &mut Frame, app: &mut App, area: Rect, theme: &Theme) {
    let mut all: Vec<Line<'static>> = Vec::new();
    if app.block_heights.len() != app.transcript.len() {
        app.block_heights.resize(app.transcript.len(), 0);
    }
    for (i, b) in app.transcript.iter().enumerate() {
        // Thinking stays open while it streams (last block of a running turn) or when the
        // user expanded all of it (alt+t); finished blocks fold to one line.
        let live = app.generating && i + 1 == app.transcript.len();
        let bl = block_lines(b, theme, !app.thinking_expanded && !live, app.tools_expanded);
        // Re-measure everything while generating (blocks mutate), otherwise only on resize.
        if app.measure_width != area.width || app.generating {
            app.block_heights[i] = measure_lines(&bl, area.width);
        }
        all.extend(bl);
        all.push(Line::default()); // separator row
    }
    if app.transcript.is_empty() && app.measure_width == 0 {
        all.push(Line::from(Span::styled(
            "ask for anything — the model can search, read and edit files in this directory",
            theme.muted_style(),
        )));
    }

    let offset = scroll_offset(app, area.height as usize);
    app.view_top = offset;
    f.render_widget(
        Paragraph::new(all).wrap(Wrap { trim: false }).scroll((offset as u16, 0)),
        area,
    );
    app.measure_width = area.width;
}

/// Scroll offset for the transcript: pinned to the bottom unless scrolled up (and re-pinned
/// once the user scrolls back down). Clamps `app.scroll` into range.
fn scroll_offset(app: &mut App, visible_h: usize) -> usize {
    let total: usize = app.block_heights.iter().sum::<usize>() + app.transcript.len();
    let max_off = total.saturating_sub(visible_h);
    if !app.at_bottom {
        app.scroll = app.scroll.min(max_off);
        if app.scroll >= max_off && max_off > 0 {
            app.at_bottom = true; // scrolled all the way down: re-pin
        }
    }
    if app.at_bottom { max_off } else { app.scroll }
}

/// The bordered message box with its text, ghost suggestion and completion popup.
fn draw_input_box(
    f: &mut Frame,
    app: &mut App,
    input_a: Rect,
    n_input_lines: u16,
    body_a: Rect,
    theme: &Theme,
) {
    let inner = Rect::new(
        input_a.x + 1,
        input_a.y + 1,
        input_a.width.saturating_sub(2),
        n_input_lines,
    );
    f.render_widget(
        WBlock::default()
            .borders(Borders::ALL)
            .border_style(theme.border_style())
            .title(Span::styled(" message ", theme.muted_style())),
        input_a,
    );
    let ghost = crate::tui::ghost_text(app);
    draw_input_text(f, inner, &app.input, ghost.as_deref(), theme);
    draw_completion(f, &app.input, app.completion.popup.as_ref(), inner, body_a, theme);
}

/// The status bar. While a turn runs (or the context is being compacted) the left side says
/// what is happening right now, behind a spinner driven by the clock: which tool runs on which
/// file, whether the request is still waiting for the model, or whether it is thinking/writing.
fn render_status_bar(f: &mut Frame, app: &mut App, area: Rect, theme: &Theme) {
    let activity = phase_of(app.generating, app.compact_pending, &app.transcript)
        .map(|p| format!("{} {}", crate::tui::spinner_glyph(), phase_text(&p)));
    let (right, right_style) = status_right(app, theme);
    let branch = crate::tui::current_branch(app);
    f.render_widget(
        Line::from(status_line(
            activity.as_deref(),
            idle_hints(app),
            &right,
            right_style,
            &branch,
            area.width as usize,
        )),
        area,
    );
}

/// Idle key hints for the status bar, most important first; higher number = dropped earlier on
/// a narrow bar. While the completion popup is open the hints are about the popup.
fn idle_hints(app: &App) -> &[(&str, u8)] {
    if app.completion.is_open() {
        &[("tab accept", 0), ("↑↓ select", 1), ("esc close", 2)]
    } else {
        &[
            ("enter send", 0),
            ("F1 help", 1),
            ("↑ history", 4),
            ("tab complete", 3),
            ("ctrl+l models", 5),
            ("ctrl+o sessions", 6),
            ("ctrl+s settings", 7),
        ]
    }
}

/// Right side of the status bar: the live status message, the running turn's controls with a
/// tok/s figure, or the idle model/theme summary.
fn status_right(app: &App, theme: &Theme) -> (String, ratatui::style::Style) {
    if let Some((msg, kind)) = &app.status_msg {
        let style = match kind {
            crate::tui::MsgKind::Error => theme.base().fg(theme.error),
            _ => theme.muted_style(),
        };
        return (msg.clone(), style);
    }
    if app.generating {
        return (generating_right(app), theme.muted_style());
    }
    let model = app.active_model.as_deref().unwrap_or("no model");
    let cp = app
        .active_model
        .as_ref()
        .map(|id| app.models.iter().any(|m| m.id == *id && m.via_copilot))
        .unwrap_or(false);
    (
        format!("{}{} · {}", model, if cp { " [gh]" } else { "" }, app.cfg.ui.theme),
        theme.muted_style(),
    )
}

/// The running turn's right side: queue depth, cancel/quit hints and the live decode rate.
fn generating_right(app: &App) -> String {
    let queued = match app.queue.len() {
        0 => String::new(),
        n => format!("queued {n}/{} · ", crate::tui::queue::PromptQueue::CAP),
    };
    let mut r = format!("{queued}esc cancel · ctrl+q quit");
    if let Some(rate) = decode_rate(app) {
        r.insert_str(0, &format!("{rate} tok/s · "));
    }
    r
}

/// Live decode throughput in tokens/sec, or None until there is something worth showing:
/// first-token timing (decode-only) once half a second has streamed, else wall-clock-per-turn
/// after the first second (before any token arrives).
fn decode_rate(app: &App) -> Option<u64> {
    if app.tokens_this_turn == 0 {
        return None;
    }
    if let Some(t_first) = app.first_token_at {
        let secs = t_first.elapsed().as_secs_f64();
        return (secs >= 0.5).then(|| (app.tokens_this_turn as f64 / secs).round() as u64);
    }
    let t0 = app.turn_start?;
    let secs = t0.elapsed().as_secs_f64();
    (secs >= 1.0).then(|| (app.tokens_this_turn as f64 / secs).round() as u64)
}


fn title_spans(app: &App, theme: &Theme, width: u16) -> Vec<Span<'static>> {
    let mut spans = vec![
        Span::styled(" re", theme.accent_style().add_modifier(Modifier::BOLD)),
        Span::raw("  "),
    ];
    match &app.active_model {
        // [gh] tag: instantly tells a pinned GitHub Copilot model from a local one.
        Some(m) => {
            let cp = app.models.iter().any(|x| x.id == *m && x.via_copilot);
            spans.push(Span::styled(
                if cp { format!("{m} [gh]") } else { m.clone() },
                theme.base(),
            ));
        }
        None => spans.push(Span::styled("no model", theme.muted_style())),
    }
    spans.push(Span::styled(format!(" ({})", effort_label(app)), theme.muted_style()));
    // Which session is being written to (short id; full ids in the ctrl+o picker).
    if let Some(s) = &app.session {
        let short: String = s.meta.id.chars().take(8).collect();
        spans.push(Span::styled(format!("  s:{short}"), theme.muted_style()));
    }
    // Premium-request usage right after the session id: `T.U: 142 [=====     ] 300`.
    if app.usage_bar && app.copilot_ctx.is_some() {
        if let Some(q) = &app.quota {
            let used_w: usize = spans.iter().map(|s| s.content.chars().count()).sum();
            // Keep room for the right-edge context number (worst case "ctx 999% ").
            let room = (width as usize).saturating_sub(used_w + 10);
            spans.extend(usage_spans(q, app.quota_stale, room, theme));
        }
    }
    // Right edge: the context number when the sidebar (and its CONTEXT meter) is hidden. The
    // spinner is not here: it lives on the status bar, which adapts to the width, so it is
    // never pushed off the end of a long title.
    let mut right = String::new();
    let budget = crate::tui::context_budget(app);
    if !sidebar_visible(app.cfg.ui.sidebar, width) && budget > 0 {
        right = format!("ctx {}% ", (ctx_used(app) * 100 / budget).min(999));
    }
    let left_w: usize = spans.iter().map(|s| s.content.chars().count()).sum();
    let pad = (width as usize).saturating_sub(left_w + right.chars().count());
    spans.push(Span::raw(" ".repeat(pad)));
    if !right.is_empty() {
        spans.push(Span::styled(right, theme.base().fg(theme.warning)));
    }
    spans
}

