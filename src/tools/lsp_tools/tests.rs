//! Tests for rendering language-server answers (recorded payloads, no server needed).

use super::*;
use serde_json::json;

#[test]
fn positions_are_one_based_in_and_zero_based_out() {
    // read numbers lines from 1; the protocol counts from 0
    assert_eq!(
        position(&json!({ "line": 12, "column": 5 })).unwrap(),
        json!({ "line": 11, "character": 4 })
    );
    // no column means the start of the line, not an error
    assert_eq!(
        position(&json!({ "line": 3 })).unwrap(),
        json!({ "line": 2, "character": 0 })
    );

    let missing = position(&json!({})).unwrap_err();
    assert!(missing.contains("line"), "{missing}");
    let zero = position(&json!({ "line": 0 })).unwrap_err();
    assert!(zero.contains("1-based"), "{zero}");
}

#[test]
fn locations_render_as_path_line_and_source() {
    let dir = std::env::temp_dir().join("re-lsp-tools-locations");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.rs"), "fn main() {}\nlet x = 1;\n").unwrap();

    // a plain Location array, as most servers answer
    let uri = path_to_uri(&dir.join("a.rs"));
    let answer = json!([
        { "uri": uri, "range": { "start": { "line": 0, "character": 3 }, "end": { "line": 0, "character": 7 } } },
        { "uri": uri, "range": { "start": { "line": 1, "character": 4 }, "end": { "line": 1, "character": 5 } } }
    ]);
    let out = format_locations(&dir, &answer);
    assert_eq!(out, "a.rs:1: fn main() {}\na.rs:2: let x = 1;", "{out}");

    // a single Location (not wrapped in an array) is the same thing
    let one = format_locations(&dir, &answer[0]);
    assert_eq!(one, "a.rs:1: fn main() {}", "{one}");

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn location_links_prefer_their_selection_range() {
    let dir = std::env::temp_dir().join("re-lsp-tools-links");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("b.py"), "def go():\n    pass\n").unwrap();
    let uri = path_to_uri(&dir.join("b.py"));

    // the target range is the whole definition; the selection is just the name
    let answer = json!({
        "originSelectionRange": { "start": { "line": 5, "character": 0 }, "end": { "line": 5, "character": 2 } },
        "targetUri": uri,
        "targetSelectionRange": { "start": { "line": 0, "character": 4 }, "end": { "line": 0, "character": 6 } },
        "targetRange": { "start": { "line": 0, "character": 0 }, "end": { "line": 1, "character": 9 } }
    });
    let out = format_locations(&dir, &answer);
    assert_eq!(out, "b.py:1: def go():", "{out}");

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn an_empty_answer_says_nothing_was_found() {
    let dir = std::env::temp_dir().join("re-lsp-tools-empty");
    assert_eq!(
        format_locations(&dir, &json!([])),
        "nothing found at that position"
    );
    assert_eq!(
        format_locations(&dir, &Value::Null),
        "nothing found at that position"
    );
    // a location whose file cannot be read still shows where it is
    let missing = path_to_uri(std::path::Path::new("/definitely/not/here.rs"));
    let out = format_locations(
        &dir,
        &json!([{ "uri": missing, "range": { "start": { "line": 8, "character": 0 } } }]),
    );
    assert_eq!(out, "/definitely/not/here.rs:9", "{out}");
}

#[test]
fn many_locations_are_capped_with_a_count() {
    let dir = std::env::temp_dir().join("re-lsp-tools-cap");
    std::fs::create_dir_all(&dir).unwrap();
    let mut lines = String::new();
    let mut answer = Vec::new();
    for i in 0..(MAX_LOCATIONS + 25) {
        lines.push_str(&format!("line {i}\n"));
        answer.push(json!({ "uri": path_to_uri(&dir.join("c.rs")), "range": { "start": { "line": i, "character": 0 } } }));
    }
    std::fs::write(dir.join("c.rs"), lines).unwrap();

    let out = format_locations(&dir, &json!(answer));
    assert!(out.contains(&format!("… and {} more", 25)), "{out}");
    assert_eq!(out.lines().count(), MAX_LOCATIONS + 1);

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn hover_accepts_every_shape_the_protocol_defines() {
    // MarkupContent (the common one)
    assert_eq!(
        format_hover(&json!({ "contents": { "kind": "markdown", "value": "**u32**" } })),
        "**u32**"
    );
    // a bare string
    assert_eq!(
        format_hover(&json!({ "contents": "fn go() -> u32" })),
        "fn go() -> u32"
    );
    // an array of marked strings (signature + documentation)
    let arr = json!({ "contents": [ { "language": "rust", "value": "fn go()" }, "Docs here." ] });
    assert_eq!(format_hover(&arr), "fn go()\n\nDocs here.");

    // nothing usable is a sentence, not an empty result the model has to interpret
    assert_eq!(
        format_hover(&json!({})),
        "the server returned no hover text"
    );
    assert_eq!(
        format_hover(&json!({ "contents": [] })),
        "nothing to show at that position"
    );
}

#[test]
fn a_huge_hover_is_clipped_not_swallowed() {
    let big = "x".repeat(HOVER_CAP_CHARS + 500);
    let out = format_hover(&json!({ "contents": { "value": big } }));
    assert!(out.ends_with("]"), "{out}");
    assert!(out.chars().count() < HOVER_CAP_CHARS + 100);
}

#[test]
fn symbols_render_an_indented_outline_with_lines_and_kinds() {
    let answer = json!([
        { "name": "Widget", "kind": 23, "detail": "struct", "range": { "start": { "line": 4 } },
          "children": [
            { "name": "new", "kind": 9, "range": { "start": { "line": 9 } } },
            { "name": "run", "kind": 6, "detail": "&self -> Result<()>", "range": { "start": { "line": 20 } } }
          ] }
    ]);
    let out = format_symbols(&answer);
    // line numbers right-aligned in five columns; children indented by two spaces per level
    assert_eq!(
        out,
        "    5  struct Widget  struct\n     10  constructor new\n     21  method run  &self -> Result<()>",
        "{out}"
    );
}

#[test]
fn flat_symbol_information_is_rendered_too() {
    // servers that do not declare hierarchical support answer with SymbolInformation: the position
    // lives under `location`, and there are no children to indent
    let answer = json!([
        { "name": "go", "kind": 12, "location": { "uri": "file:///x.rs", "range": { "start": { "line": 40 } } } },
        { "name": "S", "kind": 23, "location": { "uri": "file:///x.rs", "range": { "start": { "line": 3 } } } }
    ]);
    let out = format_symbols(&answer);
    assert_eq!(out, "   41  function go\n    4  struct S", "{out}");
}

#[test]
fn a_file_with_no_symbols_says_so() {
    assert_eq!(
        format_symbols(&json!([])),
        "the server reported no symbols for this file"
    );
    assert_eq!(
        format_symbols(&Value::Null),
        "the server reported no symbols for this file"
    );
    // a symbol without a name is skipped rather than printed as an empty row
    assert_eq!(
        format_symbols(&json!([{ "kind": 12 }])),
        "the server reported no symbols for this file"
    );
}

#[test]
fn the_outline_stops_at_its_cap() {
    let many: Vec<Value> = (0..MAX_SYMBOLS + 50)
        .map(
            |i| json!({ "name": format!("s{i}"), "kind": 13, "range": { "start": { "line": i } } }),
        )
        .collect();
    let out = format_symbols(&json!(many));
    assert!(out.contains("stopped at"), "{out}");
    assert!(
        !out.contains(&format!("s{}", MAX_SYMBOLS + 10)),
        "the cap must hold: {out}"
    );
}

#[test]
fn symbol_kinds_use_the_protocols_numbering() {
    // LSP numbers these out of alphabetical order; getting them wrong mislabels every outline
    assert_eq!(symbol_kind(5), "class");
    assert_eq!(symbol_kind(6), "method");
    assert_eq!(symbol_kind(9), "constructor");
    assert_eq!(symbol_kind(11), "interface");
    assert_eq!(symbol_kind(12), "function");
    assert_eq!(symbol_kind(23), "struct");
    assert_eq!(symbol_kind(26), "type-param");
    assert_eq!(
        symbol_kind(999),
        "symbol",
        "an unknown kind is a placeholder, not a number"
    );
}

#[test]
fn an_empty_json_value_is_not_mistaken_for_one_item() {
    assert!(as_items(&Value::Null).is_empty());
    assert!(as_items(&json!({})).is_empty());
    assert_eq!(as_items(&json!([1, 2])).len(), 2);
    assert_eq!(as_items(&json!({ "a": 1 })).len(), 1);
}

#[test]
fn source_lines_are_trimmed_and_clipped() {
    assert_eq!(
        clip_line("    let x = 1;   ").as_deref(),
        Some("let x = 1;")
    );
    assert_eq!(
        clip_line("   "),
        None,
        "a blank line adds nothing beside a location"
    );
    let long = clip_line(&"y".repeat(CONTEXT_LINE_CHARS + 10)).unwrap();
    assert!(long.ends_with('…') && long.chars().count() == CONTEXT_LINE_CHARS + 1);
}

#[test]
fn an_empty_answer_is_recognised_in_every_shape() {
    // locations: null, an empty list, or a list of entries with no uri at all
    assert!(is_empty_answer("lsp_definition", &Value::Null));
    assert!(is_empty_answer("lsp_definition", &json!([])));
    assert!(
        is_empty_answer(
            "lsp_references",
            &json!([{"range": {"start": {"line": 0}}}])
        ),
        "no uri is not a location"
    );
    assert!(!is_empty_answer(
        "lsp_definition",
        &json!([{"uri": "file:///x.rs", "range": {"start": {"line": 1, "character": 0}}}])
    ));

    // hover: no contents key, or contents that yield no text
    assert!(is_empty_answer("lsp_hover", &json!({})));
    assert!(is_empty_answer("lsp_hover", &json!({ "contents": [] })));
    assert!(!is_empty_answer("lsp_hover", &json!({ "contents": "u32" })));

    // outline: an empty answer is worth retrying; entries the renderer would skip are still an
    // answer, so they are not retried (the message says what came back)
    assert!(is_empty_answer("lsp_symbols", &json!([])));
    assert!(!is_empty_answer("lsp_symbols", &json!([{ "kind": 12 }])));
    assert!(!is_empty_answer(
        "lsp_symbols",
        &json!([{ "name": "go", "kind": 12 }])
    ));
}

#[test]
fn only_the_four_known_queries_exist() {
    for name in [
        "lsp_definition",
        "lsp_references",
        "lsp_hover",
        "lsp_symbols",
    ] {
        let q = Query::for_tool(name).unwrap_or_else(|| panic!("{name} must exist"));
        assert!(
            q.method.starts_with("textDocument/"),
            "{} does not look like an LSP method",
            q.method
        );
    }
    assert!(Query::for_tool("lsp_rename").is_none());
    assert!(!Query::for_tool("lsp_symbols").unwrap().needs_position);
    assert!(Query::for_tool("lsp_definition").unwrap().needs_position);
}
