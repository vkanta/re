//! Small helpers shared by more than one per-module test suite (the suites themselves live
//! next to the code they exercise).

#![cfg(test)]

use ratatui::buffer::Buffer;

use crate::tui::{Block, ToolStatus};

/// One buffer row as trimmed text.
pub(super) fn row_text(buf: &Buffer, y: u16, w: u16) -> String {
    (0..w).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>().trim_end().to_string()
}

/// A tool block with canned output, for the block/status renderers.
pub(super) fn tool(name: &str, args: &str, status: ToolStatus, stats: Option<(usize, usize)>) -> Block {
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
