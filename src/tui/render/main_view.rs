//! The main view: transcript + sidebar body, title bar, status bar, input box and completion
//! popup.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block as WBlock, Borders, Fill, Paragraph, Wrap};

use super::blocks::block_lines;
use super::gauges::{ctx_used, usage_spans};
use super::input_box::{draw_completion, draw_input_text, input_metrics};
use super::sidebar::{draw_sidebar, sidebar_lines};
use super::status::{phase_of, phase_text, status_line};
use super::{effort_label, measure_lines, sidebar_visible};
use crate::tui::theme::Theme;
use crate::tui::{App, Rendered, block_fingerprint};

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
        vec![
            Constraint::Min(10),
            Constraint::Length(if area.width >= 110 { 36 } else { 30 }),
        ]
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

/// How far beyond the visible rows rendered lines are kept. Scrolling a screen at a time then finds
/// everything it needs already drawn, while the cache stays bounded by the viewport instead of by the
/// session: a 10k-block transcript holds lines for roughly three screens' worth of blocks either way.
const KEEP_ROWS_BEHIND: usize = 2;

/// The transcript viewport. Three things keep a frame's cost — and its memory — proportional to what
/// is *visible* rather than to how long the session is: each block's rendering is cached behind a
/// fingerprint until that block changes, only blocks intersecting the scroll window are assembled, and
/// lines outside a margin around it are dropped (heights stay, so scrolling stays exact).
fn render_transcript(f: &mut Frame, app: &mut App, area: Rect, theme: &Theme) {
    refresh_cache(app, area.width, theme);

    // Scroll first: the window depends on total height, which every entry knows.
    let offset = scroll_offset(app, area.height as usize);
    app.view_top = offset;

    // The window starts wherever the scroll position lands — possibly part-way through a block, so
    // the rows above it are skipped rather than rendered and shifted away.
    let (visible, skip) = window(&app.rendered, offset, area.height as usize);
    // Blocks scrolled back into view may have had their lines evicted; render just those.
    ensure_lines(app, &visible, theme);
    let mut all: Vec<Line<'static>> = Vec::new();
    for &i in &visible {
        if let Some(lines) = app.rendered[i].lines.as_ref() {
            all.extend(lines.iter().cloned());
        }
        all.push(Line::default()); // separator row between blocks
    }
    if app.transcript.is_empty() && app.measure_width == 0 {
        all.push(Line::from(Span::styled(
            "ask for anything — the model can search, read and edit files in this directory",
            theme.muted_style(),
        )));
    }

    f.render_widget(
        Paragraph::new(all)
            .wrap(Wrap { trim: false })
            .scroll((skip as u16, 0)),
        area,
    );
    app.measure_width = area.width;
    evict_far_blocks(app, offset, area.height as usize);
}

/// Bring `app.rendered` in step with the transcript: one entry per block whose stamp and height are
/// current. An entry is rebuilt when its fingerprint changes — content, fold flags (alt+t / alt+e) or
/// measuring width — which during a stream means the newest block only. Lines stay wherever they were;
/// `evict_far_blocks` decides what is worth keeping.
fn refresh_cache(app: &mut App, width: u16, theme: &Theme) {
    app.rendered.resize_with(app.transcript.len(), || Rendered {
        stamp: 0,
        height: 0,
        lines: None,
    });
    for (i, block) in app.transcript.iter().enumerate() {
        // Thinking stays open while it streams (last block of a running turn); finished blocks fold.
        let live = app.generating && i + 1 == app.transcript.len();
        let collapsed = !app.thinking_expanded && !live;
        let stamp = block_fingerprint(block, collapsed, app.tools_expanded, width);
        if app.rendered[i].fresh(stamp) {
            continue; // content and flags unchanged: height stands, lines are as they were
        }
        let lines = block_lines(block, theme, collapsed, app.tools_expanded, width);
        let height = measure_lines(&lines, width);
        app.rendered[i] = Rendered {
            stamp,
            height,
            lines: Some(lines),
        };
    }
}

/// Drop rendered lines for blocks further than [`KEEP_ROWS_BEHIND`] viewports from the window, keeping
/// their heights and stamps. Bounded memory without bounding what scrolling can show: a block scrolled
/// back into view has no lines but a valid stamp, so `ensure_lines` re-renders exactly those.
fn evict_far_blocks(app: &mut App, offset: usize, height: usize) {
    let keep_from = offset.saturating_sub(KEEP_ROWS_BEHIND * height);
    let keep_to = offset + (1 + KEEP_ROWS_BEHIND) * height;
    let mut row = 0usize;
    for (i, entry) in app.rendered.iter_mut().enumerate() {
        let rows = entry.height + 1;
        let inside = row + rows > keep_from && row < keep_to;
        if !inside {
            entry.evict_lines();
        }
        row += rows;
        if row >= keep_to {
            // Everything below is outside the margin too — drop it in one pass rather than walking
            // block by block (this is the tail of a long session, which is exactly what must not
            // hold rendered lines).
            for rest in &mut app.rendered[i + 1..] {
                rest.evict_lines();
            }
            break;
        }
    }
}

/// Render the lines of any visible block that has none (it was evicted while off-screen). Heights are
/// already correct for these, so this only ever runs for blocks the user just scrolled to.
fn ensure_lines(app: &mut App, indices: &[usize], theme: &Theme) {
    for &i in indices {
        if app.rendered[i].lines.is_some() {
            continue;
        }
        let Some(block) = app.transcript.get(i) else {
            continue;
        };
        // Same collapse rule as `refresh_cache`: the newest block of a running turn stays open.
        let live = app.generating && i + 1 == app.transcript.len();
        let lines = block_lines(
            block,
            theme,
            !app.thinking_expanded && !live,
            app.tools_expanded,
            // Measured pane width from the last frame; 0 on the very first draw (mermaid then
            // falls back to its default layout width).
            app.measure_width,
        );
        app.rendered[i].lines = Some(lines);
    }
}

/// The blocks the scroll window shows, plus how many of the first one's rows sit above it. Blocks
/// are counted with their separator row, which is what `scroll_offset` totals include; a block that
/// straddles the top edge is included whole and shifted by `skip` when drawn.
fn window(rendered: &[Rendered], offset: usize, height: usize) -> (Vec<usize>, usize) {
    let mut out = Vec::new();
    let mut skip = 0usize;
    let mut row = 0usize;
    for (i, entry) in rendered.iter().enumerate() {
        let rows = entry.height + 1; // block plus its separator
        if row >= offset + height {
            break; // everything from here down is off-screen
        }
        if row + rows > offset {
            if out.is_empty() {
                skip = offset.saturating_sub(row);
            }
            out.push(i);
        }
        row += rows;
    }
    (out, skip)
}

/// Scroll offset for the transcript: pinned to the bottom unless scrolled up (and re-pinned
/// once the user scrolls back down). Clamps `app.scroll` into range.
fn scroll_offset(app: &mut App, visible_h: usize) -> usize {
    let total: usize = app.rendered.iter().map(|r| r.height + 1).sum::<usize>();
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
    draw_completion(
        f,
        &app.input,
        app.completion.popup.as_ref(),
        inner,
        body_a,
        theme,
    );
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
    // Plan mode is marked whenever the right side describes *what we are doing* — idle model summary or a
    // running turn. A transient status message keeps its own colour instead: it is news, not state.
    if let Some((msg, kind)) = &app.status_msg {
        let style = match kind {
            crate::tui::MsgKind::Error => theme.base().fg(theme.error),
            _ => theme.muted_style(),
        };
        return (msg.clone(), style);
    }
    if app.generating {
        // The mode that decides what the model may do matters most while it is working.
        let text = format!("{}{}", mode_marker(app), generating_right(app));
        return (text, plan_style(app, theme));
    }
    let model = app.active_model.as_deref().unwrap_or("no model");
    let cp = app
        .active_model
        .as_ref()
        .map(|id| app.models.iter().any(|m| m.id == *id && m.via_copilot))
        .unwrap_or(false);
    // Marker first: "PLAN gpt-5 [gh] · dracula" reads as state, then subject.
    (
        format!(
            "{}{}{} · {}",
            mode_marker(app),
            model,
            if cp { " [gh]" } else { "" },
            app.cfg.ui.theme
        ),
        plan_style(app, theme),
    )
}

/// The read-only marker shown beside the model while plan mode is on. Empty in build mode, so the status bar
/// reads exactly as it always has when nothing special is set.
fn mode_marker(app: &App) -> String {
    if app.plan_mode {
        "PLAN · ".to_string()
    } else {
        String::new()
    }
}

/// Amber while plan mode is on (the model cannot change anything — worth seeing at a glance), muted otherwise.
fn plan_style(app: &App, theme: &Theme) -> ratatui::style::Style {
    if app.plan_mode {
        theme.base().fg(theme.warning)
    } else {
        theme.muted_style()
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::Block;
    use crate::tui::ToolStatus;
    use ratatui::{Terminal, backend::TestBackend};

    /// Draw `app` at 120x40 and return the buffer's rows as trimmed text.
    fn draw_rows(app: &mut App) -> Vec<String> {
        draw_at(app, 120, 40)
    }

    /// Draw `app` at an arbitrary size (a resize changes every block's wrapped height).
    fn draw_at(app: &mut App, w: u16, h: u16) -> Vec<String> {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| crate::tui::render::render_view(f, app))
            .unwrap();
        let buf = term.backend().buffer().clone();
        (0..h)
            .map(|y| super::super::testkit::row_text(&buf, y, w))
            .collect()
    }

    /// A transcript whose every block is tall enough to wrap over several rows, so a scroll position
    /// can land in the middle of one.
    fn tall_transcript(blocks: usize) -> Vec<Block> {
        (0..blocks)
            .map(|i| Block::Assistant {
                text: format!("block {i}: {}", "word ".repeat(120)),
            })
            .collect()
    }

    /// One-line marker blocks: no wrapping, so screen rows map one-to-one onto transcript rows and
    /// the window can be asserted exactly.
    fn markers(n: usize) -> Vec<Block> {
        (0..n)
            .map(|i| Block::Assistant {
                text: format!("MARK{i:02}"),
            })
            .collect()
    }

    /// Index of the first row holding `needle`, if any.
    fn find(rows: &[String], needle: &str) -> Option<usize> {
        rows.iter().position(|r| r.contains(needle))
    }

    #[test]
    fn a_scrolled_view_shows_the_rows_at_that_offset_and_not_the_top() {
        let mut app = crate::tui::render::testkit::app_with(markers(40), false);
        draw_rows(&mut app); // primes the cache (one row per block + one separator each)

        // Block i occupies rows 2i and 2i+1, so offset 12 is exactly block 6's line.
        app.at_bottom = false;
        app.scroll = 12;
        let rows = draw_rows(&mut app);
        assert_eq!(find(&rows, "MARK06"), Some(find(&rows, "MARK").unwrap()));
        for stale in ["MARK00", "MARK05"] {
            assert!(
                find(&rows, stale).is_none(),
                "{stale} is scrolled off but still drawn: {rows:?}"
            );
        }
    }

    #[test]
    fn a_window_starting_mid_block_skips_exactly_the_rows_above_it() {
        // Block 5 spans three rows; landing two of them down must show its *third* line, not restart
        // the block at its first.
        // Enough blocks that the transcript is taller than the viewport, or scrolling clamps to 0.
        let mut blocks = markers(60);
        blocks[5] = Block::Assistant {
            text: "MARK05-FIRST\nMARK05-SECOND\nMARK05-THIRD".into(),
        };
        let mut app = crate::tui::render::testkit::app_with(blocks, false);
        draw_rows(&mut app);

        // Rows before block 5: five single-row blocks (2 rows each) plus this one's own start.
        let start_of_5: usize = app.rendered[..5].iter().map(|r| r.height + 1).sum();
        assert_eq!(
            app.rendered[5].height, 3,
            "the tall block must span three rows"
        );
        app.at_bottom = false;
        app.scroll = start_of_5 + 2;

        let rows = draw_rows(&mut app);
        let first_mark = find(&rows, "MARK").expect("some marker is visible");
        assert!(
            rows[first_mark].contains("MARK05-THIRD"),
            "expected the block's third line at the top of the window: {:?}",
            &rows[first_mark..first_mark + 3]
        );
        for gone in ["MARK05-FIRST", "MARK05-SECOND", "MARK04"] {
            assert!(find(&rows, gone).is_none(), "{gone} should be scrolled off");
        }
    }

    #[test]
    fn a_frame_that_changes_nothing_renders_no_blocks() {
        let mut app = crate::tui::render::testkit::app_with(tall_transcript(20), false);
        draw_rows(&mut app); // primes the cache
        assert!(
            super::super::blocks::renders() > 0,
            "the first frame does render"
        );

        super::super::blocks::reset_renders();
        draw_rows(&mut app);
        assert_eq!(
            super::super::blocks::renders(),
            0,
            "an unchanged transcript must be drawn from the cache"
        );
    }

    #[test]
    fn streaming_one_token_rerenders_only_the_block_that_grew() {
        let mut app = crate::tui::render::testkit::app_with(tall_transcript(20), true);
        draw_rows(&mut app);

        // A token arrives: the last block grows, everything above it is untouched.
        let last = app.transcript.len() - 1;
        if let Block::Assistant { text } = &mut app.transcript[last] {
            text.push_str(" more thinking");
        }
        super::super::blocks::reset_renders();
        draw_rows(&mut app);
        assert_eq!(
            super::super::blocks::renders(),
            1,
            "exactly the streaming block may be re-rendered per frame"
        );
    }

    #[test]
    fn toggling_thinking_or_resizing_rebuilds_every_block() {
        let mut app = crate::tui::render::testkit::app_with(tall_transcript(8), false);
        draw_rows(&mut app);

        // alt+t changes how every thinking block renders, so all of them must be rebuilt.
        app.thinking_expanded = !app.thinking_expanded;
        super::super::blocks::reset_renders();
        draw_rows(&mut app);
        assert_eq!(
            super::super::blocks::renders(),
            8,
            "alt+t rebuilds the transcript"
        );

        // A narrower terminal changes every block's wrapped height, so all of them are rebuilt.
        super::super::blocks::reset_renders();
        draw_at(&mut app, 60, 40);
        assert_eq!(
            super::super::blocks::renders(),
            8,
            "a resize rebuilds the transcript"
        );
    }

    #[test]
    fn a_tool_row_updated_in_place_is_rerendered() {
        // events.rs updates a finished tool block through `get_mut` rather than replacing it; the
        // fingerprint covers its status, so that path is caught too.
        let mut app = crate::tui::render::testkit::app_with(tall_transcript(4), false);
        app.transcript.push(crate::tui::render::testkit::tool(
            "bash",
            "cargo test",
            ToolStatus::Running,
            None,
        ));
        draw_rows(&mut app);

        let last = app.transcript.len() - 1;
        if let Block::Tool { status, .. } = &mut app.transcript[last] {
            *status = ToolStatus::Success;
        }
        super::super::blocks::reset_renders();
        draw_rows(&mut app);
        assert_eq!(
            super::super::blocks::renders(),
            1,
            "only the row whose status changed is re-rendered"
        );
    }

    #[test]
    fn lines_far_off_screen_are_dropped_but_heights_kept() {
        // The memory half of the cache: a long session keeps rendered lines only near the viewport.
        let mut app = crate::tui::render::testkit::app_with(tall_transcript(400), false);
        draw_rows(&mut app); // pinned to the bottom, so everything above is far away

        let kept = app.rendered.iter().filter(|r| r.lines.is_some()).count();
        let measured = app.rendered.iter().filter(|r| r.height > 0).count();
        assert_eq!(
            measured, 400,
            "every block keeps its height for exact scrolling"
        );
        assert!(
            kept < 120,
            "only a viewport's worth of lines should be held, not all 400 blocks (kept {kept})"
        );

        // Scrolling back up re-renders what was dropped — and shows it.
        app.at_bottom = false;
        app.scroll = 0;
        super::super::blocks::reset_renders();
        let rows = draw_rows(&mut app);
        assert!(
            rows.iter().any(|r| r.contains("block 0:")),
            "scrolling to the top must show the first block: {:?}",
            &rows[..4]
        );
        assert!(
            super::super::blocks::renders() > 0,
            "the re-shown blocks were rendered"
        );

        // Scrolled to the top now: everything *below* the margin must have been dropped too (the tail
        // of a long session is what would otherwise keep holding rendered lines forever).
        let held = app.rendered.iter().filter(|r| r.lines.is_some()).count();
        assert!(
            held < 120,
            "scrolling up left {} blocks' lines resident",
            held
        );
    }

    #[test]
    fn the_window_covers_exactly_the_visible_rows() {
        let rendered: Vec<Rendered> = (0..10)
            .map(|i| Rendered {
                stamp: i as u64,
                lines: Some(vec![Line::from(format!("line of b{i}"))]),
                height: 2, // two rows each, plus the separator row = 3 per block
            })
            .collect();

        // Rows 0..6 show blocks 0 and 1 (3 rows each) — nothing beyond.
        let (idx, skip) = window(&rendered, 0, 6);
        assert_eq!(idx, vec![0, 1]);
        assert_eq!(skip, 0);

        // Offset 4 lands one row into block 1: it is included, shifted by that one row.
        let (idx, skip) = window(&rendered, 4, 6);
        assert_eq!(idx, vec![1, 2, 3]);
        assert_eq!(skip, 1);

        // The very last rows include the final block and no phantom past it.
        let (idx, _) = window(&rendered, 27, 6);
        assert_eq!(idx.last(), Some(&9));
    }

    /// Plan mode must be visible next to the model — idle *and* while a turn runs, because that is when it
    /// decides what the model may do. And absent entirely in build mode, so the bar reads as before.
    #[test]
    fn plan_mode_is_shown_beside_the_model_while_idle_and_generating() {
        let mut app = super::super::testkit::app_with(vec![], false);
        app.active_model = Some("gpt-5".to_string());

        let rows = draw_rows(&mut app);
        assert!(
            !rows.iter().any(|r| r.contains("PLAN")),
            "build mode shows no marker: {rows:?}"
        );

        app.plan_mode = true;
        let rows = draw_rows(&mut app);
        // The title also names the model, so look from the bottom: the status bar is the last row with it.
        let bar = rows
            .iter()
            .rev()
            .find(|r| r.contains("gpt-5"))
            .expect("model in the status bar");
        assert!(bar.contains("PLAN"), "idle: {bar}");
        assert!(
            bar.find("PLAN") < bar.find("gpt-5"),
            "the marker sits beside (before) the model: {bar}"
        );

        // A running turn keeps it: this is the state where a forgotten mode does real damage.
        let mut app = super::super::testkit::app_with(vec![], true);
        app.active_model = Some("gpt-5".to_string());
        app.plan_mode = true;
        let rows = draw_rows(&mut app);
        assert!(
            rows.iter()
                .any(|r| r.contains("PLAN") && r.contains("esc cancel")),
            "generating: {rows:?}"
        );
    }

    /// `/build` is the way out, and asking for the mode you are already in says so instead of pretending.
    #[test]
    fn leaving_plan_mode_is_announced_and_recorded() {
        let mut app = super::super::testkit::app_with(vec![], false);
        crate::tui::turn_testhooks::set(&mut app, true);
        assert!(app.plan_mode);

        crate::tui::turn_testhooks::build(&mut app);
        assert!(!app.plan_mode, "/build leaves plan mode");
        let note = app.transcript.iter().rev().find_map(|b| match b {
            Block::Note(_, text) => Some(text.clone()),
            _ => None,
        });
        let text = note.clone().unwrap_or_default();
        assert!(
            text.contains("build mode"),
            "the transcript records it: {note:?}"
        );

        // Asking again is a no-op with an explanation, not a second note.
        let notes = app
            .transcript
            .iter()
            .filter(|b| matches!(b, Block::Note(..)))
            .count();
        crate::tui::turn_testhooks::build(&mut app);
        assert_eq!(
            notes,
            app.transcript
                .iter()
                .filter(|b| matches!(b, Block::Note(..)))
                .count(),
            "a repeated /build must not add another note"
        );
        assert!(
            app.status_msg
                .as_ref()
                .is_some_and(|(m, _)| m.contains("not in plan mode"))
        );
    }
}
