//! The interactive terminal UI: app state, startup, event loop and key handling.
//!
//! One module per area: `app` (state types + the App struct), `run` (startup + event loop),
//! `keys` (main-view input), `events` (agent events → transcript), `turn` (sending/queueing
//! turns), `sessions`, `auth` (Copilot login/quota), `models` (picker, context budget,
//! compaction) and `settings`; the pure helpers (`complete`, `editor`, `format`, `histsearch`,
//! `history`, `mention`, `queue`, `replay`, `scroll`, `suggest`, `toollabel`, `wrap`) and the
//! renderer (`render/`, `theme`) sit alongside.

mod app;
mod auth;
mod complete;
mod editor;
mod events;
mod format;
mod history;
mod histsearch;
mod keys;
mod mention;
mod mermaid;
mod mesh;
mod models;
mod queue;
mod render;
mod replay;
mod run;
mod scroll;
mod sessions;
mod settings;
mod suggest;
pub mod theme;
mod toollabel;
#[cfg(test)]
pub(crate) mod turn_testhooks;

mod turn;
mod wrap;

// The surface `render/` and the binary use; everything else stays module-private.
pub use app::{
    App, Block, DiffState, HistSearchState, LoginState, ModelState, MsgKind, PromptEditState,
    Rendered, SessionState, SettingsState, ToolStatus, View, WaitingLogin, block_fingerprint,
};
pub use editor::Editor;
pub use run::run_app;
pub use settings::{PROMPT_ROW, SETTINGS_FIELDS, SETTINGS_HINTS, SETTINGS_SECTIONS};

pub(crate) use app::{current_branch, spinner_glyph};
pub(crate) use keys::ghost_text;
pub(crate) use models::{context_budget, gh_context_window};
