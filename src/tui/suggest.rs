//! Ghost-text word completion for the input box (modelled on oh-my-pi's prose word completion):
//! while you type a word, the likeliest rest of it is painted dimmed after the caret; Tab or →
//! accepts it, any other key simply carries on typing.
//!
//! The model is a small n-gram table learned from the saved prompt history: how often each
//! word occurs, and how often it follows the word before it. A candidate must extend the typed
//! prefix; the one that most often follows the previous word wins, then the most frequent one,
//! then the alphabetically first (so the answer is deterministic).
//!
//! Where it stays quiet (like oh-my-pi's prose gate): the caret is not at the end of its line,
//! the word is shorter than [`MIN_PREFIX`] letters, the word is part of a path / `@mention` /
//! flag / identifier (the char before it is not a plain separator), the caret is inside an open
//! backtick span, the first line is a `/command`, or the input is a recalled history entry.
//!
//! Pure data: [`Suggester`] only reads the prompts it is handed. Key handling and drawing live
//! in `mod.rs` / `render.rs` and call [`Suggester::suggest`].

use std::collections::{BTreeMap, HashMap};

use super::Editor;

/// Letters that must be typed before a suggestion is offered.
pub const MIN_PREFIX: usize = 2;
/// Shortest history word worth suggesting (a suggestion must also be longer than the prefix).
const MIN_WORD: usize = 3;
/// A word that follows the previous word counts this many times a plain occurrence.
const FOLLOW_WEIGHT: u32 = 4;

/// Letters and apostrophes make up a word; everything else separates words.
fn is_word_char(c: char) -> bool {
    c.is_alphabetic() || c == '\''
}

/// Chars that, glued to the front of a word, mean it is not prose (`src/tui`, `@file`, `--flag`,
/// `snake_case`, `v1.2`, `a:b`).
fn glues(c: char) -> bool {
    matches!(
        c,
        '/' | '\\' | '@' | '.' | '_' | '-' | ':' | '$' | '#' | '%' | '=' | '~' | '<' | '>'
    ) || c.is_ascii_digit()
}

/// Lowercased words of `text` that are prose: letters only, not glued to path/flag/identifier
/// punctuation or digits, outside backtick spans. Returned per line so bigrams never span lines.
fn prose_words(text: &str) -> Vec<Vec<String>> {
    text.lines().map(line_words).collect()
}

fn line_words(line: &str) -> Vec<String> {
    let chars: Vec<char> = line.chars().collect();
    let mut out = Vec::new();
    let mut in_code = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '`' {
            in_code = !in_code;
            i += 1;
            continue;
        }
        if !is_word_char(c) {
            i += 1;
            continue;
        }
        let start = i;
        while i < chars.len() && is_word_char(chars[i]) {
            i += 1;
        }
        let glued_before = start > 0 && glues(chars[start - 1]);
        let glued_after = i < chars.len() && glues(chars[i]) && chars[i] != ':';
        let word: String = chars[start..i].iter().collect();
        let word = word.trim_matches('\'').to_lowercase();
        if !in_code && !glued_before && !glued_after && !word.is_empty() {
            out.push(word);
        } else {
            // A non-prose token breaks the "previous word" chain.
            out.push(String::new());
        }
    }
    out
}

/// N-gram table over history words.
#[derive(Debug, Default)]
pub struct Suggester {
    /// word → occurrences.
    words: BTreeMap<String, u32>,
    /// (previous word, word) → occurrences.
    follows: HashMap<(String, String), u32>,
    /// `History::revision` the table was built from; `None` = never built.
    built_from: Option<u64>,
}

impl Suggester {
    /// Rebuild from `prompts` when `revision` differs from the one last built from.
    pub fn sync<'a>(&mut self, revision: u64, prompts: impl Iterator<Item = &'a str>) {
        if self.built_from == Some(revision) {
            return;
        }
        self.built_from = Some(revision);
        self.words.clear();
        self.follows.clear();
        for prompt in prompts {
            for line in prose_words(prompt) {
                let mut prev: &str = "";
                for w in &line {
                    if w.chars().count() >= MIN_WORD {
                        *self.words.entry(w.clone()).or_insert(0) += 1;
                        if !prev.is_empty() {
                            *self
                                .follows
                                .entry((prev.to_string(), w.clone()))
                                .or_insert(0) += 1;
                        }
                    }
                    prev = w;
                }
            }
        }
    }

    /// The text to paint after the caret and to insert on accept, or `None` for no suggestion.
    pub fn suggest(&self, ed: &Editor) -> Option<String> {
        let line = ed.lines.get(ed.row)?;
        if ed.row + 1 != ed.lines.len() || ed.col != line.chars().count() {
            return None; // ghost text only trails the end of the text (→ keeps moving between lines)
        }
        if ed.row == 0 && line.trim_start().starts_with('/') {
            return None; // slash-command popup territory
        }
        let chars: Vec<char> = line.chars().collect();
        let start = chars
            .iter()
            .rposition(|c| !is_word_char(*c))
            .map_or(0, |i| i + 1);
        let typed: String = chars[start..].iter().collect();
        let prefix_len = typed.trim_start_matches('\'').chars().count();
        if prefix_len < MIN_PREFIX || (start > 0 && glues(chars[start - 1])) {
            return None;
        }
        if chars[..start].iter().filter(|c| **c == '`').count() % 2 == 1 {
            return None; // inside an inline-code span
        }
        let prefix = typed.trim_start_matches('\'').to_lowercase();
        let prev = line_words(&chars[..start].iter().collect::<String>())
            .pop()
            .unwrap_or_default();
        let mut best: Option<(&str, u32)> = None;
        for (word, count) in self.words.range(prefix.clone()..) {
            if !word.starts_with(&prefix) {
                break;
            }
            if word.chars().count() <= prefix.chars().count() {
                continue;
            }
            let follow = if prev.is_empty() {
                0
            } else {
                self.follows
                    .get(&(prev.clone(), word.clone()))
                    .copied()
                    .unwrap_or(0)
            };
            let score = count + FOLLOW_WEIGHT * follow;
            // Ascending iteration + strict `>` keeps the alphabetically first among equals.
            if best.is_none_or(|(_, s)| score > s) {
                best = Some((word, score));
            }
        }
        best.map(|(w, _)| w.strip_prefix(&prefix).unwrap_or_default().to_string())
            .filter(|s| !s.is_empty())
    }
}

/// Insert `suffix` at the caret (the caret sits at the end of its line when a suggestion exists).
pub fn accept(ed: &mut Editor, suffix: &str) {
    for c in suffix.chars() {
        ed.insert_char(c);
    }
}

/// Characters typed before the model is asked to continue the prompt.
pub const MODEL_MIN_CHARS: usize = 8;
/// Longest model continuation kept (chars); the model is asked for far less.
const MODEL_MAX_CHARS: usize = 80;

/// Whether the input is a place to ask the model for a continuation: the caret trails the end
/// of the text, enough is typed to give it something to go on, and it is not a `/command`.
pub fn model_eligible(ed: &Editor) -> bool {
    at_end(ed) && ed.text().trim().chars().count() >= MODEL_MIN_CHARS && !is_command(ed)
}

/// The caret sits at the very end of the text.
pub fn at_end(ed: &Editor) -> bool {
    ed.lines
        .get(ed.row)
        .is_some_and(|l| ed.row + 1 == ed.lines.len() && ed.col == l.chars().count())
}

fn is_command(ed: &Editor) -> bool {
    ed.lines
        .first()
        .is_some_and(|l| l.trim_start().starts_with('/'))
}

/// Turn raw model output into the text to append after `typed`: first line only, a repeated
/// copy of what was typed dropped, wrapping quotes / code fences removed, capped in length.
/// A leading space is kept (the continuation may start a new word). `None` when nothing is left.
pub fn clean_model_output(raw: &str, typed: &str) -> Option<String> {
    let line = raw
        .trim_start_matches(['\n', '\r'])
        .lines()
        .next()
        .unwrap_or("");
    let line = line.trim_end();
    let line = line.strip_prefix(typed).unwrap_or(line);
    let line = line
        .trim_start_matches(['"', '`'])
        .trim_end_matches(['"', '`']);
    if line.trim().is_empty() {
        return None;
    }
    let mut out: String = line.chars().take(MODEL_MAX_CHARS).collect();
    if line.chars().count() > MODEL_MAX_CHARS {
        // Do not leave half a word behind.
        if let Some(i) = out.rfind(' ') {
            out.truncate(i);
        }
    }
    (!out.trim().is_empty()).then_some(out)
}

/// A continuation the model proposed for one exact input text. It stays valid while the user
/// types the characters it predicted (so the ghost shrinks instead of flickering away).
#[derive(Debug, Default)]
pub struct ModelGhost {
    text: String,
    completion: String,
}

impl ModelGhost {
    pub fn set(&mut self, text: String, completion: String) {
        self.text = text;
        self.completion = completion;
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.completion.clear();
    }

    /// The continuation for exactly `current`, if there is one.
    pub fn get(&self, current: &str) -> Option<&str> {
        (!self.completion.is_empty() && self.text == current).then_some(self.completion.as_str())
    }

    /// Follow the input to `current`: typing the predicted characters consumes them, anything
    /// else (or an edit elsewhere) drops the ghost.
    pub fn advance(&mut self, current: &str) {
        if self.completion.is_empty() || self.text == current {
            return;
        }
        let rest = current
            .strip_prefix(self.text.as_str())
            .and_then(|typed| self.completion.strip_prefix(typed))
            .filter(|rest| !rest.is_empty())
            .map(str::to_string);
        match rest {
            Some(rest) => {
                self.text = current.to_string();
                self.completion = rest;
            }
            None => self.clear(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn learned(prompts: &[&str]) -> Suggester {
        let mut s = Suggester::default();
        s.sync(1, prompts.iter().copied());
        s
    }

    fn ed(text: &str) -> Editor {
        let mut e = Editor::default();
        e.set_text(text);
        e
    }

    fn ask(s: &Suggester, text: &str) -> Option<String> {
        s.suggest(&ed(text))
    }

    #[test]
    fn completes_the_rest_of_a_word_seen_in_history() {
        let s = learned(&["refactor the parser"]);
        assert_eq!(ask(&s, "please refac").as_deref(), Some("tor"));
        assert_eq!(ask(&s, "the pa").as_deref(), Some("rser"));
    }

    #[test]
    fn needs_a_minimum_prefix_and_a_longer_word() {
        let s = learned(&["refactor the parser"]);
        assert_eq!(ask(&s, "r"), None, "one letter is too little");
        assert_eq!(ask(&s, "refactor"), None, "nothing left to add");
        assert_eq!(ask(&s, "refactored"), None, "unknown word");
        assert_eq!(ask(&s, "zz"), None);
    }

    #[test]
    fn nothing_after_a_space_or_mid_line() {
        let s = learned(&["refactor the parser"]);
        assert_eq!(ask(&s, "refactor "), None, "no word under the caret");
        let mut e = ed("refac the");
        e.col = 5;
        assert_eq!(s.suggest(&e), None, "caret not at the end of the line");
    }

    #[test]
    fn matching_ignores_case_and_keeps_the_typed_letters() {
        let s = learned(&["Refactor the Parser"]);
        assert_eq!(ask(&s, "REFAC").as_deref(), Some("tor"));
    }

    #[test]
    fn the_word_that_follows_the_previous_word_wins() {
        let s = learned(&[
            "add tests",
            "add tests",
            "write testing notes",
            "write testing notes",
            "write testing notes",
        ]);
        // "testing" is more frequent overall, but "tests" follows "add".
        assert_eq!(ask(&s, "add tes").as_deref(), Some("ts"));
        assert_eq!(ask(&s, "write tes").as_deref(), Some("ting"));
    }

    #[test]
    fn ties_pick_the_alphabetically_first_word() {
        let s = learned(&["alpha alphabet"]);
        assert_eq!(ask(&s, "alp").as_deref(), Some("ha"));
    }

    #[test]
    fn the_more_frequent_word_wins_without_context() {
        let s = learned(&["config", "configure", "configure"]);
        assert_eq!(ask(&s, "conf").as_deref(), Some("igure"));
    }

    #[test]
    fn stays_quiet_for_paths_flags_mentions_and_identifiers() {
        let s = learned(&["refactor the parser"]);
        assert_eq!(ask(&s, "see src/refac"), None, "path");
        assert_eq!(ask(&s, "@refac"), None, "mention");
        assert_eq!(ask(&s, "run --refac"), None, "flag");
        assert_eq!(ask(&s, "my_refac"), None, "identifier");
        assert_eq!(ask(&s, "v2refac"), None, "digit-glued");
        assert_eq!(ask(&s, "use `refac"), None, "open code span");
        assert_eq!(
            ask(&s, "use `x` and refac").as_deref(),
            Some("tor"),
            "closed span"
        );
    }

    #[test]
    fn stays_quiet_on_a_slash_command_line() {
        let s = learned(&["refactor the parser"]);
        assert_eq!(ask(&s, "/refac"), None);
        assert_eq!(ask(&s, "  /refac"), None);
        assert_eq!(
            ask(&s, "/help\nrefac").as_deref(),
            Some("tor"),
            "only the first line is a command"
        );
        assert_eq!(
            ask(&s, "x\n/refac"),
            None,
            "a later line's `/word` is path-like"
        );
        let mut e = ed("refac\nnext");
        e.row = 0;
        e.col = 5;
        assert_eq!(
            s.suggest(&e),
            None,
            "not the last line: → must still move down"
        );
    }

    #[test]
    fn works_on_any_line_of_a_multiline_input() {
        let s = learned(&["refactor the parser"]);
        assert_eq!(ask(&s, "first line\nthen refac").as_deref(), Some("tor"));
    }

    #[test]
    fn history_words_in_code_or_paths_are_not_learned() {
        let s = learned(&["look at src/parser.rs and `lexer` and --verbose and snake_case"]);
        assert_eq!(ask(&s, "pars"), None, "path segment");
        assert_eq!(ask(&s, "lex"), None, "code span");
        assert_eq!(ask(&s, "verb"), None, "flag");
        assert_eq!(ask(&s, "snak"), None, "identifier");
        assert_eq!(ask(&s, "loo").as_deref(), Some("k"), "prose is learned");
    }

    #[test]
    fn a_colon_after_a_word_does_not_hide_it() {
        let s = learned(&["note: refactor"]);
        assert_eq!(ask(&s, "not").as_deref(), Some("e"));
    }

    #[test]
    fn bigrams_do_not_span_lines_or_code() {
        let s = learned(&["add\ntests", "add `x` tests", "add testing", "add testing"]);
        // Only "add testing" (x2) forms a real "add → testing" pair.
        assert_eq!(ask(&s, "add tes").as_deref(), Some("ting"));
    }

    #[test]
    fn apostrophes_belong_to_words() {
        let s = learned(&["don't stop"]);
        assert_eq!(ask(&s, "don'").as_deref(), Some("t"));
        assert_eq!(
            ask(&s, "'sto").as_deref(),
            Some("p"),
            "a leading quote is not part of the word"
        );
    }

    #[test]
    fn unicode_words_complete() {
        let s = learned(&["überprüfe die datei"]);
        assert_eq!(ask(&s, "über").as_deref(), Some("prüfe"));
    }

    #[test]
    fn sync_rebuilds_only_when_the_revision_changes() {
        let mut s = Suggester::default();
        s.sync(1, ["refactor"].into_iter());
        s.sync(1, ["other"].into_iter()); // same revision: ignored
        assert_eq!(ask(&s, "refac").as_deref(), Some("tor"));
        s.sync(2, ["other words"].into_iter());
        assert_eq!(ask(&s, "refac"), None, "old words forgotten");
        assert_eq!(ask(&s, "oth").as_deref(), Some("er"));
    }

    #[test]
    fn an_empty_model_suggests_nothing() {
        assert_eq!(ask(&Suggester::default(), "refac"), None);
    }

    #[test]
    fn accept_appends_the_suffix_at_the_caret() {
        let mut e = ed("please refac");
        accept(&mut e, "tor");
        assert_eq!(e.text(), "please refactor");
        assert_eq!(e.col, "please refactor".chars().count());
    }

    #[test]
    fn model_requests_need_text_a_trailing_caret_and_no_command() {
        assert!(model_eligible(&ed("please refactor")));
        assert!(!model_eligible(&ed("short")), "too little to go on");
        assert!(
            !model_eligible(&ed("/model-suggestions:on please")),
            "command line"
        );
        let mut e = ed("please refactor the parser");
        e.col = 6;
        assert!(!model_eligible(&e), "caret mid-line");
        assert!(!model_eligible(&Editor::default()));
    }

    #[test]
    fn model_output_is_cleaned_to_one_short_continuation() {
        let c = |raw: &str| clean_model_output(raw, "fix the b");
        assert_eq!(c("ug in the parser").as_deref(), Some("ug in the parser"));
        assert_eq!(
            c("fix the bug in x").as_deref(),
            Some("ug in x"),
            "repeated prefix dropped"
        );
        assert_eq!(c("\"ug now\"").as_deref(), Some("ug now"), "quotes dropped");
        assert_eq!(
            c("ug\nsecond line").as_deref(),
            Some("ug"),
            "first line only"
        );
        assert_eq!(
            clean_model_output(" and more", "fix it").as_deref(),
            Some(" and more")
        );
        assert_eq!(c("   "), None);
        assert_eq!(c(""), None);
        assert_eq!(c("fix the b"), None, "nothing new");
        let long = "word ".repeat(40);
        let out = clean_model_output(&long, "x").unwrap();
        assert!(
            out.chars().count() <= MODEL_MAX_CHARS && out.ends_with("word"),
            "{out:?}"
        );
    }

    #[test]
    fn model_ghost_shrinks_as_the_prediction_is_typed() {
        let mut g = ModelGhost::default();
        g.set("fix the b".into(), "ug in the parser".into());
        assert_eq!(g.get("fix the b"), Some("ug in the parser"));
        assert_eq!(g.get("fix the"), None, "only for the exact text");
        g.advance("fix the bu");
        assert_eq!(g.get("fix the bu"), Some("g in the parser"));
        g.advance("fix the bug in the parser");
        assert_eq!(g.get("fix the bug in the parser"), None, "fully typed");
        g.set("fix the b".into(), "ug".into());
        g.advance("fix the bx");
        assert_eq!(g.get("fix the bx"), None, "a different char drops it");
        g.set("fix the b".into(), "ug".into());
        g.advance("fix");
        assert_eq!(g.get("fix"), None, "deleting drops it");
        g.set("ab".into(), "cd".into());
        g.clear();
        assert_eq!(g.get("ab"), None);
    }
}
