//! Confined workers: a child `re exec` under zwinger, in its own git worktree, reaching the
//! model only through the parent over its stdin and stdout (`host`).

pub mod cli;
pub mod host;
pub mod meter;
pub mod profile;
pub mod run;
pub mod shape;
pub mod worktree;
