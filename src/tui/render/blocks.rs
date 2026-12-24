//! Transcript block rendering: one function per `Block` variant's line layout.
use ratatui::layout::Alignment;

use ratatui::style::Modifier;
use ratatui::text::{Line, Span};

use crate::agent::NoteKind;
use crate::tui::theme::Theme;
use crate::tui::{Block, ToolStatus};

/// Output lines shown per tool when expanded (alt+e).
pub(super) const EXPANDED_TOOL_LINES: usize = 40;

// How many times a block has been rendered — test-only instrumentation. The transcript's render cache
// exists to keep this number at one per frame while streaming (the newest block), so the tests that pin
// that behaviour count renders instead of guessing from timings or pointer identity. Not compiled at all
// in a release build. Thread-local rather than global: tests draw in parallel and would otherwise count
// each other's frames.
// Drawing is synchronous on the calling thread, so this is exactly "blocks this test rendered".
#[cfg(test)]
thread_local! {
    static BLOCK_RENDERS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Forget the count (call before the draws under test).
#[cfg(test)]
pub(super) fn reset_renders() {
    BLOCK_RENDERS.with(|c| c.set(0));
}

/// Blocks rendered since the last [`reset_renders`].
#[cfg(test)]
pub(super) fn renders() -> usize {
    BLOCK_RENDERS.with(|c| c.get())
}

/// `collapse_thinking`: render a thinking block as its one-line summary. `expand_tools`: show a
/// tool's output (capped) under its row instead of the one-line summary. `pane_width` is the
/// transcript column width in cells — only mermaid diagrams consult it (they are laid out to fit).
pub(super) fn block_lines(
    b: &Block,
    theme: &Theme,
    collapse_thinking: bool,
    expand_tools: bool,
    pane_width: u16,
) -> Vec<Line<'static>> {
    #[cfg(test)]
    BLOCK_RENDERS.with(|c| c.set(c.get() + 1));
    match b {
        Block::User(t) => user_lines(t, theme),
        // Chain-of-thought: dimmed italic with a left rail (see format::render_thinking).
        Block::Thinking { text } if collapse_thinking => {
            crate::tui::format::render_thinking_collapsed(text, theme)
        }
        Block::Thinking { text } => crate::tui::format::render_thinking(text, theme),
        // Assistant output follows the OUTPUT_FORMAT contract; render it as styled lines.
        Block::Assistant { text } => crate::tui::format::render(text, theme, pane_width),
        Block::Tool { .. } => tool_lines(b, expand_tools, theme),
        Block::Footer(text) => vec![Line::from(Span::styled(
            format!("  {text}"),
            theme.muted_style().add_modifier(Modifier::DIM),
        ))],
        Block::Note(kind, msg) => vec![note_line(kind, msg, theme)],
    }
}

/// A user message: the first line carries the `❯` prompt, continuation lines indent to it.
fn user_lines(t: &str, theme: &Theme) -> Vec<Line<'static>> {
    t.split('\n')
        .enumerate()
        .map(|(i, l)| {
            if i == 0 {
                Line::from(vec![
                    Span::styled(
                        "❯ ",
                        theme.base().fg(theme.user).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(l.to_string(), theme.base().fg(theme.user)),
                ])
            } else {
                Line::from(Span::styled(format!("  {l}"), theme.base().fg(theme.user)))
            }
        })
        .collect()
}

/// A tool call: status-glyph head line (so a column of calls scans like a checklist), then the
/// summary — or the full capped output when expanded (alt+e) — for finished calls.
fn tool_lines(b: &Block, expand_tools: bool, theme: &Theme) -> Vec<Line<'static>> {
    let Block::Tool {
        name,
        args_preview,
        summary,
        status,
        diff_stats,
        output,
        ..
    } = b
    else {
        return vec![]; // only Block::Tool reaches here (block_lines dispatches on the variant)
    };
    let mut out = vec![tool_head_line(
        name,
        args_preview,
        status,
        *diff_stats,
        theme,
    )];
    if summary.is_empty() || *status == ToolStatus::Running {
        return out;
    }
    let style = match status {
        ToolStatus::Success => theme.muted_style(),
        _ => theme.base().fg(theme.error),
    };
    let (rows, hidden) = if expand_tools && !output.is_empty() {
        crate::tui::toollabel::output_lines(output, EXPANDED_TOOL_LINES, 200)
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
    out
}

/// The tool call's head line: status glyph, name, argument label and diff stats.
fn tool_head_line(
    name: &str,
    args_preview: &str,
    status: &ToolStatus,
    diff_stats: Option<(usize, usize)>,
    theme: &Theme,
) -> Line<'static> {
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
            crate::tui::toollabel::label(name, args_preview, 80),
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
    Line::from(head)
}

/// A transcript note (info/error), centered.
fn note_line(kind: &NoteKind, msg: &str, theme: &Theme) -> Line<'static> {
    let color = match kind {
        NoteKind::Info => theme.info,
        _ => theme.error,
    };
    let mut note = Line::from(Span::styled(msg.to_string(), theme.base().fg(color)));
    note.alignment = Some(Alignment::Center);
    note
}

#[cfg(test)]
mod tests {
    use super::super::testkit::tool;
    use super::*;

    fn plain(lines: &[Line<'static>]) -> Vec<String> {
        lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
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
            plain(&block_lines(&ok, &t, true, false, 80)),
            ["✓ read Cargo.toml:1-3", "  42 lines"]
        );
        let run = tool(
            "bash",
            r#"{"command": "cargo test"}"#,
            ToolStatus::Running,
            None,
        );
        assert_eq!(
            plain(&block_lines(&run, &t, true, false, 80)),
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
            plain(&block_lines(&bad, &t, true, false, 80))[0],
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
            plain(&block_lines(&edit, &t, true, false, 80))[0],
            "✓ edit a.rs  +3 −1"
        );
    }

    #[test]
    fn expanded_tool_output_replaces_the_summary_and_reports_the_rest() {
        let t = Theme::by_name("dark");
        let mut b = tool("bash", r#"{"command": "ls"}"#, ToolStatus::Success, None);
        assert_eq!(
            plain(&block_lines(&b, &t, true, true, 80)),
            ["✓ bash ls", "  line1", "  line2", "  line3"]
        );
        if let Block::Tool { output, .. } = &mut b {
            *output = (0..60).map(|i| format!("r{i}\n")).collect();
        }
        let rows = plain(&block_lines(&b, &t, true, true, 80));
        assert_eq!(rows.len(), 1 + EXPANDED_TOOL_LINES + 1);
        assert_eq!(rows.last().unwrap(), "  … 20 more lines");
        assert_eq!(
            plain(&block_lines(&b, &t, true, false, 80)),
            ["✓ bash ls", "  42 lines"],
            "collapsed keeps the summary"
        );
        if let Block::Tool { output, .. } = &mut b {
            output.clear();
        }
        assert_eq!(
            plain(&block_lines(&b, &t, true, true, 80)).len(),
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
        assert_eq!(block_lines(&b, &t, true, false, 80).len(), 1);
        assert_eq!(
            block_lines(&b, &t, false, false, 80).len(),
            4,
            "header + 3 lines"
        );
    }

    #[test]
    fn footer_renders_as_one_dim_left_aligned_line() {
        let t = Theme::by_name("dark");
        let lines = block_lines(
            &Block::Footer("1.8k in · 220 out".into()),
            &t,
            true,
            false,
            80,
        );
        assert_eq!(plain(&lines), ["  1.8k in · 220 out"]);
        assert!(lines[0].alignment.is_none());
    }
}
