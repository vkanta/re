//! Pure gauge math for the title bar and sidebar meters: usage bar, context bar, token
//! formatting. All functions here are side-effect free and unit-tested in place.

use ratatui::text::Span;

use crate::tui::theme::Theme;
use crate::tui::App;

/// The usage bar cells: `bar_w` wide, `=` consumed, space remaining (clamped at full on
/// overage). Pure — unit-tested.
fn usage_bar_cells(used: u64, limit: u64, bar_w: usize) -> String {
    let frac = if limit == 0 { 0.0 } else { (used as f64 / limit as f64).clamp(0.0, 1.0) };
    let filled = (frac * bar_w as f64).round() as usize;
    (0..bar_w).map(|i| if i < filled { '=' } else { ' ' }).collect()
}

/// Short label in front of the usage figure (T.U = total usage).
const USAGE_LABEL: &str = "T.U:";

/// Title-bar usage text for `room` columns: `  T.U: 142 [=====     ] 300` when it fits, the
/// bare `  T.U: 142/300` when only that fits, nothing otherwise. Unlimited plans show `∞`.
/// Returns `(text, fraction used)`. Pure — unit-tested.
fn usage_text(q: &crate::copilot::Quota, room: usize) -> Option<(String, f64)> {
    if q.unlimited {
        let t = format!("  {USAGE_LABEL} ∞");
        return (t.chars().count() <= room).then_some((t, 0.0));
    }
    let frac = q.used as f64 / q.limit as f64;
    let (u, l) = (q.used.to_string(), q.limit.to_string());
    let bar_w = 13;
    let full = format!("  {USAGE_LABEL} {u} [{}] {l}", usage_bar_cells(q.used, q.limit, bar_w));
    if full.chars().count() <= room {
        return Some((full, frac));
    }
    let short = format!("  {USAGE_LABEL} {u}/{l}");
    (short.chars().count() <= room).then_some((short, frac))
}

/// Styled spans for [`usage_text`]: warning from 80 %, error from 95 %, muted when stale.
pub(super) fn usage_spans(q: &crate::copilot::Quota, stale: bool, room: usize, theme: &Theme) -> Vec<Span<'static>> {
    let Some((text, frac)) = usage_text(q, room) else { return Vec::new() };
    let color = if stale {
        theme.muted
    } else if frac >= 0.95 {
        theme.error
    } else if frac >= 0.80 {
        theme.warning
    } else {
        theme.accent
    };
    vec![Span::styled(text, theme.base().fg(color))]
}

/// Current context occupancy estimate for display: the last turn boundary's figure plus a
/// live approximation (streamed tokens) while a turn runs, so the marker moves.
pub(super) fn ctx_used(app: &App) -> u64 {
    if app.generating {
        app.context_tokens.saturating_add(app.tokens_this_turn)
    } else {
        app.context_tokens
    }
}

/// The meter cells: `bar_w` wide, `█` filled up to `frac`, `░` beyond, and a `│` threshold
/// marker at the `thr` column (clamped inside the bar). Pure — unit-tested.
pub(super) fn ctx_bar_cells(frac: f64, thr: f64, bar_w: usize) -> String {
    let filled = (frac.clamp(0.0, 1.0) * bar_w as f64).round() as usize;
    let marker = ((thr * bar_w as f64).round() as usize).clamp(1, bar_w.saturating_sub(1));
    (0..bar_w)
        .map(|i| {
            if i == marker {
                '│'
            } else if i < filled {
                '█'
            } else {
                '░'
            }
        })
        .collect()
}

/// Token counts for display: `950`, `3.2k`, `16k`.
pub(super) fn fmt_tokens(n: u64) -> String {
    if n < 1_000 {
        format!("{n}")
    } else if n < 10_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        format!("{:.0}k", n as f64 / 1_000.0)
    }
}

/// Color zone for the fill: error past 100%, warning within 15 points of the threshold,
/// accent otherwise.
pub(super) fn ctx_zone_color(frac: f64, thr: f64, theme: &Theme) -> ratatui::style::Color {
    if frac >= 1.0 {
        theme.error
    } else if frac >= thr - 0.15 {
        theme.warning
    } else {
        theme.accent
    }
}

/// Cut `s` to at most `max` chars, ending with `…` when shortened.
pub(super) fn ellipsize(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let keep = max.saturating_sub(1);
    let mut out: String = s.chars().take(keep).collect();
    if max > 0 {
        out.push('…');
    }
    out
}

/// Join hint segments `(text, priority)` with ` · ` so they fit in `max` cells: the segment with
/// the numerically highest priority is dropped first (ties: the later one), order is preserved.
pub(super) fn fit_hints(segs: &[(&str, u8)], max: usize) -> String {
    let mut keep: Vec<usize> = (0..segs.len()).collect();
    let width = |k: &[usize]| {
        k.iter().map(|&i| segs[i].0.chars().count()).sum::<usize>() + 3 * k.len().saturating_sub(1)
    };
    while width(&keep) > max && !keep.is_empty() {
        let worst = (0..keep.len())
            .max_by_key(|&j| (segs[keep[j]].1, j))
            .unwrap_or(0);
        keep.remove(worst);
    }
    keep.iter().map(|&i| segs[i].0).collect::<Vec<_>>().join(" · ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_hints_drops_lowest_priority_first_and_keeps_order() {
        let segs = [("enter send", 0), ("F1 help", 1), ("tab complete", 3), ("ctrl+l models", 5)];
        assert_eq!(fit_hints(&segs, 200), "enter send · F1 help · tab complete · ctrl+l models");
        assert_eq!(fit_hints(&segs, 40), "enter send · F1 help · tab complete");
        assert_eq!(fit_hints(&segs, 20), "enter send · F1 help");
        assert_eq!(fit_hints(&segs, 10), "enter send");
        assert_eq!(fit_hints(&segs, 3), "", "nothing fits: show nothing rather than clip");
    }

    #[test]
    fn ellipsize_handles_edges() {
        assert_eq!(ellipsize("abc", 3), "abc");
        assert_eq!(ellipsize("abcd", 3), "ab…");
        assert_eq!(ellipsize("abcd", 0), "");
        assert_eq!(ellipsize("éééé", 2), "é…");
    }

    #[test]
    fn ctx_bar_cells_fill_and_marker() {
        // Char-position helper ('│' is multi-byte; str::find would give byte offsets).
        let col = |s: &str, ch: char| s.chars().position(|c| c == ch);
        // 75% threshold on a 16-cell bar → marker at column 12.
        let cells = ctx_bar_cells(0.5, 0.75, 16);
        assert_eq!(cells.chars().count(), 16);
        assert_eq!(cells.matches('█').count(), 8); // 0.5 * 16
        assert_eq!(col(&cells, '│'), Some(12));
        let chars: Vec<char> = cells.chars().collect();
        assert_eq!(&chars[..8], &['█'; 8]);
        assert!(cells.contains('░'));

        // Empty and full extremes; >100% clamps to a full bar (marker still visible).
        let empty = ctx_bar_cells(0.0, 0.75, 16);
        assert_eq!(empty.matches('█').count(), 0);
        assert_eq!(col(&empty, '│'), Some(12));
        let full = ctx_bar_cells(1.4, 0.75, 16);
        assert_eq!(full.matches('█').count(), 15); // every cell but the marker
        assert_eq!(col(&full, '│'), Some(12));

        // Rounding: 0.53 * 16 = 8.48 → 8 filled; threshold markers stay inside the bar.
        assert_eq!(ctx_bar_cells(0.53, 0.75, 16).matches('█').count(), 8);
        assert_eq!(col(&ctx_bar_cells(0.5, 0.0, 16), '│'), Some(1)); // clamped low
        assert_eq!(col(&ctx_bar_cells(0.5, 1.0, 16), '│'), Some(15)); // clamped high
    }

    #[test]
    fn fmt_tokens_buckets() {
        assert_eq!(fmt_tokens(0), "0");
        assert_eq!(fmt_tokens(950), "950");
        assert_eq!(fmt_tokens(3_200), "3.2k");
        assert_eq!(fmt_tokens(16_384), "16k");
    }

    #[test]
    fn usage_bar_cells_scale_and_clamp() {
        assert_eq!(usage_bar_cells(0, 300, 10), "          ");
        assert_eq!(usage_bar_cells(150, 300, 10), "=====     ");
        assert_eq!(usage_bar_cells(300, 300, 10), "==========");
        assert_eq!(usage_bar_cells(450, 300, 10), "==========", "overage stays inside the bar");
        assert_eq!(usage_bar_cells(5, 0, 4), "    ", "no limit never divides by zero");
    }

    #[test]
    fn usage_text_adapts_to_the_room() {
        let q = crate::copilot::Quota { used: 142, limit: 300, unlimited: false };
        assert_eq!(usage_text(&q, 40).unwrap().0, "  T.U: 142 [======       ] 300");
        assert_eq!(usage_text(&q, 15).unwrap().0, "  T.U: 142/300");
        assert!(usage_text(&q, 8).is_none(), "too narrow: nothing rather than a clipped bar");
        let u = crate::copilot::Quota { used: 0, limit: 0, unlimited: true };
        assert_eq!(usage_text(&u, 40).unwrap().0, "  T.U: ∞");
    }

    #[test]
    fn usage_color_warns_then_errors_and_mutes_when_stale() {
        let theme = Theme::by_name("dark");
        let at = |used, stale| {
            let q = crate::copilot::Quota { used, limit: 100, unlimited: false };
            usage_spans(&q, stale, 40, &theme)[0].style.fg
        };
        assert_eq!(at(50, false), Some(theme.accent));
        assert_eq!(at(80, false), Some(theme.warning));
        assert_eq!(at(95, false), Some(theme.error));
        assert_eq!(at(95, true), Some(theme.muted));
    }

    #[test]
    fn ctx_zone_color_tracks_proximity() {
        let theme = Theme::by_name("dark");
        // 15 points below the threshold is still calm; within 15 points it warms up.
        assert_eq!(ctx_zone_color(0.50, 0.75, &theme), theme.accent);
        assert_eq!(ctx_zone_color(0.61, 0.75, &theme), theme.warning);
        assert_eq!(ctx_zone_color(0.80, 0.75, &theme), theme.warning);
        assert_eq!(ctx_zone_color(1.0, 0.75, &theme), theme.error);
    }
}
