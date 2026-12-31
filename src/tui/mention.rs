//! `@path` mentions: the files a prompt names are attached to the message the model receives.
//!
//! What you type stays as typed (transcript, prompt history); `expand` returns a *model text* =
//! the prompt plus an `<attached_files>` block, and `split` undoes that when a saved session is
//! replayed, so resumed transcripts show the prompt, not the file bodies.
//!
//! Rules:
//! - a mention is `@` at the start of a word followed by a workspace-relative file path;
//!   `foo@bar.com` and `@nothing` stay plain text, directories are not expanded,
//! - trailing punctuation is tolerated (`look at @a.rs, then…`): the literal token is tried first,
//!   then with `,.;:!?)]}'"` trimmed,
//! - only files inside the workspace (no absolute paths, no `..`, symlinks resolved) that are text,
//! - at most `MAX_FILES` files, `MAX_FILE_BYTES` each and `MAX_TOTAL_BYTES` overall; anything
//!   cut or skipped is reported, never silent.

use std::io::Read;
use std::path::{Component, Path, PathBuf};

pub const MAX_FILES: usize = 8;
pub const MAX_FILE_BYTES: usize = 32 * 1024;
pub const MAX_TOTAL_BYTES: usize = 96 * 1024;

const OPEN: &str = "\n\n<attached_files>\n";
const CLOSE: &str = "</attached_files>";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    Attached,
    /// Attached, but only the first `MAX_FILE_BYTES` (or what was left of the total budget).
    Truncated,
    Skipped(&'static str),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    pub path: String,
    pub status: Status,
}

/// Raw words that start with `@` (sigil removed), in order, without duplicates.
pub fn tokens(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for word in text.split_whitespace() {
        if let Some(rest) = word.strip_prefix('@') {
            if !rest.is_empty() && !out.iter().any(|t| t == rest) {
                out.push(rest.to_string());
            }
        }
    }
    out
}

fn trimmed(token: &str) -> &str {
    token.trim_end_matches([',', '.', ';', ':', '!', '?', ')', ']', '}', '\'', '"'])
}

/// A workspace-relative path that stays inside the workspace lexically (no `..`, no root).
fn is_relative_inside(p: &str) -> bool {
    !p.is_empty()
        && Path::new(p)
            .components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
}

/// Resolve a token to `(display path, absolute path)` when it names an existing file inside
/// `root`. The symlink-resolved location must also be inside `root`.
fn resolve(root: &Path, token: &str) -> Option<(String, PathBuf)> {
    let root_real = root.canonicalize().ok()?;
    for cand in [token, trimmed(token)] {
        if !is_relative_inside(cand) {
            continue;
        }
        let abs = root.join(cand);
        let Ok(real) = abs.canonicalize() else {
            continue;
        };
        if real.is_file() && real.starts_with(&root_real) {
            return Some((cand.trim_start_matches("./").to_string(), real));
        }
    }
    None
}

/// Read up to `limit` bytes; `Err` = unreadable. Returns `(bytes, file_was_longer)`.
fn read_capped(path: &Path, limit: usize) -> std::io::Result<(Vec<u8>, bool)> {
    let f = std::fs::File::open(path)?;
    let mut buf = Vec::new();
    f.take(limit as u64 + 1).read_to_end(&mut buf)?;
    let longer = buf.len() > limit;
    buf.truncate(limit);
    Ok((buf, longer))
}

/// Largest prefix of `bytes` that is valid UTF-8 (a cut can land inside a multi-byte char).
fn utf8_prefix(bytes: &[u8]) -> Option<&str> {
    match std::str::from_utf8(bytes) {
        Ok(s) => Some(s),
        Err(e) if e.error_len().is_none() => std::str::from_utf8(&bytes[..e.valid_up_to()]).ok(),
        Err(_) => None, // genuinely invalid UTF-8 → not text
    }
}

/// Build the model text and the per-file report for `text`. Unchanged text + no attachments
/// when nothing resolves.
pub fn expand(text: &str, root: &Path) -> (String, Vec<Attachment>) {
    let mut report: Vec<Attachment> = Vec::new();
    let mut body = String::new();
    let mut seen: Vec<PathBuf> = Vec::new();
    let mut total = 0usize;
    for tok in tokens(text) {
        let Some((shown, abs)) = resolve(root, &tok) else {
            continue;
        };
        if seen.contains(&abs) {
            continue;
        }
        seen.push(abs.clone());
        let skip = |why| Attachment {
            path: shown.clone(),
            status: Status::Skipped(why),
        };
        if report.len() >= MAX_FILES {
            report.push(skip("too many files"));
            continue;
        }
        let room = MAX_TOTAL_BYTES.saturating_sub(total).min(MAX_FILE_BYTES);
        if room == 0 {
            report.push(skip("size budget used up"));
            continue;
        }
        let Ok((bytes, longer)) = read_capped(&abs, room) else {
            report.push(skip("unreadable"));
            continue;
        };
        // Real images are the vision path's job (see agent::vision); never attach their bytes here.
        if crate::agent::vision::sniff_mime(&bytes).is_some() {
            report.push(skip("image — sent as image content"));
            continue;
        }
        if bytes.contains(&0) {
            report.push(skip("binary"));
            continue;
        }
        let Some(content) = utf8_prefix(&bytes) else {
            report.push(skip("not UTF-8 text"));
            continue;
        };
        total += content.len();
        body.push_str(&format!("<file path=\"{shown}\">\n{content}"));
        if !content.ends_with('\n') {
            body.push('\n');
        }
        if longer {
            body.push_str("[… truncated; use the read tool for the rest]\n");
        }
        body.push_str("</file>\n");
        report.push(Attachment {
            path: shown,
            status: if longer {
                Status::Truncated
            } else {
                Status::Attached
            },
        });
    }
    if body.is_empty() {
        return (text.to_string(), report);
    }
    (format!("{text}{OPEN}{body}{CLOSE}"), report)
}

/// Inverse of `expand` for display: the prompt as typed plus the attached paths. Text without
/// an attachment block comes back unchanged.
pub fn split(content: &str) -> (&str, Vec<String>) {
    let Some(i) = content.find(OPEN) else {
        return (content, vec![]);
    };
    if !content.ends_with(CLOSE) {
        return (content, vec![]);
    }
    let paths = content[i..]
        .lines()
        .filter_map(|l| l.strip_prefix("<file path=\"")?.strip_suffix("\">"))
        .map(str::to_string)
        .collect();
    (&content[..i], paths)
}

/// One-line summary for the transcript: `attached a.rs · b.rs (truncated) · c.bin (skipped: binary)`.
pub fn summary(report: &[Attachment]) -> Option<String> {
    if report.is_empty() {
        return None;
    }
    let parts: Vec<String> = report
        .iter()
        .map(|a| match &a.status {
            Status::Attached => a.path.clone(),
            Status::Truncated => format!("{} (truncated)", a.path),
            Status::Skipped(why) => format!("{} (skipped: {why})", a.path),
        })
        .collect();
    Some(format!("attached {}", parts.join(" · ")))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Tmp(PathBuf);
    impl Tmp {
        fn new(name: &str) -> Self {
            let d = std::env::temp_dir().join(format!("re-mention-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            Tmp(d)
        }
        fn write(&self, rel: &str, bytes: &[u8]) {
            let p = self.0.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, bytes).unwrap();
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn tokens_are_word_initial_at_signs_deduplicated() {
        assert_eq!(
            tokens("see @a.rs and @src/b.rs, @a.rs"),
            ["a.rs", "src/b.rs,"]
        );
        assert!(tokens("mail me at foo@bar.com or @ alone").is_empty());
    }

    #[test]
    fn attaches_a_mentioned_file_and_keeps_the_prompt_intact() {
        let t = Tmp::new("basic");
        t.write("src/a.rs", b"fn a() {}\n");
        let (model, rep) = expand("explain @src/a.rs please", &t.0);
        assert!(model.starts_with("explain @src/a.rs please\n\n<attached_files>\n"));
        assert!(model.contains("<file path=\"src/a.rs\">\nfn a() {}\n</file>"));
        assert!(model.ends_with("</attached_files>"));
        assert_eq!(
            rep,
            [Attachment {
                path: "src/a.rs".into(),
                status: Status::Attached
            }]
        );
    }

    #[test]
    fn no_resolvable_mention_leaves_the_text_untouched() {
        let t = Tmp::new("none");
        t.write("dir/x.txt", b"x");
        for text in ["hello", "@missing.rs", "@dir", "@dir/", "foo@x.txt"] {
            let (m, r) = expand(text, &t.0);
            assert_eq!(m, text, "{text}");
            assert!(r.is_empty(), "{text}");
        }
    }

    #[test]
    fn trailing_punctuation_is_tolerated_but_a_literal_name_wins() {
        let t = Tmp::new("punct");
        t.write("a.rs", b"1");
        t.write("odd.rs,", b"2");
        let (m, r) = expand("look at @a.rs, then (@a.rs).", &t.0);
        assert_eq!(r.len(), 1, "the same file is attached once: {r:?}");
        assert!(m.contains("<file path=\"a.rs\">"));
        let (m2, _) = expand("@odd.rs,", &t.0);
        assert!(
            m2.contains("<file path=\"odd.rs,\">\n2"),
            "literal token tried first"
        );
    }

    #[test]
    fn paths_outside_the_workspace_are_never_read() {
        let t = Tmp::new("escape");
        let outside = Tmp::new("escape-outside");
        outside.write("secret.txt", b"top secret");
        t.write("ok.txt", b"ok");
        let abs = outside.0.join("secret.txt");
        for text in [
            format!("@{}", abs.display()),
            "@../re-mention-x/secret.txt".to_string(),
            "@../".to_string(),
        ] {
            let (m, r) = expand(&text, &t.0);
            assert_eq!(m, text);
            assert!(r.is_empty());
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&abs, t.0.join("link.txt")).unwrap();
            let (m, r) = expand("@link.txt", &t.0);
            assert_eq!(
                m, "@link.txt",
                "a symlink pointing out of the workspace is refused"
            );
            assert!(r.is_empty());
        }
    }

    #[test]
    fn binary_and_non_utf8_files_are_skipped_with_a_reason() {
        let t = Tmp::new("bin");
        t.write("a.bin", b"ab\0cd");
        t.write("b.txt", &[0xff, 0xfe, 0x41]);
        let (m, r) = expand("@a.bin @b.txt", &t.0);
        assert_eq!(m, "@a.bin @b.txt");
        assert_eq!(r[0].status, Status::Skipped("binary"));
        assert_eq!(r[1].status, Status::Skipped("not UTF-8 text"));
    }

    #[test]
    fn large_files_are_truncated_on_a_char_boundary_and_flagged() {
        let t = Tmp::new("big");
        t.write("big.txt", "é".repeat(MAX_FILE_BYTES).as_bytes());
        let (m, r) = expand("@big.txt", &t.0);
        assert_eq!(r[0].status, Status::Truncated);
        assert!(m.contains("[… truncated; use the read tool for the rest]"));
        assert!(m.len() < MAX_FILE_BYTES + 400);
    }

    #[test]
    fn file_count_and_total_budget_are_enforced() {
        let t = Tmp::new("limits");
        let names: Vec<String> = (0..MAX_FILES + 2).map(|i| format!("f{i}.txt")).collect();
        for n in &names {
            t.write(n, b"x");
        }
        let prompt: Vec<String> = names.iter().map(|n| format!("@{n}")).collect();
        let (_, r) = expand(&prompt.join(" "), &t.0);
        assert_eq!(
            r.iter().filter(|a| a.status == Status::Attached).count(),
            MAX_FILES
        );
        assert_eq!(r[MAX_FILES].status, Status::Skipped("too many files"));

        let t2 = Tmp::new("budget");
        for i in 0..4 {
            t2.write(&format!("b{i}.txt"), "y".repeat(MAX_FILE_BYTES).as_bytes());
        }
        let (_, r) = expand("@b0.txt @b1.txt @b2.txt @b3.txt", &t2.0);
        assert_eq!(r[2].status, Status::Attached);
        assert_eq!(r[3].status, Status::Skipped("size budget used up"));
    }

    #[test]
    fn split_recovers_the_prompt_and_paths_and_ignores_lookalikes() {
        let t = Tmp::new("split");
        t.write("a.rs", b"x");
        t.write("d/b.rs", b"y");
        let (model, _) = expand("hi @a.rs @d/b.rs", &t.0);
        let (shown, paths) = split(&model);
        assert_eq!(shown, "hi @a.rs @d/b.rs");
        assert_eq!(paths, ["a.rs", "d/b.rs"]);
        assert_eq!(split("plain"), ("plain", vec![]));
        let fake = "talk about <attached_files> tags";
        assert_eq!(split(fake), (fake, vec![]));
        let half = "x\n\n<attached_files>\n<file path=\"a\">";
        assert_eq!(split(half), (half, vec![]), "not closed → left alone");
    }

    #[test]
    fn summary_names_every_outcome() {
        let r = vec![
            Attachment {
                path: "a.rs".into(),
                status: Status::Attached,
            },
            Attachment {
                path: "b.rs".into(),
                status: Status::Truncated,
            },
            Attachment {
                path: "c.bin".into(),
                status: Status::Skipped("binary"),
            },
        ];
        assert_eq!(
            summary(&r).unwrap(),
            "attached a.rs · b.rs (truncated) · c.bin (skipped: binary)"
        );
        assert_eq!(summary(&[]), None);
    }
}
