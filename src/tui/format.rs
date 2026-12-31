//! Line-based rendering of model output for the transcript pane.
//!
//! The system prompt contract (`OUTPUT_FORMAT` in config.rs) asks the model to structure
//! answers with a small line-oriented subset: real newlines, `- ` bullets, `1. ` numbered
//! lists, `# ` headings, ``` fences for verbatim blocks, and `**bold**` / `` `code` `` inline.
//! This module maps that subset onto styled ratatui lines. Anything outside the subset
//! degrades to plain text rather than breaking — the model may ignore the contract, and a
//! half-streamed line (unclosed fence or emphasis) re-renders correctly once it completes.
//!
//! One area gets special treatment: diagram fences. A closed ```mermaid, ```wireframe or
//! ```quadmesh block is rendered as a terminal drawing via [`super::mermaid`] / [`super::mesh`]
//! instead of showing raw syntax; while the fence is still streaming, and whenever rendering
//! fails, the body shows as ordinary muted code — so the view is never worse than plain text.

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::theme::Theme;

/// Render one assistant message into styled lines. `pane_width` is the transcript column width in
/// cells (0 when not measured yet); it only affects diagrams, which are laid out to fit.
pub fn render(md: &str, theme: &Theme, pane_width: u16) -> Vec<Line<'static>> {
    let mut out: Vec<Line<'static>> = vec![];
    // Fence state: the language of the fence we are inside ("" = plain code). A diagram block is
    // buffered separately — its lines stream in as muted code, and when the closing fence arrives
    // the provisional range is replaced by the rendered drawing (or kept, if rendering failed).
    let mut lang: Option<&str> = None;
    let mut diagram_src: Vec<&str> = vec![];
    let mut diagram_start = 0usize;
    for raw in md.lines().map(|l| l.trim_end_matches('\r')) {
        let t = raw.trim_start();
        if t.starts_with("```") || t.starts_with("~~~") {
            match lang {
                None => {
                    let l = fence_lang(t);
                    if is_diagram(l) {
                        diagram_src.clear();
                        diagram_start = out.len();
                    }
                    lang = Some(l);
                }
                Some(l) if is_diagram(l) => {
                    // Closing fence: swap the provisional source lines for a drawing when possible.
                    let src = diagram_src.join("\n");
                    if l == "wireframe" {
                        // Depth-cued mode: near/mid/far cells get accent/body/muted colours.
                        if let Some(drawing) = super::mesh::render_styled(&src, pane_width, false) {
                            out.truncate(diagram_start);
                            push_styled_diagram(&mut out, &drawing, theme);
                        }
                    } else if let Some(lines) = render_diagram(l, &src, pane_width) {
                        out.truncate(diagram_start);
                        push_diagram(&mut out, &lines, theme);
                    }
                    lang = None;
                }
                Some(_) => lang = None,
            }
            continue; // fence markers themselves are not displayed
        }
        if let Some(l) = lang {
            if is_diagram(l) {
                diagram_src.push(raw);
            }
            out.push(Line::from(Span::styled(
                format!("  {raw}"),
                theme.muted_style(),
            )));
            continue;
        }
        // Horizontal rule: nothing to show.
        let t2 = raw.trim();
        if t2.len() >= 3 && t2.chars().all(|c| c == '-' || c == '*') {
            continue;
        }
        out.push(line(raw, theme));
    }
    // Drop trailing blank lines (models often end with a newline).
    while matches!(out.last(), Some(l) if l.spans.iter().all(|s| s.content.as_ref().is_empty())) {
        out.pop();
    }
    out
}

/// The fence's info string mapped to a diagram language we render natively, lowercased:
/// "```wireframe" → "wireframe"; anything else → "".
fn fence_lang(t: &str) -> &'static str {
    let info = t.trim_start_matches(['`', '~']).trim();
    ["mermaid", "wireframe", "quadmesh"]
        .into_iter()
        .find(|l| info.eq_ignore_ascii_case(l))
        .unwrap_or("")
}

/// Fence languages this renderer draws natively; everything else shows as plain code.
fn is_diagram(lang: &str) -> bool {
    matches!(lang, "mermaid" | "wireframe" | "quadmesh")
}

/// Draw one buffered diagram fence with the renderer for its language (wireframe is handled by
/// its caller — it needs the styled grid, not plain lines).
fn render_diagram(lang: &str, src: &str, pane_width: u16) -> Option<Vec<String>> {
    match lang {
        "mermaid" => super::mermaid::render(src, pane_width),
        "quadmesh" => super::mesh::render(src, pane_width, true),
        _ => None,
    }
}

/// A rendered diagram: one accent-coloured line per row, indented like code blocks.
fn push_diagram(out: &mut Vec<Line<'static>>, lines: &[String], theme: &Theme) {
    let style = theme.accent_style();
    for l in lines {
        out.push(Line::from(Span::styled(format!("  {l}"), style)));
    }
}

/// A depth-cued wireframe drawing: near edges in accent, mid in body colour, far in muted — the
/// brightness falloff that separates the front grid from the back one (merman's per-cell colour
/// idea). Consecutive same-tier cells become a single span; indented like code blocks.
fn push_styled_diagram(
    out: &mut Vec<Line<'static>>,
    drawing: &[Vec<(char, super::mesh::Tier)>],
    theme: &Theme,
) {
    for row in drawing {
        let mut spans = vec![Span::raw("  ")];
        let mut run = String::new();
        let mut cur_tier: Option<super::mesh::Tier> = None;
        for &(ch, tier) in row {
            if cur_tier == Some(tier) {
                run.push(ch);
                continue;
            }
            if let (Some(t), true) = (cur_tier, !run.is_empty()) {
                spans.push(styled_run(&run, t, theme));
            }
            run.clear();
            run.push(ch);
            cur_tier = Some(tier);
        }
        if let Some(t) = cur_tier.filter(|_| !run.is_empty()) {
            spans.push(styled_run(&run, t, theme));
        }
        out.push(Line::from(spans));
    }
}

/// One run of same-tier cells as a styled span.
fn styled_run(text: &str, tier: super::mesh::Tier, theme: &Theme) -> Span<'static> {
    let style = match tier {
        super::mesh::Tier::Near => theme.accent_style(),
        super::mesh::Tier::Mid => theme.base(),
        super::mesh::Tier::Far => theme.muted_style(),
    };
    Span::styled(text.to_string(), style)
}

/// One-line stand-in for a finished thinking block: `⚡ thinking · ~142 tokens · alt+t to expand`.
/// The count is the usual chars/4 estimate — a size cue, not a billing figure.
pub fn render_thinking_collapsed(text: &str, theme: &Theme) -> Vec<Line<'static>> {
    let tokens = text.trim().chars().count().div_ceil(4);
    vec![Line::from(vec![
        Span::styled("⚡ ", theme.accent_style()),
        Span::styled(
            format!("thinking · ~{tokens} tokens · alt+t expands"),
            theme.thinking_style(),
        ),
    ])]
}

/// Render a chain-of-thought block: dimmed italic body with a `⚡ thinking` header and a
/// left rail on every content line (the convention used by Claude Code / Crush for
/// reasoning). Markdown is not parsed — raw text, verbatim.
pub fn render_thinking(text: &str, theme: &Theme) -> Vec<Line<'static>> {
    let style = theme.thinking_style();
    let mut out: Vec<Line<'static>> = vec![Line::from(vec![
        Span::styled("⚡ ", theme.accent_style()),
        Span::styled("thinking", style),
    ])];
    for raw in text.lines().map(|l| l.trim_end_matches('\r')) {
        if raw.trim().is_empty() {
            out.push(Line::default());
            continue;
        }
        out.push(Line::from(vec![
            Span::styled("│ ", style),
            Span::styled(raw.to_string(), style),
        ]));
    }
    // Drop trailing blank lines.
    while matches!(out.last(), Some(l) if l.spans.iter().all(|s| s.content.as_ref().is_empty())) {
        out.pop();
    }
    out
}

/// One non-code line: optional quote prefixes, then heading / bullet / numbered / plain.
fn line(raw: &str, theme: &Theme) -> Line<'static> {
    let trimmed = raw.trim_start();
    if trimmed.is_empty() {
        return Line::default();
    }
    let indent = &raw[..raw.len() - trimmed.len()];

    // Blockquote prefixes: one or more leading '>' (each may be followed by a space).
    let mut rest = trimmed;
    let mut quotes = 0usize;
    while let Some(r) = rest.strip_prefix('>') {
        quotes += 1;
        rest = r.trim_start();
    }

    let mut spans: Vec<Span<'static>> = vec![];
    if !indent.is_empty() {
        spans.push(Span::raw(indent.to_string()));
    }
    for _ in 0..quotes {
        spans.push(Span::styled("> ".to_string(), theme.muted_style()));
    }

    // Heading: 1–6 '#' followed by a space.
    if let Some(n) = heading_level(rest) {
        let text = rest[n + 1..].trim_start();
        let style = if n <= 2 {
            theme.accent_style().add_modifier(Modifier::BOLD)
        } else {
            theme.base().add_modifier(Modifier::BOLD)
        };
        spans.push(Span::styled(text.to_string(), style));
        return Line::from(spans);
    }

    // Bullet: "- ", "* " or "+ ". The marker is replaced by a styled dot; the raw
    // indent (2 spaces per nesting level) is kept as-is.
    if let Some(r) = rest
        .strip_prefix("- ")
        .or_else(|| rest.strip_prefix("* "))
        .or_else(|| rest.strip_prefix("+ "))
    {
        spans.push(Span::styled("• ".to_string(), theme.muted_style()));
        spans.extend(inline(r, theme));
        return Line::from(spans);
    }

    // Numbered list: 1–2 digits, '.', space. The marker stays, dimmed.
    if let Some(end) = numbered_prefix(rest) {
        spans.push(Span::styled(rest[..end].to_string(), theme.muted_style()));
        spans.extend(inline(&rest[end..], theme));
        return Line::from(spans);
    }

    spans.extend(inline(rest, theme));
    Line::from(spans)
}

/// Number of leading '#' (1–6) when followed by a space; None otherwise.
fn heading_level(t: &str) -> Option<usize> {
    let n = t.chars().take_while(|c| *c == '#').count();
    if (1..=6).contains(&n) && t.as_bytes().get(n) == Some(&b' ') {
        Some(n)
    } else {
        None
    }
}

/// End offset of a `N. ` list marker; None when the line is not numbered.
fn numbered_prefix(t: &str) -> Option<usize> {
    // Digits are single-byte, so the char count is a valid byte index.
    let n = t.chars().take_while(|c| c.is_ascii_digit()).count();
    if (1..=2).contains(&n) && t[n..].starts_with(". ") {
        Some(n + 2)
    } else {
        None
    }
}

/// Inline spans: `code` first (its content is verbatim), then **bold**, then *italic*.
fn inline(s: &str, theme: &Theme) -> Vec<Span<'static>> {
    let mut spans = vec![];
    let mut rest = s;
    loop {
        match rest.find('`') {
            Some(i) => {
                if i > 0 {
                    spans.extend(emphasis(&rest[..i], theme));
                }
                match rest[i + 1..].find('`') {
                    Some(j) => {
                        spans.push(Span::styled(
                            rest[i + 1..i + 1 + j].to_string(),
                            theme.base().fg(theme.info),
                        ));
                        rest = &rest[i + 2 + j..];
                    }
                    None => {
                        // Unclosed (mid-stream): keep the backtick literal, no styling.
                        spans.extend(emphasis(rest, theme));
                        break;
                    }
                }
            }
            None => {
                spans.extend(emphasis(rest, theme));
                break;
            }
        }
    }
    spans.retain(|sp| !sp.content.as_ref().is_empty());
    spans
}

/// **bold** pairs; non-bold segments go through italic handling.
fn emphasis(s: &str, theme: &Theme) -> Vec<Span<'static>> {
    let mut out = vec![];
    for (i, seg) in s.split("**").enumerate() {
        if i % 2 == 1 && !seg.is_empty() {
            out.push(Span::styled(
                seg.to_string(),
                theme.base().add_modifier(Modifier::BOLD),
            ));
        } else {
            out.extend(italic(seg, theme));
        }
    }
    out
}

/// *italic* pairs; _em_ only when not intra-word (snake_case stays plain).
fn italic(s: &str, theme: &Theme) -> Vec<Span<'static>> {
    let mut out = vec![];
    for (i, seg) in s.split('*').enumerate() {
        if i % 2 == 1 && !seg.is_empty() {
            out.push(Span::styled(
                seg.to_string(),
                theme.base().add_modifier(Modifier::ITALIC),
            ));
        } else {
            out.extend(underscore_italic(seg, theme));
        }
    }
    out
}

fn underscore_italic(s: &str, theme: &Theme) -> Vec<Span<'static>> {
    let mut out = vec![];
    let chars: Vec<char> = s.chars().collect();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '_' && !is_word_char(chars.get(i - 1).copied()) {
            // Find a closing '_' not followed by a word char, with content between.
            if let Some(j) = (i + 2..chars.len())
                .find(|&j| chars[j] == '_' && !is_word_char(chars.get(j + 1).copied()))
            {
                push(&mut out, &s[start..i], theme.base());
                push(
                    &mut out,
                    &s[i + 1..j],
                    theme.base().add_modifier(Modifier::ITALIC),
                );
                start = j + 1;
                i = j + 1;
                continue;
            }
        }
        i += 1;
    }
    push(&mut out, &s[start..], theme.base());
    out
}

fn is_word_char(c: Option<char>) -> bool {
    matches!(c, Some(c) if c.is_ascii_alphanumeric() || c == '_')
}

fn push(out: &mut Vec<Span<'static>>, text: &str, style: Style) {
    if !text.is_empty() {
        out.push(Span::styled(text.to_string(), style));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dark() -> Theme {
        Theme::by_name("dark")
    }

    fn text(l: &Line<'_>) -> String {
        l.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    #[test]
    fn plain_text_keeps_newlines() {
        let lines = render("hello\nworld", &dark(), 100);
        assert_eq!(lines.len(), 2);
        assert_eq!(text(&lines[0]), "hello");
        assert_eq!(text(&lines[1]), "world");
    }

    #[test]
    fn bullets_get_dots() {
        let lines = render("- one\n- two", &dark(), 100);
        assert!(text(&lines[0]).starts_with("• "));
        assert!(text(&lines[1]).starts_with("• "));
        assert_eq!(text(&lines[0]), "• one");
    }

    #[test]
    fn nested_bullet_keeps_indent() {
        let lines = render("- a\n  - b", &dark(), 100);
        assert_eq!(text(&lines[1]), "  • b");
    }

    #[test]
    fn numbered_list_keeps_marker() {
        let lines = render("1. first\n2. second", &dark(), 100);
        assert_eq!(text(&lines[0]), "1. first");
        // marker span is dimmed, content separate
        assert_eq!(lines[0].spans.len(), 2);
    }

    #[test]
    fn heading_strips_hashes_and_bolds() {
        let lines = render("## Title", &dark(), 100);
        assert_eq!(text(&lines[0]), "Title");
        assert!(lines[0].spans[0].style.has_modifier(Modifier::BOLD));
    }

    #[test]
    fn fenced_code_is_verbatim_and_muted() {
        let lines = render("```\ncode **x**\n```", &dark(), 100);
        assert_eq!(lines.len(), 1);
        assert_eq!(text(&lines[0]), "  code **x**"); // no bold parsing inside
    }

    #[test]
    fn literal_backslash_n_in_code_stays_two_chars() {
        let lines = render("```\na\\nb\n```", &dark(), 100);
        assert!(text(&lines[0]).contains(r"\n"));
    }

    #[test]
    fn unclosed_fence_streams_as_code() {
        let lines = render("```\nstill code", &dark(), 100);
        assert_eq!(lines.len(), 1);
        assert_eq!(text(&lines[0]), "  still code");
    }

    #[test]
    fn a_closed_mermaid_fence_renders_a_diagram_instead_of_source() {
        let lines = render(
            "before\n```mermaid\nflowchart TD\n  A[Start] --> B[Done]\n```\nafter",
            &dark(),
            100,
        );
        let all = lines.iter().map(|l| text(l)).collect::<Vec<_>>().join("\n");
        assert!(
            all.starts_with("before"),
            "prose around the fence is kept:\n{all}"
        );
        assert!(all.ends_with("after"));
        assert!(
            !all.contains("-->"),
            "the diagram replaced the source:\n{all}"
        );
        assert!(
            all.contains("Start") || all.contains("Done"),
            "node labels survive layout:\n{all}"
        );
    }

    #[test]
    fn an_unrenderable_mermaid_fence_falls_back_to_the_raw_source() {
        let lines = render(
            "```mermaid\nflowchart TD\n  not valid <<< mermaid\n```",
            &dark(),
            100,
        );
        // Raw body shown as muted code — never silently dropped.
        assert!(lines.iter().any(|l| text(l).contains("not valid")));
    }

    #[test]
    fn a_streaming_mermaid_fence_shows_its_source_until_closed() {
        let lines = render("```mermaid\nflowchart TD\n  A[Start", &dark(), 100);
        assert!(lines.iter().any(|l| text(l).contains("A[Start")));
    }

    #[test]
    fn mermaid_language_tag_is_case_insensitive() {
        let lines = render("```Mermaid\nflowchart TD\n  A --> B\n```", &dark(), 100);
        assert!(!lines.iter().any(|l| text(l).contains("-->")));
    }

    const MESH: &str = "v -1 -1 -1\nv 1 -1 -1\nv 1 1 -1\nv -1 1 -1\nf 0 1 2 3";

    #[test]
    fn a_closed_wireframe_fence_renders_a_drawing_instead_of_source() {
        let lines = render(
            &format!("before\n```wireframe\n{MESH}\n```\nafter"),
            &dark(),
            100,
        );
        let all = lines.iter().map(|l| text(l)).collect::<Vec<_>>().join("\n");
        assert!(all.starts_with("before") && all.ends_with("after"));
        assert!(
            !all.contains("v -1"),
            "the drawing replaced the source:\n{all}"
        );
        assert!(lines.len() > 3, "a mesh fence draws several rows:\n{all}");
    }

    #[test]
    fn a_wireframe_fence_colours_its_cells_by_depth_tier() {
        // A cube has real depth spread (unlike the flat-quad MESH above): near edges keep the
        // accent colour while farther tiers use body/muted — the transcript's glow falloff.
        let cube = "v -1 -1 -1\nv 1 -1 -1\nv 1 1 -1\nv -1 1 -1\nv -1 -1 1\nv 1 -1 1\nv 1 1 1\nv -1 1 1\nf 0 1 2 3\nf 4 5 6 7\nf 0 1 5 4\nf 2 3 7 6\nf 1 2 6 5\nf 0 3 7 4";
        let theme = dark();
        let lines = render(&format!("```wireframe\n{cube}\n```"), &theme, 100);
        // Drawing rows are indent + one span per same-tier run.
        let drawing: Vec<&Line> = lines
            .iter()
            .filter(|l| !text(l).trim().is_empty() && l.spans.len() > 1)
            .collect();
        assert!(!drawing.is_empty(), "no styled drawing rows");
        let fgs: std::collections::HashSet<_> = drawing
            .iter()
            .flat_map(|l| l.spans.iter().skip(1))
            .filter_map(|s| s.style.fg)
            .collect();
        assert!(fgs.len() >= 2, "depth tiers use more than one colour: {fgs:?}");
        assert!(
            fgs.contains(&theme.accent),
            "near edges keep the accent colour: {fgs:?}"
        );
    }

    #[test]
    fn a_closed_quadmesh_fence_replaces_its_source_too() {
        let lines = render(&format!("```quadmesh\n{MESH}\n```"), &dark(), 100);
        assert!(!lines.iter().any(|l| text(l).contains("f 0 1 2 3")));
        assert!(lines.len() > 3);
    }

    #[test]
    fn an_unrenderable_mesh_fence_falls_back_to_the_raw_source() {
        let lines = render("```wireframe\nnot a mesh <<<\n```", &dark(), 100);
        assert!(lines.iter().any(|l| text(l).contains("not a mesh")));
    }

    #[test]
    fn a_streaming_mesh_fence_shows_its_source_until_closed() {
        let lines = render("```quadmesh\nv -1 -1 -1\nv 1", &dark(), 100);
        assert!(lines.iter().any(|l| text(l).contains("v -1 -1 -1")));
    }

    #[test]
    fn mesh_language_tags_are_case_insensitive() {
        let lines = render(&format!("```QuadMesh\n{MESH}\n```"), &dark(), 100);
        assert!(!lines.iter().any(|l| text(l).contains("f 0 1 2 3")));
    }

    #[test]
    fn inline_bold_and_code() {
        let lines = render("use **bold** and `ls -la` here", &dark(), 100);
        let t = text(&lines[0]);
        assert_eq!(t, "use bold and ls -la here");
        let bold = lines[0]
            .spans
            .iter()
            .find(|s| s.content.as_ref() == "bold")
            .unwrap();
        assert!(bold.style.has_modifier(Modifier::BOLD));
    }

    #[test]
    fn blockquote_gets_prefix() {
        let lines = render("> quoted", &dark(), 100);
        assert_eq!(text(&lines[0]), "> quoted");
    }

    #[test]
    fn snake_case_stays_plain() {
        let lines = render("see foo_bar_baz here", &dark(), 100);
        assert_eq!(lines[0].spans.len(), 1); // single plain span, no italic split
        assert!(!lines[0].spans[0].style.has_modifier(Modifier::ITALIC));
    }

    #[test]
    fn horizontal_rule_is_skipped() {
        let lines = render("a\n---\nb", &dark(), 100);
        assert_eq!(lines.len(), 2);
        assert_eq!(text(&lines[1]), "b");
    }

    #[test]
    fn trailing_blank_lines_are_trimmed() {
        let lines = render("text\n\n", &dark(), 100);
        assert_eq!(lines.len(), 1);
    }

    #[test]
    fn thinking_block_has_header_rail_and_italic() {
        let lines = render_thinking("step one\nstep two\n", &dark());
        assert_eq!(lines.len(), 3); // header + 2 content lines, trailing blank trimmed
        assert_eq!(text(&lines[0]), "⚡ thinking");
        assert_eq!(text(&lines[1]), "│ step one");
        let body = &lines[1].spans[1];
        assert!(body.style.has_modifier(Modifier::ITALIC));
    }

    #[test]
    fn collapsed_thinking_is_one_line_with_a_token_estimate() {
        let lines = render_thinking_collapsed(&"x".repeat(400), &dark());
        assert_eq!(lines.len(), 1);
        assert_eq!(text(&lines[0]), "⚡ thinking · ~100 tokens · alt+t expands");
        assert!(text(&render_thinking_collapsed("abc", &dark())[0]).contains("~1 tokens"));
    }

    #[test]
    fn thinking_block_keeps_raw_text() {
        // No markdown parsing: markers stay literal.
        let lines = render_thinking("- not a bullet\n**bold**", &dark());
        assert_eq!(text(&lines[1]), "│ - not a bullet");
        assert_eq!(text(&lines[2]), "│ **bold**");
    }
}

/// Compact token count: `950`, `3.2k`, `16k`.
pub fn short_count(n: u64) -> String {
    match n {
        0..=999 => n.to_string(),
        1_000..=9_999 => format!("{:.1}k", n as f64 / 1_000.0),
        _ => format!("{:.0}k", n as f64 / 1_000.0),
    }
}

/// Text of the per-turn footer, or `None` when there is nothing worth showing (a failed or
/// cancelled turn with no usage). Parts appear only when known.
pub fn turn_footer(
    usage: Option<(u64, u64)>,
    rate: Option<u64>,
    secs: Option<f64>,
) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if let Some((prompt, completion)) = usage {
        parts.push(format!("{} in", short_count(prompt)));
        parts.push(format!("{} out", short_count(completion)));
    }
    if let Some(r) = rate {
        parts.push(format!("{r} tok/s"));
    }
    if let Some(s) = secs.filter(|s| *s >= 0.1 && !parts.is_empty()) {
        parts.push(if s < 10.0 {
            format!("{s:.1}s")
        } else {
            format!("{s:.0}s")
        });
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

pub fn diff_counts(diff_text: &str) -> (usize, usize) {
    let mut add = 0;
    let mut del = 0;
    for line in diff_text.lines() {
        if let Some(rest) = line.strip_prefix('+') {
            if !rest.starts_with('+') {
                add += 1;
            }
        } else if let Some(rest) = line.strip_prefix('-') {
            if !rest.starts_with('-') {
                del += 1;
            }
        }
    }
    (add, del)
}

#[cfg(test)]
mod footer_tests {
    use super::turn_footer;

    #[test]
    fn turn_footer_shows_only_what_is_known() {
        assert_eq!(
            turn_footer(Some((1800, 220)), Some(41), Some(3.24)).as_deref(),
            Some("1.8k in · 220 out · 41 tok/s · 3.2s")
        );
        assert_eq!(
            turn_footer(Some((16_384, 5)), None, Some(42.0)).as_deref(),
            Some("16k in · 5 out · 42s")
        );
        assert_eq!(
            turn_footer(None, Some(30), None).as_deref(),
            Some("30 tok/s")
        );
        assert_eq!(
            turn_footer(None, None, Some(5.0)),
            None,
            "time alone is noise"
        );
        assert_eq!(turn_footer(None, None, None), None);
        assert_eq!(
            turn_footer(Some((9, 1)), None, Some(0.02)).as_deref(),
            Some("9 in · 1 out")
        );
    }
}
