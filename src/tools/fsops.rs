//! The file tools' implementations (search/read/write/edit), run on the blocking pool.

use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};
use regex::Regex;
use serde_json::Value;

use super::edit_anchor;
use super::{SEARCH_MAX_RESULTS_CAP, cap, resolve};
use crate::diff;

const READ_FILE_CAP_BYTES: u64 = 1_000_000; // skip files larger than ~1 MB in search

pub(super) fn arg_str<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .with_context(|| format!("missing or non-string argument `{key}`"))
}

fn rel(root: &Path, p: &Path) -> String {
    p.strip_prefix(root)
        .map(|x| x.display().to_string())
        .unwrap_or_else(|_| p.display().to_string())
}

pub(super) fn do_search(root: &Path, args: &Value) -> Result<(String, Option<String>)> {
    let pattern = arg_str(args, "pattern")?;
    let re = Regex::new(pattern).with_context(|| format!("invalid regex `{pattern}`"))?;
    let path = args.get("path").and_then(Value::as_str);
    let glob = args.get("glob").and_then(Value::as_str);
    let max_results = ((args
        .get("max_results")
        .and_then(Value::as_u64)
        .unwrap_or(200)) as usize)
        .min(SEARCH_MAX_RESULTS_CAP);

    let base = match path {
        Some(p) => resolve(root, p),
        None => root.to_path_buf(),
    };
    if !base.exists() {
        bail!("search path does not exist: {}", base.display());
    }
    let filter = glob_filter(glob)?;

    let mut out = String::new();
    let (mut shown, mut total) = (0usize, 0usize);
    for entry in ignore::WalkBuilder::new(&base).build() {
        let Ok(entry) = entry else { continue };
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let p = entry.path();
        if let Some(f) = &filter {
            if !f.is_match(p) {
                continue;
            }
        }
        let Ok(meta) = entry.metadata() else { continue };
        if search_skips(p, meta.len()) {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(p) else {
            continue;
        }; // non-utf8 → skip
        if content.get(..8192).is_some_and(|h| h.contains('\0')) {
            continue; // binary
        }
        for (i, line) in content.lines().enumerate() {
            if re.is_match(line) {
                total += 1;
                if shown < max_results {
                    let rel = p.strip_prefix(root).unwrap_or(p);
                    let t: String = line.chars().take(300).collect();
                    out.push_str(&format!("{}:{}:{}\n", rel.display(), i + 1, t));
                    shown += 1;
                }
            }
        }
    }
    if total == 0 {
        out = format!("no matches for `{pattern}`");
    } else if total > shown {
        out.push_str(&format!(
            "… [{} more matches not shown — narrow the pattern or path]",
            total - shown
        ));
    }
    Ok((out, None))
}

/// Compile the optional `glob` argument into a matcher.
fn glob_filter(glob: Option<&str>) -> Result<Option<globset::GlobSet>> {
    match glob {
        Some(g) => Ok(Some(
            globset::GlobSetBuilder::new()
                .add(globset::Glob::new(g).context("invalid glob")?)
                .build()
                .context("compiling glob")?,
        )),
        None => Ok(None),
    }
}

/// Skip oversized files and known-binary extensions (the content NUL check happens after read).
fn search_skips(p: &Path, len: u64) -> bool {
    if len > READ_FILE_CAP_BYTES {
        return true;
    }
    p.extension().is_some_and(|e| {
        [
            "png", "jpg", "jpeg", "gif", "pdf", "zip", "gz", "bin", "so", "dylib", "dll", "wasm",
        ]
        .contains(&e.to_str().unwrap_or_default())
    })
}

pub(super) fn do_read(root: &Path, args: &Value) -> Result<(String, Option<String>)> {
    let p = arg_str(args, "path")?;
    let start = args
        .get("start_line")
        .and_then(Value::as_u64)
        .unwrap_or(1)
        .max(1) as usize;
    let end = args.get("end_line").and_then(Value::as_u64);

    let path = resolve(root, p);
    let content = match std::fs::read_to_string(&path) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
            bail!("{} is not a text file", path.display());
        }
        Err(e) => return Err(anyhow!(e).context(format!("cannot read {}", path.display()))),
    };
    let head = &content[..content.len().min(8192)];
    if head.contains('\0') {
        bail!("{} is not a text file", path.display());
    }
    let lines: Vec<&str> = content.lines().collect();
    let n = lines.len();
    if n == 0 {
        return Ok(("(empty file)".into(), None));
    }
    let start = start.min(n);
    let end = end.map(|e| e as usize).unwrap_or(n).clamp(start, n);

    let mut out = String::new();
    for (idx, line) in lines.iter().enumerate().take(end).skip(start - 1) {
        let t: String = line.chars().take(500).collect();
        out.push_str(&format!("{:>6}  {}\n", idx + 1, t));
    }
    if end < n {
        out.push_str(&format!("… [showing lines {}-{} of {}]", start, end, n));
    }
    Ok((cap(&out), None))
}

pub(super) fn do_write(root: &Path, args: &Value) -> Result<(String, Option<String>)> {
    let p = arg_str(args, "path")?;
    let content = arg_str(args, "content")?;
    let path = resolve(root, p);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    let old = match std::fs::read_to_string(&path) {
        Ok(o) => Some(o),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(anyhow!("reading {}: {e}", path.display())),
    };
    std::fs::write(&path, content.as_bytes())
        .with_context(|| format!("writing {}", path.display()))?;

    let diff_text = old.as_ref().map(|o| diff::unified_diff(o, content));
    let (add, del) = match &old {
        Some(o) => diff::diff_stats(o, content),
        None => (content.lines().count(), 0),
    };
    let verb = if old.is_some() { "rewrote" } else { "created" };
    Ok((
        format!("{verb} {} (+{} −{})", rel(root, &path), add, del),
        diff_text.filter(|d| !d.is_empty()),
    ))
}

pub(super) fn do_edit(root: &Path, args: &Value) -> Result<(String, Option<String>)> {
    let p = arg_str(args, "path")?;
    let old_string = arg_str(args, "old_string")?;
    let new_string = arg_str(args, "new_string")?;
    let replace_all = args
        .get("replace_all")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let near_line = args.get("near_line").and_then(Value::as_u64).map(|n| n as usize);

    if old_string.is_empty() {
        bail!("old_string is empty");
    }
    if old_string == new_string {
        bail!("old_string and new_string are identical — nothing to do");
    }

    let path = resolve(root, p);
    let content = std::fs::read_to_string(&path)
        .with_context(|| format!("cannot read {} (does it exist?)", path.display()))?;

    // Which occurrence goes, and whether it matched exactly — see `edit_anchor` for the rules.
    let found = edit_anchor::plan(&content, old_string, near_line, replace_all)?;

    let new_content = match &found {
        edit_anchor::Plan::All(_) => content.replace(old_string, new_string),
        edit_anchor::Plan::One { start, end, .. } => format!(
            "{}{}{}",
            &content[..*start],
            new_string,
            &content[*end..]
        ),
    };

    std::fs::write(&path, new_content.as_bytes())
        .with_context(|| format!("writing {}", path.display()))?;
    let d = diff::unified_diff(&content, &new_content);
    let (add, del) = diff::diff_stats(&content, &new_content);
    let mut out = format!("edited {} (+{} −{})", rel(root, &path), add, del);
    // Say when the match was not the literal text: an edit that landed on a different line than the
    // one asked for, or only after whitespace was ignored, is worth stating rather than hiding.
    if let edit_anchor::Plan::One { line, loose, .. } = &found {
        let (line, loose) = (*line, *loose);
        let mut notes = Vec::new();
        if loose {
            notes.push("matched ignoring whitespace differences".to_string());
        }
        if let Some(want) = near_line.filter(|w| *w != line) {
            notes.push(format!("nearest match to line {want} was line {line}"));
        }
        if !notes.is_empty() {
            out.push_str(&format!("\n({})", notes.join("; ")));
        }
    }
    Ok((out, Some(d)))
}
