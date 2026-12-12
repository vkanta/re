//! Configuration: single TOML file, loaded at start, editable from the TUI.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// Default llmster base URL for this deployment (user's LAN server).
pub const DEFAULT_SERVER_URL: &str = "http://192.168.2.227:1234";

pub const DEFAULT_SYSTEM_PROMPT: &str = "\
You are re, a terminal coding agent working inside the user's workspace. \
Tools resolve relative paths against the app's working directory.

Available tools:
- search: regex over workspace files (respects .gitignore); returns path:line:text matches
- read: view one file with line numbers; supports start_line/end_line ranges
- write: create or replace an entire file
- edit: replace an exact existing text fragment in a file (old_string must match exactly)
- bash: run a shell command in the workspace directory (Unix /bin/sh, Windows powershell.exe); returns exit code, stdout and stderr
- web_fetch: search the web via curl (Bing with DuckDuckGo fallback, no API key); returns numbered title/url/snippet results
- task: run one or more subagents in parallel for independent research or edits (see its own description for scout vs. worker)
MCP tools may also be available, named mcp__<server>__<tool>.

Tool priority — read/search/write/edit over bash:
1. To inspect code, use search (find where) and read (see exact lines) — never bash's cat/grep/find for files already in the workspace. They are cheaper (structured, capped output) and the only way the UI shows live diagnostics while you work.
2. To change a file, use write (new file or full rewrite) or edit (a precise fragment swap) — never bash's sed/awk/heredocs. write/edit report the language server's diagnostics on the new content right in the tool result, and keep editors/LSP clients watching the file in sync; a bash edit only gets a best-effort, delayed refresh with no diagnostics back to you.
3. Reach for bash only for what the other tools cannot do: running builds/tests/linters, git, package managers, or a multi-file rename too mechanical for edit. If you do use bash to touch a source file, assume you will not see diagnostics for it and follow up with read to confirm the result.

Rules:
1. Read before you modify; never invent file contents.
2. In edit, old_string must occur exactly once unless replace_all is true. Prefer the smallest unique fragment (include a line or two of context).
3. Keep changes minimal and consistent with surrounding code style.
4. After changing files, say briefly what changed and why. No filler.
5. If a tool call fails, read the error, adjust, retry once.
6. Be concise; structure answers with the output-format conventions below. No filler.";

/// Appended to every system prompt (default or user-configured): the line-based output
/// conventions the TUI renderer understands. Kept short and imperative so models follow it.
pub const OUTPUT_FORMAT: &str = "\
Output format — the terminal renders exactly these line-based conventions; follow them:
- Use real newlines; never write literal \\n sequences in prose.
- Bullets start with \"- \"; nested levels indent by 2 spaces. Numbered lists use \"1. \".
- Headings are short lines prefixed with \"# \" or \"## \".
- Verbatim content (code, commands, output) goes inside ``` fences; keep it exact inside.
- Inline: **bold** and `code`. Do not use tables or other markdown syntax.";

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
#[derive(Default)]
pub struct Config {
    pub server: ServerConfig,
    pub model: ModelConfig,
    pub system: SystemConfig,
    pub agent: AgentConfig,
    pub mcp: Vec<McpServer>,
    pub ui: UiConfig,
    pub session: SessionConfig,
    pub context: ContextConfig,
    pub lsp: LspConfig,
    pub copilot: CopilotConfig,
    /// Named OpenAI-compatible providers (`[[provider]]` tables), selected per run.
    #[serde(rename = "provider", skip_serializing_if = "Vec::is_empty")]
    pub providers: Vec<crate::provider::ProviderConfig>,
}

/// GitHub Copilot as the model provider (instead of a local llmster server).
/// `re auth login` stores credentials in the state dir; models are discovered
/// from the Copilot `/models` endpoint automatically. Enterprise (GHE) support:
/// set `enterprise_domain` to your instance host — re logs in against that
/// instance's own OAuth registry and probes it for the plan-specific API
/// endpoint (override with `api_endpoint` if auto-discovery fails).
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CopilotConfig {
    /// Use GitHub Copilot as the provider (default false = local server).
    pub enabled: bool,
    /// GHE host, e.g. `"git.corp.example.com"`; empty = github.com.
    pub enterprise_domain: String,
    /// Explicit Copilot API endpoint override (skips `copilot_internal/user` discovery).
    #[serde(default)]
    pub api_endpoint: Option<String>,
    /// Explicit GitHub token (else: saved `re auth login` creds → `gh auth token` → $GITHUB_TOKEN).
    pub token: String,
}

/// Language Server Protocol integration. Auto-enabled by default: when a file is written or
/// edited and a matching language server binary is on `$PATH`, re starts it lazily, feeds it
/// the file and collects diagnostics (shown in the sidebar's LSP section). The built-in table
/// covers Rust (`rust-analyzer`), Python (`pyright-langserver`/`pylsp`) and JS/TS
/// (`typescript-language-server`); `[lsp.commands]` overrides commands per file extension.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LspConfig {
    /// Master switch (default true). Servers still only start when their binary exists.
    pub enabled: bool,
    /// Per-extension command overrides, e.g. `[lsp.commands] rs = { command = "rust-analyzer" }`.
    pub commands: BTreeMap<String, LspServerCmd>,
}

impl Default for LspConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            commands: BTreeMap::new(),
        }
    }
}

/// One language server command override.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LspServerCmd {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
}

/// When auto-compaction fires, as a share of the context budget: `auto` (the default) means
/// [`CompactThreshold::AUTO_FRACTION`] of the selected model's window; a number overrides it.
/// In the config file it is `"auto"` or a fraction such as `0.5`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CompactThreshold {
    Auto,
    Fraction(f32),
}

impl CompactThreshold {
    /// Share of the context window `auto` stands for.
    pub const AUTO_FRACTION: f32 = 0.75;
    /// Smallest custom fraction accepted from the settings page.
    pub const MIN: f32 = 0.05;

    /// The fraction of the budget that triggers compaction. Out-of-range numbers written by hand
    /// into the config file are clamped to `MIN..=1.0` rather than rejected.
    pub fn fraction(self) -> f32 {
        match self {
            Self::Auto => Self::AUTO_FRACTION,
            Self::Fraction(f) if f.is_finite() => f.clamp(Self::MIN, 1.0),
            Self::Fraction(_) => Self::AUTO_FRACTION,
        }
    }

    /// Parse what the settings page accepts: `auto` (or empty), a fraction `0.05..=1`, or a
    /// percentage like `50%`.
    pub fn parse(s: &str) -> Result<Self, String> {
        let s = s.trim().to_lowercase();
        if s.is_empty() || s == "auto" {
            return Ok(Self::Auto);
        }
        let (num, scale) = match s.strip_suffix('%') {
            Some(p) => (p.trim(), 100.0),
            None => (s.as_str(), 1.0),
        };
        let v: f32 = num
            .parse()
            .map_err(|_| "`auto`, a fraction like 0.50, or a percentage like 50%".to_string())?;
        let f = v / scale;
        if !(Self::MIN..=1.0).contains(&f) {
            return Err(format!("between {} and 1.0 (or 5%–100%)", Self::MIN));
        }
        Ok(Self::Fraction(f))
    }

    /// What the settings page shows: `auto` or the fraction to two places (`0.50`).
    pub fn label(self) -> String {
        match self {
            Self::Auto => "auto".into(),
            Self::Fraction(f) => format!("{f:.2}"),
        }
    }
}

impl serde::Serialize for CompactThreshold {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Auto => s.serialize_str("auto"),
            // Via the shortest decimal text so 0.7f32 is written as 0.7, not 0.699999988….
            Self::Fraction(f) => s.serialize_f64(f.to_string().parse().unwrap_or(0.75)),
        }
    }
}

impl<'de> serde::Deserialize<'de> for CompactThreshold {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(serde::Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Num(f64),
            Text(String),
        }
        match Raw::deserialize(d)? {
            Raw::Num(n) => Ok(Self::Fraction(n as f32)),
            Raw::Text(t) if t.trim().eq_ignore_ascii_case("auto") => Ok(Self::Auto),
            Raw::Text(t) => Err(serde::de::Error::custom(format!(
                "threshold must be \"auto\" or a number, got {t:?}"
            ))),
        }
    }
}

/// Automatic context compaction: when the estimated session token count reaches
/// `threshold × context budget`, the older conversation is summarized by the model and
/// replaced with a compact summary plus the recent tail. The budget is the server-reported
/// window of the selected model, or `[model].max_tokens` when explicitly set.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ContextConfig {
    /// Run compaction automatically at turn boundaries (false = only show the meter).
    pub auto_compact: bool,
    /// Share of the context budget that triggers compaction: `"auto"` (default, 75% of the
    /// selected model's window) or a fraction such as `0.5`.
    pub threshold: CompactThreshold,
}

impl Default for ContextConfig {
    fn default() -> Self {
        Self {
            auto_compact: true,
            threshold: CompactThreshold::Auto,
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SessionConfig {
    /// Resume the most recent session for this directory on start (instead of a fresh
    /// chat). `re --new` always starts fresh regardless.
    pub auto_resume: bool,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self { auto_resume: true }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ServerConfig {
    /// Base URL of the llmster / OpenAI-compatible server (no `/v1` suffix).
    pub url: String,
    /// Optional bearer token sent as `Authorization: Bearer <token>`.
    pub api_token: String,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            url: DEFAULT_SERVER_URL.into(),
            api_token: String::new(),
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ModelConfig {
    /// Model id to use. Empty = auto-detect the active model from the server at start.
    pub name: String,
    pub temperature: f32,
    pub top_p: f32,
    /// Sampling top-k; omit the key to disable sending it.
    /// Field-level default (None) overrides the struct Default (Some(20)), which
    /// only applies when the whole `[model]` table is absent from a fresh config.
    #[serde(default)]
    pub top_k: Option<i64>,
    /// Per-response token cap sent as `max_tokens`. Omit (the default) to leave the field
    /// out of requests entirely — the server applies its own limit, and re's context meter /
    /// auto-compaction budget come from the window the server reports for the selected model
    /// (LM Studio's loaded-instance `context_length`, Copilot `/models` capabilities). Set a
    /// number to override both: the value is sent with every request and used as the budget.
    #[serde(default)]
    pub max_tokens: Option<u32>,
    /// Thinking level for Qwen4-style models (`none|minimal|low|medium|high|xhigh`, sent as
    /// the top-level `reasoning_effort`). Omit = don't send the field (server default);
    /// ctrl+t in the TUI overrides it at runtime without rewriting this file.
    #[serde(default)]
    pub reasoning_effort: Option<String>,
}

impl Default for ModelConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            temperature: 0.2,
            top_p: 0.95,
            top_k: Some(20),
            max_tokens: None, // auto: server-reported window, no per-response cap sent
            reasoning_effort: None,
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SystemConfig {
    pub prompt: String,
}

impl Default for SystemConfig {
    fn default() -> Self {
        Self {
            prompt: DEFAULT_SYSTEM_PROMPT.into(),
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AgentConfig {
    /// Built-in tools enabled for the model (others are silently dropped).
    pub allow_tools: Vec<String>,
    /// Parallel subagents via the `task` tool. On by default; set false to disable entirely.
    pub subagents: bool,
    /// Most subagents running at once per `task` call. Default 2; hard cap 8
    /// ([`crate::tools::subagent::MAX_PARALLEL`]) regardless of what is configured here.
    pub max_parallel: usize,
    /// Model for read-only scouts ("" = same model as the parent). Workers always use the
    /// parent model — they may edit files and need full capability.
    pub scout_model: String,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            allow_tools: vec![
                "search".into(),
                "read".into(),
                "write".into(),
                "edit".into(),
                "bash".into(),
                "web_fetch".into(),
                "task".into(),
            ],
            subagents: true,
            max_parallel: 2,
            scout_model: String::new(),
        }
    }
}

/// One stdio MCP server. See `mcp.rs` for the wire protocol.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
#[derive(Default)]
pub struct McpServer {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    /// Extra environment variables (in addition to inherited env).
    pub env: BTreeMap<String, String>,
    /// Optional working directory for the server process.
    pub cwd: String,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UiConfig {
    /// `dark` or `light`.
    pub theme: String,
    pub sidebar: bool,
    /// Ghost-text word completion in the input box (learned from your prompt history).
    pub suggest: bool,
    /// Ask the connected model to continue the prompt while you type (`/model-suggestions:on`).
    /// Sends the typed text and the last few messages to the model, so it is off by default.
    pub model_suggestions: bool,
    /// Premium-request usage bar in the title (`/usage:on`, `/usage:off`). Needs a Copilot login.
    pub usage_bar: bool,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            theme: "dark".into(),
            sidebar: true,
            suggest: true,
            model_suggestions: false,
            usage_bar: true,
        }
    }
}

/// Resolve the config file path.
/// Precedence: explicit flag > `$RE_CONFIG` > `$XDG_CONFIG_HOME/re/` (or `~/.config/re/`).
/// In that directory `config.yaml` wins when it exists; otherwise `config.toml`, the format
/// `re init` writes. A path's extension picks its format (see [`is_yaml`]).
pub fn config_path(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(p) = explicit {
        return Ok(p.to_path_buf());
    }
    if let Ok(p) = std::env::var("RE_CONFIG") {
        if !p.is_empty() {
            return Ok(PathBuf::from(p));
        }
    }
    match dirs::config_dir() {
        Some(base) => Ok(default_in(&base.join("re"))),
        None => anyhow::bail!("cannot determine config directory (no HOME?)"),
    }
}

/// The config file in `dir`: `config.yaml` if it exists, else `config.toml`.
pub fn default_in(dir: &Path) -> PathBuf {
    let yaml = dir.join("config.yaml");
    if yaml.exists() {
        yaml
    } else {
        dir.join("config.toml")
    }
}

/// A `.yaml` or `.yml` path is YAML 1.2; anything else is TOML.
pub fn is_yaml(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("yaml" | "yml")
    )
}

impl Config {
    /// Load from `path`; missing file yields the defaults without writing anything.
    pub fn load(path: &Path) -> Result<Config> {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::parse(path, &text).with_context(|| {
                format!(
                    "parsing config file {} (fix it or delete the file)",
                    path.display()
                )
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => bail_io(path, e),
        }
    }

    /// Serialize and replace `path` atomically (tmp file + rename).
    pub fn save(path: &Path, cfg: &Config) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating config directory {}", parent.display()))?;
        }
        let (text, tmp_ext) = if is_yaml(path) {
            (rivet_yaml::to_string(cfg)?, "yaml.tmp")
        } else {
            (toml::to_string_pretty(cfg)?, "toml.tmp")
        };
        let tmp = path.with_extension(tmp_ext);
        std::fs::write(&tmp, text.as_bytes())
            .with_context(|| format!("writing temp config {}", tmp.display()))?;
        std::fs::rename(&tmp, path)
            .with_context(|| format!("replacing config at {}", path.display()))?;
        Ok(())
    }

    /// `text` in the format `path`'s extension names.
    fn parse(path: &Path, text: &str) -> Result<Config> {
        if is_yaml(path) {
            Ok(rivet_yaml::from_str(text)?)
        } else {
            Ok(toml::from_str(text)?)
        }
    }
}

fn bail_io(path: &Path, e: std::io::Error) -> Result<Config> {
    Err(anyhow::anyhow!(
        "reading config file {}: {e}",
        path.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The default prompt must tell the model to prefer the structured file tools over bash
    /// for in-workspace changes (the whole point: LSP diagnostics only come back on
    /// write/edit, never on a bash-driven edit) and must still list every built-in tool,
    /// including `task`, so an upgrade does not silently drop guidance for a new tool.
    #[test]
    fn default_prompt_states_tool_priority_and_lists_every_builtin() {
        let p = DEFAULT_SYSTEM_PROMPT;
        for tool in [
            "search",
            "read",
            "write",
            "edit",
            "bash",
            "web_fetch",
            "task",
        ] {
            assert!(
                p.contains(tool),
                "default prompt must mention `{tool}`: {p}"
            );
        }
        assert!(p.to_lowercase().contains("tool priority"), "{p}");
        assert!(
            p.contains("diagnostics"),
            "must explain why write/edit beat bash: {p}"
        );
        // bash must be framed as a fallback, not just another equal option
        assert!(p.contains("Reach for bash only"), "{p}");
    }

    #[test]
    fn roundtrip_preserves_fields() {
        let mut c = Config::default();
        c.server.url = "http://10.0.0.9:8080/".into();
        c.model.temperature = 0.7;
        c.model.top_k = None;
        c.system.prompt = "be brief".into();
        c.mcp.push(McpServer {
            name: "x".into(),
            command: "/bin/x".into(),
            args: vec!["--fast".into()],
            env: BTreeMap::from([("K".to_string(), "V".to_string())]),
            cwd: String::new(),
        });
        let text = toml::to_string_pretty(&c).unwrap();
        let back: Config = toml::from_str(&text).unwrap();
        assert_eq!(back.server.url, c.server.url);
        assert_eq!(back.model.temperature, 0.7);
        assert_eq!(back.model.top_k, None);
        assert_eq!(back.system.prompt, "be brief");
        assert_eq!(back.mcp.len(), 1);
        assert_eq!(back.mcp[0].args, vec!["--fast"]);
        c.session.auto_resume = false;
        let text2 = toml::to_string_pretty(&c).unwrap();
        let back2: Config = toml::from_str(&text2).unwrap();
        assert!(!back2.session.auto_resume);
    }

    #[test]
    fn session_defaults_to_auto_resume() {
        // Old configs without a [session] table must still parse.
        let c: Config = toml::from_str("[server]\nurl = \"http://a:1\"\n").unwrap();
        assert!(c.session.auto_resume);
    }

    #[test]
    fn context_defaults_and_partial_override() {
        // Old configs without a [context] table must still parse, with defaults.
        let c: Config = toml::from_str("[server]\nurl = \"http://a:1\"\n").unwrap();
        assert!(c.context.auto_compact);
        assert_eq!(c.context.threshold, CompactThreshold::Auto);

        // A partial [context] table fills the other field from its default.
        let c: Config = toml::from_str("[context]\nauto_compact = false\n").unwrap();
        assert!(!c.context.auto_compact);
        assert_eq!(c.context.threshold, CompactThreshold::Auto);

        // Round-trips through save/load serialization.
        let text = toml::to_string_pretty(&c).unwrap();
        let back: Config = toml::from_str(&text).unwrap();
        assert!(!back.context.auto_compact);
    }

    #[test]
    fn compact_threshold_is_auto_or_a_fraction_in_the_file() {
        let parse = |v: &str| -> Result<Config, _> {
            toml::from_str(&format!("[context]\nthreshold = {v}\n"))
        };
        assert_eq!(
            parse("\"auto\"").unwrap().context.threshold,
            CompactThreshold::Auto
        );
        assert_eq!(
            parse("\"AUTO\"").unwrap().context.threshold,
            CompactThreshold::Auto
        );
        assert_eq!(
            parse("0.5").unwrap().context.threshold,
            CompactThreshold::Fraction(0.5)
        );
        // Configs written before `auto` existed carry a bare number and keep working.
        assert_eq!(
            parse("0.75").unwrap().context.threshold,
            CompactThreshold::Fraction(0.75)
        );
        assert!(parse("\"half\"").is_err());
        // Hand-edited nonsense loads and is clamped where it is used.
        assert_eq!(
            parse("0.0").unwrap().context.threshold.fraction(),
            CompactThreshold::MIN
        );
        assert_eq!(parse("7.0").unwrap().context.threshold.fraction(), 1.0);

        for t in [CompactThreshold::Auto, CompactThreshold::Fraction(0.7)] {
            let mut c = Config::default();
            c.context.threshold = t;
            let text = toml::to_string_pretty(&c).unwrap();
            let back: Config = toml::from_str(&text).unwrap();
            assert_eq!(back.context.threshold, t, "{text}");
        }
        let mut c = Config::default();
        c.context.threshold = CompactThreshold::Fraction(0.7);
        assert!(
            toml::to_string_pretty(&c)
                .unwrap()
                .contains("threshold = 0.7\n")
        );
        assert!(
            toml::to_string_pretty(&Config::default())
                .unwrap()
                .contains("threshold = \"auto\"")
        );
    }

    #[test]
    fn compact_threshold_settings_input() {
        use CompactThreshold::*;
        assert_eq!(CompactThreshold::parse("auto"), Ok(Auto));
        assert_eq!(CompactThreshold::parse("  "), Ok(Auto));
        assert_eq!(CompactThreshold::parse("0.50"), Ok(Fraction(0.5)));
        assert_eq!(CompactThreshold::parse("50%"), Ok(Fraction(0.5)));
        assert_eq!(CompactThreshold::parse("1"), Ok(Fraction(1.0)));
        assert!(
            CompactThreshold::parse("0.01").is_err(),
            "below the minimum"
        );
        assert!(CompactThreshold::parse("1.5").is_err(), "above 100%");
        assert!(
            CompactThreshold::parse("50").is_err(),
            "ambiguous: 50 what?"
        );
        assert!(CompactThreshold::parse("lots").is_err());
        assert_eq!(Auto.fraction(), 0.75);
        assert_eq!(Fraction(0.5).fraction(), 0.5);
        assert_eq!(
            (Auto.label(), Fraction(0.5).label()),
            ("auto".to_string(), "0.50".to_string())
        );
    }

    #[test]
    fn partial_file_fills_defaults() {
        let c: Config = toml::from_str(
            r#"
[server]
url = "http://a:1"
"#,
        )
        .unwrap();
        assert_eq!(c.server.url, "http://a:1");
        assert_eq!(
            c.model.max_tokens, None,
            "omitted max_tokens = auto-discover"
        );
        assert!(!c.agent.allow_tools.is_empty());
        assert_eq!(c.ui.theme, "dark");
        assert!(c.ui.suggest, "ghost-text completion is on by default");
        let off: Config = toml::from_str("[ui]\nsuggest = false\n").unwrap();
        assert!(!off.ui.suggest);
        assert!(!c.ui.model_suggestions, "model suggestions are opt-in");
        let on: Config = toml::from_str("[ui]\nmodel_suggestions = true\n").unwrap();
        assert!(on.ui.model_suggestions);
        assert!(c.ui.usage_bar, "usage bar is on by default");
        let off: Config = toml::from_str("[ui]\nusage_bar = false\n").unwrap();
        assert!(!off.ui.usage_bar);
    }

    #[test]
    fn copilot_defaults_and_roundtrip() {
        // Old configs without a [copilot] table still parse, disabled by default.
        let c: Config = toml::from_str("[server]\nurl = \"http://a:1\"\n").unwrap();
        assert!(!c.copilot.enabled);
        assert_eq!(c.copilot.enterprise_domain, "");

        // Enterprise settings round-trip through save/load.
        let mut c2 = Config::default();
        c2.copilot.enabled = true;
        c2.copilot.enterprise_domain = "ghe.corp.io".into();
        c2.copilot.api_endpoint = Some("https://copilot-api.ghe.corp.io".into());
        let text = toml::to_string_pretty(&c2).unwrap();
        let back: Config = toml::from_str(&text).unwrap();
        assert!(back.copilot.enabled);
        assert_eq!(back.copilot.enterprise_domain, "ghe.corp.io");
        assert_eq!(
            back.copilot.api_endpoint.as_deref(),
            Some("https://copilot-api.ghe.corp.io")
        );
    }

    #[test]
    fn unknown_fields_are_rejected() {
        // We own the schema; a typo'd key should be a loud error, not silently dropped.
        let r = toml::from_str::<Config>(r#"bogus_key = 1"#);
        assert!(
            r.is_err(),
            "unknown top-level keys must fail: {:?}",
            r.err()
        );
    }

    #[test]
    fn model_reasoning_effort_parses_and_roundtrips() {
        // Regression: a config carrying `reasoning_effort` must parse (it was reported as an
        // unknown-field error), survive a save round-trip, and default to None when omitted.
        let c: Config = toml::from_str(
            r#"
[model]
name = "qwen4"
reasoning_effort = "high"
"#,
        )
        .unwrap();
        assert_eq!(c.model.reasoning_effort.as_deref(), Some("high"));

        let text = toml::to_string_pretty(&c).unwrap();
        let back: Config = toml::from_str(&text).unwrap();
        assert_eq!(back.model.reasoning_effort.as_deref(), Some("high"));

        // omitted key → None (field not sent, server default applies)
        let c2: Config = toml::from_str("[model]\nname = \"qwen4\"\n").unwrap();
        assert_eq!(c2.model.reasoning_effort, None);
    }
    fn cfg_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("re-cfg-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn config_yaml_is_read_first_and_config_toml_still_counts() {
        let d = cfg_dir("pick");
        assert_eq!(
            default_in(&d),
            d.join("config.toml"),
            "nothing there: toml, as re init writes"
        );
        std::fs::write(d.join("config.toml"), "[server]\nurl = \"http://toml:1\"\n").unwrap();
        assert_eq!(default_in(&d), d.join("config.toml"));
        assert_eq!(
            Config::load(&default_in(&d)).unwrap().server.url,
            "http://toml:1"
        );
        std::fs::write(d.join("config.yaml"), "server:\n  url: http://yaml:1\n").unwrap();
        assert_eq!(default_in(&d), d.join("config.yaml"));
        assert_eq!(
            Config::load(&default_in(&d)).unwrap().server.url,
            "http://yaml:1"
        );
    }

    #[test]
    fn a_yaml_config_saves_as_yaml_and_reads_back_the_same() {
        let d = cfg_dir("save");
        let p = d.join("config.yaml");
        let mut c = Config::default();
        c.server.url = "http://a:1".into();
        c.model.reasoning_effort = Some("high".into());
        Config::save(&p, &c).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.contains("url: http://a:1"), "written as YAML: {text}");
        let back = Config::load(&p).unwrap();
        assert_eq!(back.server.url, "http://a:1");
        assert_eq!(back.model.reasoning_effort.as_deref(), Some("high"));
        assert_eq!(back.model.top_k, c.model.top_k);
    }

    #[test]
    fn the_extension_picks_the_parser_and_unknown_keys_are_refused_in_both() {
        assert!(is_yaml(Path::new("a/config.yml")) && is_yaml(Path::new("config.yaml")));
        assert!(!is_yaml(Path::new("config.toml")) && !is_yaml(Path::new("config")));
        let d = cfg_dir("ext");
        let y = d.join("c.yaml");
        std::fs::write(&y, "serverr:\n  url: x\n").unwrap();
        let e = Config::load(&y).unwrap_err();
        assert!(format!("{e:#}").contains("unknown field"), "{e:#}");
        // YAML text in a .toml file is parsed as TOML, and fails as TOML.
        let t = d.join("c.toml");
        std::fs::write(&t, "server:\n  url: x\n").unwrap();
        assert!(Config::load(&t).is_err());
    }
}
