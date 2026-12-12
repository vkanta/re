//! Library surface of `re`: the modules the binary is built from, exposed so
//! integration tests (`tests/`) can drive them directly.

pub mod agent;
pub mod agents;
pub mod channel;
pub mod config;
pub mod copilot;
pub mod diff;
pub mod eval;
pub mod exec;
pub mod exec_prompt;
pub mod llmster;
pub mod lsp;
pub mod mcp;
pub mod mcp_serve;
pub mod openai;
pub mod project_notes;
pub mod provider;
pub mod session;
pub mod tools;
pub mod tui;
pub mod worker;

/// Lock a mutex, recovering from poisoning instead of panicking. `re` treats poisoned
/// locks as "the data was mid-update but is still usable" — every guarded structure
/// (LSP progress maps, the agent's LLM client) degrades gracefully rather than
/// corrupting invariants, so a panic elsewhere should not take down the whole app.
pub(crate) fn lock_unpoisoned<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}
