//! Sidebar: MODELS / TOOLS / SERVICES sections and the CONTEXT meter. Lines wrap rather than
//! clip so a long model id stays readable in the narrow column.

use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Wrap};
use ratatui::Frame;

use super::gauges::{ctx_bar_cells, ctx_used, ctx_zone_color, fmt_tokens};
use crate::tui::theme::Theme;
use super::{effort_label, lsp_activity_of};
use crate::tui::App;

/// Which models the sidebar MODELS section shows: the local (llmster) model in use — or the
/// local default when a Copilot model is selected — plus the selected Copilot model, if any.
fn sidebar_model_picks<'a>(
    models: &'a [crate::llmster::ModelInfo],
    active_id: Option<&str>,
) -> (Option<&'a crate::llmster::ModelInfo>, Option<&'a crate::llmster::ModelInfo>) {
    let is_active = |m: &&crate::llmster::ModelInfo| Some(m.id.as_str()) == active_id;
    let local = models
        .iter()
        .find(|m| !m.via_copilot && is_active(m))
        .or_else(|| models.iter().find(|m| !m.via_copilot && m.loaded))
        .or_else(|| models.iter().find(|m| !m.via_copilot));
    let cp = active_id
        .and_then(|id| models.iter().find(|m| m.via_copilot && m.id == id));
    (local, cp)
}

/// Sidebar TOOLS body: the built-ins actually enabled on ONE line (the sidebar wraps it), then
/// any `allow_tools` entries that match nothing, flagged `name?` in the warning colour so a typo
/// or stale name is not mistaken for a working tool. Empty when there is nothing to show.
fn tool_rows(enabled: &[String], unknown: &[String], theme: &Theme) -> Vec<Line<'static>> {
    if enabled.is_empty() && unknown.is_empty() {
        return vec![];
    }
    let mut spans = vec![Span::styled(format!("  {}", enabled.join(" · ")), theme.base())];
    for (i, t) in unknown.iter().enumerate() {
        let sep = if i == 0 && enabled.is_empty() { "" } else { " · " };
        spans.push(Span::styled(format!("{sep}{t}?"), theme.base().fg(theme.warning)));
    }
    vec![Line::from(spans)]
}

/// Draw the sidebar. Lines wrap rather than clip: a long model id or the
/// "no /chat/completions" warning must stay fully readable in the narrow column.
pub(super) fn draw_sidebar(f: &mut Frame, area: Rect, lines: Vec<Line<'static>>) {
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), area);
}

pub(super) fn sidebar_lines(app: &App, theme: &Theme) -> Vec<Line<'static>> {
    let mut out = models_section(app, theme);
    out.push(Line::default());
    out.push(section_header("TOOLS", theme));
    out.extend(tool_rows(&app.builtin_tools, &app.unknown_tools, theme));
    out.extend(services_section(app, theme));
    // Context occupancy is built last but shown first — it is the figure that changes
    // every turn.
    let ctx = context_section(app, theme);
    if ctx.is_empty() {
        return out;
    }
    let mut part = ctx;
    part.push(Line::default());
    part.extend(out);
    part
}

fn section_header(title: &str, theme: &Theme) -> Line<'static> {
    Line::from(Span::styled(
        title.to_string(),
        theme.accent_style().add_modifier(Modifier::BOLD),
    ))
}

/// MODELS section: IDE-style (VS Code / Cursor) — what is actually selected, not the whole
/// catalog: the local llmster model plus the GitHub Copilot model when one is pinned. The full
/// list lives in the ctrl+l picker.
fn models_section(app: &App, theme: &Theme) -> Vec<Line<'static>> {
    let mut out = vec![section_header("MODELS", theme)];
    if app.models.is_empty() {
        out.push(Line::from(Span::styled(
            "  (none listed)",
            theme.muted_style(),
        )));
        return out;
    }
    let active_id = app.active_model.as_deref();
    let (local_pick, cp_pick) = sidebar_model_picks(&app.models, active_id);
    if let Some(m) = local_pick {
        out.push(local_model_line(m, active_id == Some(m.id.as_str()), app, theme));
    }
    if let Some(m) = cp_pick {
        out.extend(cp_model_lines(m, app, theme));
    }
    out
}

/// The selected (or default) local model: load mark, id, and the thinking level when active.
fn local_model_line(
    m: &crate::llmster::ModelInfo,
    active: bool,
    app: &App,
    theme: &Theme,
) -> Line<'static> {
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
    Line::from(vec![
        Span::styled(format!("  {mark} "), style),
        Span::styled(m.id.clone(), style),
        Span::styled(effort, theme.muted_style()),
    ])
}

/// The selected Copilot model: cloud mark + [gh] tag so the provider is unmissable, plus a
/// warning when it cannot serve /chat/completions (pinning one would 400 on every turn).
fn cp_model_lines(m: &crate::llmster::ModelInfo, app: &App, theme: &Theme) -> Vec<Line<'static>> {
    let mut out = vec![Line::from(vec![
        Span::styled(
            "  ☁ ",
            theme.base().fg(theme.accent).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("{} [gh]", m.id),
            theme.base().fg(theme.accent).add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!(" ({})", effort_label(app)), theme.muted_style()),
    ])];
    if !m.chat_completions {
        out.push(Line::from(Span::styled(
            "    ⚠ no /chat/completions support",
            theme.base().fg(theme.warning),
        )));
    }
    out
}

/// SERVICES section: MCP servers and LSP servers share one section and one visual language —
/// name + status dot, plus a diagnostic count for LSP servers that reported problems. Empty
/// when neither provider has anything to show.
fn services_section(app: &App, theme: &Theme) -> Vec<Line<'static>> {
    let show_lsp = !app.lsp_status.is_empty() || app.cfg.lsp.enabled;
    if app.mcp_status.is_empty() && !show_lsp {
        return vec![];
    }
    let mut out = vec![Line::default(), section_header("SERVICES", theme)];
    for (name, alive) in &app.mcp_status {
        out.push(mcp_line(name, *alive, theme));
    }
    if show_lsp && app.lsp_status.is_empty() {
        out.push(Line::from(Span::styled(
            "  lsp: none yet — edits start them",
            theme.muted_style(),
        )));
    }
    for (name, alive, errors, warnings) in &app.lsp_status {
        out.extend(lsp_server_lines(app, name, *alive, *errors, *warnings, theme));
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
    out
}

fn mcp_line(name: &str, alive: bool, theme: &Theme) -> Line<'static> {
    let dot = if alive { "●" } else { "○" };
    let style = if alive {
        theme.base().fg(theme.success)
    } else {
        theme.base().fg(theme.error)
    };
    Line::from(vec![
        Span::styled(format!("  mcp {name} "), theme.muted_style()),
        Span::styled(dot, style),
    ])
}

/// One LSP server: name + dot (error/warning badges apart — a server with only warnings is not
/// "broken", and one with errors must not hide behind a warning-colored badge), then its
/// `$/progress` activity label on its own line so a long label wraps by itself.
fn lsp_server_lines(
    app: &App,
    name: &str,
    alive: bool,
    errors: usize,
    warnings: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    // The dot is binary (alive/dead); severity lives in the badge colors below.
    let dot = if alive { "●" } else { "○" };
    let style = if !alive || errors > 0 {
        theme.base().fg(theme.error)
    } else if warnings > 0 {
        theme.base().fg(theme.warning)
    } else {
        theme.base().fg(theme.success)
    };
    let mut line = vec![
        Span::styled(format!("  {name} "), theme.muted_style()),
        Span::styled(dot.to_string(), style),
    ];
    if errors > 0 {
        line.push(Span::styled(
            format!(" {}⚠", errors),
            theme.base().fg(theme.error),
        ));
    }
    if warnings > 0 {
        line.push(Span::styled(
            format!(" ~{}", warnings),
            theme.base().fg(theme.warning),
        ));
    }
    let mut out = vec![Line::from(line)];
    if let Some(label) = lsp_activity_of(&app.lsp_activity, name, alive) {
        out.push(Line::from(Span::styled(
            format!("    ↻ {label}"),
            theme.muted_style(),
        )));
    }
    out
}

/// CONTEXT section: block bar with threshold marker plus exact token counts. Empty when no
/// budget is known (the meter hides and auto-compaction stays off).
fn context_section(app: &App, theme: &Theme) -> Vec<Line<'static>> {
    let budget = crate::tui::context_budget(app);
    if budget == 0 {
        return vec![];
    }
    let mut out = vec![section_header("CONTEXT", theme)];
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
    let gh_tag = if crate::tui::gh_context_window(&app.models, app.active_model.as_deref()).is_some()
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
    out
}

#[cfg(test)]
mod tests {
    use super::super::testkit::row_text;
    use super::*;

    #[test]
    fn sidebar_wraps_long_lines_instead_of_clipping() {
        use ratatui::{backend::TestBackend, Terminal};
        let lines = vec![
            Line::from("  ☁ claude-sonnet-5.5 [gh] (high)"),
            Line::from("    ⚠ no /chat/completions support"),
        ];
        let mut term = Terminal::new(TestBackend::new(30, 8)).unwrap();
        term.draw(|f| draw_sidebar(f, Rect::new(0, 0, 30, 8), lines.clone())).unwrap();
        let buf = term.backend().buffer().clone();
        let text: String = (0..8).map(|y| row_text(&buf, y, 30)).collect::<Vec<_>>().join(" ");
        let squashed: String = text.split_whitespace().collect();
        for needle in ["claude-sonnet-5.5", "[gh]", "(high)", "no/chat/completionssupport"] {
            assert!(squashed.contains(needle), "{needle:?} fully visible in: {text:?}");
        }
        // the 33-cell model line really did wrap: no single row holds all of it
        let rows: Vec<String> = (0..8).map(|y| row_text(&buf, y, 30)).collect();
        assert!(!rows.iter().any(|r| r.contains("[gh] (high)")), "{rows:?}");
        assert_eq!(rows[0], "  ☁ claude-sonnet-5.5 [gh]", "{rows:?}");
    }

    #[test]
    fn tool_rows_are_one_wrappable_line_with_unknown_names_flagged() {
        let theme = Theme::by_name("dark");
        let rows = tool_rows(&["read".into(), "web_fetch".into()], &["web_serach".into()], &theme);
        assert_eq!(rows.len(), 1, "one line, the sidebar wraps it");
        let text: String = rows[0].spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text, "  read · web_fetch · web_serach?");
        let warn = rows[0].spans.last().unwrap();
        assert_eq!(warn.style.fg, Some(theme.warning));
        let only_bad = tool_rows(&[], &["x".into()], &theme);
        assert_eq!(only_bad[0].spans.iter().map(|s| s.content.as_ref()).collect::<String>(), "  x?");
        assert!(tool_rows(&[], &[], &theme).is_empty());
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
}
