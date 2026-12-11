//! Picker overlays: the model list (ctrl+l), session picker, `/login` account manager and the
//! prompt-history search view.

use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block as WBlock, Borders, Fill, Paragraph, Wrap};
use ratatui::Frame;

use crate::tui::theme::Theme;
use super::gauges::{ellipsize, fit_hints};
use crate::copilot;
use crate::tui::{App, HistSearchState, LoginState, ModelState, SessionState};

// ---------------------------------------------------------------------------
// Models view
// ---------------------------------------------------------------------------

/// Paint the overlay background (when the theme has one), draw its border with `title`, and
/// return the inner content area. Every picker/overlay starts with this.
fn overlay_box(f: &mut Frame, theme: &Theme, title: String) -> Rect {
    if theme.bg != Color::Reset {
        f.render_widget(Fill::new(" ").style(theme.base()), f.area());
    }
    let area = f.area();
    f.render_widget(
        WBlock::default()
            .borders(Borders::ALL)
            .border_style(theme.border_style())
            .title(title)
            .style(theme.base()),
        area,
    );
    Rect::new(
        area.x + 1,
        area.y + 1,
        area.width.saturating_sub(2),
        area.height.saturating_sub(2),
    )
}

/// Render `lines` inside an overlay's inner area, word-wrapped.
fn overlay_body(f: &mut Frame, inner: Rect, lines: Vec<Line<'static>>) {
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}

pub(super) fn draw_models(f: &mut Frame, app: &App, st: &ModelState) {
    let theme = Theme::by_name(&app.cfg.ui.theme);
    // Border title names the provider so a GHE login is distinguishable from github.com:
    // " models — acme.ghe.com (GHE copilot) ", " models — github.com (copilot) ", or the
    // local server URL.
    let inner = overlay_box(f, &theme, format!(" models — {} ", st.provider));

    let mut lines: Vec<Line<'static>> = vec![Line::default()];
    if app.models.is_empty() {
        lines.push(Line::from(Span::styled(
            "no models listed — press r to retry",
            theme.muted_style(),
        )));
    }
    for (i, m) in app.models.iter().enumerate() {
        lines.push(model_row(m, st.sel == i, app.active_model.as_deref() == Some(m.id.as_str()), &theme));
    }
    lines.push(Line::default());
    lines.push(Line::from(Span::styled(
        "enter pin · a auto-detect · r refresh · esc close",
        theme.muted_style(),
    )));
    overlay_body(f, inner, lines);
}

/// One picker row: selection arrow, load mark, id, provider tag and context window. Copilot
/// models that don't serve /chat/completions (re's only wire today) are listed but visibly
/// dimmed with the reason — pinning one would 400 on first use.
fn model_row(
    m: &crate::llmster::ModelInfo,
    sel: bool,
    active: bool,
    theme: &Theme,
) -> Line<'static> {
    let unusable = m.via_copilot && !m.chat_completions;
    let mark = if m.loaded { "⚡" } else { "·" };
    let style = if active {
        theme.base().fg(theme.accent).add_modifier(Modifier::BOLD)
    } else if unusable || !m.loaded {
        theme.muted_style()
    } else {
        theme.base()
    };
    let ctx = m
        .context_length
        .map(|c| format!(" · {}k ctx", c / 1024))
        .unwrap_or_default();
    Line::from(vec![
        Span::styled(format!("{} ", if sel { "→" } else { "  " }), theme.accent_style()),
        Span::styled(format!("{mark} "), style),
        Span::styled(m.id.clone(), style),
        // Provider tag: Copilot-sourced models are marked so the merged list is readable.
        Span::styled(if m.via_copilot { " [gh]" } else { "" }, theme.muted_style()),
        Span::styled(
            if unusable { "  (no /chat/completions — not usable yet)" } else { "" },
            theme.base().fg(theme.warning),
        ),
        Span::styled(format!(" {}{ctx}", m.display_name), theme.muted_style()),
    ])
}

pub(super) fn draw_sessions(f: &mut Frame, app: &App, st: &SessionState) {
    let theme = Theme::by_name(&app.cfg.ui.theme);
    let inner = overlay_box(f, &theme, format!(" sessions — {} ", app.root.display()));

    let mut lines: Vec<Line<'static>> = vec![Line::default()];
    if st.list.is_empty() {
        lines.push(Line::from(Span::styled(
            "no sessions for this directory yet — they appear after the first completed turn",
            theme.muted_style(),
        )));
    }
    let now = crate::session::now_ms();
    for (i, info) in st.list.iter().enumerate() {
        let active = app.session.as_ref().is_some_and(|s| s.meta.id == info.meta.id);
        lines.push(session_row(info, st.sel == i, active, now, &theme));
    }
    lines.push(Line::default());
    lines.push(sessions_footer(st, &theme));
    overlay_body(f, inner, lines);
}

/// One session row: age, short id, model, title and message count; the live session is marked.
fn session_row(
    info: &crate::session::SessionInfo,
    sel: bool,
    active: bool,
    now: u64,
    theme: &Theme,
) -> Line<'static> {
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
    Line::from(vec![
        Span::styled(format!("{} ", if sel { "→" } else { "  " }), marker_style),
        Span::styled(
            format!("{:<9}", crate::session::format_age(info.updated_ms, now)),
            theme.muted_style(),
        ),
        Span::styled(format!("s:{short_id}"), base),
        if active { Span::styled("  ● current", base) } else { Span::raw("") },
        Span::styled(format!("  {} ", info.meta.model), theme.muted_style()),
        Span::styled(format!("“{}”", info.title), base),
        Span::styled(format!("  ({} msgs)", info.msg_count), theme.muted_style()),
    ])
}

/// Sessions footer; the two-step delete confirmation replaces the hints while pending.
fn sessions_footer(st: &SessionState, theme: &Theme) -> Line<'static> {
    match st.pending_delete {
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
    }
}

/// `/login` overlay: saved Copilot logins (most recent last, marked ● when it is the account
/// in use), two action rows, URL-entry and waiting-for-approval states.
pub(super) fn draw_login(f: &mut Frame, app: &App, st: &LoginState) {
    let theme = Theme::by_name(&app.cfg.ui.theme);
    let inner = overlay_box(f, &theme, " login — GitHub accounts ".to_string());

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
        lines.push(login_account_row(a, st.sel == i, active_token.as_deref(), &theme));
    }
    // Action rows (after the session rows).
    let actions = ["log in to github.com…", "log in to GitHub Enterprise…"];
    for (j, label) in actions.iter().enumerate() {
        let i = st.sessions.len() + j;
        let sel = st.sel == i && !st.entering_url && st.waiting.is_none();
        lines.push(Line::from(vec![
            Span::styled(
                format!("{} ", if sel { "→" } else { "  " }),
                if sel { theme.accent_style().add_modifier(Modifier::BOLD) } else { theme.muted_style() },
            ),
            Span::styled(*label, if sel { theme.base() } else { theme.muted_style() }),
        ]));
    }
    lines.push(Line::default());
    lines.extend(login_state_lines(st, &theme));
    lines.push(login_footer(st, &theme));
    overlay_body(f, inner, lines);
}

/// One saved login: host, in-use mark (token matched against the live context), endpoint and
/// a token prefix.
fn login_account_row(
    a: &copilot::StoredAuth,
    sel: bool,
    active_token: Option<&str>,
    theme: &Theme,
) -> Line<'static> {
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
    Line::from(vec![
        Span::styled(format!("{} ", if sel { "→" } else { "  " }), marker_style),
        Span::styled(host.to_string(), base.add_modifier(Modifier::BOLD)),
        if active_token == Some(a.token.as_str()) {
            Span::styled("  ● in use", theme.accent_style())
        } else {
            Span::raw("")
        },
        Span::styled(format!("  {ep}"), theme.muted_style()),
        Span::styled(
            format!("  token {}…", a.token.chars().take(8).collect::<String>()),
            theme.muted_style(),
        ),
    ])
}

/// The transient state rows: device-flow waiting instructions, or the GHE URL being typed.
fn login_state_lines(st: &LoginState, theme: &Theme) -> Vec<Line<'static>> {
    if let Some(w) = &st.waiting {
        let host = w.host.as_deref().unwrap_or("github.com");
        return vec![
            Line::from(Span::styled(
                format!("logging in to {host} — open {} ", w.verification_uri),
                theme.base(),
            )),
            Line::from(Span::styled(
                format!("and enter code: {}", w.user_code),
                theme.accent_style().add_modifier(Modifier::BOLD),
            )),
            Line::from(Span::styled(
                "waiting for you to approve in the browser… (esc closes; login finishes in background)",
                theme.muted_style(),
            )),
        ];
    }
    if st.entering_url {
        return vec![Line::from(vec![
            Span::styled("GHE URL: ", theme.base()),
            Span::styled(st.url.clone(), theme.accent_style().add_modifier(Modifier::BOLD)),
            Span::styled("▏", theme.muted_style()),
            Span::styled("   (enter start · esc cancel)", theme.muted_style()),
        ])];
    }
    vec![]
}

/// Login footer; the two-step logout confirmation replaces the hints while pending.
fn login_footer(st: &LoginState, theme: &Theme) -> Line<'static> {
    match st.pending_logout {
        Some(i) if st.sessions.get(i).is_some() => Line::from(vec![
            Span::styled(
                "enter select · d logout (twice) · esc close   ",
                theme.muted_style(),
            ),
            Span::styled(
                format!(
                    "press d again to log out of {}",
                    st.sessions[i].enterprise_domain.as_deref().unwrap_or("github.com")
                ),
                theme.base().fg(theme.error).add_modifier(Modifier::BOLD),
            ),
        ]),
        _ => Line::from(Span::styled(
            "enter select · d logout (twice) · esc close",
            theme.muted_style(),
        )),
    }
}

/// `text` as spans where the char ranges in `hits` use `hit` and the rest `base`.
fn highlight_spans(text: &str, hits: &[(usize, usize)], base: Style, hit: Style) -> Vec<Span<'static>> {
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

pub(super) fn draw_history_search(f: &mut Frame, app: &App, st: &HistSearchState) {
    draw_history_view(f, &Theme::by_name(&app.cfg.ui.theme), st);
}

pub(super) fn draw_history_view(f: &mut Frame, theme: &Theme, st: &HistSearchState) {
    let inner = overlay_box(f, theme, " history ".to_string());
    let words = crate::tui::histsearch::tokens(&st.query);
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
    let start = crate::tui::histsearch::window_start(st.sel, st.results.len(), rows);
    let label_w = (inner.width as usize).saturating_sub(4).max(8);
    for (i, prompt) in st.results.iter().enumerate().skip(start).take(rows) {
        lines.push(history_result_row(prompt, i == st.sel, &words, label_w, theme));
    }
    // Pin the footer to the last row.
    while lines.len() + 1 < inner.height as usize {
        lines.push(Line::default());
    }
    lines.push(history_footer(st, inner.width as usize, theme));
    f.render_widget(Paragraph::new(lines), inner);
}

/// One history result: selection arrow, the prompt label with query hits highlighted, and a
/// `(+n lines)` tail when the stored prompt spans more than one line.
fn history_result_row(
    prompt: &str,
    sel: bool,
    words: &[String],
    label_w: usize,
    theme: &Theme,
) -> Line<'static> {
    let mut label = crate::tui::histsearch::label(prompt);
    // More lines than the one shown: say so, so a multi-line prompt isn't a surprise.
    let extra = prompt.trim().lines().count().saturating_sub(1);
    let tail = if extra > 0 { format!("  (+{extra} lines)") } else { String::new() };
    label = ellipsize(&label, label_w.saturating_sub(tail.chars().count()));
    let hits = crate::tui::histsearch::hit_ranges(&label, words);
    let base = if sel { theme.base().add_modifier(Modifier::BOLD) } else { theme.base() };
    let hit = theme.accent_style().add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
    let mut spans = vec![Span::styled(
        format!("{} ", if sel { "→" } else { " " }),
        if sel { theme.accent_style() } else { theme.muted_style() },
    )];
    spans.extend(highlight_spans(&label, &hits, base, hit));
    if !tail.is_empty() {
        spans.push(Span::styled(tail, theme.muted_style()));
    }
    Line::from(spans)
}

/// History footer: position counter plus the key hints that still fit.
fn history_footer(st: &HistSearchState, width: usize, theme: &Theme) -> Line<'static> {
    let count = if st.results.is_empty() {
        String::new()
    } else {
        format!("{}/{}  ", st.sel + 1, st.results.len())
    };
    let hints = fit_hints(
        &[("enter use", 0), ("esc close", 1), ("↑↓ select", 2), ("del remove", 3), ("ctrl+r next", 4)],
        width.saturating_sub(count.chars().count()),
    );
    Line::from(Span::styled(format!("{count}{hints}"), theme.muted_style()))
}
#[cfg(test)]
mod tests {
    use super::super::testkit::row_text;
    use super::*;

    #[test]
    fn highlight_spans_split_text_at_hit_ranges() {
        let base = Style::default();
        let hit = Style::default().add_modifier(Modifier::BOLD);
        let spans = highlight_spans("fix the parser", &[(0, 3), (8, 14)], base, hit);
        let parts: Vec<(&str, bool)> = spans.iter().map(|s| (s.content.as_ref(), s.style == hit)).collect();
        assert_eq!(parts, [("fix", true), (" the ", false), ("parser", true)]);
        assert_eq!(highlight_spans("abc", &[], base, hit).len(), 1);
        assert_eq!(highlight_spans("abc", &[(2, 99)], base, hit)[1].content.as_ref(), "c", "ranges clamp");
    }

    fn history_screen(st: &HistSearchState, w: u16, h: u16) -> Vec<String> {
        use ratatui::{backend::TestBackend, Terminal};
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
        assert!(rows.iter().any(|r| r.contains("→ parser tests  (+1 lines)")), "{all}");
        assert!(rows[10].starts_with("│2/2  enter use"), "{all}");
    }

    #[test]
    fn history_search_explains_empty_states() {
        let none = HistSearchState::default();
        assert!(history_screen(&none, 70, 8).join("\n").contains("no saved prompts yet"));
        let miss = HistSearchState { query: "zzz".into(), ..Default::default() };
        assert!(history_screen(&miss, 70, 8).join("\n").contains("no prompt contains all of those words"));
    }

    #[test]
    fn history_search_scrolls_to_keep_the_selection_visible() {
        let results: Vec<String> = (0..30).map(|i| format!("prompt number {i}")).collect();
        let st = HistSearchState { query: String::new(), sel: 25, results };
        let rows = history_screen(&st, 60, 10).join("\n");
        assert!(rows.contains("→ prompt number 25"), "{rows}");
        assert!(!rows.contains("prompt number 0\n"), "{rows}");
    }
}
