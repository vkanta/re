//! Prompt history for the input box (Up/Down recall, like a shell).
//!
//! Pure state + a tiny JSONL file (`<state>/re/history.jsonl`, one JSON string per line so
//! multi-line prompts survive). Recall rules:
//! - the first `prev` stashes whatever is typed (the "draft"); walking past the newest entry
//!   with `next` restores it, so browsing never loses work,
//! - consecutive duplicates are stored once, blank prompts never,
//! - only the newest `CAP` entries are kept in memory and on disk.
//!
//! Cleared drafts (`ctrl+c`) enter the in-memory list only (`push_session`), mirroring
//! oh-my-pi: recoverable with Up, never written to disk.

use std::io::Write;
use std::path::PathBuf;

const CAP: usize = 500;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    text: String,
    /// False for cleared drafts: recallable with Up, never written to disk or searched.
    persisted: bool,
}

#[derive(Debug, Default)]
pub struct History {
    entries: Vec<Entry>,
    /// Index of the entry currently shown in the input; `None` = not browsing.
    cursor: Option<usize>,
    /// What was typed when browsing started.
    draft: String,
    path: Option<PathBuf>,
    /// Bumped whenever the saved prompts change, so derived indexes (`suggest`) know to rebuild.
    revision: u64,
}

impl History {
    /// Default location; `None` when the platform has no state dir.
    pub fn default_path() -> Option<PathBuf> {
        Some(dirs::state_dir()?.join("re").join("history.jsonl"))
    }

    /// Load `path` (missing or corrupt lines are skipped) and persist future pushes there.
    pub fn load(path: Option<PathBuf>) -> Self {
        let mut entries: Vec<Entry> = path
            .as_deref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .map(|s| {
                s.lines()
                    .filter_map(|l| serde_json::from_str::<String>(l).ok())
                    .map(|text| Entry {
                        text,
                        persisted: true,
                    })
                    .collect()
            })
            .unwrap_or_default();
        let on_disk = entries.len();
        if entries.len() > CAP {
            entries.drain(..entries.len() - CAP);
        }
        let h = History {
            entries,
            cursor: None,
            draft: String::new(),
            path,
            revision: 0,
        };
        // Compact only when the file has grown well past the cap, so most starts don't write.
        if on_disk > CAP * 2 {
            h.rewrite();
        }
        h
    }

    pub fn is_browsing(&self) -> bool {
        self.cursor.is_some()
    }

    /// Record a sent prompt (persisted).
    pub fn push(&mut self, text: &str) {
        if self.record(text, true) {
            self.append(text);
        }
    }

    /// Record a cleared draft so Up can bring it back (not persisted).
    pub fn push_session(&mut self, text: &str) {
        self.record(text, false);
    }

    fn record(&mut self, text: &str, persisted: bool) -> bool {
        self.cursor = None;
        self.draft.clear();
        if text.trim().is_empty() || self.entries.last().is_some_and(|l| l.text == text) {
            return false;
        }
        self.entries.push(Entry {
            text: text.to_string(),
            persisted,
        });
        self.revision += 1;
        if self.entries.len() > CAP {
            self.entries.remove(0);
        }
        true
    }

    /// Step to an older entry. `current` is the input's text, stashed when browsing starts.
    /// `None` when there is nothing older.
    pub fn prev(&mut self, current: &str) -> Option<&str> {
        let i = match self.cursor {
            None => {
                if self.entries.is_empty() {
                    return None;
                }
                self.draft = current.to_string();
                self.entries.len() - 1
            }
            Some(0) => return None,
            Some(i) => i - 1,
        };
        self.cursor = Some(i);
        Some(&self.entries[i].text)
    }

    /// Step to a newer entry; past the newest, restore the stashed draft and stop browsing.
    /// `None` when not browsing.
    pub fn next(&mut self) -> Option<String> {
        let i = self.cursor?;
        if i + 1 < self.entries.len() {
            self.cursor = Some(i + 1);
            Some(self.entries[i + 1].text.clone())
        } else {
            self.cursor = None;
            Some(std::mem::take(&mut self.draft))
        }
    }

    /// Saved prompts containing every word of `query` (split like `histsearch::tokens`), newest
    /// first, each distinct prompt once, at most `limit`. An empty query lists the newest.
    /// Cleared drafts are not searchable.
    pub fn search(&self, query: &str, limit: usize) -> Vec<String> {
        let words = super::histsearch::tokens(query);
        let mut out: Vec<String> = Vec::new();
        for e in self.entries.iter().rev().filter(|e| e.persisted) {
            if out.len() >= limit {
                break;
            }
            if super::histsearch::matches(&e.text, &words) && !out.contains(&e.text) {
                out.push(e.text.clone());
            }
        }
        out
    }

    /// Saved prompts, oldest first (cleared drafts excluded, like `search`).
    pub fn prompts(&self) -> impl Iterator<Item = &str> {
        self.entries
            .iter()
            .filter(|e| e.persisted)
            .map(|e| e.text.as_str())
    }

    /// Changes whenever the saved prompts do.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Remove every saved copy of `text` (memory and disk). Returns whether anything went.
    pub fn delete(&mut self, text: &str) -> bool {
        let before = self.entries.len();
        self.entries.retain(|e| !(e.persisted && e.text == text));
        self.cursor = None;
        self.draft.clear();
        let changed = self.entries.len() != before;
        if changed {
            self.revision += 1;
            self.rewrite();
        }
        changed
    }

    fn append(&self, text: &str) {
        let Some(path) = &self.path else { return };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            if let Ok(line) = serde_json::to_string(text) {
                let _ = writeln!(f, "{line}");
            }
        }
    }

    fn rewrite(&self) {
        let Some(path) = &self.path else { return };
        let body: String = self
            .entries
            .iter()
            .filter(|e| e.persisted)
            .filter_map(|e| serde_json::to_string(&e.text).ok())
            .map(|l| l + "\n")
            .collect();
        let _ = std::fs::write(path, body);
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mem(items: &[&str]) -> History {
        let mut h = History::default();
        for i in items {
            h.push(i);
        }
        h
    }

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("re-hist-{}-{name}", std::process::id()));
        let _ = std::fs::remove_file(&d);
        d
    }

    #[test]
    fn prev_walks_back_then_stops_at_oldest() {
        let mut h = mem(&["a", "b", "c"]);
        assert_eq!(h.prev(""), Some("c"));
        assert_eq!(h.prev(""), Some("b"));
        assert_eq!(h.prev(""), Some("a"));
        assert_eq!(h.prev(""), None, "oldest reached");
        assert_eq!(h.prev(""), None);
    }

    #[test]
    fn next_walks_forward_and_restores_the_draft() {
        let mut h = mem(&["a", "b"]);
        assert_eq!(h.prev("half typed"), Some("b"));
        assert_eq!(h.prev("ignored"), Some("a"), "draft is stashed once");
        assert_eq!(h.next().as_deref(), Some("b"));
        assert_eq!(h.next().as_deref(), Some("half typed"));
        assert!(!h.is_browsing());
        assert_eq!(h.next(), None, "not browsing any more");
    }

    #[test]
    fn empty_history_never_starts_browsing() {
        let mut h = History::default();
        assert_eq!(h.prev("x"), None);
        assert!(!h.is_browsing());
    }

    #[test]
    fn blank_and_consecutive_duplicates_are_skipped() {
        let h = mem(&["a", "a", "  ", "", "b", "a"]);
        assert_eq!(h.len(), 3);
    }

    #[test]
    fn push_resets_browsing() {
        let mut h = mem(&["a", "b"]);
        h.prev("");
        h.push("c");
        assert!(!h.is_browsing());
        assert_eq!(h.prev(""), Some("c"));
    }

    #[test]
    fn capped_at_newest_entries() {
        let mut h = History::default();
        for i in 0..CAP + 10 {
            h.push(&format!("p{i}"));
        }
        assert_eq!(h.len(), CAP);
        assert_eq!(h.prev(""), Some(format!("p{}", CAP + 9).as_str()));
    }

    #[test]
    fn persists_multiline_prompts_across_loads() {
        let p = tmp("persist");
        let mut h = History::load(Some(p.clone()));
        h.push("one");
        h.push("two\nlines \"quoted\"");
        let mut h2 = History::load(Some(p.clone()));
        assert_eq!(h2.prev(""), Some("two\nlines \"quoted\""));
        assert_eq!(h2.prev(""), Some("one"));
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn session_entries_are_not_persisted() {
        let p = tmp("session");
        let mut h = History::load(Some(p.clone()));
        h.push_session("cleared draft");
        assert_eq!(h.prev(""), Some("cleared draft"));
        assert!(History::load(Some(p.clone())).entries.is_empty());
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn search_requires_every_word_newest_first_and_dedups() {
        let mut h = mem(&[
            "fix the parser",
            "add tests",
            "parser tests",
            "fix the parser",
        ]);
        h.push("unrelated");
        assert_eq!(h.search("parser", 10), ["fix the parser", "parser tests"]);
        assert_eq!(
            h.search("PARSER fix", 10),
            ["fix the parser"],
            "all words, any case"
        );
        assert_eq!(
            h.search("tests parser", 10),
            ["parser tests"],
            "order of words is free"
        );
        assert_eq!(
            h.search("", 3),
            ["unrelated", "fix the parser", "parser tests"],
            "empty = newest"
        );
        assert!(h.search("nothing", 10).is_empty());
        assert_eq!(h.search("", 1).len(), 1);
    }

    #[test]
    fn cleared_drafts_are_recallable_but_not_searchable() {
        let mut h = mem(&["saved one"]);
        h.push_session("secret draft");
        assert_eq!(h.search("draft", 10), Vec::<String>::new());
        assert_eq!(h.search("", 10), ["saved one"]);
        assert_eq!(h.prev(""), Some("secret draft"), "Up still recalls it");
    }

    #[test]
    fn delete_removes_every_copy_in_memory_and_on_disk() {
        let p = tmp("delete");
        let mut h = History::load(Some(p.clone()));
        for t in ["a", "b", "a", "c"] {
            h.push(t);
        }
        h.push_session("draft");
        assert!(h.delete("a"));
        assert!(!h.delete("a"), "already gone");
        assert_eq!(h.search("", 10), ["c", "b"]);
        let again = History::load(Some(p.clone()));
        assert_eq!(again.search("", 10), ["c", "b"], "persisted");
        assert!(
            again.entries.iter().all(|e| e.text != "draft"),
            "drafts never reach the file"
        );
        let mut h2 = History::load(Some(p.clone()));
        assert_eq!(h2.prev(""), Some("c"));
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn corrupt_lines_are_skipped_and_missing_file_is_fine() {
        let p = tmp("corrupt");
        std::fs::write(&p, "\"ok\"\nnot json\n\"also ok\"\n").unwrap();
        let h = History::load(Some(p.clone()));
        assert_eq!(
            h.entries
                .iter()
                .map(|e| e.text.as_str())
                .collect::<Vec<_>>(),
            ["ok", "also ok"]
        );
        let _ = std::fs::remove_file(&p);
        assert!(History::load(Some(p)).entries.is_empty());
    }

    #[test]
    fn oversized_file_is_compacted_on_load() {
        let p = tmp("compact");
        let body: String = (0..CAP * 2 + 5).map(|i| format!("\"p{i}\"\n")).collect();
        std::fs::write(&p, body).unwrap();
        let h = History::load(Some(p.clone()));
        assert_eq!(h.len(), CAP);
        assert_eq!(std::fs::read_to_string(&p).unwrap().lines().count(), CAP);
        let _ = std::fs::remove_file(p);
    }
}
