//! Word-wrap layout for the multi-line input box. Pure functions over one logical line (or the
//! whole line list), so the height calculation, the renderer, the caret position and Up/Down
//! navigation all agree on exactly where every visual row begins and ends.
//!
//! Rules (display only — the text that is sent is never modified):
//! - rows break after the last space that fits; the space stays on the row it ends (it "hangs"),
//! - a word longer than a row is hard-broken at the row width,
//! - widths are terminal cells (`unicode-width`), so CJK / emoji never overflow a row,
//! - the caller passes `w` = usable columns *minus one*: the spare cell always exists for the
//!   caret at the end of a full row and for a hanging space.

use unicode_width::UnicodeWidthChar;

/// Half-open char range `[start, end)` of one visual row within a logical line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Row {
    pub start: usize,
    pub end: usize,
}

/// Terminal cells a char occupies (control chars and combining marks count as 0).
pub fn cell_width(c: char) -> usize {
    c.width().unwrap_or(0)
}

/// Split one logical line into visual rows of at most `w` cells (plus one hanging space).
/// An empty line is one empty row, so the caret always has somewhere to sit.
pub fn wrap_rows(line: &str, w: usize) -> Vec<Row> {
    let w = w.max(1);
    let chars: Vec<char> = line.chars().collect();
    let n = chars.len();
    let mut rows = Vec::new();
    let mut start = 0;
    loop {
        let mut cur = 0;
        let mut i = start;
        let mut brk = None; // char index just past the last space seen on this row
        while i < n {
            let cw = cell_width(chars[i]);
            // Always take at least one char so a too-wide glyph cannot stall the loop.
            if cur + cw > w && i > start {
                break;
            }
            cur += cw;
            i += 1;
            if chars[i - 1] == ' ' {
                brk = Some(i);
            }
        }
        if i >= n {
            rows.push(Row { start, end: n });
            return rows;
        }
        // chars[i] did not fit. A space hangs in the spare cell; otherwise break after the
        // last space on the row, or mid-word when the row holds a single long word.
        let end = if chars[i] == ' ' {
            i + 1
        } else {
            match brk {
                Some(b) if b > start => b,
                _ => i,
            }
        };
        rows.push(Row { start, end });
        start = end;
    }
}

/// Which row of `rows` the caret at char column `col` sits on. A boundary column belongs to
/// the row that *starts* there; the end of the last row belongs to the last row.
pub fn row_of(rows: &[Row], col: usize) -> usize {
    rows.iter().rposition(|r| r.start <= col).unwrap_or(0)
}

/// Display cells between char columns `a..b` of `chars`.
pub fn cells_between(chars: &[char], a: usize, b: usize) -> usize {
    chars[a.min(chars.len())..b.min(chars.len())]
        .iter()
        .map(|&c| cell_width(c))
        .sum()
}

/// The char column on `row` whose cell span contains display offset `x`, clamped to the row.
/// On a non-final row the caret may not sit at `row.end` (that column belongs to the next row),
/// so it stops on the row's last char.
pub fn col_at_cell(chars: &[char], row: Row, is_last_row: bool, x: usize) -> usize {
    let max = if is_last_row {
        row.end
    } else {
        row.end.saturating_sub(1).max(row.start)
    };
    let mut acc = 0;
    for (col, &c) in chars.iter().enumerate().take(max).skip(row.start) {
        let cw = cell_width(c);
        if acc + cw > x {
            return col;
        }
        acc += cw;
    }
    max
}

/// All visual rows of `lines`, flattened: `(logical line index, row)`.
pub fn layout(lines: &[String], w: usize) -> Vec<(usize, Row)> {
    lines
        .iter()
        .enumerate()
        .flat_map(|(i, l)| wrap_rows(l, w).into_iter().map(move |r| (i, r)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(line: &str, w: usize) -> Vec<String> {
        let chars: Vec<char> = line.chars().collect();
        wrap_rows(line, w)
            .into_iter()
            .map(|r| chars[r.start..r.end].iter().collect())
            .collect()
    }

    #[test]
    fn empty_and_short_lines_are_one_row() {
        assert_eq!(wrap_rows("", 10), vec![Row { start: 0, end: 0 }]);
        assert_eq!(texts("hello", 10), ["hello"]);
        assert_eq!(texts("0123456789", 10), ["0123456789"]); // exactly w: still one row
    }

    #[test]
    fn breaks_after_the_last_space_that_fits() {
        assert_eq!(
            texts("hello wonderful world", 12),
            ["hello ", "wonderful ", "world"]
        );
        // never splits a word that could move to the next row
        assert_eq!(texts("aa bbbb cc", 6), ["aa ", "bbbb ", "cc"]);
    }

    #[test]
    fn long_words_are_hard_broken_at_the_row_width() {
        assert_eq!(texts("abcdefghijkl", 5), ["abcde", "fghij", "kl"]);
        assert_eq!(texts("hi abcdefghij", 5), ["hi ", "abcde", "fghij"]);
    }

    #[test]
    fn a_space_at_the_row_edge_hangs_in_the_spare_cell() {
        // "hello wo" fills 8 cells; the following space hangs instead of orphaning "wo"/"rld".
        assert_eq!(texts("helloooo world", 8), ["helloooo ", "world"]);
        // trailing space after a full row leaves the caret an empty last row
        assert_eq!(texts("12345678 ", 8), ["12345678 ", ""]);
    }

    #[test]
    fn wide_characters_count_two_cells() {
        // each CJK glyph is 2 cells: 3 glyphs = 6 cells → a 5-cell row holds only 2
        assert_eq!(texts("日本語", 5), ["日本", "語"]);
        assert_eq!(texts("日本語", 6), ["日本語"]);
    }

    #[test]
    fn a_glyph_wider_than_the_row_still_makes_progress() {
        assert_eq!(texts("日本", 1), ["日", "本"]);
    }

    #[test]
    fn every_char_lands_in_exactly_one_row() {
        let line = "the quick  brown fox, jumps over the lazy dog   and   more";
        for w in 1..30 {
            let rows = wrap_rows(line, w);
            assert_eq!(rows[0].start, 0);
            assert_eq!(rows.last().unwrap().end, line.chars().count());
            for pair in rows.windows(2) {
                assert_eq!(pair[0].end, pair[1].start, "gap/overlap at w={w}");
            }
            for r in &rows {
                let chars: Vec<char> = line.chars().collect();
                // content (ignoring one hanging trailing space) fits the width
                let body = if r.end > r.start && chars[r.end - 1] == ' ' {
                    r.end - 1
                } else {
                    r.end
                };
                assert!(
                    cells_between(&chars, r.start, body) <= w.max(1) || body - r.start == 1,
                    "w={w} {r:?}"
                );
            }
        }
    }

    #[test]
    fn caret_row_and_cells() {
        let rows = wrap_rows("hello wonderful world", 12); // "hello " | "wonderful " | "world"
        assert_eq!(row_of(&rows, 0), 0);
        assert_eq!(row_of(&rows, 5), 0);
        assert_eq!(row_of(&rows, 6), 1); // boundary belongs to the row that starts there
        assert_eq!(row_of(&rows, 21), 2); // end of the last row
        let chars: Vec<char> = "hello wonderful world".chars().collect();
        assert_eq!(cells_between(&chars, rows[1].start, 9), 3);
    }

    #[test]
    fn col_at_cell_clamps_inside_the_row() {
        let chars: Vec<char> = "hello wonderful world".chars().collect();
        let rows = wrap_rows("hello wonderful world", 12);
        // non-final row: far-right x stops on the row's last char, never on the next row
        assert_eq!(col_at_cell(&chars, rows[0], false, 99), 5);
        assert_eq!(col_at_cell(&chars, rows[1], false, 3), 9);
        // final row: may sit one past the end
        assert_eq!(col_at_cell(&chars, rows[2], true, 99), 21);
        // x inside a wide glyph resolves to that glyph
        let w: Vec<char> = "日本語".chars().collect();
        assert_eq!(col_at_cell(&w, Row { start: 0, end: 3 }, true, 3), 1);
    }

    #[test]
    fn layout_flattens_lines_in_order() {
        let lines = vec!["aaa bbb".to_string(), String::new(), "cc".to_string()];
        let l = layout(&lines, 4);
        let shape: Vec<(usize, usize, usize)> =
            l.iter().map(|(i, r)| (*i, r.start, r.end)).collect();
        assert_eq!(shape, [(0, 0, 4), (0, 4, 7), (1, 0, 0), (2, 0, 2)]);
    }
}
