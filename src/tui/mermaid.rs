//! Native rendering of Mermaid diagram fences in assistant messages.
//!
//! When the model wraps a diagram in a ```mermaid fence, `format::render` hands the buffered source
//! here and shows the result as terminal text instead of raw syntax — laid out by `merman`, a pure
//! Rust headless Mermaid implementation (no browser, no subprocess). Rendering is best-effort:
//! anything merman cannot parse or lay out returns [`None`] and the caller keeps showing the raw
//! fence body, so a broken diagram never hides what the model wrote.
//!
//! Output is width-capped to the transcript pane: `Paragraph` wraps every line at the pane edge,
//! and a wrapped box-drawing diagram is unreadable — better to lay it out narrower up front.
//! Results are cached per thread keyed by (width, source): blocks re-render on scroll-back, theme
//! changes and resize, and layout work should happen once per distinct diagram, not once per frame.

use std::cell::RefCell;
use std::collections::HashMap;

use merman::Renderer;
use merman::ascii::AsciiViewportPolicy;

/// Pane width at which we give up on a diagram entirely (indent + border need room).
const MIN_PANE_WIDTH: u16 = 24;
/// Fallback layout width when the pane width is not known yet (first frame, evicted-block re-render).
const DEFAULT_WIDTH: usize = 100;
/// Cached diagrams before the cache is cleared wholesale. Diagrams are small and re-layout is
/// cheaper than an LRU; a long session simply pays one extra layout after each clear.
const MAX_CACHED: usize = 64;

/// Rendered diagram lines for one (layout width, source) pair; `None` = merman rejected it.
type DiagramCache = HashMap<(usize, String), Option<Vec<String>>>;

thread_local! {
    /// Long-lived engine defaults (parser caches, resource policies). One per thread: the TUI draws
    /// on a single thread and tests draw in parallel, so nothing is shared across threads anyway.
    static RENDERER: Renderer = Renderer::new();
    /// Failures are cached too so an unrenderable fence is not re-parsed on every frame it stays
    /// on screen.
    static CACHE: RefCell<DiagramCache> = RefCell::new(HashMap::new());
}

/// Render one Mermaid source into terminal lines that fit a `pane_width`-cell transcript column.
/// Returns `None` when merman cannot render the input — the caller then shows the raw source.
pub fn render(source: &str, pane_width: u16) -> Option<Vec<String>> {
    // Two cells of indent are added by the caller; keep a cell in hand for safety.
    let width = if pane_width >= MIN_PANE_WIDTH {
        pane_width as usize - 4
    } else if pane_width == 0 {
        DEFAULT_WIDTH // width not measured yet (very first frame)
    } else {
        return None; // too narrow to draw anything readable
    };
    CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        let key = (width, source.to_string());
        if let Some(hit) = cache.get(&key) {
            return hit.clone();
        }
        let rendered = render_uncached(source, width);
        if cache.len() >= MAX_CACHED {
            cache.clear();
        }
        cache.insert(key, rendered.clone());
        rendered
    })
}

/// One merman layout pass: bounded defaults, viewport capped to `width` cells.
fn render_uncached(source: &str, width: usize) -> Option<Vec<String>> {
    RENDERER.with(|renderer| {
        let mut request = renderer.default_ascii_request();
        request.viewport = AsciiViewportPolicy::with_max_width(width);
        let output = renderer
            .render_ascii_with(source, request, Default::default())
            .ok()?;
        let text = output.as_text().to_string();
        if text.trim().is_empty() {
            return None; // nothing drawn: treat as a failure and show the source instead
        }
        Some(text.lines().map(str::to_string).collect())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_flowchart_renders_to_multiple_lines() {
        let lines = render("flowchart TD\n  A[Start] --> B{Done?}", 100).unwrap();
        assert!(lines.len() >= 3, "expected a real diagram, got {lines:?}");
        assert!(
            !lines.iter().any(|l| l.contains("-->")),
            "arrows should be drawn, not shown as source"
        );
    }

    #[test]
    fn garbage_returns_none_so_the_raw_fence_shows() {
        assert!(render("flowchart TD\n  this is not mermaid <<<", 100).is_none());
    }

    #[test]
    fn a_narrow_pane_falls_back_instead_of_wrapping() {
        assert!(render("flowchart TD\n  A[Start] --> B[Done]", 20).is_none());
    }

    #[test]
    fn repeated_renders_hit_the_cache_with_identical_output() {
        let src = "sequenceDiagram\n  Alice->>Bob: hi\n  Bob-->>Alice: ok";
        let first = render(src, 100).unwrap();
        let again = render(src, 100).unwrap();
        assert_eq!(first, again);
    }
}
