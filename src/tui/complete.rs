//! Tab completion for the input box (modelled on oh-my-pi's composer): a popup of candidates
//! opens while you type in a completion context and Tab accepts the highlighted one.
//!
//! Contexts:
//! - `/name` at the very start of the first line → slash commands,
//! - `@word` (a whitespace-delimited token starting with `@`) → workspace paths, automatically,
//! - any other token containing `/` (e.g. `src/tu`) → workspace paths, on an explicit Tab only.
//!
//! Everything here is pure data + filesystem reads confined to [`build_index`]; key handling and
//! drawing live in `mod.rs` / `render.rs` and only call into this module.
//!
//! Non-goals: paths containing whitespace (they would not survive tokenisation, so they are left
//! out of the index), absolute / `~` paths, and expanding `@path` on send (it stays literal text
//! the model can `read`).

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crossterm::event::KeyCode;

use super::Editor;

/// Popup rows shown at once (the list scrolls to keep the selection visible).
pub const VISIBLE_ROWS: usize = 8;
/// Candidates kept per query.
const MAX_ITEMS: usize = 50;
/// Hard limits on the workspace index: entry count and wall time of one walk.
const INDEX_CAP: usize = 20_000;
const INDEX_BUDGET: Duration = Duration::from_millis(200);
/// A completion session older than this re-walks the workspace when it starts.
const INDEX_TTL: Duration = Duration::from_secs(10);

/// Slash commands the input understands: `(name, description)`. `send_turn` executes them, so a
/// new command must be added here *and* handled there.
pub const SLASH_COMMANDS: &[(&str, &str)] = &[
    (
        "build",
        "leave plan mode: the model may edit files and run commands again",
    ),
    ("clear", "clear the screen (conversation stays in context)"),
    (
        "compact",
        "summarize older context now instead of waiting for the threshold",
    ),
    (
        "continue",
        "resume after a failed or cancelled turn (keeps finished work)",
    ),
    ("diff", "open the next file-edit diff (ctrl+d)"),
    ("help", "keys and commands (F1)"),
    ("history", "search your past prompts (ctrl+r)"),
    ("login", "manage GitHub logins: accounts, login, logout"),
    (
        "model-suggestions:off",
        "stop asking the model to continue your prompt",
    ),
    (
        "model-suggestions:on",
        "let the model continue your prompt as you type (Tab accepts)",
    ),
    ("models", "pick a model (ctrl+l)"),
    (
        "plan",
        "turn on plan mode: read-only turns that propose changes (/build to leave)",
    ),
    ("quit", "exit (ctrl+q)"),
    ("sessions", "resume, start or delete sessions (ctrl+o)"),
    ("settings", "server, sampling, theme (ctrl+s)"),
    ("thinking", "cycle the thinking level (ctrl+t)"),
    ("usage:off", "hide the Copilot usage bar in the title"),
    (
        "usage:on",
        "show Copilot premium-request usage in the title",
    ),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Slash,
    File,
}

/// The token under the caret that completion would replace: chars `[start, end)` of line `row`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Context {
    pub kind: Kind,
    pub row: usize,
    pub start: usize,
    pub end: usize,
    /// The token began with `@` (kept on insertion).
    pub at: bool,
    /// Text to match: the token without its `/` or `@` sigil (explicit paths: the whole token).
    pub query: String,
}

/// Which completion context (if any) the caret at `col` of `line` is in. `explicit` is true
/// when the user pressed Tab, which additionally accepts bare path tokens.
pub fn context(line: &str, row: usize, col: usize, explicit: bool) -> Option<Context> {
    let chars: Vec<char> = line.chars().collect();
    let end = col.min(chars.len());
    let start = chars[..end]
        .iter()
        .rposition(|c| c.is_whitespace())
        .map_or(0, |i| i + 1);
    if start == end {
        return None;
    }
    let token: String = chars[start..end].iter().collect();
    let ctx = |kind, at, query: &str| Context {
        kind,
        row,
        start,
        end,
        at,
        query: query.to_string(),
    };
    if let Some(q) = token.strip_prefix('/') {
        let leading = chars[..start].iter().all(|c| c.is_whitespace());
        if row == 0 && leading && !q.contains('/') {
            return Some(ctx(Kind::Slash, false, q));
        }
    }
    if let Some(q) = token.strip_prefix('@') {
        return Some(ctx(Kind::File, true, q));
    }
    if explicit && token.contains('/') {
        return Some(ctx(Kind::File, false, &token));
    }
    None
}

/// One workspace path, relative to the root, `/`-separated, directories with a trailing `/`.
#[derive(Debug, Clone)]
pub struct Entry {
    pub path: String,
    lower: String,
    /// Byte offset of the basename within `lower`.
    base: usize,
}

impl Entry {
    fn new(path: String) -> Self {
        let lower = path.to_lowercase();
        let base = lower.trim_end_matches('/').rfind('/').map_or(0, |i| i + 1);
        Self { path, lower, base }
    }

    pub fn is_dir(&self) -> bool {
        self.path.ends_with('/')
    }

    /// Number of parent directories (0 = directly under the root).
    fn depth(&self) -> usize {
        self.lower.trim_end_matches('/').matches('/').count()
    }
}

/// Walk `root` (honouring ignore files, skipping `.git`, including other dot-files) into a flat
/// path list. Stops at `cap` entries or `budget` of wall time, whichever comes first; paths with
/// whitespace are skipped (see the module non-goals).
pub fn build_index(root: &Path, cap: usize, budget: Duration) -> Vec<Entry> {
    let t0 = Instant::now();
    let mut out = Vec::new();
    let walker = ignore::WalkBuilder::new(root)
        .hidden(false)
        .require_git(false)
        .sort_by_file_name(|a, b| a.cmp(b))
        .filter_entry(|e| e.file_name() != ".git")
        .build();
    for dent in walker.flatten() {
        if out.len() >= cap || t0.elapsed() > budget {
            break;
        }
        if dent.depth() == 0 {
            continue;
        }
        let Ok(rel) = dent.path().strip_prefix(root) else {
            continue;
        };
        let mut p = rel.to_string_lossy().replace('\\', "/");
        if p.chars().any(char::is_whitespace) {
            continue;
        }
        if dent.file_type().is_some_and(|t| t.is_dir()) {
            p.push('/');
        }
        out.push(Entry::new(p));
    }
    out
}

fn is_subsequence(hay: &str, needle: &str) -> bool {
    let mut it = hay.chars();
    needle.chars().all(|n| it.any(|h| h == n))
}

/// Best matches for `query` (case-insensitive), at most `limit`.
/// - empty query: the root's direct children, directories first;
/// - query containing `/`: drill-down — children of the typed directory whose name starts with
///   what follows the last `/`, directories first (falls through to the ranking when empty);
/// - otherwise a workspace-wide ranking: basename prefix, basename substring, path substring,
///   then subsequence; shallower and shorter paths first within a tier.
pub fn rank<'a>(entries: &'a [Entry], query: &str, limit: usize) -> Vec<&'a Entry> {
    let q = query.strip_prefix("./").unwrap_or(query).to_lowercase();
    let dirs_first = |a: &&Entry, b: &&Entry| (!a.is_dir(), &a.lower).cmp(&(!b.is_dir(), &b.lower));
    let mut hits: Vec<&Entry> = Vec::new();
    if q.is_empty() {
        hits = entries.iter().filter(|e| e.depth() == 0).collect();
        hits.sort_by(dirs_first);
    } else if let Some(i) = q.rfind('/') {
        let (dir, leaf) = (&q[..=i], &q[i + 1..]);
        hits = entries
            .iter()
            .filter(|e| {
                e.lower.strip_prefix(dir).is_some_and(|rest| {
                    let name = rest.trim_end_matches('/');
                    !name.is_empty() && !name.contains('/') && name.starts_with(leaf)
                })
            })
            .collect();
        hits.sort_by(dirs_first);
    }
    // No drill-down hit (`tui/ren` is not a path from the root): rank by path match instead.
    if hits.is_empty() && !q.is_empty() {
        let mut scored: Vec<(u8, &Entry)> = entries
            .iter()
            .filter_map(|e| {
                let name = &e.lower[e.base..];
                let tier = if name.starts_with(&q) {
                    0
                } else if name.contains(&q) {
                    1
                } else if e.lower.contains(&q) {
                    2
                } else if is_subsequence(&e.lower, &q) {
                    3
                } else {
                    return None;
                };
                Some((tier, e))
            })
            .collect();
        scored.sort_by(|(ta, a), (tb, b)| {
            (ta, a.depth(), a.lower.len(), &a.lower).cmp(&(tb, b.depth(), b.lower.len(), &b.lower))
        });
        hits = scored.into_iter().map(|(_, e)| e).collect();
    }
    hits.truncate(limit);
    hits
}

/// A candidate in the popup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    /// Text inserted in place of the token (includes `@` / `/` sigils and a directory's `/`).
    pub value: String,
    /// What the popup shows.
    pub label: String,
    pub detail: String,
    pub is_dir: bool,
}

/// Owns the (lazily built, TTL-refreshed) workspace index.
pub struct Completer {
    root: PathBuf,
    index: Vec<Entry>,
    built: Option<Instant>,
}

impl Completer {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            index: Vec::new(),
            built: None,
        }
    }

    fn walk(&mut self) {
        self.index = build_index(&self.root, INDEX_CAP, INDEX_BUDGET);
        self.built = Some(Instant::now());
    }

    /// A completion session is starting: re-walk when the cache is older than [`INDEX_TTL`].
    fn begin_session(&mut self) {
        if self.built.is_some_and(|t| t.elapsed() > INDEX_TTL) {
            self.walk();
        }
    }

    fn items(&mut self, ctx: &Context) -> Vec<Item> {
        match ctx.kind {
            Kind::Slash => {
                let q = ctx.query.to_lowercase();
                let mut cmds: Vec<&(&str, &str)> = SLASH_COMMANDS
                    .iter()
                    .filter(|(n, _)| n.contains(q.as_str()))
                    .collect();
                cmds.sort_by_key(|(n, _)| (!n.starts_with(q.as_str()), *n));
                cmds.into_iter()
                    .map(|(n, d)| Item {
                        value: format!("/{n}"),
                        label: format!("/{n}"),
                        detail: d.to_string(),
                        is_dir: false,
                    })
                    .collect()
            }
            Kind::File => {
                if self.built.is_none() {
                    self.walk();
                }
                let sigil = if ctx.at { "@" } else { "" };
                rank(&self.index, &ctx.query, MAX_ITEMS)
                    .into_iter()
                    .map(|e| Item {
                        value: format!("{sigil}{}", e.path),
                        label: e.path.clone(),
                        detail: String::new(),
                        is_dir: e.is_dir(),
                    })
                    .collect()
            }
        }
    }
}

/// An open popup.
#[derive(Debug, Clone)]
pub struct Popup {
    pub ctx: Context,
    pub items: Vec<Item>,
    pub sel: usize,
    /// The user moved the selection, so Enter accepts instead of sending (slash popups always do).
    pub moved: bool,
    /// Opened by Tab: keeps bare-path tokens in context while it stays open.
    pub explicit: bool,
}

/// Completion state for the input box: the popup (if open), the index, and the token the user
/// dismissed with Esc (so it does not pop straight back up).
pub struct Completion {
    completer: Completer,
    pub popup: Option<Popup>,
    dismissed: Option<(usize, usize)>,
}

impl Completion {
    pub fn new(root: PathBuf) -> Self {
        Self {
            completer: Completer::new(root),
            popup: None,
            dismissed: None,
        }
    }

    /// Re-evaluate after the editor changed. `force` (Tab) opens even a dismissed popup and
    /// accepts bare path tokens. An unchanged context keeps the selection.
    pub fn refresh(&mut self, ed: &Editor, force: bool) {
        let explicit = force || self.popup.as_ref().is_some_and(|p| p.explicit);
        let line = ed.lines.get(ed.row).map_or("", String::as_str);
        let Some(ctx) = context(line, ed.row, ed.col, explicit) else {
            self.popup = None;
            self.dismissed = None;
            return;
        };
        if !force && self.dismissed == Some((ctx.row, ctx.start)) {
            self.popup = None;
            return;
        }
        if self.popup.as_ref().is_some_and(|p| p.ctx == ctx) {
            return;
        }
        if self.popup.is_none() && ctx.kind == Kind::File {
            self.completer.begin_session();
        }
        let items = self.completer.items(&ctx);
        // `/clear` typed in full: nothing left to complete.
        let complete_already = ctx.kind == Kind::Slash
            && items.len() == 1
            && items[0].value.strip_prefix('/') == Some(ctx.query.as_str());
        if items.is_empty() || complete_already {
            self.popup = None;
            return;
        }
        self.popup = Some(Popup {
            ctx,
            items,
            sel: 0,
            moved: false,
            explicit,
        });
    }

    pub fn close(&mut self) {
        self.popup = None;
    }

    /// Esc: close and remember the token so it stays closed until the token changes.
    pub fn dismiss(&mut self) {
        if let Some(p) = self.popup.take() {
            self.dismissed = Some((p.ctx.row, p.ctx.start));
        }
    }

    /// Move the highlight (wraps around). Marks the selection as deliberate.
    pub fn select(&mut self, delta: isize) {
        if let Some(p) = self.popup.as_mut() {
            let n = p.items.len() as isize;
            p.sel = (p.sel as isize + delta).rem_euclid(n) as usize;
            p.moved = true;
        }
    }

    /// Enter accepts when the user moved the selection — or whenever a slash-command popup is open,
    /// where sending the partial token as text would be meaningless (a fully typed command closes
    /// the popup first, so Enter still sends it). Otherwise Enter sends the message.
    pub fn enter_accepts(&self) -> bool {
        self.popup
            .as_ref()
            .is_some_and(|p| p.moved || p.ctx.kind == Kind::Slash)
    }

    /// Insert the highlighted candidate. Directories keep the popup open one level deeper.
    pub fn accept(&mut self, ed: &mut Editor) {
        let Some(p) = self.popup.take() else { return };
        let item = &p.items[p.sel];
        apply(ed, &p.ctx, item);
        if item.is_dir {
            self.refresh(ed, p.explicit);
        } else {
            self.refresh(ed, false);
        }
    }

    /// Route a key while the popup is open; `true` = consumed. Esc closes (so it never reaches
    /// cancel-generation), Up/Down/Shift+Tab move the highlight, Enter accepts once the highlight
    /// was moved or for slash commands (otherwise it falls through and sends the message). With no
    /// popup nothing is consumed, so Up/Down keep moving the caret across wrapped rows.
    pub fn key(&mut self, code: KeyCode, ed: &mut Editor) -> bool {
        if self.popup.is_none() {
            return false;
        }
        match code {
            KeyCode::Esc => self.dismiss(),
            KeyCode::Up | KeyCode::BackTab => self.select(-1),
            KeyCode::Down => self.select(1),
            KeyCode::Enter if self.enter_accepts() => self.accept(ed),
            _ => return false,
        }
        true
    }

    /// Tab: accept when the popup is open; otherwise try to open one (accepting at once when
    /// there is exactly one candidate, like a shell).
    pub fn is_open(&self) -> bool {
        self.popup.is_some()
    }

    pub fn tab(&mut self, ed: &mut Editor) {
        if self.popup.is_some() {
            self.accept(ed);
            return;
        }
        self.refresh(ed, true);
        if self.popup.as_ref().is_some_and(|p| p.items.len() == 1) {
            self.accept(ed);
        }
    }
}

/// Replace the context's token with `item`, leaving the caret after it. Files get a trailing
/// space (unless one already follows); directories and slash commands do not.
fn apply(ed: &mut Editor, ctx: &Context, item: &Item) {
    let chars: Vec<char> = ed.lines[ctx.row].chars().collect();
    let mut text = item.value.clone();
    let mut caret = ctx.start + text.chars().count();
    if ctx.kind == Kind::File && !item.is_dir {
        if chars.get(ctx.end) == Some(&' ') {
            caret += 1; // hop over the space that is already there
        } else {
            text.push(' ');
            caret += 1;
        }
    }
    let mut new: String = chars[..ctx.start].iter().collect();
    new.push_str(&text);
    new.extend(&chars[ctx.end..]);
    ed.lines[ctx.row] = new;
    ed.row = ctx.row;
    ed.col = caret;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(line: &str, row: usize, col: usize, explicit: bool) -> Option<Context> {
        context(line, row, col, explicit)
    }

    #[test]
    fn slash_context_only_at_the_start_of_the_first_line() {
        let c = ctx("/cl", 0, 3, false).unwrap();
        assert_eq!(
            (c.kind, c.start, c.end, c.query.as_str()),
            (Kind::Slash, 0, 3, "cl")
        );
        assert!(
            ctx("  /cl", 0, 5, false).is_some(),
            "leading whitespace is fine"
        );
        assert!(
            ctx("/cl", 1, 3, false).is_none(),
            "second line: not a command"
        );
        assert!(
            ctx("say /cl", 0, 7, false).is_none(),
            "mid-text: not a command"
        );
        assert!(
            ctx("/usr/bin", 0, 8, false).is_none(),
            "a second slash makes it a path, not a command"
        );
        assert_eq!(
            ctx("/", 0, 1, false).unwrap().query,
            "",
            "bare slash lists every command"
        );
    }

    #[test]
    fn at_token_completes_files_automatically() {
        let c = ctx("look at @src/tu", 0, 15, false).unwrap();
        assert_eq!(
            (c.kind, c.at, c.start, c.end, c.query.as_str()),
            (Kind::File, true, 8, 15, "src/tu")
        );
        assert_eq!(ctx("@", 0, 1, false).unwrap().query, "");
        assert!(
            ctx("a@b", 0, 3, false).is_none(),
            "an @ inside a word (an e-mail) is not a mention"
        );
    }

    #[test]
    fn bare_path_tokens_need_an_explicit_tab() {
        assert!(ctx("open src/tu", 0, 11, false).is_none());
        let c = ctx("open src/tu", 0, 11, true).unwrap();
        assert_eq!(
            (c.kind, c.at, c.query.as_str()),
            (Kind::File, false, "src/tu")
        );
        assert!(
            ctx("open src", 0, 8, true).is_none(),
            "no slash → not a path even on Tab"
        );
    }

    #[test]
    fn context_uses_only_the_text_before_the_caret() {
        let c = ctx("@src/tui and more", 0, 4, false).unwrap();
        assert_eq!((c.end, c.query.as_str()), (4, "src"));
        assert!(
            ctx("hello ", 0, 6, false).is_none(),
            "caret after a space: no token"
        );
        let c = ctx("日本 @ファイル", 0, 6, false).unwrap();
        assert_eq!(
            (c.start, c.end, c.query.as_str()),
            (3, 6, "ファ"),
            "columns are chars, not bytes"
        );
    }

    fn entries(paths: &[&str]) -> Vec<Entry> {
        paths.iter().map(|p| Entry::new(p.to_string())).collect()
    }

    fn names<'a>(hits: &[&'a Entry]) -> Vec<&'a str> {
        hits.iter().map(|e| e.path.as_str()).collect()
    }

    #[test]
    fn empty_query_lists_root_children_dirs_first() {
        let e = entries(&["Cargo.toml", "src/", "src/main.rs", "README.md", "assets/"]);
        assert_eq!(
            names(&rank(&e, "", 10)),
            ["assets/", "src/", "Cargo.toml", "README.md"]
        );
    }

    #[test]
    fn ranking_prefers_basename_prefix_then_substring_then_path_then_subsequence() {
        let e = entries(&[
            "docs/render-notes.md",
            "src/tui/render.rs",
            "render.rs",
            "src/tools/mod.rs",
            "src/other/unrelated_render_x.rs",
        ]);
        // basename prefixes first (shallower wins), then basename substring
        assert_eq!(
            names(&rank(&e, "render", 10)),
            [
                "render.rs",
                "docs/render-notes.md",
                "src/tui/render.rs",
                "src/other/unrelated_render_x.rs"
            ]
        );
        // case-insensitive
        assert_eq!(rank(&e, "RENDER", 10).len(), 4);
        // path substring (not in any basename), then subsequence
        assert_eq!(names(&rank(&e, "tui/ren", 10)), ["src/tui/render.rs"]);
        assert_eq!(names(&rank(&e, "stmo", 10)), ["src/tools/mod.rs"]);
        assert!(rank(&e, "zzz", 10).is_empty());
    }

    #[test]
    fn slash_queries_drill_down_one_level() {
        let e = entries(&[
            "src/",
            "src/tui/",
            "src/tui/mod.rs",
            "src/tools/",
            "src/main.rs",
            "srcx/",
        ]);
        assert_eq!(
            names(&rank(&e, "src/", 10)),
            ["src/tools/", "src/tui/", "src/main.rs"]
        );
        assert_eq!(names(&rank(&e, "src/t", 10)), ["src/tools/", "src/tui/"]);
        assert_eq!(
            names(&rank(&e, "./src/m", 10)),
            ["src/main.rs"],
            "leading ./ is ignored"
        );
        assert_eq!(names(&rank(&e, "src/tui/", 10)), ["src/tui/mod.rs"]);
        assert!(rank(&e, "nope/", 10).is_empty());
        // a drill-down that finds nothing from the root falls back to a path match
        let e = entries(&["src/", "src/tui/", "src/tui/render.rs"]);
        assert_eq!(names(&rank(&e, "tui/ren", 10)), ["src/tui/render.rs"]);
        // …but a real drill-down wins over the fallback
        assert_eq!(names(&rank(&e, "src/tui/r", 10)), ["src/tui/render.rs"]);
    }

    #[test]
    fn rank_respects_the_limit() {
        let e = entries(&["a1", "a2", "a3", "a4"]);
        assert_eq!(rank(&e, "a", 2).len(), 2);
    }

    struct TmpTree(PathBuf);
    impl TmpTree {
        fn new(tag: &str) -> Self {
            let d = std::env::temp_dir().join(format!(
                "re-complete-{tag}-{}-{:?}",
                std::process::id(),
                std::time::SystemTime::now()
            ));
            std::fs::create_dir_all(&d).unwrap();
            Self(d)
        }
        fn file(&self, rel: &str) {
            let p = self.0.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "x").unwrap();
        }
    }
    impl Drop for TmpTree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn index_paths(root: &Path, cap: usize) -> Vec<String> {
        build_index(root, cap, Duration::from_secs(5))
            .into_iter()
            .map(|e| e.path)
            .collect()
    }

    #[test]
    fn index_honours_gitignore_skips_dot_git_and_keeps_dotfiles() {
        let t = TmpTree::new("idx");
        t.file("src/main.rs");
        t.file(".git/config");
        t.file(".github/ci.yml");
        t.file("target/debug/x");
        t.file("my notes.txt");
        std::fs::write(t.0.join(".gitignore"), "target/\n").unwrap();
        let p = index_paths(&t.0, 1000);
        assert!(
            p.iter().any(|i| i.starts_with("src/")) && p.iter().any(|i| i == "src/main.rs"),
            "{p:?}"
        );
        assert!(
            p.iter().any(|i| i == ".github/ci.yml"),
            "dot-files are kept: {p:?}"
        );
        assert!(p.iter().any(|i| i == ".gitignore"));
        assert!(
            !p.iter().any(|x| x.starts_with(".git/") || x == ".git/"),
            ".git skipped: {p:?}"
        );
        assert!(
            !p.iter().any(|x| x.starts_with("target")),
            "gitignored (without a repo): {p:?}"
        );
        assert!(
            !p.iter().any(|x| x.contains(' ')),
            "whitespace paths skipped: {p:?}"
        );
    }

    #[test]
    fn index_stops_at_the_cap() {
        let t = TmpTree::new("cap");
        for i in 0..30 {
            t.file(&format!("f{i:02}.txt"));
        }
        assert_eq!(index_paths(&t.0, 10).len(), 10);
        assert_eq!(index_paths(&t.0, 1000).len(), 30);
    }

    fn ed(text: &str) -> Editor {
        let lines: Vec<String> = text.split('\n').map(String::from).collect();
        let row = lines.len() - 1;
        let col = lines[row].chars().count();
        Editor { lines, row, col }
    }

    fn comp_with(files: &[&str]) -> (Completion, TmpTree) {
        let t = TmpTree::new("flow");
        for f in files {
            t.file(f);
        }
        (Completion::new(t.0.clone()), t)
    }

    fn values(c: &Completion) -> Vec<String> {
        c.popup
            .as_ref()
            .map(|p| p.items.iter().map(|i| i.value.clone()).collect())
            .unwrap_or_default()
    }

    #[test]
    fn typing_an_at_token_opens_the_popup_and_tab_accepts_a_file() {
        let (mut c, _t) = comp_with(&["src/main.rs", "src/lib.rs", "README.md"]);
        let mut e = ed("see @main");
        c.refresh(&e, false);
        assert_eq!(values(&c), ["@src/main.rs"]);
        c.tab(&mut e);
        assert_eq!(
            e.text(),
            "see @src/main.rs ",
            "file + trailing space, @ kept"
        );
        assert_eq!(e.col, e.text().chars().count());
        assert!(c.popup.is_none(), "popup closes after a file");
    }

    #[test]
    fn accepting_a_directory_reopens_inside_it() {
        let (mut c, _t) = comp_with(&["src/main.rs", "src/lib.rs"]);
        let mut e = ed("@sr");
        c.refresh(&e, false);
        assert_eq!(values(&c)[0], "@src/", "the directory itself ranks first");
        c.tab(&mut e);
        assert_eq!(e.text(), "@src/", "no trailing space after a directory");
        assert_eq!(
            values(&c),
            ["@src/lib.rs", "@src/main.rs"],
            "drilled one level down"
        );
        c.select(1);
        c.tab(&mut e);
        assert_eq!(e.text(), "@src/main.rs ");
    }

    #[test]
    fn accept_replaces_only_the_token_before_the_caret_and_hops_an_existing_space() {
        let (mut c, _t) = comp_with(&["src/main.rs"]);
        let mut e = Editor {
            lines: vec!["a @ma b".into()],
            row: 0,
            col: 5,
        };
        c.refresh(&e, false);
        c.tab(&mut e);
        assert_eq!(e.text(), "a @src/main.rs b");
        assert_eq!(
            e.col,
            "a @src/main.rs ".chars().count(),
            "caret hops the existing space"
        );
    }

    #[test]
    fn explicit_tab_on_a_bare_path_completes_and_single_match_accepts_at_once() {
        let (mut c, _t) = comp_with(&["src/tui/mod.rs", "src/tools/mod.rs"]);
        let mut e = ed("open src/tui/m");
        c.refresh(&e, false);
        assert!(c.popup.is_none(), "bare path does not auto-open");
        c.tab(&mut e);
        assert_eq!(
            e.text(),
            "open src/tui/mod.rs ",
            "single candidate accepted immediately, no @ added"
        );
    }

    #[test]
    fn explicit_tab_with_several_candidates_opens_the_popup_without_inserting() {
        let (mut c, _t) = comp_with(&["src/tui/mod.rs", "src/tools/mod.rs"]);
        let mut e = ed("open src/t");
        c.tab(&mut e);
        assert_eq!(e.text(), "open src/t");
        assert_eq!(values(&c), ["src/tools/", "src/tui/"]);
    }

    #[test]
    fn tab_without_a_context_does_nothing() {
        let (mut c, _t) = comp_with(&["a.txt"]);
        let mut e = ed("plain words");
        c.tab(&mut e);
        assert_eq!(e.text(), "plain words");
        assert!(c.popup.is_none());
    }

    #[test]
    fn esc_dismisses_until_the_token_is_left() {
        let (mut c, _t) = comp_with(&["src/main.rs", "src/map.rs"]);
        let mut e = ed("@ma");
        c.refresh(&e, false);
        assert!(c.popup.is_some());
        c.dismiss();
        assert!(c.popup.is_none());
        e.insert_char('i'); // still the same token
        c.refresh(&e, false);
        assert!(
            c.popup.is_none(),
            "stays closed while editing the dismissed token"
        );
        c.tab(&mut e); // explicit Tab overrides the dismissal
        assert!(c.popup.is_some() || e.text() != "@mai");
        e.insert_char(' '); // leave the token…
        c.refresh(&e, false);
        e.insert_char('@');
        c.refresh(&e, false);
        assert!(c.popup.is_some(), "a new token completes again");
    }

    #[test]
    fn selection_wraps_and_marks_the_choice_as_deliberate() {
        let (mut c, _t) = comp_with(&["a1.txt", "a2.txt", "a3.txt"]);
        let e = ed("@a");
        c.refresh(&e, false);
        assert!(!c.enter_accepts(), "nothing chosen yet: Enter would send");
        c.select(-1);
        assert_eq!(c.popup.as_ref().unwrap().sel, 2, "wraps to the last item");
        assert!(c.enter_accepts());
        c.select(1);
        assert_eq!(c.popup.as_ref().unwrap().sel, 0);
    }

    #[test]
    fn key_routing_with_and_without_a_popup() {
        let (mut c, _t) = comp_with(&["a1.txt", "a2.txt"]);
        let mut e = ed("@a");
        // no popup: nothing is consumed (Up/Down move the caret, Esc cancels a turn, Enter sends)
        c.close();
        for k in [
            KeyCode::Esc,
            KeyCode::Up,
            KeyCode::Down,
            KeyCode::Enter,
            KeyCode::BackTab,
        ] {
            assert!(!c.key(k, &mut e), "{k:?} must pass through without a popup");
        }
        c.refresh(&e, false);
        assert!(
            !c.key(KeyCode::Enter, &mut e),
            "popup open but nothing chosen: Enter sends"
        );
        assert!(
            !c.key(KeyCode::Char('x'), &mut e),
            "typing is never consumed"
        );
        assert!(c.key(KeyCode::Down, &mut e));
        assert_eq!(c.popup.as_ref().unwrap().sel, 1);
        assert!(c.key(KeyCode::BackTab, &mut e));
        assert_eq!(c.popup.as_ref().unwrap().sel, 0);
        assert!(c.key(KeyCode::Up, &mut e));
        assert_eq!(c.popup.as_ref().unwrap().sel, 1, "Up wraps");
        assert!(
            c.key(KeyCode::Enter, &mut e),
            "highlight moved: Enter accepts"
        );
        assert_eq!(e.text(), "@a2.txt ");
        c.refresh(&ed("@a"), false);
        assert!(c.key(KeyCode::Esc, &mut e), "Esc closes the popup first");
        assert!(c.popup.is_none());
        assert!(
            !c.key(KeyCode::Esc, &mut e),
            "the next Esc is free to cancel generation"
        );
    }

    #[test]
    fn refresh_keeps_the_selection_while_the_context_is_unchanged() {
        let (mut c, _t) = comp_with(&["a1.txt", "a2.txt"]);
        let e = ed("@a");
        c.refresh(&e, false);
        c.select(1);
        c.refresh(&e, false);
        assert_eq!(c.popup.as_ref().unwrap().sel, 1);
    }

    #[test]
    fn slash_commands_complete_and_close_when_already_complete() {
        let (mut c, _t) = comp_with(&[]);
        let mut e = ed("/cl");
        c.refresh(&e, false);
        assert_eq!(values(&c), ["/clear"]);
        c.tab(&mut e);
        assert_eq!(e.text(), "/clear", "no trailing space for a command");
        assert!(
            c.popup.is_none(),
            "fully typed command has nothing left to complete"
        );
        let e = ed("/zzz");
        c.refresh(&e, false);
        assert!(c.popup.is_none(), "unknown command: no popup");
        let e = ed("/");
        c.refresh(&e, false);
        assert_eq!(
            values(&c).len(),
            SLASH_COMMANDS.len(),
            "bare slash lists the commands"
        );
    }

    #[test]
    fn enter_accepts_a_highlighted_slash_command_without_moving() {
        let (mut c, _t) = comp_with(&[]);
        let mut e = ed("/c");
        c.refresh(&e, false);
        // "/c" matches all three; the highlighted one is accepted either way.
        assert_eq!(values(&c), ["/clear", "/compact", "/continue"]);
        assert!(
            c.enter_accepts(),
            "a slash popup accepts on Enter without moving the selection"
        );
        assert!(c.key(KeyCode::Enter, &mut e));
        assert_eq!(e.text(), "/clear");
        // A fully typed command closes the popup, so Enter sends it instead.
        let e = ed("/clear");
        c.refresh(&e, false);
        assert!(c.popup.is_none());
        assert!(!c.enter_accepts());
    }

    #[test]
    fn moving_out_of_the_context_closes_the_popup() {
        let (mut c, _t) = comp_with(&["a1.txt"]);
        let mut e = ed("@a");
        c.refresh(&e, false);
        assert!(c.popup.is_some());
        e.insert_char(' ');
        c.refresh(&e, false);
        assert!(c.popup.is_none());
    }

    #[test]
    fn index_refreshes_after_the_ttl_only_when_a_session_starts() {
        let (mut c, t) = comp_with(&["old.txt"]);
        let e = ed("@");
        c.refresh(&e, false);
        assert_eq!(values(&c), ["@old.txt"]);
        t.file("new.txt");
        c.close();
        c.refresh(&e, false);
        assert_eq!(
            values(&c),
            ["@old.txt"],
            "fresh cache: no re-walk per session"
        );
        c.completer.built = Some(Instant::now() - INDEX_TTL - Duration::from_secs(1));
        c.close();
        c.refresh(&e, false);
        assert_eq!(
            values(&c),
            ["@new.txt", "@old.txt"],
            "stale cache re-walked at session start"
        );
    }
}
