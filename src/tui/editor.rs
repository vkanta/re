//! Multi-line text editor: logical lines + row/col caret. Word wrapping
//! for display lives in `wrap`; completion popups in `complete`.

use super::wrap;

// Multi-line text editor (logical lines + row/col caret; wrapping lives in `wrap`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Editor {
    pub lines: Vec<String>,
    pub row: usize,
    /// Caret column in characters within `lines[row]`.
    pub col: usize,
}

impl Default for Editor {
    fn default() -> Self {
        Self {
            lines: vec![String::new()],
            row: 0,
            col: 0,
        }
    }
}

impl Editor {
    pub fn text(&self) -> String {
        self.lines.join("\n")
    }

    fn line_len(&self, r: usize) -> usize {
        self.lines.get(r).map_or(0, |l| l.chars().count())
    }

    fn col_byte(&self, r: usize, c: usize) -> usize {
        let len = self.line_len(r);
        self.lines[r]
            .chars()
            .take(c.min(len))
            .map(|ch| ch.len_utf8())
            .sum()
    }

    pub fn insert_char(&mut self, ch: char) {
        if ch == '\n' {
            let b = self.col_byte(self.row, self.col);
            let (head, tail) = self.lines[self.row].split_at(b);
            let rest = tail.to_string();
            self.lines[self.row] = head.to_string();
            self.lines.insert(self.row + 1, rest);
            self.row += 1;
            self.col = 0;
        } else {
            let b = self.col_byte(self.row, self.col);
            self.lines[self.row].insert(b, ch);
            self.col += 1;
        }
    }

    pub fn backspace(&mut self) {
        if self.col > 0 {
            let c = self.col - 1;
            let b = self.col_byte(self.row, c);
            let len = self.lines[self.row][b..]
                .chars()
                .next()
                .map_or(0, |ch| ch.len_utf8());
            self.lines[self.row].replace_range(b..b + len, "");
            self.col -= 1;
        } else if self.row > 0 {
            let prev_len = self.line_len(self.row - 1);
            let cur = self.lines.remove(self.row);
            self.lines[self.row - 1].push_str(&cur);
            self.row -= 1;
            self.col = prev_len;
        }
    }

    pub fn delete_forward(&mut self) {
        if self.col < self.line_len(self.row) {
            let b = self.col_byte(self.row, self.col);
            let len = self.lines[self.row][b..]
                .chars()
                .next()
                .map_or(0, |ch| ch.len_utf8());
            self.lines[self.row].replace_range(b..b + len, "");
        } else if self.row + 1 < self.lines.len() {
            let next = self.lines.remove(self.row + 1);
            self.lines[self.row].push_str(&next);
        }
    }

    pub fn set_text(&mut self, text: &str) {
        self.lines = text.split('\n').map(str::to_string).collect();
        self.row = self.lines.len() - 1;
        self.col = self.line_len(self.row);
    }

    pub fn is_empty(&self) -> bool {
        self.lines.iter().all(|l| l.is_empty())
    }

    /// Delete from the caret to the end of the line (joins the next line when already there).
    pub fn kill_to_end(&mut self) {
        if self.col < self.line_len(self.row) {
            let b = self.col_byte(self.row, self.col);
            self.lines[self.row].truncate(b);
        } else {
            self.delete_forward();
        }
    }

    /// Delete from the start of the line to the caret.
    pub fn kill_to_start(&mut self) {
        let b = self.col_byte(self.row, self.col);
        self.lines[self.row].replace_range(..b, "");
        self.col = 0;
    }

    /// Column of the start of the word before the caret (skips spaces, then a word).
    fn word_left_col(&self) -> usize {
        let cs: Vec<char> = self.lines[self.row].chars().collect();
        let mut c = self.col.min(cs.len());
        while c > 0 && cs[c - 1].is_whitespace() {
            c -= 1;
        }
        while c > 0 && !cs[c - 1].is_whitespace() {
            c -= 1;
        }
        c
    }

    /// Column just past the word after the caret (skips spaces, then a word).
    fn word_right_col(&self) -> usize {
        let cs: Vec<char> = self.lines[self.row].chars().collect();
        let mut c = self.col.min(cs.len());
        while c < cs.len() && cs[c].is_whitespace() {
            c += 1;
        }
        while c < cs.len() && !cs[c].is_whitespace() {
            c += 1;
        }
        c
    }

    pub fn word_right_target(&self) -> usize {
        self.word_right_col()
    }

    /// Delete from the caret to column `to` (>= caret) on the current line.
    pub fn delete_to(&mut self, to: usize) {
        let (a, b) = (self.col_byte(self.row, self.col), self.col_byte(self.row, to));
        if b > a {
            self.lines[self.row].replace_range(a..b, "");
        }
    }

    /// Index of the last visual row when wrapping at `w` (0 = logical lines).
    pub fn last_visual_row(&self, w: usize) -> usize {
        if w == 0 {
            self.lines.len() - 1
        } else {
            wrap::layout(&self.lines, w).len() - 1
        }
    }

    pub fn word_left(&mut self) {
        if self.col == 0 {
            self.move_left(); // hop to the end of the previous line
        } else {
            self.col = self.word_left_col();
        }
    }

    pub fn word_right(&mut self) {
        if self.col >= self.line_len(self.row) {
            self.move_right();
        } else {
            self.col = self.word_right_col();
        }
    }

    /// Delete the word before the caret (joins lines when at column 0).
    pub fn delete_word_back(&mut self) {
        if self.col == 0 {
            self.backspace();
            return;
        }
        let from = self.word_left_col();
        let (a, b) = (self.col_byte(self.row, from), self.col_byte(self.row, self.col));
        self.lines[self.row].replace_range(a..b, "");
        self.col = from;
    }

    pub fn move_left(&mut self) {
        if self.col > 0 {
            self.col -= 1;
        } else if self.row > 0 {
            self.row -= 1;
            self.col = self.line_len(self.row);
        }
    }

    pub fn move_right(&mut self) {
        if self.col < self.line_len(self.row) {
            self.col += 1;
        } else if self.row + 1 < self.lines.len() {
            self.row += 1;
            self.col = 0;
        }
    }

    pub fn move_up(&mut self) {
        if self.row > 0 {
            self.row -= 1;
            self.col = self.col.min(self.line_len(self.row));
        }
    }

    pub fn move_down(&mut self) {
        if self.row + 1 < self.lines.len() {
            self.row += 1;
            self.col = self.col.min(self.line_len(self.row));
        }
    }

    pub fn home(&mut self) {
        self.col = 0;
    }

    pub fn end(&mut self) {
        self.col = self.line_len(self.row);
    }

    /// Index of the caret's visual row when lines are word-wrapped at `w` cells
    /// (0 = width unknown → plain logical row).
    pub fn visual_row(&self, w: usize) -> usize {
        if w == 0 {
            return self.row;
        }
        let mut v = 0usize;
        for (i, l) in self.lines.iter().enumerate() {
            let rows = wrap::wrap_rows(l, w);
            if i == self.row {
                return v + wrap::row_of(&rows, self.col);
            }
            v += rows.len();
        }
        v
    }

    /// Up across *visual* rows when wrapping at `w` (0 = plain logical-line move). The caret
    /// keeps its display column, so up/down round-trips are stable and wide glyphs line up.
    pub fn move_up_folded(&mut self, w: usize) {
        if w == 0 {
            self.move_up();
        } else {
            self.move_visual(w, false);
        }
    }

    pub fn move_down_folded(&mut self, w: usize) {
        if w == 0 {
            self.move_down();
        } else {
            self.move_visual(w, true);
        }
    }

    fn move_visual(&mut self, w: usize, down: bool) {
        let layout = wrap::layout(&self.lines, w);
        let cur = self.visual_row(w);
        let target = if down {
            if cur + 1 >= layout.len() {
                return;
            }
            cur + 1
        } else {
            if cur == 0 {
                return;
            }
            cur - 1
        };
        let here: Vec<char> = self.lines[self.row].chars().collect();
        let x = wrap::cells_between(&here, layout[cur].1.start, self.col);
        let (li, row) = layout[target];
        let is_last = layout.get(target + 1).is_none_or(|(next, _)| *next != li);
        let there: Vec<char> = self.lines[li].chars().collect();
        self.row = li;
        self.col = wrap::col_at_cell(&there, row, is_last, x);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ed(lines: Vec<String>, row: usize, col: usize) -> Editor {
        Editor { lines, row, col }
    }

    #[test]
    fn word_motions_skip_spaces_then_words() {
        let mut e = ed(vec!["foo  bar baz".into()], 0, 12);
        e.word_left();
        assert_eq!(e.col, 9);
        e.word_left();
        assert_eq!(e.col, 5);
        e.word_right();
        assert_eq!(e.col, 8);
        e.word_right();
        e.word_right();
        assert_eq!(e.col, 12, "stays at the end of the last line");
    }

    #[test]
    fn word_left_and_right_cross_line_boundaries() {
        let mut e = ed(vec!["ab".into(), "cd".into()], 1, 0);
        e.word_left();
        assert_eq!((e.row, e.col), (0, 2));
        e.word_right();
        assert_eq!((e.row, e.col), (1, 0));
    }

    #[test]
    fn kill_and_delete_word_edit_in_place() {
        let mut e = ed(vec!["one two three".into()], 0, 7);
        e.delete_word_back();
        assert_eq!((e.lines[0].as_str(), e.col), ("one  three", 4));
        e.kill_to_end();
        assert_eq!(e.lines[0], "one ");
        e.kill_to_start();
        assert_eq!((e.lines[0].as_str(), e.col), ("", 0));
    }

    #[test]
    fn kill_to_end_joins_next_line_at_eol_and_word_delete_joins_at_bol() {
        let mut e = ed(vec!["ab".into(), "cd".into()], 0, 2);
        e.kill_to_end();
        assert_eq!(e.lines, ["abcd"]);
        let mut e = ed(vec!["ab".into(), "cd".into()], 1, 0);
        e.delete_word_back();
        assert_eq!(
            (e.lines.clone(), e.row, e.col),
            (vec!["abcd".to_string()], 0, 2)
        );
    }

    #[test]
    fn editing_handles_multibyte_text() {
        let mut e = ed(vec!["héllo wörld".into()], 0, 11);
        e.delete_word_back();
        assert_eq!(e.lines[0], "héllo ");
        e.kill_to_start();
        assert_eq!(e.lines[0], "");
    }

    #[test]
    fn alt_d_deletes_the_next_word() {
        let mut e = ed(vec!["foo bar".into()], 0, 0);
        let to = e.word_right_target();
        e.delete_to(to);
        assert_eq!(e.lines[0], " bar");
    }

    #[test]
    fn set_text_puts_the_caret_at_the_end() {
        let mut e = Editor::default();
        e.set_text("a\nbc");
        assert_eq!((e.lines.len(), e.row, e.col), (2, 1, 2));
        assert_eq!(e.text(), "a\nbc");
        assert!(!e.is_empty());
        e.set_text("");
        assert!(e.is_empty());
    }

    #[test]
    fn last_visual_row_counts_wrapped_rows() {
        let e = ed(vec!["aaaa bbbb cccc".into(), "x".into()], 0, 0);
        assert_eq!(e.last_visual_row(0), 1);
        assert_eq!(e.last_visual_row(9), 2);
    }

    #[test]
    fn visual_row_accumulates_across_wrapped_lines() {
        // "aaaa bbbb cccc" at w=6 → "aaaa ", "bbbb ", "cccc": 3 rows; caret on line 1 → row 3.
        let e = ed(vec!["aaaa bbbb cccc".into(), "yy".into()], 1, 1);
        assert_eq!(e.visual_row(6), 3);
        assert_eq!(e.visual_row(0), 1); // width unknown = logical row
        // caret on a word that wrapped to the second row
        let e = ed(vec!["aaaa bbbb cccc".into()], 0, 7);
        assert_eq!(e.visual_row(6), 1);
        // caret at the very end sits on the last row (not a phantom extra one)
        let e = ed(vec!["aaaa bbbb cccc".into()], 0, 14);
        assert_eq!(e.visual_row(6), 2);
    }

    #[test]
    fn wrapped_up_down_round_trip_preserves_display_column() {
        // rows at w=6: "aaaa " | "bbbb " | "cccc"; start on the 'b' at offset 2 of row 1.
        let mut e = ed(vec!["aaaa bbbb cccc".into()], 0, 7);
        e.move_down_folded(6);
        assert_eq!(e.col, 12, "same display column on the next row");
        e.move_up_folded(6);
        assert_eq!(e.col, 7);
        e.move_up_folded(6);
        assert_eq!(e.col, 2);
        e.move_up_folded(6); // already on the first visual row: no-op
        assert_eq!((e.row, e.col), (0, 2));
    }

    #[test]
    fn wrapped_down_never_lands_on_the_next_rows_first_cell() {
        // far-right column on a non-final row must stay on that row's last char
        let mut e = ed(vec!["aaaa bbbb cccc".into(), "zzzzzzzzzz".into()], 0, 0);
        e.col = 4; // the hanging space of row 0
        e.move_down_folded(6);
        assert_eq!(
            (e.row, e.col),
            (0, 9),
            "row 1's last char (its hanging space), not row 2's start"
        );
        assert_eq!(e.visual_row(6), 1);
    }

    #[test]
    fn wrapped_down_crosses_logical_lines_and_clamps_to_short_rows() {
        let mut e = ed(vec!["abcdef".into(), "xy".into()], 0, 5);
        e.move_down_folded(50);
        assert_eq!((e.row, e.col), (1, 2)); // clamped to the shorter line's end
        e.move_down_folded(50); // last visual row: no-op
        assert_eq!((e.row, e.col), (1, 2));
    }

    #[test]
    fn wrapped_moves_align_wide_glyphs_by_cells() {
        // row 0 = "日本" (4 cells), row 1 = "語a"; caret after 日 (x = 2) → down lands after 語.
        let mut e = ed(vec!["日本語a".into()], 0, 1);
        e.move_down_folded(5);
        assert_eq!((e.row, e.col), (0, 3));
    }

    #[test]
    fn wrapped_moves_fall_back_to_plain_without_width() {
        let mut e = ed(vec!["abc".into(), "def".into()], 1, 0);
        e.move_up_folded(0);
        assert_eq!(e.row, 0);
        e.move_down_folded(0);
        assert_eq!(e.row, 1);
    }
}
