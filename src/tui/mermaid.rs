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

/// The classic Bob→Alice exchange expressed in every diagram family this build compiles
/// (`all-diagrams` + `ascii`). Two views on the same table: a silent guard that every family
/// still renders — it fails loudly if a merman upgrade or a feature change breaks one — and an
/// ignored gallery printer to eyeball the layouts:
///
/// ```sh
/// cargo test --lib tui::mermaid::gallery -- --ignored --nocapture
/// ```
#[cfg(test)]
mod gallery {
    const SAMPLES: &[(&str, &str)] = &[
        (
            "flowchart",
            "flowchart LR\n  Bob((Bob)) -->|hello| Alice((Alice))",
        ),
        (
            "sequence",
            "sequenceDiagram\n  Bob->>Alice: hello\n  Alice-->>Bob: hi!",
        ),
        ("zenuml", "zenuml\nBob->Alice: hello()\nAlice-->Bob: hi()"),
        (
            "class",
            "classDiagram\n  Bob \"1\" --> \"*\" Alice : messages",
        ),
        (
            "state",
            "stateDiagram-v2\n  [*] --> Bob\n  Bob --> Alice : hello\n  Alice --> [*]",
        ),
        (
            "er",
            "erDiagram\n  BOB ||--o{ NOTE : writes\n  NOTE }o--|| ALICE : for",
        ),
        (
            "gantt",
            "gantt\n  dateFormat YYYY-MM-DD\n  section Chat\n  Bob greets :b, 2024-01-01, 1d\n  Alice replies :a, after b, 1d",
        ),
        (
            "pie",
            "pie title Talking time\n  \"Bob\" : 60\n  \"Alice\" : 40",
        ),
        (
            "journey",
            "journey\n  title First contact\n  section Greeting\n    Bob says hello: 5: Bob\n    Alice replies: 3: Alice",
        ),
        (
            "gitgraph",
            "gitGraph\n  commit id: \"bob: hello\"\n  branch reply\n  checkout reply\n  commit id: \"alice: hi\"",
        ),
        (
            "mindmap",
            "mindmap\n    root((Bob))\n      Alice\n        hello",
        ),
        (
            "quadrantchart",
            "quadrantChart\n  title Chat energy\n  x-axis Quiet --> Loud\n  y-axis Slow --> Fast\n  \"Bob\": [0.8, 0.7]\n  \"Alice\": [0.2, 0.3]",
        ),
        (
            "xychart",
            "xychart-beta\n  title \"Messages\"\n  x-axis [mon, tue]\n  y-axis \"count\" 0 --> 5\n  line [3, 4]\n  line [4, 1]",
        ),
        (
            "block",
            "block-beta\ncolumns 2\nBob[\"Bob sends\"] Alice[\"Alice receives\"]\nBob --> Alice",
        ),
        (
            "packet",
            "packet-beta\n  title \"hello\"\n  0-15: \"from Bob\"\n  16-31: \"to Alice\"",
        ),
        ("sankey", "sankey-beta\n\nBob,Alice,10\nAlice,Bob,4"),
        (
            "timeline",
            "timeline\n  title First contact\n  2024 : Bob greets Alice\n  2025 : Alice replies",
        ),
        (
            "requirement",
            "requirementDiagram\n  requirement bobToAlice {\n    id: 1\n    text: Bob messages Alice\n    risk: low\n    verifymethod: test\n  }\n  element aliceSys {\n    type: software\n  }",
        ),
        (
            "c4",
            "C4Context\n  Person(bob, \"Bob\")\n  Person(alice, \"Alice\")\n  Rel(bob, alice, \"sends hello to\")",
        ),
        (
            "architecture",
            "architecture-beta\n  service bob[Bob]\n  service alice[Alice]\n  bob:R --> L:alice",
        ),
        (
            "agentflow",
            "agentflow-beta LR\n    flow Chat[Conversation]\n        A[Bob asks]@{shape: input}\n        B[Alice replies]@{shape: tool}\n        A -->|hello| B\n    end",
        ),
        (
            "eventmodeling",
            "eventmodeling\ntf 01 ui ChatWindow\ntf 02 cmd Bob.SendMessage ->> 01 { to: Alice }\ntf 03 evt Alice.Receives",
        ),
        (
            "ishikawa",
            "ishikawa-beta\n  Alice never replies\n    Message lost in transit\n    Bob typed lowercase hi",
        ),
        (
            "kanban",
            "kanban\n  bobCol[Todo]\n    hello[Bob: say hello]@{ assigned: Bob, priority: High }\n  aliceCol[Done]\n    reply[Alice: replied]@{ assigned: Alice }",
        ),
        (
            "cynefin",
            "cynefin-beta\n  clear\n    \"Bob says hi\"\n  complex\n    \"Alice replies\"\n  clear --> complex : \"probe\"",
        ),
        (
            "radar",
            "radar-beta\n    axis t[\"Time\"], q[\"Quality\"]\n    curve bob[\"Bob\"]{80, 60}\n    curve alice[\"Alice\"]{40, 90}",
        ),
        (
            "railroad",
            "railroad-beta\ntitle \"Greeting\"\nGreeting = sequence(terminal(\"Bob\"), terminal(\"->\"), terminal(\"Alice\")) ;",
        ),
        (
            "swimlane",
            "swimlane-beta LR\nsubgraph Bob\n  Send[Send hello]\nend\nsubgraph Alice\n  Reply[Reply hi]\nend\nSend --> Reply",
        ),
        (
            "treeView",
            "treeView-beta\n    chat/\n        from-bob.txt ## hello\n        from-alice.txt ## hi",
        ),
        (
            "treemap",
            "treemap-beta\n\"Messages\"\n    \"Bob to Alice\": 12\n    \"Alice to Bob\": 5",
        ),
        (
            "usecase",
            "usecase-beta\nactor Bob(\"Bob\")\nHello[\"say hello to Alice\"]\nBob --> Hello",
        ),
        (
            "venn",
            "venn-beta\nset A[\"Bob\"]:20\nset B[\"Alice\"]:14\nunion A,B[\"shared\"]:4",
        ),
        (
            "wardley",
            "wardley-beta\nanchor Alice [0.95, 0.90]\ncomponent Bob [0.75, 0.85]\nBob -> Alice",
        ),
        (
            "json",
            "json\n{\"from\": \"Bob\", \"to\": \"Alice\", \"msg\": \"hello\"}",
        ),
        ("info", "info"),
    ];
    /// Every family must render; names any that stop working instead of failing on the first.
    #[test]
    fn every_family_renders_bob_to_alice() {
        let mut failed = vec![];
        for (family, src) in SAMPLES {
            if super::render(src, 90).is_none() {
                failed.push(*family);
            }
        }
        assert!(
            failed.is_empty(),
            "families that no longer render: {failed:?}"
        );
    }

    /// Print every diagram for visual inspection (run with --ignored --nocapture).
    #[test]
    #[ignore = "prints ~35 diagrams; a visual-inspection gallery, not an assertion"]
    fn show_gallery() {
        for (family, src) in SAMPLES {
            println!("\n========== {family} ==========");
            match super::render(src, 90) {
                Some(lines) => lines.iter().for_each(|l| println!("{}", l.trim_end())),
                None => println!("FAILED to render"),
            }
        }
    }
}
