//! Unified diffs and stats built on `similar`.

use similar::{DiffOp, TextDiff};

/// Map a `similar` op to concrete (old_start, old_end, new_start, new_end) line ranges.
fn ranges(op: &DiffOp) -> (usize, usize, usize, usize) {
    match op {
        DiffOp::Equal {
            old_index,
            new_index,
            len,
        } => (*old_index, *old_index + len, *new_index, *new_index + len),
        DiffOp::Delete {
            old_index,
            old_len,
            new_index,
        } => (*old_index, *old_index + old_len, *new_index, *new_index),
        DiffOp::Insert {
            old_index,
            new_index,
            new_len,
        } => (*old_index, *old_index, *new_index, *new_index + new_len),
        DiffOp::Replace {
            old_index,
            old_len,
            new_index,
            new_len,
        } => (
            *old_index,
            *old_index + old_len,
            *new_index,
            *new_index + new_len,
        ),
    }
}

/// Split text into display lines. A single trailing newline is not an extra line.
fn lines(text: &str) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    let t = text.strip_suffix('\n').unwrap_or(text);
    t.split('\n').map(str::to_string).collect()
}

const CTX: usize = 3;

/// One aligned line in the diff sequence.
enum Ev {
    /// Context line present on both sides (kept only when near a change).
    Ctx { old_i: usize, new_i: usize },
    /// Removed line; `new_pos` is its insertion point in the new text (for headers).
    Del { old_i: usize, new_pos: usize },
    /// Added line; `old_pos` is its deletion point in the old text (for headers).
    Ins { new_i: usize, old_pos: usize },
}

impl Ev {
    fn active(&self, kept_ctx: bool) -> bool {
        match self {
            Ev::Ctx { .. } => kept_ctx,
            _ => true,
        }
    }
}

/// Build a unified diff (3 lines of context) between two texts.
/// Returns an empty string when the line content is identical.
/// Unified diff of two texts: `similar`'s ops turned into hunks with [`CTX`] lines of context.
/// Header-less on purpose — the TUI shows the path in the tool block, and omitting `---`/`+++` keeps
/// line-prefix parsing unambiguous for anything reading the result back.
pub fn unified_diff(old: &str, new: &str) -> String {
    let old_l = lines(old);
    let new_l = lines(new);
    if old_l == new_l {
        return String::new();
    }
    let ops = diff_ops(&old_l, &new_l);
    // Which lines are worth showing: anything changed, plus context around it.
    let (old_keep, new_keep) = kept_flags(&ops, old_l.len(), new_l.len());
    let evs = events(&ops, &old_l, &new_l);

    let mut out = String::new();
    for run in hunks(&evs, &old_keep, &new_keep) {
        push_hunk(&mut out, run, &old_l, &new_l);
    }
    out
}

/// Aligned edit operations between the two line lists. `similar` 3.x takes slices of *references*.
fn diff_ops(old_l: &[String], new_l: &[String]) -> Vec<DiffOp> {
    let old_r: Vec<&str> = old_l.iter().map(String::as_str).collect();
    let new_r: Vec<&str> = new_l.iter().map(String::as_str).collect();
    TextDiff::from_slices(&old_r, &new_r).ops().to_vec()
}

/// Per-line "show me" flags: every changed line and [`CTX`] rows either side of each change. Equal
/// segments far from a change stay out, which is what keeps the output readable on big files.
fn kept_flags(ops: &[DiffOp], old_len: usize, new_len: usize) -> (Vec<bool>, Vec<bool>) {
    let mut old_keep = vec![false; old_len];
    let mut new_keep = vec![false; new_len];
    for op in ops.iter().filter(|op| !matches!(op, DiffOp::Equal { .. })) {
        let (o0, o1, n0, n1) = ranges(op);
        mark(&mut old_keep, o0.saturating_sub(CTX)..(o1 + CTX));
        mark(&mut new_keep, n0.saturating_sub(CTX)..(n1 + CTX));
    }
    (old_keep, new_keep)
}

fn mark(flags: &mut [bool], range: std::ops::Range<usize>) {
    for i in range {
        if let Some(f) = flags.get_mut(i) {
            *f = true;
        }
    }
}

/// The aligned line sequence a diff is rendered from: one event per old/new line, in order.
fn events(ops: &[DiffOp], old_l: &[String], new_l: &[String]) -> Vec<Ev> {
    let mut evs = Vec::new();
    for op in ops {
        let (o0, o1, n0, n1) = ranges(op);
        match op {
            DiffOp::Equal { .. } => {
                for i in o0..o1 {
                    evs.push(Ev::Ctx {
                        old_i: i,
                        new_i: n0 + (i - o0),
                    });
                }
            }
            DiffOp::Delete { .. } | DiffOp::Replace { .. } => {
                for i in o0..o1 {
                    evs.push(Ev::Del {
                        old_i: i,
                        new_pos: n0.min(new_l.len()),
                    });
                }
                if matches!(op, DiffOp::Replace { .. }) {
                    for i in n0..n1 {
                        evs.push(Ev::Ins {
                            new_i: i,
                            old_pos: o1.min(old_l.len()),
                        });
                    }
                }
            }
            DiffOp::Insert { .. } => {
                for i in n0..n1 {
                    evs.push(Ev::Ins {
                        new_i: i,
                        old_pos: o0.min(old_l.len()),
                    });
                }
            }
        }
    }
    evs
}

/// Maximal runs of active events — one per hunk. Unkept context is a gap that ends the run.
fn hunks<'a>(evs: &'a [Ev], old_keep: &[bool], new_keep: &[bool]) -> Vec<&'a [Ev]> {
    let active = |ev: &Ev| ev.active(kept_ctx_flag(ev, old_keep, new_keep));
    let mut runs = Vec::new();
    let mut i = 0usize;
    while i < evs.len() {
        if !active(&evs[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < evs.len() && active(&evs[i]) {
            i += 1;
        }
        runs.push(&evs[start..i]);
    }
    runs
}

/// One hunk: its `@@` header, then the lines with their prefixes. Positions come from the first real
/// old/new index in the run, or — for a pure insertion or deletion — from where it lands.
fn push_hunk(out: &mut String, run: &[Ev], old_l: &[String], new_l: &[String]) {
    let (o_start, n_start, o_cnt, n_cnt) = hunk_positions(run);
    out.push_str(&format!(
        "@@ -{},{} +{},{} @@\n",
        o_start.saturating_add(1),
        o_cnt.max(1),
        n_start.saturating_add(1),
        n_cnt.max(1)
    ));
    for ev in run {
        match ev {
            Ev::Ctx { old_i, .. } => out.push_str(&format!(" {}\n", old_l[*old_i])),
            Ev::Del { old_i, .. } => out.push_str(&format!("-{}\n", old_l[*old_i])),
            Ev::Ins { new_i, .. } => out.push_str(&format!("+{}\n", new_l[*new_i])),
        }
    }
}

/// `(first old line, first new line, old count, new count)` for a hunk. Deletions and insertions do not
/// advance the *other* side's start; they only offer an earlier insertion point, hence the `min`s.
fn hunk_positions(run: &[Ev]) -> (usize, usize, usize, usize) {
    let mut o_start: Option<usize> = None;
    let mut n_start: Option<usize> = None;
    let mut o_cnt = 0usize;
    let mut n_cnt = 0usize;
    for ev in run {
        match ev {
            Ev::Ctx { old_i, new_i } => {
                o_start.get_or_insert(*old_i);
                n_start.get_or_insert(*new_i);
                o_cnt += 1;
                n_cnt += 1;
            }
            Ev::Del { old_i, new_pos } => {
                o_start.get_or_insert(*old_i);
                n_start = Some(n_start.map(|c| c.min(*new_pos)).unwrap_or(*new_pos));
            }
            Ev::Ins { new_i, old_pos } => {
                n_start.get_or_insert(*new_i);
                o_start = Some(o_start.map(|c| c.min(*old_pos)).unwrap_or(*old_pos));
            }
        }
    }
    (o_start.unwrap_or(0), n_start.unwrap_or(0), o_cnt, n_cnt)
}
fn kept_ctx_flag(ev: &Ev, old_keep: &[bool], new_keep: &[bool]) -> bool {
    match ev {
        Ev::Ctx { old_i, new_i } => old_keep[*old_i] && new_keep[*new_i],
        _ => true,
    }
}

/// Count added/removed lines.
pub fn diff_stats(old: &str, new: &str) -> (usize, usize) {
    let old_l = lines(old);
    let new_l = lines(new);
    let old_r: Vec<&str> = old_l.iter().map(String::as_str).collect();
    let new_r: Vec<&str> = new_l.iter().map(String::as_str).collect();
    let (mut add, mut del) = (0usize, 0usize);
    for op in TextDiff::from_slices(&old_r, &new_r).ops() {
        if matches!(op, DiffOp::Equal { .. }) {
            continue; // unchanged lines count on neither side
        }
        let (o0, o1, n0, n1) = ranges(op);
        del += o1 - o0; // 0 for pure inserts
        add += n1 - n0; // 0 for pure deletes
    }
    (add, del)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_produces_empty() {
        assert_eq!(unified_diff("a\nb\n", "a\nb\n"), "");
        let (a, d) = diff_stats("x\ny\n", "x\ny\n");
        assert_eq!((a, d), (0, 0));
    }

    #[test]
    fn insert_has_plus_line_and_full_context() {
        // change at line index 4 of 7 → full 3 ctx before + 3 after
        let d = unified_diff("1\n2\n3\n4\n5\n6\n7\n", "1\n2\n3\n4\nX\n5\n6\n7\n");
        assert!(d.starts_with("@@"), "{d}");
        let plus: Vec<&str> = d.lines().filter(|l| l.starts_with('+')).collect();
        assert_eq!(plus, vec!["+X"], "{d}");
        let ctx: Vec<&str> = d.lines().filter(|l| l.starts_with(' ')).collect();
        assert_eq!(ctx.len(), CTX * 2, "3 lines before + 3 after: {d}");
        let (add, del) = diff_stats("1\n2\n3\n", "1\nX\n2\n3\n");
        assert_eq!((add, del), (1, 0));
    }

    #[test]
    fn leading_context_present_at_hunk_start() {
        // first change is deep in the file: hunk must still open with context lines
        let old: String = (0..20).map(|i| format!("l{i}\n")).collect();
        let mut v: Vec<String> = (0..20).map(|i| format!("l{i}")).collect();
        v[15] = "CHANGED".into();
        let d = unified_diff(&old, &v.join("\n"));
        assert_eq!(d.matches("@@ -").count(), 1, "{d}");
        // hunk body: first non-header line must be a context line ' l12'
        let body = d
            .lines()
            .skip_while(|l| !l.starts_with("@@"))
            .nth(1)
            .unwrap();
        assert_eq!(body, " l12", "{d}");
    }

    #[test]
    fn replace_counts_both_sides() {
        let d = unified_diff("one\ntwo\nthree\n", "ONE\ntwo\nthree\n");
        assert!(d.contains("-one") && d.contains("+ONE"), "{d}");
        let (add, del) = diff_stats("one\ntwo\nthree\n", "ONE\ntwo\nthree\n");
        assert_eq!((add, del), (1, 1));
    }

    #[test]
    fn far_apart_changes_yield_two_hunks() {
        let old: String = (0..40).map(|i| format!("l{i}\n")).collect();
        let mut v: Vec<String> = (0..40).map(|i| format!("l{i}")).collect();
        v[2] = "CHANGED_TWO".into();
        v[35] = "CHANGED_THIRTYFIVE".into();
        let d = unified_diff(&old, &v.join("\n"));
        assert_eq!(d.matches("@@ -").count(), 2, "{d}");
    }

    #[test]
    fn pure_insert_at_eof() {
        let d = unified_diff("a\nb\n", "a\nb\nc\n");
        assert!(d.contains("+c"), "{d}");
        assert!(!d.lines().any(|l| l.starts_with('-')), "{d}");
    }

    #[test]
    fn trailing_newline_is_not_a_line() {
        assert_eq!(lines("a\nb\n"), vec!["a", "b"]);
        assert!(lines("").is_empty());
        assert_eq!(unified_diff("a", "a\n"), ""); // same display lines
    }
}
