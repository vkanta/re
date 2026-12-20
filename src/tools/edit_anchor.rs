//! Deciding what an `edit` replaces: exact text first, then a whitespace-tolerant pass, optionally
//! pinned to the line number the model read (`near_line`). Pure string work — no I/O — so every
//! rule below is unit-testable without a filesystem. Reading and writing stay in [`super::fsops`].

use anyhow::{Result, bail};

/// A byte range in the file content that matches what the model asked to replace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Span {
    pub start: usize,
    pub end: usize,
}

/// What `edit` decided to do with one call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Plan {
    /// One occurrence — swap this range. `loose` means it only matched once whitespace was
    /// ignored; `line` is where it sits (1-based, as `read` numbers lines).
    One {
        start: usize,
        end: usize,
        line: usize,
        loose: bool,
    },
    /// Several exact occurrences and `replace_all=true`: every one of them goes.
    All(usize),
}

/// Choose the replacement for `old` in `content`.
///
/// Exact matches win; only when there are none does whitespace-insensitive matching get a look,
/// which rescues an edit whose indentation or line breaks drifted between read and write. With
/// `near_line`, several candidates are resolved by proximity instead of refused; an exact tie is
/// still refused rather than guessed.
pub(super) fn plan(
    content: &str,
    old: &str,
    near_line: Option<usize>,
    replace_all: bool,
) -> Result<Plan> {
    if let Some(line) = near_line.filter(|l| *l > total_lines(content)) {
        bail!(
            "near_line {line} is past the end of the file ({} lines)",
            total_lines(content)
        );
    }
    let exact = exact_spans(content, old);
    if !exact.is_empty() {
        if exact.len() == 1 {
            return Ok(one(content, exact[0], false));
        }
        if replace_all {
            return Ok(Plan::All(exact.len()));
        }
        let ambiguous = || {
            format!(
                "old_string matches {} times (lines {}). Give a larger unique fragment or pass \
                 near_line to pick one.",
                exact.len(),
                line_list(content, &exact)
            )
        };
        return pick(content, &exact, near_line, &ambiguous, |i| {
            one(content, exact[i], false)
        });
    }

    let loose = loose_spans(content, old);
    if loose.is_empty() {
        bail!(
            "old_string is not in the file (neither exactly nor ignoring whitespace). Read it \
             again and copy the text as it appears now."
        );
    }
    // A single tolerant match needs no anchor: it is the only thing it could be.
    if loose.len() == 1 {
        return Ok(one(content, loose[0], true));
    }
    let ambiguous = || {
        format!(
            "old_string matches {} times once whitespace is ignored (lines {}). Pass near_line to \
             choose one, or give a fragment that is exact.",
            loose.len(),
            line_list(content, &loose)
        )
    };
    pick(content, &loose, near_line, &ambiguous, |i| {
        one(content, loose[i], true)
    })
}

fn one(content: &str, s: Span, loose: bool) -> Plan {
    Plan::One {
        start: s.start,
        end: s.end,
        line: line_of(content, s.start),
        loose,
    }
}

/// Resolve among several candidates: `near_line` picks the closest, no anchor refuses. A tie is
/// always refused — guessing between two equally close matches would silently corrupt one.
fn pick(
    content: &str,
    spans: &[Span],
    near_line: Option<usize>,
    no_anchor_msg: &dyn Fn() -> String,
    build: impl Fn(usize) -> Plan,
) -> Result<Plan> {
    let Some(line) = near_line else {
        bail!("{}", no_anchor_msg());
    };
    let mut best: Vec<usize> = Vec::new();
    let mut distance = usize::MAX;
    for (i, s) in spans.iter().enumerate() {
        let d = line_of(content, s.start).abs_diff(line);
        match d.cmp(&distance) {
            std::cmp::Ordering::Less => {
                distance = d;
                best = vec![i];
            }
            std::cmp::Ordering::Equal => best.push(i),
            std::cmp::Ordering::Greater => {}
        }
    }
    match best.as_slice() {
        [only] => Ok(build(*only)),
        _ => bail!(
            "near_line {line} is equally close to matches on lines {} — widen old_string or set \
             replace_all=true",
            best.iter()
                .map(|i| line_of(content, spans[*i].start).to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// Every occurrence of `old` in `content`, in order.
pub(super) fn exact_spans(content: &str, old: &str) -> Vec<Span> {
    content
        .match_indices(old)
        .map(|(i, m)| Span {
            start: i,
            end: i + m.len(),
        })
        .collect()
}

/// Occurrences that match once whitespace runs are collapsed — the pass that rescues an edit whose
/// indentation or line breaks drifted. Empty when `old` holds no non-space text (nothing to match).
pub(super) fn loose_spans(content: &str, old: &str) -> Vec<Span> {
    let needle = normalized(old).0;
    if needle.is_empty() {
        return Vec::new();
    }
    let (hay, offsets) = normalized(content);
    let mut out = Vec::new();
    let mut from = 0usize;
    while let Some(rel) = hay[from..].find(&needle) {
        let a = from + rel;
        let b = a + needle.len();
        // Map back into the file. Both sides are trimmed (see `normalized`), so the first and last
        // character of a match are always real ones and never a collapsed-run placeholder.
        let start = offsets[a];
        let last = offsets[b - 1];
        out.push(Span {
            start,
            end: last + content[last..].chars().next().map_or(1, char::len_utf8),
        });
        from = b;
    }
    out
}

/// Whitespace runs collapsed to a single space and both ends trimmed, plus — one entry per byte of
/// the result — where that byte came from in the source. A run becomes one space carrying the offset
/// of the next real character; matches never start or end on such a placeholder (both sides are
/// trimmed), so span boundaries always come from a real character.
fn normalized(s: &str) -> (String, Vec<usize>) {
    let mut text = String::with_capacity(s.len());
    // one source offset per byte of `text`, so a byte index into the result indexes this too
    let mut offsets: Vec<usize> = Vec::with_capacity(s.len());
    let mut space_pending = false;
    for (i, c) in s.char_indices() {
        if c.is_whitespace() {
            space_pending = !text.is_empty(); // leading whitespace is dropped, not a separator
            continue;
        }
        if space_pending {
            push_byte(&mut text, &mut offsets, ' ', i);
            space_pending = false;
        }
        push_byte(&mut text, &mut offsets, c, i);
    }
    (text, offsets)
}

/// Append one character to the result and its source offset once per byte it occupies, so a byte
/// index into the result indexes `offsets` too.
fn push_byte(text: &mut String, offsets: &mut Vec<usize>, c: char, at: usize) {
    text.push(c);
    offsets.resize(offsets.len() + c.len_utf8(), at);
}

/// 1-based line number of a byte offset — the numbering `read` shows.
pub(super) fn line_of(content: &str, offset: usize) -> usize {
    1 + content[..offset.min(content.len())]
        .bytes()
        .filter(|b| *b == b'\n')
        .count()
}

fn total_lines(content: &str) -> usize {
    content.lines().count().max(1)
}

/// "4, 17, 23" — the candidate lines an ambiguity message names.
fn line_list(content: &str, spans: &[Span]) -> String {
    spans
        .iter()
        .map(|s| line_of(content, s.start).to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The text a plan would replace — the assertion that actually matters for byte offsets.
    fn replaced<'a>(content: &'a str, p: &Plan) -> &'a str {
        match p {
            Plan::One { start, end, .. } => &content[*start..*end],
            Plan::All(_) => "",
        }
    }

    /// Shape of a plan without spelling out its fields: `one@2`, `one-loose@3`, `all 4`.
    fn shape(p: &Plan) -> String {
        match p {
            Plan::One { line, loose, .. } => {
                format!("{}@{line}", if *loose { "one-loose" } else { "one" })
            }
            Plan::All(n) => format!("all {n}"),
        }
    }

    #[test]
    fn a_single_exact_match_is_taken_as_it_is() {
        let c = "fn a() {}\nfn b() {}\n";
        let p = plan(c, "fn b() {}", None, false).unwrap();
        assert_eq!(shape(&p), "one@2");
        assert_eq!(replaced(c, &p), "fn b() {}");
    }

    #[test]
    fn several_exact_matches_need_an_anchor_or_replace_all() {
        let c = "x\nx\n";
        let e = plan(c, "x", None, false).unwrap_err().to_string();
        assert!(e.contains("matches 2 times"), "{e}");
        assert!(e.contains("1, 2"), "candidate lines must be named: {e}");
        assert!(
            e.contains("near_line"),
            "the hint must name the escape hatch: {e}"
        );

        // replace_all takes every one; an anchor picks the closest instead
        assert_eq!(plan(c, "x", None, true).unwrap(), Plan::All(2));
        let near = plan(c, "x", Some(1), false).unwrap();
        assert_eq!(shape(&near), "one@1");
        assert_eq!(replaced(c, &near), "x");
    }

    #[test]
    fn an_anchor_resolves_duplicates_and_a_tie_is_refused() {
        let dup = "one\ntwo\none\n";
        // closer to line 1 than line 3, and the other way round
        assert_eq!(shape(&plan(dup, "one", Some(1), false).unwrap()), "one@1");
        assert_eq!(shape(&plan(dup, "one", Some(3), false).unwrap()), "one@3");
        // equidistant: refuse rather than corrupt one of them
        let tie = plan(dup, "one", Some(2), false).unwrap_err().to_string();
        assert!(tie.contains("equally close"), "{tie}");
        assert!(tie.contains("1, 3"), "{tie}");

        // an anchor past the end of the file is a mistake worth naming
        let e = plan(dup, "one", Some(99), false).unwrap_err().to_string();
        assert!(e.contains("past the end"), "{e}");
    }

    #[test]
    fn indentation_drift_still_matches_and_is_flagged() {
        // what the model read (re-indented, one level short) vs how the file looks
        let file = "fn main() {\n    if a {\n        go();\n    }\n}\n";
        let p = plan(file, "if a {\n  go();\n}", None, false).unwrap();
        assert_eq!(shape(&p), "one-loose@2");
        assert_eq!(replaced(file, &p), "if a {\n        go();\n    }");
    }

    #[test]
    fn loose_matching_never_fires_when_the_text_is_exact() {
        let c = "let x = 1;\nlet   y = 2;\n";
        assert_eq!(shape(&plan(c, "let x = 1;", None, false).unwrap()), "one@1");
        // whitespace-only old_string has nothing to match: refused, not matched everywhere
        assert!(plan(c, "   \n  ", None, false).is_err());
    }

    #[test]
    fn loose_matches_are_listed_when_they_are_ambiguous() {
        // tabs in the file, spaces in what the model read: only the tolerant pass can match
        let c = "fn a() {\n\tx();\n}\nfn b() {\n\tx();\n}\n";
        let e = plan(c, "  x();", None, false).unwrap_err().to_string(); // spaces vs the file's tabs
        assert!(e.contains("whitespace is ignored"), "{e}");
        assert!(e.contains("2, 5"), "candidate lines must be named: {e}");
        // anchored, it resolves to the nearer one
        assert_eq!(
            shape(&plan(c, "  x();", Some(5), false).unwrap()),
            "one-loose@5"
        );
    }

    #[test]
    fn a_missing_fragment_says_both_attempts_failed() {
        let e = plan("fn a() {}", "fn b() {}", None, false)
            .unwrap_err()
            .to_string();
        assert!(e.contains("neither exactly nor ignoring whitespace"), "{e}");
    }

    #[test]
    fn normalized_collapses_runs_and_trims() {
        let src = "  a \n\n b\t c  ";
        let (text, offsets) = normalized(src);
        assert_eq!(text, "a b c");
        // one source offset per byte of the result …
        assert_eq!(offsets.len(), text.len());
        // … and every real character maps back to itself; a collapsed run points at the next one
        for (i, ch) in text.char_indices() {
            if ch == ' ' {
                continue;
            }
            assert_eq!(src[offsets[i]..].chars().next(), Some(ch), "byte {i}");
        }
    }

    #[test]
    fn line_numbers_match_read_output() {
        let c = "one\ntwo\nthree";
        assert_eq!(line_of(c, 0), 1);
        assert_eq!(line_of(c, 4), 2);
        assert_eq!(line_of(c, c.len()), 3); // an offset at EOF is the last line
        assert_eq!(total_lines(""), 1);
    }

    #[test]
    fn multibyte_text_maps_back_to_byte_offsets() {
        let c = "// café\nlet v = \"héllo\";\n";
        let p = plan(c, "let   v = \"héllo\";", None, false).unwrap();
        assert_eq!(shape(&p), "one-loose@2");
        assert_eq!(replaced(c, &p), "let v = \"héllo\";");
    }

    #[test]
    fn a_fragment_spanning_lines_matches_ignoring_the_breaks() {
        let c = "struct S {\n    a: u32,\n    b: u32,\n}\n";
        // the model collapsed the two fields onto one line
        let p = plan(c, "a: u32, b: u32,", None, false).unwrap();
        assert_eq!(shape(&p), "one-loose@2");
        assert_eq!(replaced(c, &p), "a: u32,\n    b: u32,");
    }
}
