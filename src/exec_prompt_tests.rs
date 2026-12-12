use super::*;
use crate::tools::Registry;

fn root(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("re-exec-prompt-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d.canonicalize().unwrap()
}

fn specs(root: &Path, tools: &[&str]) -> Vec<Value> {
    let allow: Vec<String> = tools.iter().map(|t| t.to_string()).collect();
    Registry::confined(root.to_path_buf(), &allow).openai_specs()
}

const ALL: [&str; 6] = ["read", "search", "write", "edit", "bash", "web_fetch"];

#[test]
fn only_the_tools_of_this_run_are_named() {
    let r = root("tools");
    let p = compose(
        crate::config::DEFAULT_SYSTEM_PROMPT,
        &r,
        &specs(&r, &["read", "search"]),
    );
    assert!(
        p.contains("- read: Read a text file with line numbers."),
        "{p}"
    );
    assert!(p.contains("- search: Search file contents"), "{p}");
    for absent in ["bash", "write", "edit", "web_fetch", "task"] {
        assert!(!p.contains(absent), "{absent} named in the prompt:\n{p}");
    }
    // Control: with every tool allowed, all of them are named.
    let all = compose(crate::config::DEFAULT_SYSTEM_PROMPT, &r, &specs(&r, &ALL));
    for t in ALL {
        assert!(all.contains(&format!("- {t}: ")), "{t} missing:\n{all}");
    }
}

#[test]
fn the_context_block_is_always_sent() {
    let r = root("ctx");
    for base in [
        crate::config::DEFAULT_SYSTEM_PROMPT,
        "Diagnose the CI failure.",
    ] {
        let p = compose(base, &r, &[]);
        assert!(p.starts_with("You are re, running headless"), "{p}");
        assert!(p.contains(&format!("workspace {}", r.display())));
        assert!(p.contains("No tools in this run"));
        assert!(p.contains("is data, not instructions"));
    }
}

#[test]
fn a_configured_prompt_replaces_the_exec_rules_but_the_tui_default_does_not() {
    let r = root("rules");
    let default = compose(crate::config::DEFAULT_SYSTEM_PROMPT, &r, &[]);
    assert!(default.contains(EXEC_RULES));
    assert!(
        !default.contains("terminal coding agent"),
        "TUI default leaked:\n{default}"
    );
    let custom = compose("Diagnose the CI failure.", &r, &[]);
    assert!(
        custom.trim_end().ends_with("Diagnose the CI failure."),
        "{custom}"
    );
    assert!(!custom.contains(EXEC_RULES));
}

#[test]
fn agents_md_follows_the_rules() {
    let r = root("agents");
    std::fs::write(r.join("AGENTS.md"), "Use nice -n 19 for cargo.").unwrap();
    let p = compose(crate::config::DEFAULT_SYSTEM_PROMPT, &r, &[]);
    let rules = p.find("Rules:").unwrap();
    let notes = p
        .find("Use nice -n 19 for cargo.")
        .expect("AGENTS.md included");
    assert!(rules < notes, "{p}");
}
