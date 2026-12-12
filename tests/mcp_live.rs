// Live check against the user's configured servers (skipped unless RE_LIVE_MCP=1)
use re::config::Config;

#[tokio::test]
async fn connects_configured_servers() {
    if std::env::var("RE_LIVE_MCP").is_err() {
        return;
    }
    let cfg: Config =
        toml::from_str(&std::fs::read_to_string("/home/vkanta/.config/re/config.toml").unwrap())
            .unwrap();
    for entry in &cfg.mcp {
        match re::mcp::connect(entry).await {
            Ok(s) => println!(
                "OK   {} -> {} tools: {}",
                entry.name,
                s.tools().len(),
                s.tools()
                    .iter()
                    .map(|t| t.name.clone())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Err(e) => println!("FAIL {}: {e:#}", entry.name),
        }
    }
}
