//! Named model providers: any number of OpenAI-compatible endpoints side by side.
//!
//! ```toml
//! [[provider]]
//! name = "mistral"
//! url = "https://api.mistral.ai"      # base URL, no /v1
//! model = "mistral-small-latest"
//! token_file = "$MISTRAL_API_KEY_FILE" # the token is read from the file this variable names
//! top_k = false                       # capability flags, see `ProviderConfig`
//! reasoning_effort = false
//! ```
//!
//! `re exec --provider mistral` selects one. A provider entry never holds a token itself: the
//! config may be committed, copied or printed. A secret store hands the token over either in a
//! variable (`token_env`) or, narrower, as a file whose path is in a variable (`token_file`), so
//! the token itself never enters any environment.

use anyhow::{Context, Result, bail};

use crate::openai::LlmClient;

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProviderConfig {
    /// The name `--provider` selects.
    pub name: String,
    /// Base URL of the OpenAI-compatible API, without the chat path.
    pub url: String,
    /// Chat completions path under `url`.
    pub chat_path: String,
    /// Default model id for this provider.
    pub model: String,
    /// Environment variable holding the bearer token; empty = no token.
    pub token_env: String,
    /// File holding the bearer token, read when the client is built. `$VAR` takes the path
    /// from that variable. Messages name the variable, never the path. Excludes `token_env`.
    pub token_file: String,
    /// The provider supports tool calls. When false, a run that names tools is refused.
    pub tools: bool,
    /// Send `stream_options.include_usage` to get token usage in streaming mode.
    pub stream_usage: bool,
    /// Send `top_k` when the model config sets it (non-standard; strict APIs reject it).
    pub top_k: bool,
    /// Send `reasoning_effort` when set (Qwen-style thinking control).
    pub reasoning_effort: bool,
}

impl Default for ProviderConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            url: String::new(),
            chat_path: "/v1/chat/completions".into(),
            model: String::new(),
            token_env: String::new(),
            token_file: String::new(),
            tools: true,
            stream_usage: true,
            top_k: true,
            reasoning_effort: true,
        }
    }
}

/// Which optional request fields a client sends. The default (all on) is what re sent before
/// providers existed, so a plain `[server]` setup behaves exactly as before.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Caps {
    pub stream_usage: bool,
    pub top_k: bool,
    pub reasoning_effort: bool,
}

impl Default for Caps {
    fn default() -> Self {
        Self {
            stream_usage: true,
            top_k: true,
            reasoning_effort: true,
        }
    }
}

impl ProviderConfig {
    pub fn caps(&self) -> Caps {
        Caps {
            stream_usage: self.stream_usage,
            top_k: self.top_k,
            reasoning_effort: self.reasoning_effort,
        }
    }

    /// The file `token_file` names, resolved (`$VAR` read from the environment); `None` for no
    /// token file. A worker's profile denies it.
    pub fn token_path(&self) -> Option<std::path::PathBuf> {
        let spec = self.token_file.trim();
        if spec.is_empty() {
            return None;
        }
        let path = match spec.strip_prefix('$') {
            Some(var) => std::env::var(var).ok()?,
            None => spec.to_string(),
        };
        Some(std::path::PathBuf::from(path.trim()))
    }

    /// The token from `token_file` or `token_env`; neither set means the provider needs none.
    pub fn token(&self) -> Result<String> {
        if !self.token_file.is_empty() {
            if !self.token_env.is_empty() {
                bail!(
                    "provider {}: set token_env or token_file, not both",
                    self.name
                );
            }
            return read_token_file(&self.name, &self.token_file, |v| std::env::var(v).ok());
        }
        if self.token_env.is_empty() {
            return Ok(String::new());
        }
        token_from_env(&self.name, &self.token_env, |v| std::env::var(v).ok())
    }

    /// A client for this provider; `url` overrides the configured base URL.
    pub fn client(&self, url: Option<&str>) -> Result<LlmClient> {
        let base = url.unwrap_or(&self.url);
        if base.is_empty() {
            bail!("provider {}: no url", self.name);
        }
        check_chat_path(&self.name, base, &self.chat_path)?;
        Ok(LlmClient::new(base, &self.token()?)
            .with_chat_path(&self.chat_path)
            .with_caps(self.caps()))
    }
}

/// Read the token from `spec`: a path, or `$VAR` naming a variable that holds the path.
/// Errors name the variable or say `token_file`; the path never appears, because errors reach
/// the run record.
/// The token in variable `var`, trimmed; unset or blank is an error naming the variable.
fn token_from_env(
    name: &str,
    var: &str,
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<String> {
    match lookup(var) {
        Some(t) if !t.trim().is_empty() => Ok(t.trim().to_string()),
        _ => bail!("provider {name}: ${var} is not set"),
    }
}

fn read_token_file(
    name: &str,
    spec: &str,
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<String> {
    let (path, label) = match spec.strip_prefix('$') {
        Some(var) => match lookup(var).filter(|p| !p.trim().is_empty()) {
            Some(p) => (p, format!("the file named by ${var}")),
            None => bail!("provider {name}: ${var} is not set"),
        },
        None => (spec.to_string(), "token_file".to_string()),
    };
    // io::Error's message carries the OS reason, not the path.
    let text = std::fs::read_to_string(path.trim())
        .map_err(|e| anyhow::anyhow!("provider {name}: cannot read {label}: {e}"))?;
    let token = text.trim();
    if token.is_empty() {
        bail!("provider {name}: {label} is empty");
    }
    Ok(token.to_string())
}

/// The client sends to `base + chat_path` as plain text. A path like `@evil.com/v1` would move
/// the request (and the token) to another host, so the joined URL must keep the base's scheme,
/// host and port, and the path must start with `/`.
fn check_chat_path(name: &str, base: &str, path: &str) -> Result<()> {
    if !path.starts_with('/') {
        bail!("provider {name}: chat_path must start with '/': {path}");
    }
    let base_url = reqwest::Url::parse(base.trim().trim_end_matches('/'))
        .with_context(|| format!("provider {name}: url {base}"))?;
    let joined = format!("{}{}", base.trim().trim_end_matches('/'), path);
    let full =
        reqwest::Url::parse(&joined).with_context(|| format!("provider {name}: url {joined}"))?;
    let origin = |u: &reqwest::Url| {
        (
            u.scheme().to_string(),
            u.host_str().map(str::to_string),
            u.port_or_known_default(),
        )
    };
    if origin(&full) != origin(&base_url)
        || !full.username().is_empty()
        || full.password().is_some()
    {
        bail!("provider {name}: chat_path {path} changes the host of {base}");
    }
    Ok(())
}

/// The provider called `name`, or an error naming the ones that exist.
pub fn find<'a>(providers: &'a [ProviderConfig], name: &str) -> Result<&'a ProviderConfig> {
    providers.iter().find(|p| p.name == name).with_context(|| {
        let names: Vec<&str> = providers.iter().map(|p| p.name.as_str()).collect();
        format!(
            "no provider named {name} (configured: {})",
            names.join(", ")
        )
    })
}

/// Names must be present and unique, so `--provider` is never ambiguous.
pub fn validate(providers: &[ProviderConfig]) -> Result<()> {
    for (i, p) in providers.iter().enumerate() {
        if p.name.trim().is_empty() {
            bail!("provider #{} has no name", i + 1);
        }
        if providers[..i].iter().any(|q| q.name == p.name) {
            bail!("provider {} is defined twice", p.name);
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "provider_tests.rs"]
mod tests;
