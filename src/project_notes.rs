//! Project instructions: an `AGENTS.md` in the workspace root, added to the system prompt.
//!
//! The file is the place for rules that belong to a repository and not to the user's global
//! prompt: how it is formatted, what to run before a commit, which tool to use for what. It
//! is read on every turn, so an edit applies to the next prompt without a restart.

use std::path::Path;

/// File name looked up in the workspace root.
pub const FILE_NAME: &str = "AGENTS.md";

/// Most bytes of the file that reach the prompt. The text is sent on every call, so an
/// oversized file would take the context window from the work; the cut is announced in
/// the prompt so the model knows the rules may continue.
pub const MAX_BYTES: usize = 16 * 1024;

/// The project's instructions, or `None` when there is no `AGENTS.md`, it cannot be read, or
/// it holds only white space. A file that is not valid UTF-8 is read lossily, not refused.
pub fn load(root: &Path) -> Option<String> {
    let bytes = std::fs::read(root.join(FILE_NAME)).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if text.len() <= MAX_BYTES {
        return Some(text.to_string());
    }
    // cut on a character boundary, not in the middle of a multi-byte character
    let mut end = MAX_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    Some(format!(
        "{}\n… [{FILE_NAME} truncated: only the first {MAX_BYTES} bytes are shown]",
        text[..end].trim_end()
    ))
}

/// The system prompt for a turn in the workspace at `root`: [`compose`] with the file read now,
/// so an edit to `AGENTS.md` applies to the next prompt.
pub fn system_prompt(base: &str, root: &Path, output_format: &str) -> String {
    compose(base, load(root).as_deref(), output_format)
}

/// The system prompt for a turn: the configured prompt, then the project's instructions under
/// a heading that says where they come from, then the output contract last, so the renderer's
/// rules are never displaced by anything a project file says.
pub fn compose(base: &str, project: Option<&str>, output_format: &str) -> String {
    match project {
        Some(text) => format!(
            "{}\n\n# Project instructions ({FILE_NAME})\n\n{}\n\n{}",
            base.trim_end(),
            text,
            output_format
        ),
        None => format!("{}\n\n{}", base.trim_end(), output_format),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("re-test-agents-md-{tag}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn no_file_or_a_blank_one_adds_nothing() {
        let dir = temp("none");
        assert_eq!(load(&dir), None);
        std::fs::write(dir.join(FILE_NAME), " \n\t\n").unwrap();
        assert_eq!(load(&dir), None);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_file_is_read_trimmed_and_picked_up_again_after_an_edit() {
        let dir = temp("read");
        std::fs::write(dir.join(FILE_NAME), "\n  Use the edit tool.\n\n").unwrap();
        assert_eq!(load(&dir).as_deref(), Some("Use the edit tool."));
        std::fs::write(dir.join(FILE_NAME), "Run gofmt-spaces.").unwrap();
        assert_eq!(load(&dir).as_deref(), Some("Run gofmt-spaces."));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_directory_of_that_name_or_invalid_utf8_does_not_fail() {
        let dir = temp("odd");
        std::fs::create_dir(dir.join(FILE_NAME)).unwrap();
        assert_eq!(load(&dir), None, "a directory is not instructions");
        std::fs::remove_dir(dir.join(FILE_NAME)).unwrap();
        std::fs::write(dir.join(FILE_NAME), b"rule \xff one").unwrap();
        let text = load(&dir).unwrap();
        assert!(
            text.starts_with("rule ") && text.ends_with(" one"),
            "{text}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn an_oversized_file_is_cut_on_a_character_boundary_and_says_so() {
        let dir = temp("big");
        // 3-byte characters, so the byte limit falls inside one when MAX_BYTES % 3 != 0
        let body = "€".repeat(MAX_BYTES); // 3 * MAX_BYTES bytes
        std::fs::write(dir.join(FILE_NAME), &body).unwrap();
        let text = load(&dir).unwrap();
        let kept = text.split('\n').next().unwrap();
        assert!(kept.len() <= MAX_BYTES, "{} bytes kept", kept.len());
        assert!(kept.chars().all(|c| c == '€'), "cut inside a character");
        assert!(text.contains("truncated"), "{}", &text[text.len() - 80..]);

        // exactly at the limit: nothing is cut or announced
        std::fs::write(dir.join(FILE_NAME), "a".repeat(MAX_BYTES)).unwrap();
        let text = load(&dir).unwrap();
        assert_eq!(text.len(), MAX_BYTES);
        assert!(!text.contains("truncated"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_prompt_of_a_workspace_follows_its_file() {
        let dir = temp("prompt");
        assert_eq!(system_prompt("base", &dir, "FORMAT"), "base\n\nFORMAT");
        std::fs::write(dir.join(FILE_NAME), "Use edit for source files.").unwrap();
        let prompt = system_prompt("base", &dir, "FORMAT");
        assert!(
            prompt.contains("# Project instructions (AGENTS.md)\n\nUse edit for source files."),
            "{prompt}"
        );
        assert!(
            prompt.starts_with("base") && prompt.ends_with("FORMAT"),
            "{prompt}"
        );
        std::fs::remove_file(dir.join(FILE_NAME)).unwrap();
        assert_eq!(
            system_prompt("base", &dir, "FORMAT"),
            "base\n\nFORMAT",
            "removing the file removes the section"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_prompt_is_byte_identical_between_turns_so_a_provider_can_cache_it() {
        let dir = temp("stable");
        std::fs::write(dir.join(FILE_NAME), "Use edit.").unwrap();
        let first = system_prompt("base", &dir, "FORMAT");
        let second = system_prompt("base", &dir, "FORMAT");
        assert_eq!(
            first, second,
            "nothing volatile (time, counters) may enter the system prompt"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_output_contract_stays_last() {
        let with = compose("base  \n", Some("Use edit."), "FORMAT");
        assert_eq!(
            with,
            "base\n\n# Project instructions (AGENTS.md)\n\nUse edit.\n\nFORMAT"
        );
        assert!(with.ends_with("FORMAT"));
        // without a file the prompt is exactly what it was before this module existed
        assert_eq!(compose("base  \n", None, "FORMAT"), "base\n\nFORMAT");
    }
}

#[cfg(test)]
mod wire_tests {
    use super::*;
    use std::sync::{Arc, atomic::AtomicBool};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A one-shot server that records the request body and answers with a finished stream.
    async fn capture_server() -> (String, tokio::sync::oneshot::Receiver<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 8192];
            let body = loop {
                let n = sock.read(&mut chunk).await.unwrap();
                buf.extend_from_slice(&chunk[..n]);
                let text = String::from_utf8_lossy(&buf).to_string();
                if let Some(split) = text.find("\r\n\r\n") {
                    let len = text[..split]
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    if text.len() >= split + 4 + len {
                        break text[split + 4..split + 4 + len].to_string();
                    }
                }
            };
            let _ = tx.send(body);
            let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
            let head =
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
            let _ = sock.write_all(format!("{head}{sse}").as_bytes()).await;
            let _ = sock.shutdown().await;
        });
        (url, rx)
    }

    /// The text of AGENTS.md reaches the model as part of the system message of a real turn.
    #[tokio::test]
    async fn the_project_file_reaches_the_model_in_the_system_message() {
        let dir = std::env::temp_dir().join("re-test-agents-md-wire");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(FILE_NAME),
            "Always use the edit tool for source files.",
        )
        .unwrap();

        let (url, request) = capture_server().await;
        let agent = crate::agent::Agent::new(
            crate::openai::LlmClient::new(&url, ""),
            Arc::new(crate::tools::Registry::new(dir.clone(), &[])),
        );
        let cfg = crate::agent::TurnConfig {
            model: "m".into(),
            params: crate::openai::SamplingParams {
                temperature: 0.2,
                top_p: 0.9,
                top_k: None,
                max_tokens: Some(8),
            },
            reasoning_effort: None,
            system_prompt: system_prompt("You are re.", &dir, "FORMAT-CONTRACT"),
        };
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        agent
            .run_turn(
                Vec::new(),
                "hello",
                &cfg,
                tx,
                Arc::new(AtomicBool::new(false)),
            )
            .await
            .expect("turn");

        // Bounded: a turn that never sends a request fails here instead of hanging the suite.
        let request = tokio::time::timeout(std::time::Duration::from_secs(10), request)
            .await
            .expect("the turn sent no request within 10 s");
        let body: serde_json::Value = serde_json::from_str(&request.unwrap()).unwrap();
        let system = body["messages"][0]["content"].as_str().unwrap();
        assert_eq!(body["messages"][0]["role"], "system");
        assert!(system.starts_with("You are re."), "{system}");
        assert!(
            system.contains(
                "# Project instructions (AGENTS.md)\n\nAlways use the edit tool for source files."
            ),
            "{system}"
        );
        assert!(system.ends_with("FORMAT-CONTRACT"), "{system}");
        std::fs::remove_dir_all(&dir).ok();
    }
}
