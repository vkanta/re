//! Rendering for all views. All layout math is done here; state mutation happens only in
//! the event loop, except for transcript height caching (`App::block_heights`).

use std::io;

use ratatui::buffer::Buffer;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block as WBlock, Borders, Fill, Paragraph, Widget, Wrap};
use ratatui::{DefaultTerminal, Frame};

use crate::agent::NoteKind;

use super::theme::Theme;
use super::wrap;
use super::{
    App, Block, DiffState, HistSearchState, LoginState, ModelState, PromptEditState,
    SETTINGS_FIELDS, SETTINGS_HINTS, SETTINGS_SECTIONS, SessionState, SettingsState, ToolStatus,
    View,
};
use crate::copilot;

pub fn draw(term: &mut DefaultTerminal, app: &mut App) -> io::Result<()> {
    term.draw(|f| match &app.view {
        View::Main => draw_main(f, app),
        View::Settings(st) => draw_settings(f, app, st),
        View::PromptEditor(st) => draw_prompt_editor(f, app, st),
        View::Diff(st) => draw_diff(f, app, st),
        View::Models(st) => draw_models(f, app, st),
        View::Sessions(st) => draw_sessions(f, app, st),
        View::Login(st) => draw_login(f, app, st),
        View::HistorySearch(st) => draw_history_search(f, app, st),
        View::Help => draw_help(f, app),
    })?;
    Ok(())
}

/// Measure how many visual lines `lines` occupy when word-wrapped to `width`.
/// Renders into an off-screen buffer (exact, including unicode widths).
fn measure_lines(lines: &[Line<'static>], width: u16) -> usize {
    if lines.is_empty() || width == 0 {
        return 0;
    }
    let mut cap = (lines.len() * 2 + 4).min(512);
    loop {
        let area = Rect::new(0, 0, width, cap as u16);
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

// ---------------------------------------------------------------------------
// Main view
// ---------------------------------------------------------------------------

/// Below this width the sidebar would leave the transcript too narrow to read, so it hides
/// itself (the title bar then carries the essentials: model, thinking level, context).
const SIDEBAR_MIN_WIDTH: u16 = 90;

/// Output lines shown per tool when expanded (alt+e).
const EXPANDED_TOOL_LINES: usize = 40;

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

fn sidebar_visible(enabled: bool, width: u16) -> bool {
    enabled && width >= SIDEBAR_MIN_WIDTH
}

fn draw_main(f: &mut Frame, app: &mut App) {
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
        vec![
            Constraint::Min(10),
            Constraint::Length(if area.width >= 110 { 36 } else { 30 }),
        ]
    } else {
        vec![Constraint::Min(10)]
    };
    let body_areas = Layout::horizontal(body_chunks).split(body_a);
    let transcript_area = body_areas[0];

    // Per-block lines + height cache.
    let mut all: Vec<Line<'static>> = Vec::new();
    if app.block_heights.len() != app.transcript.len() {
        app.block_heights.resize(app.transcript.len(), 0);
    }
    for (i, b) in app.transcript.iter().enumerate() {
        // Thinking stays open while it streams (last block of a running turn) or when the
        // user expanded all of it (alt+t); finished blocks fold to one line.
        let live = app.generating && i + 1 == app.transcript.len();
        let bl = block_lines(
            b,
            &theme,
            !app.thinking_expanded && !live,
            app.tools_expanded,
        );
        // Re-measure everything while generating (blocks mutate), otherwise only on resize.
        if app.measure_width != transcript_area.width || app.generating {
            app.block_heights[i] = measure_lines(&bl, transcript_area.width);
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

    let total: usize = app.block_heights.iter().sum::<usize>() + app.transcript.len();
    let visible_h = transcript_area.height as usize;
    let max_off = total.saturating_sub(visible_h);
    if !app.at_bottom {
        app.scroll = app.scroll.min(max_off);
        if app.scroll >= max_off && max_off > 0 {
            app.at_bottom = true; // scrolled all the way down: re-pin
        }
    }
    let offset = if app.at_bottom { max_off } else { app.scroll };
    app.view_top = offset;

    f.render_widget(
        Paragraph::new(all)
            .wrap(Wrap { trim: false })
            .scroll((offset as u16, 0)),
        transcript_area,
    );
    app.measure_width = transcript_area.width;

    if body_areas.len() > 1 {
        draw_sidebar(f, body_areas[1], sidebar_lines(app, &theme));
    }

    // ---- input box -----------------------------------------------------------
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
    let ghost = super::ghost_text(app);
    draw_input_text(f, inner, &app.input, ghost.as_deref(), &theme);
    draw_completion(
        f,
        &app.input,
        app.completion.popup.as_ref(),
        inner,
        body_a,
        &theme,
    );

    // ---- status bar ----------------------------------------------------------
    // While a turn runs (or the context is being compacted) the left side says what is happening
    // right now, behind a spinner driven by the clock: which tool runs on which file, whether the
    // request is still waiting for the model, or whether it is thinking or writing.
    let activity = phase_of(app.generating, app.compact_pending, &app.transcript)
        .map(|p| format!("{} {}", super::spinner_glyph(), phase_text(&p)));
    // Idle hints, most important first; higher number = dropped earlier on a narrow bar.
    let idle_hints: &[(&str, u8)] = if app.completion.is_open() {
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
    };
    let (right, right_style) = match &app.status_msg {
        Some((msg, kind)) => {
            let style = match kind {
                super::MsgKind::Error => theme.base().fg(theme.error),
                _ => theme.muted_style(),
            };
            (msg.clone(), style)
        }
        None if app.generating => {
            let queued = match app.queue.len() {
                0 => String::new(),
                n => format!("queued {n}/{} · ", super::queue::PromptQueue::CAP),
            };
            let mut r = format!("{queued}esc cancel · ctrl+q quit");
            // Live decode throughput; hidden until at least one token has streamed.
            // Uses first-token timing (decode-only) when available, falling back to
            // wall-clock-per-turn for the first second before any tokens arrive.
            if app.tokens_this_turn > 0 {
                if let Some(t_first) = app.first_token_at {
                    let secs = t_first.elapsed().as_secs_f64();
                    if secs >= 0.5 {
                        r.insert_str(
                            0,
                            &format!(
                                "{} tok/s · ",
                                (app.tokens_this_turn as f64 / secs).round() as u64
                            ),
                        );
                    }
                } else if let Some(t0) = app.turn_start {
                    let secs = t0.elapsed().as_secs_f64();
                    if secs >= 1.0 {
                        r.insert_str(
                            0,
                            &format!(
                                "{} tok/s · ",
                                (app.tokens_this_turn as f64 / secs).round() as u64
                            ),
                        );
                    }
                }
            }
            (r, theme.muted_style())
        }
        None => {
            let model = app.active_model.as_deref().unwrap_or("no model");
            let cp = app
                .active_model
                .as_ref()
                .map(|id| app.models.iter().any(|m| m.id == *id && m.via_copilot))
                .unwrap_or(false);
            (
                format!(
                    "{}{} · {}",
                    model,
                    if cp { " [gh]" } else { "" },
                    app.cfg.ui.theme
                ),
                theme.muted_style(),
            )
        }
    };
    let w = status_a.width as usize;
    let branch = super::current_branch(app);
    f.render_widget(
        Line::from(status_line(
            activity.as_deref(),
            idle_hints,
            &right,
            right_style,
            &branch,
            w,
        )),
        status_a,
    );
}

/// The thinking level as shown next to the model. Always a value: `None` (field not sent, the
/// server's default applies) reads "auto", so the marker never vanishes from the header or sidebar.
fn effort_label(app: &App) -> &'static str {
    app.reasoning_effort.map_or("auto", |e| e.short())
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
    spans.push(Span::styled(
        format!(" ({})", effort_label(app)),
        theme.muted_style(),
    ));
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
    let budget = super::context_budget(app);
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

/// The usage bar cells: `bar_w` wide, `=` consumed, space remaining (clamped at full on
/// overage). Pure — unit-tested.
fn usage_bar_cells(used: u64, limit: u64, bar_w: usize) -> String {
    let frac = if limit == 0 {
        0.0
    } else {
        (used as f64 / limit as f64).clamp(0.0, 1.0)
    };
    let filled = (frac * bar_w as f64).round() as usize;
    (0..bar_w)
        .map(|i| if i < filled { '=' } else { ' ' })
        .collect()
}

/// Short label in front of the usage figure (T.U = total usage).
const USAGE_LABEL: &str = "T.U:";

/// Title-bar usage text for `room` columns: `  T.U: 142 [=====     ] 300` when it fits, the
/// bare `  T.U: 142/300` when only that fits, nothing otherwise. Unlimited plans show `∞`.
/// Returns `(text, fraction used)`. Pure — unit-tested.
fn usage_text(q: &crate::copilot::Quota, room: usize) -> Option<(String, f64)> {
    if q.unlimited {
        let t = format!("  {USAGE_LABEL} ∞");
        return (t.chars().count() <= room).then_some((t, 0.0));
    }
    let frac = q.used as f64 / q.limit as f64;
    let (u, l) = (q.used.to_string(), q.limit.to_string());
    let bar_w = 13;
    let full = format!(
        "  {USAGE_LABEL} {u} [{}] {l}",
        usage_bar_cells(q.used, q.limit, bar_w)
    );
    if full.chars().count() <= room {
        return Some((full, frac));
    }
    let short = format!("  {USAGE_LABEL} {u}/{l}");
    (short.chars().count() <= room).then_some((short, frac))
}

/// Styled spans for [`usage_text`]: warning from 80 %, error from 95 %, muted when stale.
fn usage_spans(
    q: &crate::copilot::Quota,
    stale: bool,
    room: usize,
    theme: &Theme,
) -> Vec<Span<'static>> {
    let Some((text, frac)) = usage_text(q, room) else {
        return Vec::new();
    };
    let color = if stale {
        theme.muted
    } else if frac >= 0.95 {
        theme.error
    } else if frac >= 0.80 {
        theme.warning
    } else {
        theme.accent
    };
    vec![Span::styled(text, theme.base().fg(color))]
}

/// Current context occupancy estimate for display: the last turn boundary's figure plus a
/// live approximation (streamed tokens) while a turn runs, so the marker moves.
fn ctx_used(app: &App) -> u64 {
    if app.generating {
        app.context_tokens.saturating_add(app.tokens_this_turn)
    } else {
        app.context_tokens
    }
}

/// The meter cells: `bar_w` wide, `█` filled up to `frac`, `░` beyond, and a `│` threshold
/// marker at the `thr` column (clamped inside the bar). Pure — unit-tested.
fn ctx_bar_cells(frac: f64, thr: f64, bar_w: usize) -> String {
    let filled = (frac.clamp(0.0, 1.0) * bar_w as f64).round() as usize;
    let marker = ((thr * bar_w as f64).round() as usize).clamp(1, bar_w.saturating_sub(1));
    (0..bar_w)
        .map(|i| {
            if i == marker {
                '│'
            } else if i < filled {
                '█'
            } else {
                '░'
            }
        })
        .collect()
}

/// Token counts for display: `950`, `3.2k`, `16k`.
fn fmt_tokens(n: u64) -> String {
    if n < 1_000 {
        format!("{n}")
    } else if n < 10_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        format!("{:.0}k", n as f64 / 1_000.0)
    }
}

/// Color zone for the fill: error past 100%, warning within 15 points of the threshold,
/// accent otherwise.
fn ctx_zone_color(frac: f64, thr: f64, theme: &Theme) -> ratatui::style::Color {
    if frac >= 1.0 {
        theme.error
    } else if frac >= thr - 0.15 {
        theme.warning
    } else {
        theme.accent
    }
}

/// Cut `s` to at most `max` chars, ending with `…` when shortened.
fn ellipsize(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let keep = max.saturating_sub(1);
    let mut out: String = s.chars().take(keep).collect();
    if max > 0 {
        out.push('…');
    }
    out
}

/// Join hint segments `(text, priority)` with ` · ` so they fit in `max` cells: the segment with
/// the numerically highest priority is dropped first (ties: the later one), order is preserved.
fn fit_hints(segs: &[(&str, u8)], max: usize) -> String {
    let mut keep: Vec<usize> = (0..segs.len()).collect();
    let width = |k: &[usize]| {
        k.iter().map(|&i| segs[i].0.chars().count()).sum::<usize>() + 3 * k.len().saturating_sub(1)
    };
    while width(&keep) > max && !keep.is_empty() {
        let worst = (0..keep.len())
            .max_by_key(|&j| (segs[keep[j]].1, j))
            .unwrap_or(0);
        keep.remove(worst);
    }
    keep.iter()
        .map(|&i| segs[i].0)
        .collect::<Vec<_>>()
        .join(" · ")
}

/// What the turn is doing right now, as far as the transcript shows.
#[derive(Debug, PartialEq, Eq)]
enum Phase {
    /// The context is being summarized (blocks new turns).
    Compacting,
    /// A tool is running: its name and the argument preview.
    Tool(String, String),
    /// The model is producing its chain of thought.
    Thinking,
    /// The model is writing the answer.
    Writing,
    /// The request is out and nothing has come back yet.
    Waiting,
}

/// The phase of the running turn, or `None` when nothing is running. The newest block decides:
/// a running tool wins over what was streamed before it, and a turn whose newest block is the
/// user's prompt (or a finished tool) is waiting for the model.
fn phase_of(generating: bool, compacting: bool, transcript: &[Block]) -> Option<Phase> {
    if compacting {
        return Some(Phase::Compacting);
    }
    if !generating {
        return None;
    }
    let running = transcript.iter().rev().find_map(|b| match b {
        Block::Tool {
            name,
            args_preview,
            status: ToolStatus::Running,
            ..
        } => Some(Phase::Tool(name.clone(), args_preview.clone())),
        _ => None,
    });
    if running.is_some() {
        return running;
    }
    Some(match transcript.last() {
        Some(Block::Thinking { .. }) => Phase::Thinking,
        Some(Block::Assistant { .. }) => Phase::Writing,
        _ => Phase::Waiting,
    })
}

/// The words for a phase.
fn phase_text(p: &Phase) -> String {
    match p {
        Phase::Compacting => "compacting context…".to_string(),
        Phase::Tool(name, preview) => {
            format!("{} {} …", name, super::toollabel::label(name, preview, 30))
        }
        Phase::Thinking => "thinking…".to_string(),
        Phase::Writing => "writing…".to_string(),
        Phase::Waiting => "waiting for the model…".to_string(),
    }
}

/// The branch as it is shown: shortened to `max` cells, never fewer than [`MIN_BRANCH`].
const MIN_BRANCH: usize = 8;

/// Cells the left side of the status bar keeps before the right-hand message is sized: enough
/// for `enter send · F1 help`, or the tool that is running.
const LEFT_FLOOR: usize = 24;

/// One status bar of `width` cells: `left  ·  right   branch`. The branch is placed first, at the
/// far right, and keeps at least [`MIN_BRANCH`] cells (a long name is cut with `…`, never
/// dropped). The rest is fitted into what remains: the right-hand message wins space over the
/// left side, and the idle hints lose their lowest-priority entries first. While a turn runs
/// `activity` is the left side and the hints are not shown.
fn status_line(
    activity: Option<&str>,
    hints: &[(&str, u8)],
    right: &str,
    right_style: Style,
    branch: &str,
    width: usize,
) -> Vec<Span<'static>> {
    // The branch gets its cells first: " ⎇ name", at most a third of the bar, at least MIN_BRANCH.
    let branch_name = if branch.is_empty() {
        String::new()
    } else {
        let cap = (width / 3).max(MIN_BRANCH).min(width.saturating_sub(2));
        ellipsize(branch, cap)
    };
    let branch_w = if branch_name.is_empty() {
        0
    } else {
        branch_name.chars().count() + 3
    };
    let body = width.saturating_sub(branch_w);
    // The left side (hints, or what the turn is doing) keeps a floor of cells before the
    // right-hand message is sized, so a long model name or status never squeezes it out; the
    // message gets the rest and is cut with `…`.
    let floor = LEFT_FLOOR.min(body * 3 / 5);
    let right_full = right.chars().count();
    let room = body.saturating_sub(right_full + 2).max(floor);
    let left = match activity {
        Some(a) => ellipsize(a, room),
        None => fit_hints(hints, room),
    };
    let right = ellipsize(right, body.saturating_sub(left.chars().count() + 2));
    let gap = body.saturating_sub(left.chars().count() + right.chars().count());
    let mut spans = vec![
        Span::styled(left, Style::default().fg(Color::DarkGray)),
        Span::raw(" ".repeat(gap)),
        Span::styled(right, right_style),
    ];
    if branch_w > 0 {
        spans.push(Span::styled(" ⎇ ", Style::default().fg(Color::DarkGray)));
        spans.push(Span::styled(branch_name, Style::default().fg(Color::Cyan)));
    }
    spans
}

/// `collapse_thinking`: render a thinking block as its one-line summary. `expand_tools`: show a
/// tool's output (capped) under its row instead of the one-line summary.
fn block_lines(
    b: &Block,
    theme: &Theme,
    collapse_thinking: bool,
    expand_tools: bool,
) -> Vec<Line<'static>> {
    let mut out = vec![];
    match b {
        Block::User(t) => {
            for (i, l) in t.split('\n').enumerate() {
                if i == 0 {
                    out.push(Line::from(vec![
                        Span::styled(
                            "❯ ",
                            theme.base().fg(theme.user).add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(l.to_string(), theme.base().fg(theme.user)),
                    ]));
                } else {
                    out.push(Line::from(Span::styled(
                        format!("  {l}"),
                        theme.base().fg(theme.user),
                    )));
                }
            }
        }
        // Chain-of-thought: dimmed italic with a left rail (see format::render_thinking).
        Block::Thinking { text } if collapse_thinking => {
            out.extend(super::format::render_thinking_collapsed(text, theme))
        }
        Block::Thinking { text } => out.extend(super::format::render_thinking(text, theme)),
        // Assistant output follows the OUTPUT_FORMAT contract; render it as styled lines.
        Block::Assistant { text } => out.extend(super::format::render(text, theme)),
        Block::Tool {
            name,
            args_preview,
            summary,
            status,
            diff_stats,
            output,
            ..
        } => {
            // Status glyph first so a column of tool calls scans like a checklist.
            let (glyph, glyph_color) = match status {
                ToolStatus::Running => ("…", theme.warning),
                ToolStatus::Success => ("✓", theme.success),
                ToolStatus::Failed => ("✗", theme.error),
            };
            let mut head = vec![
                Span::styled(format!("{glyph} "), theme.base().fg(glyph_color)),
                Span::styled(
                    format!("{name} "),
                    theme.accent_style().add_modifier(Modifier::BOLD),
                ),
            ];
            if !args_preview.is_empty() {
                head.push(Span::styled(
                    super::toollabel::label(name, args_preview, 80),
                    theme.muted_style(),
                ));
            }
            if *status == ToolStatus::Success {
                if let Some((a, d)) = diff_stats {
                    head.push(Span::styled(
                        format!("  +{a} −{d}"),
                        theme.base().fg(theme.info),
                    ));
                }
            }
            out.push(Line::from(head));
            if !summary.is_empty() && *status != ToolStatus::Running {
                let style = match status {
                    ToolStatus::Success => theme.muted_style(),
                    _ => theme.base().fg(theme.error),
                };
                let (rows, hidden) = if expand_tools && !output.is_empty() {
                    super::toollabel::output_lines(output, EXPANDED_TOOL_LINES, 200)
                } else {
                    (summary.split('\n').take(3).map(str::to_string).collect(), 0)
                };
                for l in rows {
                    out.push(Line::from(Span::styled(format!("  {l}"), style)));
                }
                if hidden > 0 {
                    out.push(Line::from(Span::styled(
                        format!("  … {hidden} more lines"),
                        theme.muted_style(),
                    )));
                }
            }
        }
        Block::Footer(text) => out.push(Line::from(Span::styled(
            format!("  {text}"),
            theme.muted_style().add_modifier(Modifier::DIM),
        ))),
        Block::Note(kind, msg) => {
            let color = match kind {
                NoteKind::Info => theme.info,
                _ => theme.error,
            };
            let mut note = Line::from(Span::styled(msg.clone(), theme.base().fg(color)));
            note.alignment = Some(Alignment::Center);
            out.push(note);
        }
    }
    out
}

/// Wrap width (cells; 0 = screen too narrow) and visible row count for the input box on a
/// `screen_w` x `screen_h` terminal. The text is word-wrapped (display only — the sent text is
/// never modified) to the box width minus one spare cell, which always exists for the caret at
/// the end of a full row and for a hanging space. The box grows with the content up to a third
/// of the screen (at least 5, at most 12 rows).
fn input_metrics(lines: &[String], screen_w: u16, screen_h: u16) -> (usize, u16) {
    if screen_w < 4 {
        return (0, 1);
    }
    let wrap_w = (screen_w.saturating_sub(3)) as usize;
    let rows = wrap::layout(lines, wrap_w.max(1)).len();
    let max_rows = (screen_h as usize / 3).clamp(5, 12);
    (wrap_w.max(1), rows.clamp(1, max_rows) as u16)
}

/// Popup of completion candidates, floating just above the input box and left-aligned to the
/// token being completed (clamped to the screen). `bounds` is the area it may cover (the
/// transcript body). The list scrolls to keep the highlighted row visible.
fn draw_completion(
    f: &mut Frame,
    input: &super::Editor,
    popup: Option<&super::complete::Popup>,
    input_inner: Rect,
    bounds: Rect,
    theme: &Theme,
) {
    use ratatui::widgets::Clear;
    let Some(p) = popup else { return };
    if bounds.height < 3 || bounds.width < 12 {
        return;
    }
    let rows = p
        .items
        .len()
        .min(super::complete::VISIBLE_ROWS)
        .min(bounds.height as usize - 2);
    let label_w = p
        .items
        .iter()
        .map(|i| i.label.chars().map(wrap::cell_width).sum::<usize>())
        .max()
        .unwrap_or(0);
    let detail_w = p
        .items
        .iter()
        .map(|i| i.detail.chars().count())
        .max()
        .unwrap_or(0);
    let want = label_w + if detail_w > 0 { detail_w + 2 } else { 0 } + 4;
    let width = want.clamp(20, bounds.width as usize) as u16;
    // Anchor under the token: its display column within the caret's wrapped row.
    let w = (input_inner.width as usize).saturating_sub(1).max(1);
    let line = &input.lines[p.ctx.row];
    let chars: Vec<char> = line.chars().collect();
    let rows_of_line = wrap::wrap_rows(line, w);
    let anchor = rows_of_line
        .get(wrap::row_of(&rows_of_line, p.ctx.start))
        .map_or(0, |r| wrap::cells_between(&chars, r.start, p.ctx.start));
    let x = (input_inner.x + anchor as u16)
        .min(bounds.right().saturating_sub(width))
        .max(bounds.x);
    let height = rows as u16 + 2;
    let area = Rect::new(
        x,
        input_inner
            .y
            .saturating_sub(1)
            .saturating_sub(height)
            .max(bounds.y),
        width,
        height,
    );

    let top = p
        .sel
        .saturating_sub(rows.saturating_sub(1))
        .min(p.items.len() - rows);
    let inner_w = width as usize - 2;
    let mut lines: Vec<Line<'static>> = Vec::with_capacity(rows);
    for (i, item) in p.items.iter().enumerate().skip(top).take(rows) {
        let selected = i == p.sel;
        let base = if selected {
            theme.base().add_modifier(Modifier::REVERSED)
        } else {
            theme.base()
        };
        let mut label = item.label.clone();
        let max_label = inner_w.saturating_sub(1);
        if label.chars().count() > max_label {
            // keep the tail of a long path: the end is what tells candidates apart
            let tail: String = label
                .chars()
                .rev()
                .take(max_label.saturating_sub(1))
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            label = format!("…{tail}");
        }
        let used = label.chars().count();
        let mut spans = vec![Span::styled(format!(" {label}"), base)];
        let mut fill = inner_w.saturating_sub(used + 1);
        if !item.detail.is_empty() && fill > 3 {
            let d: String = item.detail.chars().take(fill - 2).collect();
            fill -= d.chars().count() + 2;
            spans.push(Span::styled(
                format!("  {d}"),
                if selected { base } else { theme.muted_style() },
            ));
        }
        spans.push(Span::styled(" ".repeat(fill), base));
        lines.push(Line::from(spans));
    }
    let title = if p.items.len() > rows {
        format!(" {}/{} ", p.sel + 1, p.items.len())
    } else {
        String::new()
    };
    f.render_widget(Clear, area);
    f.render_widget(
        Paragraph::new(lines).block(
            WBlock::default()
                .borders(Borders::ALL)
                .border_style(theme.accent_style())
                .title(Span::styled(title, theme.muted_style()))
                .title_bottom(Span::styled(" tab accept · ↑↓ ", theme.muted_style()))
                .style(theme.base()),
        ),
        area,
    );
}

/// Draw the wrapped input text (with caret) into `inner`, scrolled to keep the caret row visible.
fn draw_input_text(
    f: &mut Frame,
    inner: Rect,
    input: &super::Editor,
    ghost: Option<&str>,
    theme: &Theme,
) {
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let h = inner.height as usize;
    let w = (inner.width as usize).saturating_sub(1).max(1);
    let layout = wrap::layout(&input.lines, w);
    let caret_v = input.visual_row(w);
    let start = caret_v.saturating_sub(h - 1);
    let mut lines: Vec<Line<'static>> = Vec::with_capacity(h);
    for (v, (li, row)) in layout.iter().enumerate().skip(start).take(h) {
        let caret_col = (v == caret_v).then_some(input.col);
        lines.push(input_row_line(
            &input.lines[*li],
            *row,
            caret_col,
            ghost,
            inner.width as usize,
            theme,
        ));
    }
    while lines.len() < h {
        lines.push(Line::default());
    }
    f.render_widget(Paragraph::new(lines), inner);
}

/// One visual row of the input: the chars of `row` within logical `line`. `caret_col` is the
/// caret's char column when the caret is on this row; it is drawn reversed (a reversed space
/// when it sits past the last char). `ghost` is dimmed suggestion text drawn right after an
/// end-of-row caret; it is left out unless it fits whole in the `width` cells of the row.
fn input_row_line(
    line: &str,
    row: wrap::Row,
    caret_col: Option<usize>,
    ghost: Option<&str>,
    width: usize,
    theme: &Theme,
) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    for (i, ch) in line
        .chars()
        .enumerate()
        .skip(row.start)
        .take(row.end - row.start)
    {
        let at_caret = caret_col == Some(i);
        let style = if at_caret {
            theme.base().add_modifier(Modifier::REVERSED)
        } else {
            theme.base()
        };
        spans.push(Span::styled(ch.to_string(), style));
    }
    if caret_col.is_some_and(|c| c >= row.end) {
        spans.push(Span::styled(
            " ",
            theme.base().add_modifier(Modifier::REVERSED),
        ));
        if let Some(g) = ghost {
            let used: usize = line
                .chars()
                .skip(row.start)
                .take(row.end - row.start)
                .map(wrap::cell_width)
                .sum();
            let need: usize = g.chars().map(wrap::cell_width).sum();
            if used + 1 + need <= width {
                spans.push(Span::styled(g.to_string(), theme.muted_style()));
            }
        }
    }
    Line::from(spans)
}

/// Which models the sidebar MODELS section shows: the local (llmster) model in use — or the
/// local default when a Copilot model is selected — plus the selected Copilot model, if any.
fn sidebar_model_picks<'a>(
    models: &'a [crate::llmster::ModelInfo],
    active_id: Option<&str>,
) -> (
    Option<&'a crate::llmster::ModelInfo>,
    Option<&'a crate::llmster::ModelInfo>,
) {
    let is_active = |m: &&crate::llmster::ModelInfo| Some(m.id.as_str()) == active_id;
    let local = models
        .iter()
        .find(|m| !m.via_copilot && is_active(m))
        .or_else(|| models.iter().find(|m| !m.via_copilot && m.loaded))
        .or_else(|| models.iter().find(|m| !m.via_copilot));
    let cp = active_id.and_then(|id| models.iter().find(|m| m.via_copilot && m.id == id));
    (local, cp)
}

/// Sidebar TOOLS body: the built-ins actually enabled on ONE line (the sidebar wraps it), then
/// any `allow_tools` entries that match nothing, flagged `name?` in the warning colour so a typo
/// or stale name is not mistaken for a working tool. Empty when there is nothing to show.
fn tool_rows(enabled: &[String], unknown: &[String], theme: &Theme) -> Vec<Line<'static>> {
    if enabled.is_empty() && unknown.is_empty() {
        return vec![];
    }
    let mut spans = vec![Span::styled(
        format!("  {}", enabled.join(" · ")),
        theme.base(),
    )];
    for (i, t) in unknown.iter().enumerate() {
        let sep = if i == 0 && enabled.is_empty() {
            ""
        } else {
            " · "
        };
        spans.push(Span::styled(
            format!("{sep}{t}?"),
            theme.base().fg(theme.warning),
        ));
    }
    vec![Line::from(spans)]
}

/// Draw the sidebar. Lines wrap rather than clip: a long model id or the
/// "no /chat/completions" warning must stay fully readable in the narrow column.
fn draw_sidebar(f: &mut Frame, area: Rect, lines: Vec<Line<'static>>) {
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), area);
}

fn sidebar_lines(app: &App, theme: &Theme) -> Vec<Line<'static>> {
    let mut out = vec![Line::from(Span::styled(
        "MODELS",
        theme.accent_style().add_modifier(Modifier::BOLD),
    ))];
    if app.models.is_empty() {
        out.push(Line::from(Span::styled(
            "  (none listed)",
            theme.muted_style(),
        )));
    } else {
        // IDE-style (VS Code / Cursor): the sidebar shows what is actually selected, not
        // the whole catalog — the local llmster model plus the GitHub Copilot model when
        // one is pinned. The full list lives in the ctrl+l picker.
        let active_id = app.active_model.as_deref();
        let (local_pick, cp_pick) = sidebar_model_picks(&app.models, active_id);
        if let Some(m) = local_pick {
            let active = active_id == Some(m.id.as_str());
            let mark = if m.loaded { "⚡" } else { "·" };
            let style = if active {
                theme.base().fg(theme.accent).add_modifier(Modifier::BOLD)
            } else {
                theme.muted_style() // local default shown while a GHE model is selected
            };
            // thinking level rides next to the active model: "⚡ qwen4 (high)"
            let effort = if active {
                format!(" ({})", effort_label(app))
            } else {
                String::new()
            };
            out.push(Line::from(vec![
                Span::styled(format!("  {mark} "), style),
                Span::styled(m.id.clone(), style),
                Span::styled(effort, theme.muted_style()),
            ]));
        }
        if let Some(m) = cp_pick {
            // Selected Copilot model: cloud mark + [gh] tag so the provider is unmissable.
            let effort = format!(" ({})", effort_label(app));
            out.push(Line::from(vec![
                Span::styled(
                    "  ☁ ",
                    theme.base().fg(theme.accent).add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("{} [gh]", m.id),
                    theme.base().fg(theme.accent).add_modifier(Modifier::BOLD),
                ),
                Span::styled(effort, theme.muted_style()),
            ]));
            // A pinned model that can't serve /chat/completions would 400 on every turn —
            // say so right in the sidebar instead of failing silently.
            if !m.chat_completions {
                out.push(Line::from(Span::styled(
                    "    ⚠ no /chat/completions support",
                    theme.base().fg(theme.warning),
                )));
            }
        }
    }
    out.push(Line::default());
    out.push(Line::from(Span::styled(
        "TOOLS",
        theme.accent_style().add_modifier(Modifier::BOLD),
    )));
    out.extend(tool_rows(&app.builtin_tools, &app.unknown_tools, theme));
    // SERVICES: MCP servers and LSP servers share one section and one visual language —
    // name + status dot, plus a diagnostic count for LSP servers that reported problems.
    let show_lsp = !app.lsp_status.is_empty() || app.cfg.lsp.enabled;
    if !app.mcp_status.is_empty() || show_lsp {
        out.push(Line::default());
        out.push(Line::from(Span::styled(
            "SERVICES",
            theme.accent_style().add_modifier(Modifier::BOLD),
        )));
        for (name, alive) in &app.mcp_status {
            let dot = if *alive { "●" } else { "○" };
            let style = if *alive {
                theme.base().fg(theme.success)
            } else {
                theme.base().fg(theme.error)
            };
            out.push(Line::from(vec![
                Span::styled(format!("  mcp {name} "), theme.muted_style()),
                Span::styled(dot, style),
            ]));
        }
        if show_lsp && app.lsp_status.is_empty() {
            out.push(Line::from(Span::styled(
                "  lsp: none yet — edits start them",
                theme.muted_style(),
            )));
        }
        for (name, alive, errors, warnings) in &app.lsp_status {
            // The dot is binary (alive/dead); severity lives in the badge colors below.
            let dot = if *alive { "●" } else { "○" };
            let style = if !*alive || *errors > 0 {
                theme.base().fg(theme.error)
            } else if *warnings > 0 {
                theme.base().fg(theme.warning)
            } else {
                theme.base().fg(theme.success)
            };
            let mut line = vec![
                Span::styled(format!("  {name} "), theme.muted_style()),
                Span::styled(dot.to_string(), style),
            ];
            // Errors and warnings are counted apart: a server with only warnings is not
            // "broken", and one with errors must not hide behind a warning-colored badge.
            if *errors > 0 {
                line.push(Span::styled(
                    format!(" {}⚠", errors),
                    theme.base().fg(theme.error),
                ));
            }
            if *warnings > 0 {
                line.push(Span::styled(
                    format!(" ~{}", warnings),
                    theme.base().fg(theme.warning),
                ));
            }
            out.push(Line::from(line));
            // What the server is busy with, on its own line so a long label wraps by itself.
            if let Some(label) = lsp_activity_of(&app.lsp_activity, name, *alive) {
                out.push(Line::from(Span::styled(
                    format!("    ↻ {label}"),
                    theme.muted_style(),
                )));
            }
        }
        // Languages whose server binary is missing from $PATH — actionable hint.
        if show_lsp {
            for hint in &app.lsp_missing {
                out.push(Line::from(Span::styled(
                    format!("  ⚠ {hint}"),
                    theme.base().fg(theme.warning),
                )));
            }
        }
    }
    // Context occupancy: block bar with threshold marker plus exact token counts. Built last
    // but shown first — it is the figure that changes every turn.
    let ctx_start = out.len();
    let budget = super::context_budget(app);
    if budget > 0 {
        out.push(Line::default());
        out.push(Line::from(Span::styled(
            "CONTEXT",
            theme.accent_style().add_modifier(Modifier::BOLD),
        )));
        // The sidebar is 30 wide; render a slightly narrower bar than the title's.
        let used = ctx_used(app);
        let thr = app.cfg.context.threshold.fraction() as f64;
        let frac = used as f64 / budget as f64;
        let cells: Vec<char> = ctx_bar_cells(frac, thr, 20).chars().collect();
        let fill_color = ctx_zone_color(frac, thr, theme);
        out.push(Line::from(Span::styled(
            cells.into_iter().collect::<String>(),
            theme.base().fg(fill_color),
        )));
        let auto = if app.cfg.context.auto_compact {
            format!("auto@{:.0}%", app.cfg.context.threshold.fraction() * 100.0)
        } else {
            "auto off".into()
        };
        // [gh] tag: the budget is the selected Copilot model's own window, not the config.
        let gh_tag = if super::gh_context_window(&app.models, app.active_model.as_deref()).is_some()
        {
            " [gh]"
        } else {
            ""
        };
        out.push(Line::from(Span::styled(
            format!(
                "  {} / {} tok · {auto}{gh_tag}",
                fmt_tokens(used),
                fmt_tokens(budget)
            ),
            theme.muted_style(),
        )));
    }
    let mut ctx_part = out.split_off(ctx_start);
    if !ctx_part.is_empty() {
        ctx_part.remove(0); // the blank separator that preceded it
        ctx_part.push(Line::default());
        ctx_part.extend(out);
        return ctx_part;
    }
    out
}

// ---------------------------------------------------------------------------
// Settings view
// ---------------------------------------------------------------------------

fn draw_settings(f: &mut Frame, app: &App, st: &SettingsState) {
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
    status: Option<&(String, super::MsgKind)>,
    theme: &Theme,
) -> Vec<Line<'static>> {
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
    // Prompt pseudo-row, in the last section.
    let sel = st.sel == super::PROMPT_ROW;
    let preview: String = prompt.chars().take(60).collect();
    lines.push(Line::from(vec![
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
    ]));
    lines.push(Line::default());
    // What the selected row accepts.
    let hint = SETTINGS_HINTS
        .get(st.sel)
        .copied()
        .unwrap_or("enter opens the system prompt editor");
    lines.push(Line::from(Span::styled(
        format!("  {hint}"),
        theme.muted_style(),
    )));
    // Save/validate feedback lands in status_msg; the settings box covers the main
    // status bar, so mirror it into the footer or Ctrl+S would look like a no-op.
    let footer = match status {
        Some((msg, kind)) => {
            let style = match kind {
                super::MsgKind::Error => theme.base().fg(theme.error),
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
    };
    lines.push(footer);
    lines
}

// ---------------------------------------------------------------------------
// Prompt editor view
// ---------------------------------------------------------------------------

fn draw_prompt_editor(f: &mut Frame, app: &App, st: &PromptEditState) {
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

fn draw_diff(f: &mut Frame, app: &App, st: &DiffState) {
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

// ---------------------------------------------------------------------------
// Models view
// ---------------------------------------------------------------------------

fn draw_models(f: &mut Frame, app: &App, st: &ModelState) {
    let theme = Theme::by_name(&app.cfg.ui.theme);
    if theme.bg != Color::Reset {
        f.render_widget(Fill::new(" ").style(theme.base()), f.area());
    }
    let area = f.area();

    let mut lines: Vec<Line<'static>> = vec![Line::default()];
    if app.models.is_empty() {
        lines.push(Line::from(Span::styled(
            "no models listed — press r to retry",
            theme.muted_style(),
        )));
    }
    for (i, m) in app.models.iter().enumerate() {
        let sel = st.sel == i;
        let active = app.active_model.as_deref() == Some(m.id.as_str());
        // Copilot models that don't serve /chat/completions (re's only wire today) are
        // listed but visibly dimmed with the reason — pinning one would 400 on first use.
        let unusable = m.via_copilot && !m.chat_completions;
        let mark = if m.loaded { "⚡" } else { "·" };
        let style = if active {
            theme.base().fg(theme.accent).add_modifier(Modifier::BOLD)
        } else if unusable {
            theme.muted_style()
        } else if m.loaded {
            theme.base()
        } else {
            theme.muted_style()
        };
        let ctx = m
            .context_length
            .map(|c| format!(" · {}k ctx", c / 1024))
            .unwrap_or_default();
        lines.push(Line::from(vec![
            Span::styled(
                format!("{} ", if sel { "→" } else { "  " }),
                theme.accent_style(),
            ),
            Span::styled(format!("{mark} "), style),
            Span::styled(m.id.clone(), style),
            // Provider tag: Copilot-sourced models are marked so the merged list is readable.
            Span::styled(
                if m.via_copilot { " [gh]" } else { "" },
                theme.muted_style(),
            ),
            Span::styled(
                if unusable {
                    "  (no /chat/completions — not usable yet)"
                } else {
                    ""
                },
                theme.base().fg(theme.warning),
            ),
            Span::styled(format!(" {}{ctx}", m.display_name), theme.muted_style()),
        ]));
    }
    lines.push(Line::default());
    lines.push(Line::from(Span::styled(
        "enter pin · a auto-detect · r refresh · esc close",
        theme.muted_style(),
    )));

    // Border title names the provider so a GHE login is distinguishable from github.com:
    // " models — acme.ghe.com (GHE copilot) ", " models — github.com (copilot) ", or the
    // local server URL.
    f.render_widget(
        WBlock::default()
            .borders(Borders::ALL)
            .border_style(theme.border_style())
            .title(format!(" models — {} ", st.provider))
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

// ---------------------------------------------------------------------------
// Sessions view
// ---------------------------------------------------------------------------

fn draw_sessions(f: &mut Frame, app: &App, st: &SessionState) {
    let theme = Theme::by_name(&app.cfg.ui.theme);
    if theme.bg != Color::Reset {
        f.render_widget(Fill::new(" ").style(theme.base()), f.area());
    }
    let area = f.area();

    let mut lines: Vec<Line<'static>> = vec![Line::default()];
    if st.list.is_empty() {
        lines.push(Line::from(Span::styled(
            "no sessions for this directory yet — they appear after the first completed turn",
            theme.muted_style(),
        )));
    }
    let now = crate::session::now_ms();
    for (i, info) in st.list.iter().enumerate() {
        let sel = st.sel == i;
        let active = app
            .session
            .as_ref()
            .is_some_and(|s| s.meta.id == info.meta.id);
        let marker_style = if sel {
            theme.accent_style().add_modifier(Modifier::BOLD)
        } else {
            theme.muted_style()
        };
        let base = if active {
            theme.base().fg(theme.accent).add_modifier(Modifier::BOLD)
        } else {
            theme.base()
        };
        let short_id: String = info.meta.id.chars().take(12).collect();
        lines.push(Line::from(vec![
            Span::styled(format!("{} ", if sel { "→" } else { "  " }), marker_style),
            Span::styled(
                format!("{:<9}", crate::session::format_age(info.updated_ms, now)),
                theme.muted_style(),
            ),
            Span::styled(format!("s:{short_id}"), base),
            if active {
                Span::styled("  ● current", base)
            } else {
                Span::raw("")
            },
            Span::styled(format!("  {} ", info.meta.model), theme.muted_style()),
            Span::styled(format!("“{}”", info.title), base),
            Span::styled(format!("  ({} msgs)", info.msg_count), theme.muted_style()),
        ]));
    }
    lines.push(Line::default());
    let footer = match st.pending_delete {
        Some(i) if st.list.get(i).is_some() => Line::from(vec![
            Span::styled(
                "enter resume · d delete (twice) · n new · r refresh · esc close   ",
                theme.muted_style(),
            ),
            Span::styled(
                format!("press d again to delete {}", st.list[i].meta.id),
                theme.base().fg(theme.error).add_modifier(Modifier::BOLD),
            ),
        ]),
        _ => Line::from(Span::styled(
            "enter resume · d delete (twice) · n new · r refresh · esc close",
            theme.muted_style(),
        )),
    };
    lines.push(footer);

    f.render_widget(
        WBlock::default()
            .borders(Borders::ALL)
            .border_style(theme.border_style())
            .title(format!(" sessions — {} ", app.root.display()))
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

/// `/login` overlay: saved Copilot logins (most recent last, marked ● when it is the account
/// in use), two action rows, URL-entry and waiting-for-approval states.
fn draw_login(f: &mut Frame, app: &App, st: &LoginState) {
    let theme = Theme::by_name(&app.cfg.ui.theme);
    if theme.bg != Color::Reset {
        f.render_widget(Fill::new(" ").style(theme.base()), f.area());
    }
    let area = f.area();

    let mut lines: Vec<Line<'static>> = vec![Line::default()];
    // The account currently serving requests (matched by token against the live context).
    let active_token = app.copilot_ctx.as_ref().map(|(_, t)| t.clone());
    if st.sessions.is_empty() {
        lines.push(Line::from(Span::styled(
            "no GitHub logins yet — pick an action below (or run `re auth login`)",
            theme.muted_style(),
        )));
    }
    for (i, a) in st.sessions.iter().enumerate() {
        let sel = st.sel == i;
        let marker_style = if sel {
            theme.accent_style().add_modifier(Modifier::BOLD)
        } else {
            theme.muted_style()
        };
        let base = theme.base();
        let host = a.enterprise_domain.as_deref().unwrap_or("github.com");
        let ep = a
            .api_endpoint
            .clone()
            .unwrap_or_else(|| copilot::copilot_base_url(a.enterprise_domain.as_deref()));
        lines.push(Line::from(vec![
            Span::styled(format!("{} ", if sel { "→" } else { "  " }), marker_style),
            Span::styled(host.to_string(), base.add_modifier(Modifier::BOLD)),
            if active_token.as_deref() == Some(a.token.as_str()) {
                Span::styled("  ● in use", theme.accent_style())
            } else {
                Span::raw("")
            },
            Span::styled(format!("  {ep}"), theme.muted_style()),
            Span::styled(
                format!("  token {}…", a.token.chars().take(8).collect::<String>()),
                theme.muted_style(),
            ),
        ]));
    }
    // Action rows (after the session rows).
    let actions = ["log in to github.com…", "log in to GitHub Enterprise…"];
    for (j, label) in actions.iter().enumerate() {
        let i = st.sessions.len() + j;
        let sel = st.sel == i && !st.entering_url && st.waiting.is_none();
        lines.push(Line::from(vec![
            Span::styled(
                format!("{} ", if sel { "→" } else { "  " }),
                if sel {
                    theme.accent_style().add_modifier(Modifier::BOLD)
                } else {
                    theme.muted_style()
                },
            ),
            Span::styled(
                *label,
                if sel {
                    theme.base()
                } else {
                    theme.muted_style()
                },
            ),
        ]));
    }
    lines.push(Line::default());
    if let Some(w) = &st.waiting {
        let host = w.host.as_deref().unwrap_or("github.com");
        lines.push(Line::from(Span::styled(
            format!("logging in to {host} — open {} ", w.verification_uri),
            theme.base(),
        )));
        lines.push(Line::from(Span::styled(
            format!("and enter code: {}", w.user_code),
            theme.accent_style().add_modifier(Modifier::BOLD),
        )));
        lines.push(Line::from(Span::styled(
            "waiting for you to approve in the browser… (esc closes; login finishes in background)",
            theme.muted_style(),
        )));
    } else if st.entering_url {
        lines.push(Line::from(vec![
            Span::styled("GHE URL: ", theme.base()),
            Span::styled(
                st.url.clone(),
                theme.accent_style().add_modifier(Modifier::BOLD),
            ),
            Span::styled("▏", theme.muted_style()),
            Span::styled("   (enter start · esc cancel)", theme.muted_style()),
        ]));
    }
    let footer = match st.pending_logout {
        Some(i) if st.sessions.get(i).is_some() => Line::from(vec![
            Span::styled(
                "enter select · d logout (twice) · esc close   ",
                theme.muted_style(),
            ),
            Span::styled(
                format!(
                    "press d again to log out of {}",
                    st.sessions[i]
                        .enterprise_domain
                        .as_deref()
                        .unwrap_or("github.com")
                ),
                theme.base().fg(theme.error).add_modifier(Modifier::BOLD),
            ),
        ]),
        _ => Line::from(Span::styled(
            "enter select · d logout (twice) · esc close",
            theme.muted_style(),
        )),
    };
    lines.push(footer);

    f.render_widget(
        WBlock::default()
            .borders(Borders::ALL)
            .border_style(theme.border_style())
            .title(" login — GitHub accounts ")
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

/// `text` as spans where the char ranges in `hits` use `hit` and the rest `base`.
fn highlight_spans(
    text: &str,
    hits: &[(usize, usize)],
    base: Style,
    hit: Style,
) -> Vec<Span<'static>> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut pos = 0;
    for &(a, b) in hits {
        let (a, b) = (a.min(chars.len()), b.min(chars.len()));
        if a > pos {
            out.push(Span::styled(chars[pos..a].iter().collect::<String>(), base));
        }
        if b > a {
            out.push(Span::styled(chars[a..b].iter().collect::<String>(), hit));
        }
        pos = pos.max(b);
    }
    if pos < chars.len() {
        out.push(Span::styled(chars[pos..].iter().collect::<String>(), base));
    }
    out
}

fn draw_history_search(f: &mut Frame, app: &App, st: &HistSearchState) {
    draw_history_view(f, &Theme::by_name(&app.cfg.ui.theme), st);
}

fn draw_history_view(f: &mut Frame, theme: &Theme, st: &HistSearchState) {
    if theme.bg != Color::Reset {
        f.render_widget(Fill::new(" ").style(theme.base()), f.area());
    }
    let area = f.area();
    f.render_widget(
        WBlock::default()
            .borders(Borders::ALL)
            .border_style(theme.border_style())
            .title(" history ")
            .style(theme.base()),
        area,
    );
    let inner = Rect::new(
        area.x + 1,
        area.y + 1,
        area.width.saturating_sub(2),
        area.height.saturating_sub(2),
    );
    let words = super::histsearch::tokens(&st.query);
    let mut lines: Vec<Line<'static>> = vec![Line::from(vec![
        Span::styled("search ", theme.muted_style()),
        Span::styled(st.query.clone(), theme.base()),
        Span::styled("▏", theme.accent_style()),
    ])];
    lines.push(Line::default());
    // Rows left for results: query + blank above, blank + footer below.
    let rows = (inner.height as usize).saturating_sub(4).max(1);
    if st.results.is_empty() {
        let msg = if st.query.trim().is_empty() {
            "no saved prompts yet — they appear after you send one"
        } else {
            "no prompt contains all of those words"
        };
        lines.push(Line::from(Span::styled(msg, theme.muted_style())));
    }
    let start = super::histsearch::window_start(st.sel, st.results.len(), rows);
    let label_w = (inner.width as usize).saturating_sub(4).max(8);
    for (i, prompt) in st.results.iter().enumerate().skip(start).take(rows) {
        let sel = i == st.sel;
        let mut label = super::histsearch::label(prompt);
        // More lines than the one shown: say so, so a multi-line prompt isn't a surprise.
        let extra = prompt.trim().lines().count().saturating_sub(1);
        let tail = if extra > 0 {
            format!("  (+{extra} lines)")
        } else {
            String::new()
        };
        label = ellipsize(&label, label_w.saturating_sub(tail.chars().count()));
        let hits = super::histsearch::hit_ranges(&label, &words);
        let base = if sel {
            theme.base().add_modifier(Modifier::BOLD)
        } else {
            theme.base()
        };
        let hit = theme
            .accent_style()
            .add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
        let mut spans = vec![Span::styled(
            format!("{} ", if sel { "→" } else { " " }),
            if sel {
                theme.accent_style()
            } else {
                theme.muted_style()
            },
        )];
        spans.extend(highlight_spans(&label, &hits, base, hit));
        if !tail.is_empty() {
            spans.push(Span::styled(tail, theme.muted_style()));
        }
        lines.push(Line::from(spans));
    }
    // Pin the footer to the last row.
    while lines.len() + 1 < inner.height as usize {
        lines.push(Line::default());
    }
    let count = if st.results.is_empty() {
        String::new()
    } else {
        format!("{}/{}  ", st.sel + 1, st.results.len())
    };
    let hints = fit_hints(
        &[
            ("enter use", 0),
            ("esc close", 1),
            ("↑↓ select", 2),
            ("del remove", 3),
            ("ctrl+r next", 4),
        ],
        (inner.width as usize).saturating_sub(count.chars().count()),
    );
    lines.push(Line::from(Span::styled(
        format!("{count}{hints}"),
        theme.muted_style(),
    )));
    f.render_widget(Paragraph::new(lines), inner);
}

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
                "resume a turn that stopped before the model answered (rate limit, lost connection)",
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

fn draw_help(f: &mut Frame, app: &mut App) {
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

    fn render_input(
        lines: &[&str],
        row: usize,
        col: usize,
        w: u16,
        h: u16,
    ) -> (ratatui::buffer::Buffer, u16) {
        use ratatui::{Terminal, backend::TestBackend};
        let lines: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
        let (_, n) = input_metrics(&lines, w, 30);
        let editor = super::super::Editor { lines, row, col };
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| {
            // same geometry as draw_main: the box is `w` wide, its inner area `w - 2`
            let inner = Rect::new(0, 0, w - 2, n);
            draw_input_text(f, inner, &editor, None, &Theme::by_name("dark"));
        })
        .unwrap();
        (term.backend().buffer().clone(), n)
    }

    fn settings_state(sel: usize) -> SettingsState {
        let mut st = SettingsState {
            sel,
            ..Default::default()
        };
        for (i, v) in [
            "http://a:1",
            "",
            "0.7",
            "0.8",
            "20",
            "auto",
            "on",
            "auto",
            "2",
            "dark",
        ]
        .iter()
        .enumerate()
        {
            st.edits[i] = v.to_string();
        }
        st
    }

    fn page_text(sel: usize) -> Vec<String> {
        let lines = settings_lines(
            &settings_state(sel),
            "be brief",
            None,
            &Theme::by_name("dark"),
        );
        lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    #[test]
    fn settings_page_fits_a_24_row_terminal_and_groups_the_compaction_rows() {
        let text = page_text(0);
        assert!(
            text.len() + 2 <= 24,
            "{} lines + border must fit 24 rows:\n{}",
            text.len(),
            text.join("\n")
        );
        let at = |needle: &str| {
            text.iter()
                .position(|l| l.contains(needle))
                .unwrap_or_else(|| panic!("no {needle}"))
        };
        assert_eq!(
            at("context.threshold"),
            at("context.auto_compact") + 1,
            "adjacent rows"
        );
        assert!(
            text[at("context.auto_compact") - 1].contains("Context"),
            "under a Context heading"
        );
        assert!(text[at("context.threshold")].contains("auto"));
        for h in ["Server", "Model", "Context", "UI & prompt"] {
            assert!(text.iter().any(|l| l.trim() == h), "heading {h}");
        }
    }

    #[test]
    fn settings_hint_follows_the_selected_row() {
        let hint = |sel| {
            page_text(sel)
                .iter()
                .rev()
                .nth(1)
                .unwrap()
                .trim()
                .to_string()
        };
        assert!(
            hint(super::super::F_THRESHOLD).contains("75%"),
            "{}",
            hint(super::super::F_THRESHOLD)
        );
        assert!(hint(super::super::F_AUTO_COMPACT).contains("toggles"));
        assert!(hint(super::super::PROMPT_ROW).contains("prompt editor"));
        assert_eq!(super::super::SETTINGS_HINTS.len(), SETTINGS_FIELDS.len());
        assert_eq!(super::super::SETTINGS_SECTIONS.len(), SETTINGS_FIELDS.len());
    }

    fn row_text(buf: &ratatui::buffer::Buffer, y: u16, w: u16) -> String {
        (0..w)
            .map(|x| buf[(x, y)].symbol().to_string())
            .collect::<String>()
            .trim_end()
            .to_string()
    }

    #[test]
    fn ghost_text_trails_the_end_caret_dimmed_and_only_when_it_fits() {
        let theme = Theme::by_name("dark");
        let row = wrap::Row { start: 0, end: 5 };
        let line = input_row_line("refac", row, Some(5), Some("tor"), 20, &theme);
        let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text, "refac tor", "caret cell, then the suggestion");
        assert_eq!(line.spans.last().unwrap().style, theme.muted_style());
        // 5 chars + caret + 3 ghost = 9 cells: one short of fitting in 8.
        let tight = input_row_line("refac", row, Some(5), Some("tor"), 8, &theme);
        assert_eq!(tight.spans.len(), 6, "no ghost when it would not fit");
        // No ghost when the caret is not at the end of the row.
        let mid = input_row_line("refac", row, Some(2), Some("tor"), 20, &theme);
        assert_eq!(mid.spans.len(), 5);
    }

    #[test]
    fn input_uses_the_full_width_not_a_100_column_cap() {
        let (w, n) = input_metrics(&["x".repeat(150)], 200, 40);
        assert_eq!(w, 197); // 200 - 3: borders + the spare caret cell
        assert_eq!(n, 1, "150 chars fit one row on a 200-column terminal");
        let (w, n) = input_metrics(&["x".repeat(150)], 60, 40);
        assert_eq!((w, n), (57, 3));
    }

    #[test]
    fn input_height_grows_then_caps_by_screen_height() {
        let long = "word ".repeat(200);
        assert_eq!(input_metrics(std::slice::from_ref(&long), 40, 30).1, 10); // 30/3
        assert_eq!(input_metrics(std::slice::from_ref(&long), 40, 9).1, 5); // floor of 5
        assert_eq!(input_metrics(&[long], 40, 90).1, 12); // ceiling of 12
        assert_eq!(input_metrics(&["a".into(), "b".into()], 40, 30).1, 2);
        assert_eq!(input_metrics(&[String::new()], 3, 30), (0, 1)); // too narrow
    }

    #[test]
    fn rendered_input_wraps_at_word_boundaries() {
        // 14-column box → 12 inner → wrap width 11
        let (buf, n) = render_input(&["hello wonderful world"], 0, 21, 14, 6);
        assert_eq!(n, 3);
        assert_eq!(row_text(&buf, 0, 12), "hello");
        assert_eq!(row_text(&buf, 1, 12), "wonderful");
        assert_eq!(row_text(&buf, 2, 12), "world");
    }

    #[test]
    fn caret_at_end_of_a_full_row_is_visible() {
        // exactly fills the 11-cell wrap width; the caret needs the spare 12th cell.
        let (buf, _) = render_input(&["abcdefghijk"], 0, 11, 14, 3);
        assert_eq!(row_text(&buf, 0, 12), "abcdefghijk");
        assert!(
            buf[(11, 0)].modifier.contains(Modifier::REVERSED),
            "caret cell drawn in the spare column"
        );
    }

    #[test]
    fn caret_is_highlighted_on_its_char_and_scrolls_into_view() {
        let (buf, _) = render_input(&["hello wonderful world"], 0, 6, 14, 6);
        assert!(
            buf[(0, 1)].modifier.contains(Modifier::REVERSED),
            "caret on the 'w' that starts row 1"
        );
        // five-row cap: a 40-line input shows the caret's neighbourhood, not the top
        let many: Vec<&str> = std::iter::repeat_n("line", 40).collect();
        let (buf, n) = render_input(&many, 39, 4, 14, 12);
        assert_eq!(n, 10); // 30/3
        assert!(
            buf[(4, n - 1)].modifier.contains(Modifier::REVERSED),
            "caret on the last visible row"
        );
    }

    #[test]
    fn wide_glyph_rows_stay_inside_the_box() {
        let (buf, n) = render_input(&["日本語日本語日本語"], 0, 0, 14, 6);
        assert_eq!(n, 2, "9 glyphs × 2 cells = 18 cells over an 11-cell width");
        assert_eq!(
            row_text(&buf, 0, 12)
                .chars()
                .filter(|c| !c.is_whitespace())
                .count(),
            5
        );
    }

    fn popup_screen(
        items: &[(&str, &str)],
        sel: usize,
        input: &str,
        token_start: usize,
        w: u16,
    ) -> ratatui::buffer::Buffer {
        use super::super::complete::{Context, Item, Kind, Popup};
        use ratatui::{Terminal, backend::TestBackend};
        let editor = super::super::Editor {
            lines: vec![input.into()],
            row: 0,
            col: input.chars().count(),
        };
        let popup = Some(Popup {
            ctx: Context {
                kind: Kind::File,
                row: 0,
                start: token_start,
                end: input.chars().count(),
                at: true,
                query: String::new(),
            },
            items: items
                .iter()
                .map(|(l, d)| Item {
                    value: l.to_string(),
                    label: l.to_string(),
                    detail: d.to_string(),
                    is_dir: false,
                })
                .collect(),
            sel,
            moved: false,
            explicit: false,
        });
        let mut term = Terminal::new(TestBackend::new(w, 20)).unwrap();
        term.draw(|f| {
            let body = Rect::new(0, 1, w, 14);
            let inner = Rect::new(1, 17, w - 2, 1);
            draw_completion(
                f,
                &editor,
                popup.as_ref(),
                inner,
                body,
                &Theme::by_name("dark"),
            );
        })
        .unwrap();
        term.backend().buffer().clone()
    }

    fn screen_text(buf: &ratatui::buffer::Buffer, w: u16) -> Vec<String> {
        (0..buf.area.height).map(|y| row_text(buf, y, w)).collect()
    }

    #[test]
    fn popup_floats_above_the_input_anchored_at_the_token() {
        let buf = popup_screen(&[("src/a.rs", ""), ("src/b.rs", "")], 0, "see @sr", 4, 60);
        let rows = screen_text(&buf, 60);
        let top = rows
            .iter()
            .position(|r| r.contains('┌'))
            .expect("popup top border");
        assert!(
            rows[top + 1].contains("src/a.rs") && rows[top + 2].contains("src/b.rs"),
            "{rows:?}"
        );
        assert!(rows[top + 3].contains('└'), "{rows:?}");
        assert!(top + 3 < 17, "ends above the input row (y=17): {rows:?}");
        assert_eq!(
            rows[top + 1].find('│'),
            Some(5),
            "left edge under the token (x=1 + 4 cells)"
        );
        // selected row is reversed, the other is not
        assert!(
            buf[(7, (top + 1) as u16)]
                .modifier
                .contains(Modifier::REVERSED)
        );
        assert!(
            !buf[(7, (top + 2) as u16)]
                .modifier
                .contains(Modifier::REVERSED)
        );
    }

    #[test]
    fn popup_scrolls_to_keep_the_selection_visible_and_shows_position() {
        let items: Vec<(String, String)> = (0..20)
            .map(|i| (format!("file{i:02}"), String::new()))
            .collect();
        let refs: Vec<(&str, &str)> = items
            .iter()
            .map(|(a, b)| (a.as_str(), b.as_str()))
            .collect();
        let buf = popup_screen(&refs, 15, "@f", 0, 60);
        let text = screen_text(&buf, 60).join("\n");
        assert!(
            text.contains("file15") && !text.contains("file00"),
            "window follows the selection:\n{text}"
        );
        assert!(text.contains("16/20"), "position indicator:\n{text}");
    }

    #[test]
    fn popup_clamps_to_the_right_edge_and_truncates_long_labels_keeping_the_tail() {
        let long = "very/deeply/nested/directory/structure/with/file_name.rs";
        let buf = popup_screen(&[(long, "")], 0, "@v", 30, 40);
        let rows = screen_text(&buf, 40);
        let top = rows.iter().position(|r| r.contains('┌')).unwrap();
        let chars: Vec<char> = rows[top].chars().collect();
        assert_eq!(
            chars.iter().rposition(|&c| c == '┐'),
            Some(39),
            "right edge flush with the screen: {rows:?}"
        );
        let label_row = &rows[top + 1];
        assert!(
            label_row.contains("file_name.rs") && label_row.contains('…'),
            "{rows:?}"
        );
        assert!(
            !label_row.contains("very/"),
            "head is cut, tail kept: {rows:?}"
        );
        assert!(label_row.chars().count() <= 40);
    }

    #[test]
    fn popup_shows_details_for_commands() {
        let buf = popup_screen(&[("/clear", "clear the screen")], 0, "/cl", 0, 60);
        let text = screen_text(&buf, 60).join("\n");
        assert!(
            text.contains("/clear") && text.contains("clear the screen"),
            "{text}"
        );
    }

    #[test]
    fn sidebar_wraps_long_lines_instead_of_clipping() {
        use ratatui::{Terminal, backend::TestBackend};
        let lines = vec![
            Line::from("  ☁ claude-sonnet-5.5 [gh] (high)"),
            Line::from("    ⚠ no /chat/completions support"),
        ];
        let mut term = Terminal::new(TestBackend::new(30, 8)).unwrap();
        term.draw(|f| draw_sidebar(f, Rect::new(0, 0, 30, 8), lines.clone()))
            .unwrap();
        let buf = term.backend().buffer().clone();
        let text: String = (0..8)
            .map(|y| row_text(&buf, y, 30))
            .collect::<Vec<_>>()
            .join(" ");
        let squashed: String = text.split_whitespace().collect();
        for needle in [
            "claude-sonnet-5.5",
            "[gh]",
            "(high)",
            "no/chat/completionssupport",
        ] {
            assert!(
                squashed.contains(needle),
                "{needle:?} fully visible in: {text:?}"
            );
        }
        // the 33-cell model line really did wrap: no single row holds all of it
        let rows: Vec<String> = (0..8).map(|y| row_text(&buf, y, 30)).collect();
        assert!(!rows.iter().any(|r| r.contains("[gh] (high)")), "{rows:?}");
        assert_eq!(rows[0], "  ☁ claude-sonnet-5.5 [gh]", "{rows:?}");
    }

    #[test]
    fn tool_rows_are_one_wrappable_line_with_unknown_names_flagged() {
        let theme = Theme::by_name("dark");
        let rows = tool_rows(
            &["read".into(), "web_fetch".into()],
            &["web_serach".into()],
            &theme,
        );
        assert_eq!(rows.len(), 1, "one line, the sidebar wraps it");
        let text: String = rows[0].spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text, "  read · web_fetch · web_serach?");
        let warn = rows[0].spans.last().unwrap();
        assert_eq!(warn.style.fg, Some(theme.warning));
        let only_bad = tool_rows(&[], &["x".into()], &theme);
        assert_eq!(
            only_bad[0]
                .spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>(),
            "  x?"
        );
        assert!(tool_rows(&[], &[], &theme).is_empty());
    }

    fn plain(lines: &[Line<'static>]) -> Vec<String> {
        lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    fn tool(name: &str, args: &str, status: ToolStatus, stats: Option<(usize, usize)>) -> Block {
        Block::Tool {
            name: name.into(),
            args_preview: args.into(),
            summary: "42 lines".into(),
            status,
            diff: None,
            diff_stats: stats,
            output: "line1\nline2\nline3".into(),
        }
    }

    #[test]
    fn tool_rows_lead_with_status_and_a_compact_target() {
        let t = Theme::by_name("dark");
        let ok = tool(
            "read",
            r#"{"path": "Cargo.toml", "start_line": 1, "end_line": 3}"#,
            ToolStatus::Success,
            None,
        );
        assert_eq!(
            plain(&block_lines(&ok, &t, true, false)),
            ["✓ read Cargo.toml:1-3", "  42 lines"]
        );
        let run = tool(
            "bash",
            r#"{"command": "cargo test"}"#,
            ToolStatus::Running,
            None,
        );
        assert_eq!(
            plain(&block_lines(&run, &t, true, false)),
            ["… bash cargo test"],
            "no summary while running"
        );
        let bad = tool(
            "edit",
            r#"{"path": "a.rs"}"#,
            ToolStatus::Failed,
            Some((1, 1)),
        );
        assert_eq!(
            plain(&block_lines(&bad, &t, true, false))[0],
            "✗ edit a.rs",
            "no diff stats on failure"
        );
        let edit = tool(
            "edit",
            r#"{"path": "a.rs"}"#,
            ToolStatus::Success,
            Some((3, 1)),
        );
        assert_eq!(
            plain(&block_lines(&edit, &t, true, false))[0],
            "✓ edit a.rs  +3 −1"
        );
    }

    #[test]
    fn expanded_tool_output_replaces_the_summary_and_reports_the_rest() {
        let t = Theme::by_name("dark");
        let mut b = tool("bash", r#"{"command": "ls"}"#, ToolStatus::Success, None);
        assert_eq!(
            plain(&block_lines(&b, &t, true, true)),
            ["✓ bash ls", "  line1", "  line2", "  line3"]
        );
        if let Block::Tool { output, .. } = &mut b {
            *output = (0..60).map(|i| format!("r{i}\n")).collect();
        }
        let rows = plain(&block_lines(&b, &t, true, true));
        assert_eq!(rows.len(), 1 + EXPANDED_TOOL_LINES + 1);
        assert_eq!(rows.last().unwrap(), "  … 20 more lines");
        assert_eq!(
            plain(&block_lines(&b, &t, true, false)),
            ["✓ bash ls", "  42 lines"],
            "collapsed keeps the summary"
        );
        if let Block::Tool { output, .. } = &mut b {
            output.clear();
        }
        assert_eq!(
            plain(&block_lines(&b, &t, true, true)).len(),
            2,
            "no stored output: summary stays"
        );
    }

    #[test]
    fn finished_thinking_folds_and_live_thinking_stays_open() {
        let t = Theme::by_name("dark");
        let b = Block::Thinking {
            text: "one\ntwo\nthree".into(),
        };
        assert_eq!(block_lines(&b, &t, true, false).len(), 1);
        assert_eq!(
            block_lines(&b, &t, false, false).len(),
            4,
            "header + 3 lines"
        );
    }

    #[test]
    fn footer_renders_as_one_dim_left_aligned_line() {
        let t = Theme::by_name("dark");
        let lines = block_lines(&Block::Footer("1.8k in · 220 out".into()), &t, true, false);
        assert_eq!(plain(&lines), ["  1.8k in · 220 out"]);
        assert!(lines[0].alignment.is_none());
    }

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

    #[test]
    fn highlight_spans_split_text_at_hit_ranges() {
        let base = Style::default();
        let hit = Style::default().add_modifier(Modifier::BOLD);
        let spans = highlight_spans("fix the parser", &[(0, 3), (8, 14)], base, hit);
        let parts: Vec<(&str, bool)> = spans
            .iter()
            .map(|s| (s.content.as_ref(), s.style == hit))
            .collect();
        assert_eq!(parts, [("fix", true), (" the ", false), ("parser", true)]);
        assert_eq!(highlight_spans("abc", &[], base, hit).len(), 1);
        assert_eq!(
            highlight_spans("abc", &[(2, 99)], base, hit)[1]
                .content
                .as_ref(),
            "c",
            "ranges clamp"
        );
    }

    fn history_screen(st: &HistSearchState, w: u16, h: u16) -> Vec<String> {
        use ratatui::{Terminal, backend::TestBackend};
        let theme = Theme::by_name("dark");
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| draw_history_view(f, &theme, st)).unwrap();
        let buf = term.backend().buffer().clone();
        (0..h).map(|y| row_text(&buf, y, w)).collect()
    }

    #[test]
    fn history_search_lists_results_marks_the_selection_and_shows_the_count() {
        let st = HistSearchState {
            query: "pars".into(),
            sel: 1,
            results: vec!["fix the parser".into(), "parser tests\nsecond line".into()],
        };
        let rows = history_screen(&st, 70, 12);
        let all = rows.join("\n");
        assert!(rows[1].contains("search pars"), "{all}");
        assert!(rows.iter().any(|r| r.contains("  fix the parser")), "{all}");
        assert!(
            rows.iter()
                .any(|r| r.contains("→ parser tests  (+1 lines)")),
            "{all}"
        );
        assert!(rows[10].starts_with("│2/2  enter use"), "{all}");
    }

    #[test]
    fn history_search_explains_empty_states() {
        let none = HistSearchState::default();
        assert!(
            history_screen(&none, 70, 8)
                .join("\n")
                .contains("no saved prompts yet")
        );
        let miss = HistSearchState {
            query: "zzz".into(),
            ..Default::default()
        };
        assert!(
            history_screen(&miss, 70, 8)
                .join("\n")
                .contains("no prompt contains all of those words")
        );
    }

    #[test]
    fn history_search_scrolls_to_keep_the_selection_visible() {
        let results: Vec<String> = (0..30).map(|i| format!("prompt number {i}")).collect();
        let st = HistSearchState {
            query: String::new(),
            sel: 25,
            results,
        };
        let rows = history_screen(&st, 60, 10).join("\n");
        assert!(rows.contains("→ prompt number 25"), "{rows}");
        assert!(!rows.contains("prompt number 0\n"), "{rows}");
    }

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

    #[test]
    fn fit_hints_drops_lowest_priority_first_and_keeps_order() {
        let segs = [
            ("enter send", 0),
            ("F1 help", 1),
            ("tab complete", 3),
            ("ctrl+l models", 5),
        ];
        assert_eq!(
            fit_hints(&segs, 200),
            "enter send · F1 help · tab complete · ctrl+l models"
        );
        assert_eq!(fit_hints(&segs, 40), "enter send · F1 help · tab complete");
        assert_eq!(fit_hints(&segs, 20), "enter send · F1 help");
        assert_eq!(fit_hints(&segs, 10), "enter send");
        assert_eq!(
            fit_hints(&segs, 3),
            "",
            "nothing fits: show nothing rather than clip"
        );
    }

    #[test]
    fn ellipsize_handles_edges() {
        assert_eq!(ellipsize("abc", 3), "abc");
        assert_eq!(ellipsize("abcd", 3), "ab…");
        assert_eq!(ellipsize("abcd", 0), "");
        assert_eq!(ellipsize("éééé", 2), "é…");
    }

    #[test]
    fn ctx_bar_cells_fill_and_marker() {
        // Char-position helper ('│' is multi-byte; str::find would give byte offsets).
        let col = |s: &str, ch: char| s.chars().position(|c| c == ch);
        // 75% threshold on a 16-cell bar → marker at column 12.
        let cells = ctx_bar_cells(0.5, 0.75, 16);
        assert_eq!(cells.chars().count(), 16);
        assert_eq!(cells.matches('█').count(), 8); // 0.5 * 16
        assert_eq!(col(&cells, '│'), Some(12));
        let chars: Vec<char> = cells.chars().collect();
        assert_eq!(&chars[..8], &['█'; 8]);
        assert!(cells.contains('░'));

        // Empty and full extremes; >100% clamps to a full bar (marker still visible).
        let empty = ctx_bar_cells(0.0, 0.75, 16);
        assert_eq!(empty.matches('█').count(), 0);
        assert_eq!(col(&empty, '│'), Some(12));
        let full = ctx_bar_cells(1.4, 0.75, 16);
        assert_eq!(full.matches('█').count(), 15); // every cell but the marker
        assert_eq!(col(&full, '│'), Some(12));

        // Rounding: 0.53 * 16 = 8.48 → 8 filled; threshold markers stay inside the bar.
        assert_eq!(ctx_bar_cells(0.53, 0.75, 16).matches('█').count(), 8);
        assert_eq!(col(&ctx_bar_cells(0.5, 0.0, 16), '│'), Some(1)); // clamped low
        assert_eq!(col(&ctx_bar_cells(0.5, 1.0, 16), '│'), Some(15)); // clamped high
    }

    #[test]
    fn fmt_tokens_buckets() {
        assert_eq!(fmt_tokens(0), "0");
        assert_eq!(fmt_tokens(950), "950");
        assert_eq!(fmt_tokens(3_200), "3.2k");
        assert_eq!(fmt_tokens(16_384), "16k");
    }

    #[test]
    fn usage_bar_cells_scale_and_clamp() {
        assert_eq!(usage_bar_cells(0, 300, 10), "          ");
        assert_eq!(usage_bar_cells(150, 300, 10), "=====     ");
        assert_eq!(usage_bar_cells(300, 300, 10), "==========");
        assert_eq!(
            usage_bar_cells(450, 300, 10),
            "==========",
            "overage stays inside the bar"
        );
        assert_eq!(
            usage_bar_cells(5, 0, 4),
            "    ",
            "no limit never divides by zero"
        );
    }

    #[test]
    fn usage_text_adapts_to_the_room() {
        let q = crate::copilot::Quota {
            used: 142,
            limit: 300,
            unlimited: false,
        };
        assert_eq!(
            usage_text(&q, 40).unwrap().0,
            "  T.U: 142 [======       ] 300"
        );
        assert_eq!(usage_text(&q, 15).unwrap().0, "  T.U: 142/300");
        assert!(
            usage_text(&q, 8).is_none(),
            "too narrow: nothing rather than a clipped bar"
        );
        let u = crate::copilot::Quota {
            used: 0,
            limit: 0,
            unlimited: true,
        };
        assert_eq!(usage_text(&u, 40).unwrap().0, "  T.U: ∞");
    }

    #[test]
    fn usage_color_warns_then_errors_and_mutes_when_stale() {
        let theme = Theme::by_name("dark");
        let at = |used, stale| {
            let q = crate::copilot::Quota {
                used,
                limit: 100,
                unlimited: false,
            };
            usage_spans(&q, stale, 40, &theme)[0].style.fg
        };
        assert_eq!(at(50, false), Some(theme.accent));
        assert_eq!(at(80, false), Some(theme.warning));
        assert_eq!(at(95, false), Some(theme.error));
        assert_eq!(at(95, true), Some(theme.muted));
    }

    #[test]
    fn ctx_zone_color_tracks_proximity() {
        let theme = Theme::by_name("dark");
        // 15 points below the threshold is still calm; within 15 points it warms up.
        assert_eq!(ctx_zone_color(0.50, 0.75, &theme), theme.accent);
        assert_eq!(ctx_zone_color(0.61, 0.75, &theme), theme.warning);
        assert_eq!(ctx_zone_color(0.80, 0.75, &theme), theme.warning);
        assert_eq!(ctx_zone_color(1.0, 0.75, &theme), theme.error);
    }

    fn mi(id: &str, loaded: bool, via_copilot: bool) -> crate::llmster::ModelInfo {
        crate::llmster::ModelInfo {
            id: id.into(),
            display_name: id.into(),
            loaded,
            context_length: None,
            via_copilot,
            chat_completions: true,
        }
    }

    #[test]
    fn sidebar_shows_local_model_plus_selected_ghe_only() {
        let models = vec![
            mi("strix/hallo-30b", true, false),
            mi("deepseek-r1", false, false),
            mi("gpt-4o", true, true),
            mi("claude-sonnet-4.5", true, true),
        ];

        // Local model active: only that one shows (no GHE line — none selected).
        let (local, cp) = sidebar_model_picks(&models, Some("strix/hallo-30b"));
        assert_eq!(local.map(|m| m.id.as_str()), Some("strix/hallo-30b"));
        assert!(cp.is_none(), "no GHE line when a local model is selected");

        // Copilot model active: the GHE model shows AND the local default stays visible.
        let (local, cp) = sidebar_model_picks(&models, Some("gpt-4o"));
        assert_eq!(cp.map(|m| m.id.as_str()), Some("gpt-4o"));
        assert_eq!(
            local.map(|m| m.id.as_str()),
            Some("strix/hallo-30b"),
            "loaded local model is the fallback line"
        );

        // No active model: local default, no GHE line.
        let (local, cp) = sidebar_model_picks(&models, None);
        assert_eq!(local.map(|m| m.id.as_str()), Some("strix/hallo-30b"));
        assert!(cp.is_none());

        // Copilot-only world (llmster dark): just the selected GHE model.
        let cp_only = vec![mi("gpt-4o", true, true)];
        let (local, cp) = sidebar_model_picks(&cp_only, Some("gpt-4o"));
        assert!(local.is_none());
        assert_eq!(cp.map(|m| m.id.as_str()), Some("gpt-4o"));
    }

    fn spans_text(spans: Vec<Span<'static>>) -> String {
        spans.iter().map(|s| s.content.as_ref()).collect()
    }

    const LONG_BRANCH: &str = "feature/IMT-978-update-window-remote-zone";
    const IDLE: &[(&str, u8)] = &[
        ("enter send", 0),
        ("F1 help", 1),
        ("tab complete", 3),
        ("↑ history", 4),
        ("ctrl+l models", 5),
        ("ctrl+o sessions", 6),
        ("ctrl+s settings", 7),
    ];

    fn bar(activity: Option<&str>, right: &str, branch: &str, w: usize) -> String {
        spans_text(status_line(
            activity,
            IDLE,
            right,
            Style::default(),
            branch,
            w,
        ))
    }

    /// The branch is on the bar at every width, idle or running, with a short or a long message
    /// and a short or a long name. This is the point of reserving its cells first.
    #[test]
    fn the_branch_is_always_visible() {
        for w in [20usize, 24, 30, 40, 60, 80, 120, 200] {
            for branch in ["main", LONG_BRANCH] {
                for right in ["ok", "claude-sonnet-5.5 [gh] · dark", &"x".repeat(150)] {
                    for activity in [
                        None,
                        Some("⠹ edit src/tui/render.rs …"),
                        Some("⠹ waiting for the model…"),
                    ] {
                        let t = bar(activity, right, branch, w);
                        assert!(
                            t.contains('⎇'),
                            "width {w} {branch:?} {right:?} {activity:?}: {t:?}"
                        );
                        let shown: String = t.split('⎇').nth(1).unwrap().trim().to_string();
                        assert!(
                            shown.chars().count() >= MIN_BRANCH.min(branch.chars().count()),
                            "width {w}: only {shown:?} of {branch:?} in {t:?}"
                        );
                        assert!(t.chars().count() <= w, "width {w}: overflows: {t:?}");
                    }
                }
            }
        }
    }

    /// A branch that fits is shown whole, right-aligned; a long one is cut with `…`, not dropped.
    #[test]
    fn the_branch_sits_at_the_far_right_whole_or_cut() {
        let t = bar(None, "ok", "main", 80);
        assert!(t.ends_with("⎇ main"), "{t:?}");
        assert_eq!(t.chars().count(), 80, "the bar keeps its width: {t:?}");
        assert!(t.starts_with("enter send"), "{t:?}");

        let cut = bar(None, "ok", LONG_BRANCH, 60);
        assert!(cut.contains('…') && cut.contains("feature/"), "{cut:?}");
        let whole = bar(None, "ok", LONG_BRANCH, 200);
        assert!(whole.ends_with(LONG_BRANCH), "{whole:?}");
    }

    /// No branch (not a repo), no marker and no stray separator.
    #[test]
    fn no_branch_means_no_marker() {
        let t = bar(None, "ok", "", 40);
        assert!(!t.contains('⎇'), "{t:?}");
        assert_eq!(t.chars().count(), 40);
    }

    /// Narrow bars give up hints, lowest priority first, but keep the first hint and the branch.
    #[test]
    fn narrow_bars_drop_hints_before_the_branch() {
        let wide = bar(None, "ok", "main", 120);
        for h in ["enter send", "F1 help", "ctrl+s settings"] {
            assert!(wide.contains(h), "{h}: {wide:?}");
        }
        let narrow = bar(None, "ok", "main", 44);
        assert!(narrow.contains("enter send"), "{narrow:?}");
        assert!(!narrow.contains("ctrl+s settings"), "{narrow:?}");
        assert!(narrow.ends_with("⎇ main"), "{narrow:?}");
    }

    /// A long message on the right does not squeeze the left side out: from 60 cells up the first
    /// hints are on the bar, and the activity keeps its tool and file.
    #[test]
    fn a_long_message_does_not_squeeze_out_the_left_side() {
        let msg = "claude-sonnet-5.5 [gh] · dark";
        for w in [60usize, 70, 80, 100] {
            let idle = bar(None, msg, "feat/IMT-1181-release-notes", w);
            assert!(idle.contains("enter send · F1 help"), "width {w}: {idle:?}");
            assert!(idle.contains('⎇'), "width {w}: {idle:?}");
            let run = bar(
                Some("⠹ edit src/tui/render.rs …"),
                "412 tok/s · esc cancel · ctrl+q quit",
                "feat/IMT-1181-release-notes",
                w,
            );
            assert!(run.contains("⠹ edit src/tui"), "width {w}: {run:?}");
            assert!(run.chars().count() <= w, "width {w}: {run:?}");
        }
    }

    /// While running, the activity is the left side and the hints are gone; the right message wins
    /// space from it, and the branch still stays.
    #[test]
    fn a_running_turn_shows_the_activity_and_keeps_the_branch() {
        let t = bar(
            Some("⠹ edit src/tui/render.rs …"),
            "esc cancel · ctrl+q quit",
            "main",
            80,
        );
        assert!(t.starts_with("⠹ edit src/tui/render.rs"), "{t:?}");
        assert!(t.contains("esc cancel"), "{t:?}");
        assert!(
            !t.contains("F1 help"),
            "hints are not shown while running: {t:?}"
        );
        assert!(t.ends_with("⎇ main"), "{t:?}");

        let tight = bar(
            Some("⠹ edit src/tui/render.rs …"),
            "esc cancel · ctrl+q quit",
            "main",
            40,
        );
        assert!(
            tight.contains("esc cancel") && tight.ends_with("⎇ main"),
            "{tight:?}"
        );
    }

    #[test]
    fn the_phase_follows_the_newest_block() {
        let user = Block::User("fix it".into());
        let thinking = Block::Thinking { text: "hm".into() };
        let writing = Block::Assistant { text: "ok".into() };

        assert_eq!(
            phase_of(false, false, std::slice::from_ref(&user)),
            None,
            "idle"
        );
        assert_eq!(phase_of(true, false, &[]), Some(Phase::Waiting));
        assert_eq!(
            phase_of(true, false, std::slice::from_ref(&user)),
            Some(Phase::Waiting)
        );
        assert_eq!(
            phase_of(true, false, &[user.clone(), thinking]),
            Some(Phase::Thinking)
        );
        assert_eq!(
            phase_of(true, false, &[user.clone(), writing]),
            Some(Phase::Writing)
        );
        assert_eq!(
            phase_of(
                true,
                false,
                &[
                    user.clone(),
                    tool("edit", "src/a.rs", ToolStatus::Running, None)
                ]
            ),
            Some(Phase::Tool("edit".into(), "src/a.rs".into()))
        );
        // A finished tool is no longer "running": the model is deciding what to do next.
        assert_eq!(
            phase_of(
                true,
                false,
                &[
                    user.clone(),
                    tool("edit", "src/a.rs", ToolStatus::Success, None)
                ]
            ),
            Some(Phase::Waiting)
        );
        // Compaction shows even though no turn runs, and wins over everything.
        assert_eq!(phase_of(false, true, &[]), Some(Phase::Compacting));
        assert_eq!(
            phase_of(
                true,
                true,
                &[tool("edit", "src/a.rs", ToolStatus::Running, None)]
            ),
            Some(Phase::Compacting)
        );
    }

    #[test]
    fn the_phase_has_words() {
        assert_eq!(phase_text(&Phase::Waiting), "waiting for the model…");
        assert_eq!(phase_text(&Phase::Thinking), "thinking…");
        assert_eq!(phase_text(&Phase::Writing), "writing…");
        assert_eq!(phase_text(&Phase::Compacting), "compacting context…");
        let t = phase_text(&Phase::Tool("edit".into(), "src/a.rs".into()));
        assert!(
            t.starts_with("edit ") && t.ends_with('…') && t.contains("a.rs"),
            "{t:?}"
        );
    }

    /// The frame is a function of the clock: it turns every 100 ms however often it is drawn.
    #[test]
    fn the_spinner_is_driven_by_the_clock() {
        use crate::tui::spinner_at;
        assert_eq!(spinner_at(0), spinner_at(99));
        assert_ne!(spinner_at(0), spinner_at(100));
        assert_eq!(spinner_at(0), spinner_at(1000), "ten frames, then around");
        let frames: std::collections::HashSet<_> =
            (0..10u128).map(|i| spinner_at(i * 100)).collect();
        assert_eq!(frames.len(), 10);
    }
}
