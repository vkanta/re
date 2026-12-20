//! Compact, human labels for tool calls: `read src/main.rs:10-40`, `bash cargo test`,
//! `edit Cargo.toml` — instead of the raw JSON argument preview.
//!
//! Input is the agent's `args_preview`: the call's JSON arguments cut at 140 chars, so it may
//! end mid-string. Extraction therefore scans for `"key": <value>` by hand and only accepts
//! values that are complete (closed string / finished number); anything else falls back to the
//! raw preview, never to a half value presented as whole.

/// Value of a complete string field, with JSON escapes for `\"`, `\\`, `\n`, `\t` undone.
fn str_field(json: &str, key: &str) -> Option<String> {
    let pat = format!("\"{key}\"");
    let mut from = 0;
    while let Some(i) = json[from..].find(&pat) {
        let after = from + i + pat.len();
        from = after;
        let rest = json[after..].trim_start().strip_prefix(':')?.trim_start();
        let Some(body) = rest.strip_prefix('"') else {
            continue;
        };
        let mut out = String::new();
        let mut chars = body.chars();
        while let Some(c) = chars.next() {
            match c {
                '"' => return Some(out),
                '\\' => match chars.next()? {
                    'n' => out.push(' '),
                    't' => out.push(' '),
                    c => out.push(c),
                },
                c => out.push(c),
            }
        }
        return None; // cut before the closing quote
    }
    None
}

/// Value of an unsigned integer field, only when followed by a delimiter (so `12` cut from
/// `1234` is not reported).
fn num_field(json: &str, key: &str) -> Option<u64> {
    let pat = format!("\"{key}\"");
    let i = json.find(&pat)?;
    let rest = json[i + pat.len()..]
        .trim_start()
        .strip_prefix(':')?
        .trim_start();
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    let tail = &rest[digits.len()..];
    if digits.is_empty() || tail.is_empty() {
        return None;
    }
    digits.parse().ok()
}

fn clip(s: &str, max: usize) -> String {
    let mut out: String = s.chars().take(max).collect();
    if s.chars().count() > max {
        out.push('…');
    }
    out
}

/// The argument worth showing for `name`, or `None` to fall back to the raw preview.
pub fn target(name: &str, preview: &str) -> Option<String> {
    match name {
        "read" => {
            let path = str_field(preview, "path")?;
            Some(
                match (
                    num_field(preview, "start_line"),
                    num_field(preview, "end_line"),
                ) {
                    (Some(a), Some(b)) => format!("{path}:{a}-{b}"),
                    (Some(a), None) => format!("{path}:{a}-"),
                    (None, Some(b)) => format!("{path}:1-{b}"),
                    (None, None) => path,
                },
            )
        }
        "write" | "edit" => str_field(preview, "path"),
        // `lsp_definition src/agent.rs:150` — the position is what makes the row readable
        "lsp_definition" | "lsp_references" | "lsp_hover" => {
            let path = str_field(preview, "path")?;
            Some(match num_field(preview, "line") {
                Some(l) => format!("{path}:{l}"),
                None => path,
            })
        }
        "lsp_symbols" => str_field(preview, "path"),
        "bash" => str_field(preview, "command").map(|c| clip(c.trim(), 60)),
        "web_fetch" => str_field(preview, "url")
            .or_else(|| str_field(preview, "query").map(|q| format!("“{}”", clip(&q, 50)))),
        "search" => {
            let pat = str_field(preview, "pattern")?;
            Some(match str_field(preview, "path") {
                Some(p) => format!("/{}/ in {p}", clip(&pat, 40)),
                None => format!("/{}/", clip(&pat, 40)),
            })
        }
        _ => None,
    }
}

/// Label for display: the extracted target, else the raw preview cut to `fallback_max` chars.
pub fn label(name: &str, preview: &str, fallback_max: usize) -> String {
    target(name, preview).unwrap_or_else(|| clip(preview, fallback_max))
}

/// Lines of a tool's output for the expanded view: at most `max_lines`, each cut to
/// `max_cols` chars, plus how many lines were left out. Blank trailing lines are dropped.
pub fn output_lines(output: &str, max_lines: usize, max_cols: usize) -> (Vec<String>, usize) {
    let all: Vec<&str> = output.trim_end().lines().collect();
    let shown = all
        .iter()
        .take(max_lines)
        .map(|l| clip(l.trim_end(), max_cols))
        .collect();
    (shown, all.len().saturating_sub(max_lines))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_shows_path_and_line_range() {
        let p = r#"{"path": "src/main.rs", "start_line": 10, "end_line": 40}"#;
        assert_eq!(target("read", p).unwrap(), "src/main.rs:10-40");
        assert_eq!(target("read", r#"{"path": "a.rs"}"#).unwrap(), "a.rs");
        assert_eq!(
            target("read", r#"{"path":"a.rs","start_line":5}"#).unwrap(),
            "a.rs:5-"
        );
        assert_eq!(
            target("read", r#"{"path":"a.rs","end_line":9}"#).unwrap(),
            "a.rs:1-9"
        );
    }

    #[test]
    fn numbers_cut_mid_digit_are_not_trusted() {
        assert_eq!(
            target("read", r#"{"path": "a.rs", "start_line": 12"#).unwrap(),
            "a.rs"
        );
    }

    #[test]
    fn write_and_edit_show_the_path_even_when_the_rest_is_cut() {
        let p = r##"{"path": "src/tui/render.rs", "old_string": "#[cfg(test)] mod te"##;
        assert_eq!(target("edit", p).unwrap(), "src/tui/render.rs");
        assert_eq!(
            target("write", r#"{"path":"x.txt","content":"hel"#).unwrap(),
            "x.txt"
        );
    }

    #[test]
    fn bash_shows_the_command_unescaped_and_clipped() {
        let p = r#"{"command": "echo \"hi\"\nls"}"#;
        assert_eq!(target("bash", p).unwrap(), "echo \"hi\" ls");
        let long = format!(r#"{{"command": "{}"}}"#, "x".repeat(100));
        let t = target("bash", &long).unwrap();
        assert_eq!(t.chars().count(), 61);
        assert!(t.ends_with('…'));
    }

    #[test]
    fn a_cut_string_is_never_shown_as_complete() {
        assert_eq!(target("bash", r#"{"command": "cargo te"#), None);
        assert_eq!(
            label("bash", r#"{"command": "cargo te"#, 10),
            "{\"command\"…"
        );
    }

    #[test]
    fn language_server_queries_show_path_and_line() {
        let p = r#"{"path": "src/agent.rs", "line": 150, "column": 9}"#;
        assert_eq!(target("lsp_definition", p).unwrap(), "src/agent.rs:150");
        assert_eq!(target("lsp_references", p).unwrap(), "src/agent.rs:150");
        assert_eq!(target("lsp_hover", r#"{"path": "a.rs"}"#).unwrap(), "a.rs");
        assert_eq!(
            target("lsp_symbols", r#"{"path": "a.rs"}"#).unwrap(),
            "a.rs"
        );
    }

    #[test]
    fn web_fetch_prefers_url_then_query() {
        assert_eq!(
            target("web_fetch", r#"{"url": "https://a.dev/x"}"#).unwrap(),
            "https://a.dev/x"
        );
        assert_eq!(
            target("web_fetch", r#"{"query": "rust async"}"#).unwrap(),
            "“rust async”"
        );
    }

    #[test]
    fn search_shows_pattern_and_scope() {
        assert_eq!(
            target("search", r#"{"pattern": "fn main", "path": "src"}"#).unwrap(),
            "/fn main/ in src"
        );
        assert_eq!(
            target("search", r#"{"pattern": "TODO"}"#).unwrap(),
            "/TODO/"
        );
    }

    #[test]
    fn unknown_tools_and_non_string_values_fall_back() {
        assert_eq!(target("mcp__x__y", r#"{"a": 1}"#), None);
        assert_eq!(target("read", r#"{"path": 5}"#), None);
        assert_eq!(label("mcp__x__y", r#"{"a": 1}"#, 5), "{\"a\":…");
    }

    #[test]
    fn multibyte_values_do_not_panic() {
        assert_eq!(
            target("read", r#"{"path": "dossier/été.txt"}"#).unwrap(),
            "dossier/été.txt"
        );
        assert_eq!(clip("ééééé", 3), "ééé…");
    }

    #[test]
    fn output_lines_caps_rows_and_columns_and_counts_the_rest() {
        let out = "a\nb\nc\nd\n\n\n";
        assert_eq!(
            output_lines(out, 2, 10),
            (vec!["a".to_string(), "b".to_string()], 2)
        );
        assert_eq!(
            output_lines(out, 10, 10).1,
            0,
            "trailing blanks are not 'hidden lines'"
        );
        let (rows, _) = output_lines(&"x".repeat(50), 5, 8);
        assert_eq!(rows, ["xxxxxxxx…"]);
        assert_eq!(output_lines("", 5, 5), (vec![], 0));
    }
}
