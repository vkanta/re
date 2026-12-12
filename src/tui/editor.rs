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
        let (a, b) = (
            self.col_byte(self.row, self.col),
            self.col_byte(self.row, to),
        );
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
        let (a, b) = (
            self.col_byte(self.row, from),
            self.col_byte(self.row, self.col),
        );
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
