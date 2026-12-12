//! Status bar (bottom line): turn phase text and the branch/activity layout.

use ratatui::style::{Color, Style};
use ratatui::text::Span;

use super::gauges::ellipsize;
use super::gauges::fit_hints;
use crate::tui::{Block, ToolStatus};

/// What the turn is doing right now, as far as the transcript shows.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Phase {
    /// The context is being summarized (blocks new turns).
    Compacting,
    /// A tool is running: its name and the argument preview.
    Tool(String, String),
    /// The model is producing its chain of thought.
    Thinking,
    /// The model is writing the answer.
    Writing,
    /// The request is out and nothing has come back yet.
    Waiting,
}

/// The phase of the running turn, or `None` when nothing is running. The newest block decides:
/// a running tool wins over what was streamed before it, and a turn whose newest block is the
/// user's prompt (or a finished tool) is waiting for the model.
pub(super) fn phase_of(generating: bool, compacting: bool, transcript: &[Block]) -> Option<Phase> {
    if compacting {
        return Some(Phase::Compacting);
    }
    if !generating {
        return None;
    }
    let running = transcript.iter().rev().find_map(|b| match b {
        Block::Tool {
            name,
            args_preview,
            status: ToolStatus::Running,
            ..
        } => Some(Phase::Tool(name.clone(), args_preview.clone())),
        _ => None,
    });
    if running.is_some() {
        return running;
    }
    Some(match transcript.last() {
        Some(Block::Thinking { .. }) => Phase::Thinking,
        Some(Block::Assistant { .. }) => Phase::Writing,
        _ => Phase::Waiting,
    })
}

/// The words for a phase.
pub(super) fn phase_text(p: &Phase) -> String {
    match p {
        Phase::Compacting => "compacting context…".to_string(),
        Phase::Tool(name, preview) => {
            format!("{} {} …", name, crate::tui::toollabel::label(name, preview, 30))
        }
        Phase::Thinking => "thinking…".to_string(),
        Phase::Writing => "writing…".to_string(),
        Phase::Waiting => "waiting for the model…".to_string(),
    }
}

/// The branch as it is shown: shortened to `max` cells, never fewer than [`MIN_BRANCH`].
const MIN_BRANCH: usize = 8;

/// Cells the left side of the status bar keeps before the right-hand message is sized: enough
/// for `enter send · F1 help`, or the tool that is running.
const LEFT_FLOOR: usize = 24;

/// One status bar of `width` cells: `left  ·  right   branch`. The branch is placed first, at the
/// far right, and keeps at least [`MIN_BRANCH`] cells (a long name is cut with `…`, never
/// dropped). The rest is fitted into what remains: the right-hand message wins space over the
/// left side, and the idle hints lose their lowest-priority entries first. While a turn runs
/// `activity` is the left side and the hints are not shown.
pub(super) fn status_line(
    activity: Option<&str>,
    hints: &[(&str, u8)],
    right: &str,
    right_style: Style,
    branch: &str,
    width: usize,
) -> Vec<Span<'static>> {
    // The branch gets its cells first: " ⎇ name", at most a third of the bar, at least MIN_BRANCH.
    let branch_name = if branch.is_empty() {
        String::new()
    } else {
        let cap = (width / 3).max(MIN_BRANCH).min(width.saturating_sub(2));
        ellipsize(branch, cap)
    };
    let branch_w = if branch_name.is_empty() {
        0
    } else {
        branch_name.chars().count() + 3
    };
    let body = width.saturating_sub(branch_w);
    // The left side (hints, or what the turn is doing) keeps a floor of cells before the
    // right-hand message is sized, so a long model name or status never squeezes it out; the
    // message gets the rest and is cut with `…`.
    let floor = LEFT_FLOOR.min(body * 3 / 5);
    let right_full = right.chars().count();
    let room = body.saturating_sub(right_full + 2).max(floor);
    let left = match activity {
        Some(a) => ellipsize(a, room),
        None => fit_hints(hints, room),
    };
    let right = ellipsize(right, body.saturating_sub(left.chars().count() + 2));
    let gap = body.saturating_sub(left.chars().count() + right.chars().count());
    let mut spans = vec![
        Span::styled(left, Style::default().fg(Color::DarkGray)),
        Span::raw(" ".repeat(gap)),
        Span::styled(right, right_style),
    ];
    if branch_w > 0 {
        spans.push(Span::styled(" ⎇ ", Style::default().fg(Color::DarkGray)));
        spans.push(Span::styled(branch_name, Style::default().fg(Color::Cyan)));
    }
    spans
}


#[cfg(test)]
mod tests {
    use super::super::testkit::tool;
    use super::*;

    const LONG_BRANCH: &str = "feature/IMT-978-update-window-remote-zone";
    const IDLE: &[(&str, u8)] = &[
        ("enter send", 0),
        ("F1 help", 1),
        ("tab complete", 3),
        ("↑ history", 4),
        ("ctrl+l models", 5),
        ("ctrl+o sessions", 6),
        ("ctrl+s settings", 7),
    ];

    fn spans_text(spans: Vec<Span<'static>>) -> String {
        spans.iter().map(|s| s.content.as_ref()).collect()
    }

    fn bar(activity: Option<&str>, right: &str, branch: &str, w: usize) -> String {
        spans_text(status_line(
            activity,
            IDLE,
            right,
            Style::default(),
            branch,
            w,
        ))
    }

    #[test]
    fn the_branch_is_always_visible() {
        for w in [20usize, 24, 30, 40, 60, 80, 120, 200] {
            for branch in ["main", LONG_BRANCH] {
                for right in ["ok", "claude-sonnet-5.5 [gh] · dark", &"x".repeat(150)] {
                    for activity in [
                        None,
                        Some("⠹ edit src/tui/render.rs …"),
                        Some("⠹ waiting for the model…"),
                    ] {
                        let t = bar(activity, right, branch, w);
                        assert!(
                            t.contains('⎇'),
                            "width {w} {branch:?} {right:?} {activity:?}: {t:?}"
                        );
                        let shown: String = t.split('⎇').nth(1).unwrap().trim().to_string();
                        assert!(
                            shown.chars().count() >= MIN_BRANCH.min(branch.chars().count()),
                            "width {w}: only {shown:?} of {branch:?} in {t:?}"
                        );
                        assert!(t.chars().count() <= w, "width {w}: overflows: {t:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn the_branch_sits_at_the_far_right_whole_or_cut() {
        let t = bar(None, "ok", "main", 80);
        assert!(t.ends_with("⎇ main"), "{t:?}");
        assert_eq!(t.chars().count(), 80, "the bar keeps its width: {t:?}");
        assert!(t.starts_with("enter send"), "{t:?}");

        let cut = bar(None, "ok", LONG_BRANCH, 60);
        assert!(cut.contains('…') && cut.contains("feature/"), "{cut:?}");
        let whole = bar(None, "ok", LONG_BRANCH, 200);
        assert!(whole.ends_with(LONG_BRANCH), "{whole:?}");
    }

    #[test]
    fn no_branch_means_no_marker() {
        let t = bar(None, "ok", "", 40);
        assert!(!t.contains('⎇'), "{t:?}");
        assert_eq!(t.chars().count(), 40);
    }

    #[test]
    fn narrow_bars_drop_hints_before_the_branch() {
        let wide = bar(None, "ok", "main", 120);
        for h in ["enter send", "F1 help", "ctrl+s settings"] {
            assert!(wide.contains(h), "{h}: {wide:?}");
        }
        let narrow = bar(None, "ok", "main", 44);
        assert!(narrow.contains("enter send"), "{narrow:?}");
        assert!(!narrow.contains("ctrl+s settings"), "{narrow:?}");
        assert!(narrow.ends_with("⎇ main"), "{narrow:?}");
    }

    #[test]
    fn a_long_message_does_not_squeeze_out_the_left_side() {
        let msg = "claude-sonnet-5.5 [gh] · dark";
        for w in [60usize, 70, 80, 100] {
            let idle = bar(None, msg, "feat/IMT-1181-release-notes", w);
            assert!(idle.contains("enter send · F1 help"), "width {w}: {idle:?}");
            assert!(idle.contains('⎇'), "width {w}: {idle:?}");
            let run = bar(
                Some("⠹ edit src/tui/render.rs …"),
                "412 tok/s · esc cancel · ctrl+q quit",
                "feat/IMT-1181-release-notes",
                w,
            );
            assert!(run.contains("⠹ edit src/tui"), "width {w}: {run:?}");
            assert!(run.chars().count() <= w, "width {w}: {run:?}");
        }
    }

    #[test]
    fn a_running_turn_shows_the_activity_and_keeps_the_branch() {
        let t = bar(
            Some("⠹ edit src/tui/render.rs …"),
            "esc cancel · ctrl+q quit",
            "main",
            80,
        );
        assert!(t.starts_with("⠹ edit src/tui/render.rs"), "{t:?}");
        assert!(t.contains("esc cancel"), "{t:?}");
        assert!(
            !t.contains("F1 help"),
            "hints are not shown while running: {t:?}"
        );
        assert!(t.ends_with("⎇ main"), "{t:?}");

        let tight = bar(
            Some("⠹ edit src/tui/render.rs …"),
            "esc cancel · ctrl+q quit",
            "main",
            40,
        );
        assert!(
            tight.contains("esc cancel") && tight.ends_with("⎇ main"),
            "{tight:?}"
        );
    }

    #[test]
    fn the_phase_follows_the_newest_block() {
        let user = Block::User("fix it".into());
        let thinking = Block::Thinking { text: "hm".into() };
        let writing = Block::Assistant { text: "ok".into() };

        assert_eq!(
            phase_of(false, false, std::slice::from_ref(&user)),
            None,
            "idle"
        );
        assert_eq!(phase_of(true, false, &[]), Some(Phase::Waiting));
        assert_eq!(
            phase_of(true, false, std::slice::from_ref(&user)),
            Some(Phase::Waiting)
        );
        assert_eq!(
            phase_of(true, false, &[user.clone(), thinking]),
            Some(Phase::Thinking)
        );
        assert_eq!(
            phase_of(true, false, &[user.clone(), writing]),
            Some(Phase::Writing)
        );
        assert_eq!(
            phase_of(
                true,
                false,
                &[
                    user.clone(),
                    tool("edit", "src/a.rs", ToolStatus::Running, None)
                ]
            ),
            Some(Phase::Tool("edit".into(), "src/a.rs".into()))
        );
        // A finished tool is no longer "running": the model is deciding what to do next.
        assert_eq!(
            phase_of(
                true,
                false,
                &[
                    user.clone(),
                    tool("edit", "src/a.rs", ToolStatus::Success, None)
                ]
            ),
            Some(Phase::Waiting)
        );
        // Compaction shows even though no turn runs, and wins over everything.
        assert_eq!(phase_of(false, true, &[]), Some(Phase::Compacting));
        assert_eq!(
            phase_of(
                true,
                true,
                &[tool("edit", "src/a.rs", ToolStatus::Running, None)]
            ),
            Some(Phase::Compacting)
        );
    }

    #[test]
    fn the_phase_has_words() {
        assert_eq!(phase_text(&Phase::Waiting), "waiting for the model…");
        assert_eq!(phase_text(&Phase::Thinking), "thinking…");
        assert_eq!(phase_text(&Phase::Writing), "writing…");
        assert_eq!(phase_text(&Phase::Compacting), "compacting context…");
        let t = phase_text(&Phase::Tool("edit".into(), "src/a.rs".into()));
        assert!(
            t.starts_with("edit ") && t.ends_with('…') && t.contains("a.rs"),
            "{t:?}"
        );
    }

    #[test]
    fn the_spinner_is_driven_by_the_clock() {
        use crate::tui::app::spinner_at;
        assert_eq!(spinner_at(0), spinner_at(99));
        assert_ne!(spinner_at(0), spinner_at(100));
        assert_eq!(spinner_at(0), spinner_at(1000), "ten frames, then around");
        let frames: std::collections::HashSet<_> =
            (0..10u128).map(|i| spinner_at(i * 100)).collect();
        assert_eq!(frames.len(), 10);
    }
}
