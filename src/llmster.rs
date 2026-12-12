//! Model discovery against a llmster (LM Studio) / OpenAI-compatible server.
//!
//! Active-model detection: `GET /api/v1/models` exposes `loaded_instances` per model —
//! the first LLM with a loaded instance is the active one. Falls back to the plain
//! OpenAI `/v1/models` list when the native API is unavailable (e.g. other servers).

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;

#[derive(Debug, Clone)]
pub struct ModelInfo {
    /// Model id to send in chat requests.
    pub id: String,
    pub display_name: String,
    /// Has at least one running instance on the server.
    pub loaded: bool,
    pub context_length: Option<u64>,
    /// True when this model comes from GitHub Copilot rather than the local server; drives
    /// per-model routing in [`crate::openai::LlmClient`] and a tag in the picker.
    pub via_copilot: bool,
    /// False for Copilot models that don't serve /chat/completions (re's only wire today):
    /// listed but dimmed with a reason so users don't pin them blind. Local models are
    /// always true.
    pub chat_completions: bool,
}

#[derive(Debug, Clone)]
pub struct ServerClient {
    http: reqwest::Client,
    base_url: String,
    token: Option<String>,
}

// ---- native API shapes (GET /api/v1/models) --------------------------------

#[derive(Debug, Deserialize)]
struct NativeList {
    #[serde(default)]
    models: Vec<NativeModel>,
}

#[derive(Debug, Deserialize)]
struct NativeModel {
    key: String,
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(rename = "display_name", default)]
    display_name: Option<String>,
    #[serde(rename = "loaded_instances", default)]
    loaded_instances: Vec<NativeInstance>,
}

#[derive(Debug, Deserialize)]
struct NativeInstance {
    #[serde(default)]
    config: NativeConfig,
}

#[derive(Debug, Default, Deserialize)]
struct NativeConfig {
    #[serde(rename = "context_length", default)]
    context_length: Option<u64>,
}

// ---- OpenAI shapes (GET /v1/models) -----------------------------------------

#[derive(Debug, Deserialize)]
struct OaiList {
    data: Vec<OaiModel>,
}

#[derive(Debug, Deserialize)]
struct OaiModel {
    id: String,
    #[serde(default)]
    display_name: Option<String>,
}

impl ServerClient {
    pub fn new(base_url: &str, token: &str) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(5))
            .build()
            .expect("reqwest client");
        Self {
            http,
            base_url: base_url.trim().trim_end_matches('/').to_string(),
            token: if token.is_empty() {
                None
            } else {
                Some(token.to_string())
            },
        }
    }

    async fn get_json(&self, path: &str) -> Result<reqwest::Response> {
        let mut req = self.http.get(format!("{}{}", self.base_url, path));
        if let Some(t) = &self.token {
            req = req.header(reqwest::header::AUTHORIZATION, format!("Bearer {t}"));
        }
        let resp = req.send().await.with_context(|| {
            format!(
                "cannot reach server at {}{} (is llmster running? try `re probe`)",
                self.base_url, path
            )
        })?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(anyhow!(
                "GET {} → HTTP {}: {}",
                path,
                status.as_u16(),
                snippet(&body)
            ));
        }
        Ok(resp)
    }

    /// All LLMs the server knows about. Prefers the native API (has load state),
    /// falls back to OpenAI `/v1/models`.
    pub async fn list_models(&self) -> Result<Vec<ModelInfo>> {
        match self.get_json("/api/v1/models").await {
            Ok(resp) => {
                let parsed: NativeList = resp.json().await.context("parsing /api/v1/models")?;
                Ok(parsed
                    .models
                    .into_iter()
                    .filter(|m| m.kind.as_deref() != Some("embedding"))
                    .map(|m| ModelInfo {
                        id: m.key.clone(),
                        display_name: m.display_name.unwrap_or_else(|| m.key.clone()),
                        loaded: !m.loaded_instances.is_empty(),
                        context_length: m
                            .loaded_instances
                            .first()
                            .and_then(|i| i.config.context_length),
                        via_copilot: false,
                        chat_completions: true,
                    })
                    .collect())
            }
            Err(e) => {
                tracing::debug!("native /api/v1/models failed ({e}); trying /v1/models");
                let resp = self.get_json("/v1/models").await?;
                let parsed: OaiList = resp.json().await.context("parsing /v1/models")?;
                Ok(parsed
                    .data
                    .into_iter()
                    .map(|m| ModelInfo {
                        id: m.id.clone(),
                        display_name: m.display_name.unwrap_or_else(|| m.id.clone()),
                        loaded: false,
                        context_length: None,
                        via_copilot: false,
                        chat_completions: true,
                    })
                    .collect())
            }
        }
    }

    /// Resolve the model id to use for chat given an optional config override.
    pub async fn resolve_model(&self, override_name: &str) -> Result<(String, Option<ModelInfo>)> {
        let models = self.list_models().await?;
        if !override_name.is_empty() {
            // exact match wins; otherwise trust the user's id as-is (server validates it)
            if let Some(m) = models
                .iter()
                .find(|m| m.id == override_name || m.display_name == override_name)
            {
                return Ok((m.id.clone(), Some(m.clone())));
            }
            return Ok((override_name.to_string(), None));
        }
        // auto: loaded instance first, else the first listed model
        let pick = models
            .iter()
            .find(|m| m.loaded)
            .cloned()
            .or_else(|| models.first().cloned());
        match pick {
            Some(m) => {
                let id = m.id.clone();
                Ok((id, Some(m)))
            }
            None => bail!(
                "no models available on {} — load one in LM Studio or set [model].name",
                self.base_url
            ),
        }
    }
}

fn snippet(s: &str) -> String {
    let s = s.trim();
    if s.chars().count() > 400 {
        format!("{}…", s.chars().take(400).collect::<String>())
    } else {
        s.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_native_list_with_loaded_instance() {
        let json = r#"{
            "models": [
                {"key":"strix/hallo-30b","type":"llm","display_name":"Strix Hallo 30B",
                 "loaded_instances":[{"id":"strix/hallo-30b","config":{"context_length":16384}}]},
                {"key":"deepseek-r1","type":"llm","loaded_instances":[]},
                {"key":"nomic-embed-v1.5","type":"embedding","loaded_instances":[]}
            ]}"#;
        let parsed: NativeList = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.models.len(), 3);
        // replicate the filter/map from list_models
        let mapped: Vec<ModelInfo> = parsed
            .models
            .into_iter()
            .filter(|m| m.kind.as_deref() != Some("embedding"))
            .map(|m| ModelInfo {
                id: m.key.clone(),
                display_name: m.display_name.unwrap_or_else(|| m.key.clone()),
                loaded: !m.loaded_instances.is_empty(),
                context_length: m
                    .loaded_instances
                    .first()
                    .and_then(|i| i.config.context_length),
                via_copilot: false,
                chat_completions: true,
            })
            .collect();
        assert_eq!(mapped.len(), 2);
        assert_eq!(mapped[0].id, "strix/hallo-30b");
        assert!(mapped[0].loaded);
        assert_eq!(mapped[0].context_length, Some(16384));
        assert!(!mapped[1].loaded);
    }

    #[test]
    fn parses_oai_list() {
        let parsed: OaiList = serde_json::from_str(r#"{"data":[{"id":"a/b"}]}"#).unwrap();
        assert_eq!(parsed.data[0].id, "a/b");
    }
}
