//! Pure helpers for the prompt-history search overlay (`ctrl+r`): query tokenizing, matching,
//! hit highlighting and the scroll window. Behaviour follows oh-my-pi's history search: every
//! query word must appear (any order, any case), words are runs of letters/digits.

/// Lower-cased alphanumeric runs of `query` (`"fix  the-parser"` → `fix`, `the`, `parser`).
pub fn tokens(query: &str) -> Vec<String> {
    query
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .collect()
}

/// Whether `prompt` contains every token. No tokens matches everything.
pub fn matches(prompt: &str, words: &[String]) -> bool {
    let low = prompt.to_lowercase();
    words.iter().all(|w| low.contains(w.as_str()))
}

/// First line of a prompt with whitespace runs collapsed — what a result row shows.
pub fn label(prompt: &str) -> String {
    prompt
        .lines()
        .next()
        .unwrap_or("")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Char ranges `[start, end)` of `label` to highlight: every occurrence of every token,
/// case-insensitively, merged where they touch or overlap.
pub fn hit_ranges(label: &str, words: &[String]) -> Vec<(usize, usize)> {
    let chars: Vec<char> = label.chars().flat_map(|c| c.to_lowercase()).collect();
    // Lowercasing can change length (e.g. 'İ'); only trust positions when it did not.
    if chars.len() != label.chars().count() {
        return vec![];
    }
    let mut spans: Vec<(usize, usize)> = Vec::new();
    for w in words {
        let w: Vec<char> = w.chars().collect();
        if w.is_empty() || w.len() > chars.len() {
            continue;
        }
        for i in 0..=chars.len() - w.len() {
            if chars[i..i + w.len()] == w[..] {
                spans.push((i, i + w.len()));
            }
        }
    }
    spans.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (a, b) in spans {
        match merged.last_mut() {
            Some(last) if a <= last.1 => last.1 = last.1.max(b),
            _ => merged.push((a, b)),
        }
    }
    merged
}

/// First visible row so that `sel` is inside a window of `rows` rows over `len` items, moving as
/// little as possible from the top (the selection hugs the bottom edge once it scrolls).
pub fn window_start(sel: usize, len: usize, rows: usize) -> usize {
    if rows == 0 || len <= rows {
        return 0;
    }
    let sel = sel.min(len - 1);
    (sel + 1).saturating_sub(rows).min(len - rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(q: &str) -> Vec<String> {
        tokens(q)
    }

    #[test]
    fn tokens_split_on_non_alphanumerics_and_lowercase() {
        assert_eq!(
            tokens("Fix  the-parser_v2!"),
            ["fix", "the", "parser", "v2"]
        );
        assert!(tokens("  -- ").is_empty());
        assert_eq!(tokens("été"), ["été"]);
    }

    #[test]
    fn matching_needs_every_word_in_any_order() {
        assert!(matches("Fix the Parser", &w("parser fix")));
        assert!(!matches("fix the parser", &w("parser lexer")));
        assert!(matches("anything", &[]));
        assert!(
            matches("substring match", &w("string")),
            "words match inside words"
        );
    }

    #[test]
    fn label_is_the_first_line_collapsed() {
        assert_eq!(label("  fix   the\tparser \nsecond line"), "fix the parser");
        assert_eq!(label(""), "");
    }

    #[test]
    fn hit_ranges_mark_every_occurrence_and_merge_overlaps() {
        assert_eq!(
            hit_ranges("fix the parser fix", &w("fix")),
            [(0, 3), (15, 18)]
        );
        assert_eq!(
            hit_ranges("parser", &w("par arse")),
            [(0, 5)],
            "overlapping hits merge"
        );
        assert_eq!(hit_ranges("Fix", &w("fIX")), [(0, 3)], "case-insensitive");
        assert!(hit_ranges("fix", &[]).is_empty());
        assert!(hit_ranges("ab", &w("abcdef")).is_empty());
    }

    #[test]
    fn hit_ranges_use_char_positions_for_multibyte_text() {
        assert_eq!(hit_ranges("héllo wörld", &w("wörld")), [(6, 11)]);
    }

    #[test]
    fn window_keeps_the_selection_visible_with_minimal_movement() {
        assert_eq!(window_start(0, 3, 5), 0, "everything fits");
        assert_eq!(window_start(2, 10, 4), 0);
        assert_eq!(window_start(4, 10, 4), 1, "scrolls just enough");
        assert_eq!(window_start(9, 10, 4), 6);
        assert_eq!(window_start(99, 10, 4), 6, "out-of-range selection clamps");
        assert_eq!(window_start(3, 10, 0), 0);
    }
}
