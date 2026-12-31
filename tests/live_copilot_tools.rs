//! LIVE end-to-end check of tool calling through the real agent loop against GitHub Copilot.
//! Ignored by default (needs network + `gh auth login`). Run:
//!   RE_LIVE_MODEL=kimi-k3 cargo test --test live_copilot_tools -- --ignored --nocapture

use re::agent::{Agent, AgentEvent, TurnConfig};
use re::openai::{LlmClient, SamplingParams};
use re::tools::Registry;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

#[tokio::test]
#[ignore]
async fn tool_round_trip_against_copilot() {
    let model = std::env::var("RE_LIVE_MODEL").unwrap_or_else(|_| "kimi-k3".into());
    let tok = std::process::Command::new("gh")
        .args(["auth", "token"])
        .output()
        .unwrap();
    let token = String::from_utf8(tok.stdout).unwrap().trim().to_string();
    assert!(!token.is_empty(), "gh auth token empty");
    let api = "https://api.githubcopilot.com";

    let llm = LlmClient::new("http://127.0.0.1:1", "").add_copilot_backend(
        api,
        &token,
        std::slice::from_ref(&model),
    );
    let root = std::env::current_dir().unwrap();
    let agent = Agent::new(llm, Arc::new(Registry::new(root, &[])));
    let cfg = TurnConfig {
        model: model.clone(),
        params: SamplingParams {
            temperature: 0.2,
            top_p: 0.95,
            top_k: None,
            max_tokens: Some(2048),
        },
        system_prompt: "You are a coding agent. Use tools when asked.".into(),
        plan_mode: false,
        reasoning_effort: None,
    };
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let (hist, _, _) = agent
        .run_turn(vec![], serde_json::json!(std::env::var("RE_LIVE_PROMPT").unwrap_or_else(|_| "Use the read tool on Cargo.toml with end_line 3, then tell me the package name in one sentence.".into())), &cfg, tx, Arc::new(AtomicBool::new(false)))
        .await
        .unwrap();
    let mut starts = 0;
    let mut oks = 0;
    let mut errs = vec![];
    while let Ok(ev) = rx.try_recv() {
        match ev {
            AgentEvent::ToolStart { name, args_preview } => {
                starts += 1;
                eprintln!("[tool] {name} {args_preview}");
            }
            AgentEvent::ToolDone { ok, summary, .. } => {
                if ok {
                    oks += 1
                };
                eprintln!("  done ok={ok} {summary}");
            }
            AgentEvent::Note(_, m) => errs.push(m),
            _ => {}
        }
    }
    eprintln!("final: {}", hist.last().unwrap());
    assert!(errs.is_empty(), "errors: {errs:?}");
    assert!(
        starts >= 1 && oks == starts,
        "tools started={starts} ok={oks}"
    );
}
