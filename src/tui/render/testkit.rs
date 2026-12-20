//! Small helpers shared by more than one per-module test suite (the suites themselves live
//! next to the code they exercise).

#![cfg(test)]

use std::sync::Arc;

use ratatui::buffer::Buffer;

use crate::agent::{Agent, AgentEvent};
use crate::config::Config;
use crate::openai::LlmClient;
use crate::tools::Registry;
use crate::tui::{App, Block, ToolStatus};

/// One buffer row as trimmed text.
pub(super) fn row_text(buf: &Buffer, y: u16, w: u16) -> String {
    (0..w)
        .map(|x| buf[(x, y)].symbol().to_string())
        .collect::<String>()
        .trim_end()
        .to_string()
}

/// A tool block with canned output, for the block/status renderers.
pub(super) fn tool(
    name: &str,
    args: &str,
    status: ToolStatus,
    stats: Option<(usize, usize)>,
) -> Block {
    Block::Tool {
        name: name.into(),
        args_preview: args.into(),
        summary: "42 lines".into(),
        status,
        diff: None,
        diff_stats: stats,
        output: "line1\nline2\nline3".into(),
    }
}

/// An `App` wired just enough to draw: no server, no LSP, an empty model list. Everything the main
/// view reads is set by hand afterwards (transcript, `generating`, scroll state).
pub(crate) fn app_with(blocks: Vec<Block>, generating: bool) -> App {
    let root = std::env::temp_dir();
    let cfg = Config::default();
    let agent = Arc::new(Agent::new(
        LlmClient::new("http://127.0.0.1:1", ""),
        Arc::new(Registry::new(root.clone(), &[])),
    ));
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<AgentEvent>();
    let mut app = App::from_startup(
        cfg,
        std::env::temp_dir().join("re-bench-config.toml"),
        root,
        crate::tui::app::Boot {
            models: Vec::new(),
            active_model: Some("bench".into()),
            copilot_ctx: None,
            copilot_github_api: None,
            mcp_status: Vec::new(),
            builtin_tools: Vec::new(),
            unknown_tools: Vec::new(),
            sessions_store: None,
            resumed_session: None,
            resumed_msgs: None,
            reasoning_effort: None,
            agent,
            agent_tx: tx,
            lsp: None,
        },
    );
    app.transcript = blocks;
    app.generating = generating;
    app.at_bottom = true;
    app
}

/// A transcript of `n` blocks with the shapes a real session produces: user prompts, long assistant
/// answers, tool rows and folded thinking. Length is what the per-frame cost scales with.
pub(super) fn long_transcript(n: usize) -> Vec<Block> {
    (0..n)
        .map(|i| match i % 4 {
            0 => Block::User(format!("question number {i} about the workspace")),
            1 => Block::Assistant {
                text: format!(
                    "Answer {i}: {}\n{}",
                    "a fairly long paragraph that wraps across several terminal rows ".repeat(3),
                    "and continues on a second paragraph so the block is genuinely multi-line."
                        .repeat(2)
                ),
            },
            2 => tool(
                "read",
                &format!("src/file{i}.rs"),
                crate::tui::ToolStatus::Success,
                Some((10, 2)),
            ),
            _ => Block::Thinking {
                text: format!(
                    "reasoning step {i}: {}",
                    "consider the options and ".repeat(20)
                ),
            },
        })
        .collect()
}
