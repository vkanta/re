//! The input box: size math, the bordered text area with caret/ghost rendering, and the
//! floating completion popup.

use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block as WBlock, Borders, Paragraph};
use ratatui::Frame;

use crate::tui::theme::Theme;
use crate::tui::wrap;

/// `screen_w` x `screen_h` terminal. The text is word-wrapped (display only — the sent text is
/// never modified) to the box width minus one spare cell, which always exists for the caret at
/// the end of a full row and for a hanging space. The box grows with the content up to a third
/// of the screen (at least 5, at most 12 rows).
pub(super) fn input_metrics(lines: &[String], screen_w: u16, screen_h: u16) -> (usize, u16) {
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
pub(super) fn draw_completion(
    f: &mut Frame,
    input: &crate::tui::Editor,
    popup: Option<&crate::tui::complete::Popup>,
    input_inner: Rect,
    bounds: Rect,
    theme: &Theme,
) {
    use ratatui::widgets::Clear;
    let Some(p) = popup else { return };
    if bounds.height < 3 || bounds.width < 12 {
        return;
    }
    let rows = p.items.len().min(crate::tui::complete::VISIBLE_ROWS).min(bounds.height as usize - 2);
    let label_w = p.items.iter().map(|i| i.label.chars().map(wrap::cell_width).sum::<usize>()).max().unwrap_or(0);
    let detail_w = p.items.iter().map(|i| i.detail.chars().count()).max().unwrap_or(0);
    let want = label_w + if detail_w > 0 { detail_w + 2 } else { 0 } + 4;
    let width = want.clamp(20, bounds.width as usize) as u16;
    let x = popup_anchor_x(input, input_inner, p, bounds, width);
    let height = rows as u16 + 2;
    let area = Rect::new(x, input_inner.y.saturating_sub(1).saturating_sub(height).max(bounds.y), width, height);

    // Scroll so the selection stays visible.
    let top = p.sel.saturating_sub(rows.saturating_sub(1)).min(p.items.len() - rows);
    let lines = popup_item_lines(p, top, rows, width as usize - 2, theme);
    let title = if p.items.len() > rows { format!(" {}/{} ", p.sel + 1, p.items.len()) } else { String::new() };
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

/// Horizontal anchor of the popup: the token's display column within the caret's wrapped row,
/// clamped inside `bounds`.
fn popup_anchor_x(
    input: &crate::tui::Editor,
    input_inner: Rect,
    p: &crate::tui::complete::Popup,
    bounds: Rect,
    width: u16,
) -> u16 {
    // Anchor under the token: its display column within the caret's wrapped row.
    let w = (input_inner.width as usize).saturating_sub(1).max(1);
    let line = &input.lines[p.ctx.row];
    let chars: Vec<char> = line.chars().collect();
    let rows_of_line = wrap::wrap_rows(line, w);
    let anchor = rows_of_line
        .get(wrap::row_of(&rows_of_line, p.ctx.start))
        .map_or(0, |r| wrap::cells_between(&chars, r.start, p.ctx.start));
    (input_inner.x + anchor as u16).min(bounds.right().saturating_sub(width)).max(bounds.x)
}

/// The popup's candidate rows: selected one reversed, long labels tail-truncated (the end of a
/// path is what tells candidates apart), detail right-aligned in the leftover space.
fn popup_item_lines(
    p: &crate::tui::complete::Popup,
    top: usize,
    rows: usize,
    inner_w: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let mut lines: Vec<Line<'static>> = Vec::with_capacity(rows);
    for (i, item) in p.items.iter().enumerate().skip(top).take(rows) {
        let selected = i == p.sel;
        let base = if selected { theme.base().add_modifier(Modifier::REVERSED) } else { theme.base() };
        let mut label = item.label.clone();
        let max_label = inner_w.saturating_sub(1);
        if label.chars().count() > max_label {
            // keep the tail of a long path: the end is what tells candidates apart
            let tail: String = label.chars().rev().take(max_label.saturating_sub(1)).collect::<Vec<_>>().into_iter().rev().collect();
            label = format!("…{tail}");
        }
        let used = label.chars().count();
        let mut spans = vec![Span::styled(format!(" {label}"), base)];
        let mut fill = inner_w.saturating_sub(used + 1);
        if !item.detail.is_empty() && fill > 3 {
            let d: String = item.detail.chars().take(fill - 2).collect();
            fill -= d.chars().count() + 2;
            spans.push(Span::styled(format!("  {d}"), if selected { base } else { theme.muted_style() }));
        }
        spans.push(Span::styled(" ".repeat(fill), base));
        lines.push(Line::from(spans));
    }
    lines
}
/// Draw the wrapped input text (with caret) into `inner`, scrolled to keep the caret row visible.
pub(super) fn draw_input_text(
    f: &mut Frame,
    inner: Rect,
    input: &crate::tui::Editor,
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
        lines.push(input_row_line(&input.lines[*li], *row, caret_col, ghost, inner.width as usize, theme));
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
    for (i, ch) in line.chars().enumerate().skip(row.start).take(row.end - row.start) {
        let at_caret = caret_col == Some(i);
        let style = if at_caret {
            theme.base().add_modifier(Modifier::REVERSED)
        } else {
            theme.base()
        };
        spans.push(Span::styled(ch.to_string(), style));
    }
    if caret_col.is_some_and(|c| c >= row.end) {
        spans.push(Span::styled(" ", theme.base().add_modifier(Modifier::REVERSED)));
        if let Some(g) = ghost {
            let used: usize =
                line.chars().skip(row.start).take(row.end - row.start).map(wrap::cell_width).sum();
            let need: usize = g.chars().map(wrap::cell_width).sum();
            if used + 1 + need <= width {
                spans.push(Span::styled(g.to_string(), theme.muted_style()));
            }
        }
    }
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use super::super::testkit::row_text;
    use super::*;

    fn render_input(lines: &[&str], row: usize, col: usize, w: u16, h: u16) -> (ratatui::buffer::Buffer, u16) {
        use ratatui::{backend::TestBackend, Terminal};
        let lines: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
        let (_, n) = input_metrics(&lines, w, 30);
        let editor = crate::tui::Editor { lines, row, col };
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| {
            // same geometry as draw_main: the box is `w` wide, its inner area `w - 2`
            let inner = Rect::new(0, 0, w - 2, n);
            draw_input_text(f, inner, &editor, None, &Theme::by_name("dark"));
        })
        .unwrap();
        (term.backend().buffer().clone(), n)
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
        assert!(buf[(11, 0)].modifier.contains(Modifier::REVERSED), "caret cell drawn in the spare column");
    }

    #[test]
    fn caret_is_highlighted_on_its_char_and_scrolls_into_view() {
        let (buf, _) = render_input(&["hello wonderful world"], 0, 6, 14, 6);
        assert!(buf[(0, 1)].modifier.contains(Modifier::REVERSED), "caret on the 'w' that starts row 1");
        // five-row cap: a 40-line input shows the caret's neighbourhood, not the top
        let many: Vec<&str> = std::iter::repeat_n("line", 40).collect();
        let (buf, n) = render_input(&many, 39, 4, 14, 12);
        assert_eq!(n, 10); // 30/3
        assert!(buf[(4, n - 1)].modifier.contains(Modifier::REVERSED), "caret on the last visible row");
    }

    #[test]
    fn wide_glyph_rows_stay_inside_the_box() {
        let (buf, n) = render_input(&["日本語日本語日本語"], 0, 0, 14, 6);
        assert_eq!(n, 2, "9 glyphs × 2 cells = 18 cells over an 11-cell width");
        assert_eq!(row_text(&buf, 0, 12).chars().filter(|c| !c.is_whitespace()).count(), 5);
    }

    fn popup_screen(items: &[(&str, &str)], sel: usize, input: &str, token_start: usize, w: u16) -> ratatui::buffer::Buffer {
        use crate::tui::complete::{Context, Item, Kind, Popup};
        use ratatui::{backend::TestBackend, Terminal};
        let editor = crate::tui::Editor { lines: vec![input.into()], row: 0, col: input.chars().count() };
        let popup = Some(Popup {
            ctx: Context { kind: Kind::File, row: 0, start: token_start, end: input.chars().count(), at: true, query: String::new() },
            items: items.iter().map(|(l, d)| Item { value: l.to_string(), label: l.to_string(), detail: d.to_string(), is_dir: false }).collect(),
            sel,
            moved: false,
            explicit: false,
        });
        let mut term = Terminal::new(TestBackend::new(w, 20)).unwrap();
        term.draw(|f| {
            let body = Rect::new(0, 1, w, 14);
            let inner = Rect::new(1, 17, w - 2, 1);
            draw_completion(f, &editor, popup.as_ref(), inner, body, &Theme::by_name("dark"));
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
        let top = rows.iter().position(|r| r.contains('┌')).expect("popup top border");
        assert!(rows[top + 1].contains("src/a.rs") && rows[top + 2].contains("src/b.rs"), "{rows:?}");
        assert!(rows[top + 3].contains('└'), "{rows:?}");
        assert!(top + 3 < 17, "ends above the input row (y=17): {rows:?}");
        assert_eq!(rows[top + 1].find('│'), Some(5), "left edge under the token (x=1 + 4 cells)");
        // selected row is reversed, the other is not
        assert!(buf[(7, (top + 1) as u16)].modifier.contains(Modifier::REVERSED));
        assert!(!buf[(7, (top + 2) as u16)].modifier.contains(Modifier::REVERSED));
    }

    #[test]
    fn popup_scrolls_to_keep_the_selection_visible_and_shows_position() {
        let items: Vec<(String, String)> = (0..20).map(|i| (format!("file{i:02}"), String::new())).collect();
        let refs: Vec<(&str, &str)> = items.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
        let buf = popup_screen(&refs, 15, "@f", 0, 60);
        let text = screen_text(&buf, 60).join("\n");
        assert!(text.contains("file15") && !text.contains("file00"), "window follows the selection:\n{text}");
        assert!(text.contains("16/20"), "position indicator:\n{text}");
    }

    #[test]
    fn popup_clamps_to_the_right_edge_and_truncates_long_labels_keeping_the_tail() {
        let long = "very/deeply/nested/directory/structure/with/file_name.rs";
        let buf = popup_screen(&[(long, "")], 0, "@v", 30, 40);
        let rows = screen_text(&buf, 40);
        let top = rows.iter().position(|r| r.contains('┌')).unwrap();
        let chars: Vec<char> = rows[top].chars().collect();
        assert_eq!(chars.iter().rposition(|&c| c == '┐'), Some(39), "right edge flush with the screen: {rows:?}");
        let label_row = &rows[top + 1];
        assert!(label_row.contains("file_name.rs") && label_row.contains('…'), "{rows:?}");
        assert!(!label_row.contains("very/"), "head is cut, tail kept: {rows:?}");
        assert!(label_row.chars().count() <= 40);
    }

    #[test]
    fn popup_shows_details_for_commands() {
        let buf = popup_screen(&[("/clear", "clear the screen")], 0, "/cl", 0, 60);
        let text = screen_text(&buf, 60).join("\n");
        assert!(text.contains("/clear") && text.contains("clear the screen"), "{text}");
    }
}
