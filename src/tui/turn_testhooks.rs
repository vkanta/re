// Test-only entry points for the slash commands, so render tests can drive `/plan` and `/build` without
// going through the input box.

use crate::tui::App;
use crate::tui::turn::set_plan_mode;

/// `/plan <on|off>` — set the mode explicitly.
pub(crate) fn set(app: &mut App, on: bool) {
    set_plan_mode(app, on, false);
}

/// `/build` — leave plan mode.
pub(crate) fn build(app: &mut App) {
    set_plan_mode(app, false, false);
}
