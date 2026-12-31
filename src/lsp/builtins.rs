//! Built-in language → command table and server resolution for file paths.

use std::path::Path;

use crate::config::LspConfig;

pub struct LangServer {
    pub name: &'static str,
    pub extensions: &'static [&'static str],
    pub command: &'static str,
    pub args: &'static [&'static str],
}

const BUILTINS: &[LangServer] = &[
    LangServer {
        name: "rust-analyzer",
        extensions: &["rs"],
        command: "rust-analyzer",
        args: &[],
    },
    // First for `.py` when installed (../py-analyzer): diagnostics-only, but disk is its source
    // of truth — it re-reads files on save/watch/external-change and republishes without being
    // told, so its counts never go stale behind an edit made by a tool. pyright/pylsp follow as
    // the full type-checking fallbacks; a config override for `py` wins over all three.
    LangServer {
        name: "py-analyzer",
        extensions: &["py"],
        command: "py-analyzer",
        args: &[],
    },
    LangServer {
        name: "pyright",
        extensions: &["py", "pyi"],
        command: "pyright-langserver",
        args: &["--stdio"],
    },
    // TypeScript 7 is native and has no tsserver; its own `tsc` is the language server. It is
    // tried first. A `tsc` that predates `--lsp` (TypeScript 5) exits at once, the start fails
    // and the next candidate is used.
    LangServer {
        name: "tsc-lsp",
        extensions: &["ts", "tsx", "js", "jsx", "mjs", "cjs"],
        command: "tsc",
        args: &["--lsp", "--stdio"],
    },
    LangServer {
        name: "typescript-language-server",
        extensions: &["ts", "tsx", "js", "jsx", "mjs", "cjs"],
        command: "typescript-language-server",
        args: &["--stdio"],
    },
    LangServer {
        name: "pylsp",
        extensions: &["py"],
        command: "pylsp",
        args: &[],
    },
    // First for `.go` when installed (../go-analyzer): diagnostics-only, but disk is its source
    // of truth — it re-reads files on save/watch/external-change and republishes without being
    // told, so its counts never go stale behind an edit made by a tool. gopls follows as the
    // full-featured fallback; a config override for `go` wins over both.
    LangServer {
        name: "go-analyzer",
        extensions: &["go"],
        command: "go-analyzer",
        args: &[],
    },
    LangServer {
        name: "gopls",
        extensions: &["go"],
        command: "gopls",
        args: &[],
    },
    // vscode-langservers-extracted ships these two.
    LangServer {
        name: "vscode-css-language-server",
        extensions: &["css", "scss", "less"],
        command: "vscode-css-language-server",
        args: &["--stdio"],
    },
    LangServer {
        name: "vscode-html-language-server",
        extensions: &["html", "htm"],
        command: "vscode-html-language-server",
        args: &["--stdio"],
    },
    // Eclipse JDT LS: the de-facto Java server. It is a launcher script (often `jdtls`) that
    // needs a JDK on `$PATH`; when absent its start fails and the sidebar says why.
    LangServer {
        name: "jdtls",
        extensions: &["java"],
        command: "jdtls",
        args: &[],
    },
];

/// A resolved server candidate: what to spawn, and under which name it is tracked.
#[derive(Clone)]
pub(crate) struct LangSpec {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
}

/// The LSP `languageId` for a file extension. Servers key their behaviour on it: the
/// TypeScript server wants `typescript`/`typescriptreact`, not the extension. An extension
/// without an entry is sent as is.
pub(crate) fn language_id(ext: &str) -> &str {
    match ext {
        "rs" => "rust",
        "py" | "pyi" => "python",
        "ts" => "typescript",
        "tsx" => "typescriptreact",
        "js" | "mjs" | "cjs" => "javascript",
        "jsx" => "javascriptreact",
        "htm" => "html",
        "go" => "go",
        "java" => "java",
        other => other,
    }
}

/// All server candidates for a path, best first: the config override (if any), then every
/// built-in matching the extension. `.py` has two (pyright, pylsp) so a machine with only
/// one of them still gets diagnostics — the old single-match table silently did nothing
/// when pyright was absent.
pub(crate) fn candidates_for(path: &Path, cfg: &LspConfig) -> Vec<LangSpec> {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(cmd) = cfg.commands.get(ext) {
        out.push(LangSpec {
            name: format!("{ext}-lsp"),
            command: cmd.command.clone(),
            args: cmd.args.clone(),
        });
    }
    for b in BUILTINS.iter().filter(|s| s.extensions.contains(&ext)) {
        out.push(LangSpec {
            name: b.name.to_string(),
            command: b.command.to_string(),
            args: b.args.iter().map(|s| s.to_string()).collect(),
        });
    }
    out
}

/// Resolve the language server for a file path, preferring config overrides over built-ins.
pub(crate) fn resolve_server(path: &Path, cfg: &LspConfig) -> Option<LangSpec> {
    candidates_for(path, cfg).into_iter().next()
}

/// True when `cmd` resolves to a file on `$PATH` (same rule the LSP integration tests use).
pub fn binary_on_path(cmd: &str) -> bool {
    let Some(paths) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&paths).any(|dir| dir.join(cmd).is_file())
}
