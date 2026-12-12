//! GitHub Copilot provider: OAuth device-flow login (github.com **and** GitHub
//! Enterprise), plan-specific endpoint discovery, and model listing.
//!
//! Design notes (mirrors what oh-my-pi / opencode do in practice):
//! - The Copilot API (`api.githubcopilot.com`) is OpenAI-compatible at
//!   `/chat/completions` (no `/v1` prefix) and lists models at `/models`.
//! - Auth is a GitHub OAuth **device flow**. Two client ids are used:
//!     * public github.com → the minimal-grant OpenCode app (`read:user` only):
//!       enterprise orgs that restrict OAuth apps block broad historic grants.
//!     * GitHub Enterprise → the GitHub-owned Copilot CLI client, because a
//!       private GHE instance runs its own OAuth registry and rejects clients
//!       registered on github.com.
//! - The plan-specific API endpoint is discovered via
//!   `GET {github_api}/copilot_internal/user` → `endpoints.api`. Fallback for
//!   enterprise domains is `https://copilot-api.<domain>`; `[copilot]
//!   api_endpoint` in the config overrides everything.
//! - Requests must carry a Copilot identity (User-Agent / Editor-Version /
//!   Copilot-Integration-Id / Openai-Intent); some orgs gate premium models
//!   per client surface, so chat uses the `copilot-chat` integration id while
//!   discovery keeps the CLI one.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::llmster::ModelInfo;

/// Version string used in the Copilot identity headers (`copilot/<v>`).
pub const CLI_VERSION: &str = "1.0.82";

/// Minimal-grant OAuth app for public github.com device login (read:user only —
/// enterprise orgs that restrict OAuth apps block broad historic grants).
pub const CLIENT_ID_PUBLIC: &str = "Ov23li8tweQw6odWQebz";
/// GitHub-owned Copilot CLI client. Private GHE instances run their own OAuth
/// registry and reject github.com-registered clients, so enterprise logins keep
/// this one.
pub const CLIENT_ID_ENTERPRISE: &str = "Ov23ctDVkRmgkPke0Mmm";

/// Scope requested during login (minimal: identity only).
const OAUTH_SCOPE: &str = "read:user";

// ---------------------------------------------------------------------------
// Pure helpers (unit-tested)
// ---------------------------------------------------------------------------

/// Accepts `ghe.corp.com`, `https://ghe.corp.com/` or a full URL; returns the
/// lower-cased hostname. None for blank/unparseable input.
pub fn normalize_domain(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    let with_scheme = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    };
    let url = reqwest::Url::parse(&with_scheme).ok()?;
    let host = url.host_str()?.to_ascii_lowercase();
    if host.is_empty() { None } else { Some(host) }
}

/// True for the public GitHub hosts (everything else counts as enterprise).
pub fn is_public_github(host: &str) -> bool {
    matches!(
        host.trim().to_ascii_lowercase().as_str(),
        "github.com" | "www.github.com" | "api.github.com"
    )
}

/// Copilot API base URL for a (possibly enterprise) domain.
/// Public → `https://api.githubcopilot.com`; GHE → `https://copilot-api.<domain>`
/// (a domain that already starts with `copilot-api.` is kept as-is).
pub fn copilot_base_url(domain: Option<&str>) -> String {
    match domain
        .map(str::trim)
        .filter(|d| !d.is_empty() && !is_public_github(d))
    {
        None => "https://api.githubcopilot.com".into(),
        Some(d) => {
            let host = if d.starts_with("copilot-api.") {
                d.to_string()
            } else {
                format!("copilot-api.{d}")
            };
            format!("https://{host}")
        }
    }
}

/// GitHub REST API base for the account a token belongs to. GHE Server serves its REST API
/// under `/api/v3`; GHE Cloud tenants (`<tenant>.ghe.com`, data residency) use
/// `https://api.<tenant>.ghe.com` (best effort — `[copilot] api_endpoint` overrides the
/// discovered Copilot endpoint when auto-detection fails).
pub fn github_api_base(domain: Option<&str>) -> String {
    match domain
        .map(str::trim)
        .filter(|d| !d.is_empty() && !is_public_github(d))
    {
        None => "https://api.github.com".into(),
        Some(d) if d.ends_with(".ghe.com") && !d.starts_with("api.") => format!("https://api.{d}"),
        Some(d) => format!("https://{d}/api/v3"),
    }
}

/// OAuth client id for the device flow: minimal-grant app on github.com, the
/// GitHub-owned CLI client on enterprise instances (own OAuth registry).
pub fn client_id_for(domain: Option<&str>) -> &'static str {
    match domain
        .map(str::trim)
        .filter(|d| !d.is_empty() && !is_public_github(d))
    {
        None => CLIENT_ID_PUBLIC,
        Some(_) => CLIENT_ID_ENTERPRISE,
    }
}

/// Extract the plan-specific Copilot endpoint advertised by
/// `copilot_internal/user` (`endpoints.api`). Best effort: any shape mismatch → None.
pub fn parse_account_endpoint(json: &Value) -> Option<String> {
    let ep = json.pointer("/endpoints/api").and_then(Value::as_str)?;
    normalize_https_url(ep)
}

/// Keep only well-formed `https://` URLs with a host, trailing slashes stripped.
pub fn normalize_https_url(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if !trimmed.starts_with("https://") {
        return None;
    }
    let url = reqwest::Url::parse(trimmed).ok()?;
    if url.scheme() != "https" || url.host_str()?.is_empty() {
        return None;
    }
    Some(trimmed.trim_end_matches('/').to_string())
}

/// Outcome of one device-flow token poll (the error field of a 200/4xx response).
#[derive(Debug, PartialEq, Eq)]
pub enum PollOutcome {
    /// Got the access token.
    Success(String),
    /// User has not approved yet — keep polling at the current interval.
    Pending,
    /// Server asked us to slow down (interval += 5 s per oh-my-pi/GitHub guidance).
    SlowDown,
    /// Device code expired or the user denied — give up.
    Fatal(String),
}

/// Classify one token-poll response body. Pure so the polling loop stays testable.
pub fn classify_poll(body: &Value) -> PollOutcome {
    if let Some(tok) = body.get("access_token").and_then(Value::as_str) {
        if !tok.is_empty() {
            return PollOutcome::Success(tok.to_string());
        }
    }
    match body.get("error").and_then(Value::as_str).unwrap_or("") {
        "" => PollOutcome::Fatal(format!("no access_token in response: {body}")),
        "authorization_pending" => PollOutcome::Pending,
        "slow_down" => PollOutcome::SlowDown,
        other => PollOutcome::Fatal(other.to_string()),
    }
}

/// Map the Copilot `/models` payload to [`ModelInfo`]s. Lenient: unknown shapes
/// yield an empty list rather than an error; context length prefers
/// `capabilities.limits.max_context_window_tokens`, then `max_input_tokens`.
pub fn parse_models(json: &Value) -> Vec<ModelInfo> {
    json.get("data")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|m| {
                    let id = m.get("id").and_then(Value::as_str)?;
                    if id.is_empty() {
                        return None;
                    }
                    let display_name = m
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(id)
                        .to_string();
                    let context_length = m
                        .pointer("/capabilities/limits/max_context_window_tokens")
                        .or_else(|| m.pointer("/capabilities/limits/max_input_tokens"))
                        .and_then(Value::as_u64);
                    // re speaks /chat/completions today. Models that don't list it
                    // (e.g. gpt-5.6-luna → /responses only) are still listed — the API
                    // may add support later — but flagged so the UI can dim them.
                    let endpoints = m
                        .get("supported_endpoints")
                        .and_then(Value::as_array)
                        .map(|a| {
                            a.iter()
                                .filter_map(Value::as_str)
                                .any(|e| e == "/chat/completions")
                        })
                        .unwrap_or(false);
                    Some(ModelInfo {
                        id: id.to_string(),
                        display_name,
                        // Everything listed by /models is usable; "loaded" keeps its
                        // meaning for the local-server path only.
                        loaded: true,
                        context_length,
                        via_copilot: true,
                        chat_completions: endpoints,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Stored credentials
// ---------------------------------------------------------------------------

/// What `re auth login` persists (state dir, mode 0600 — never the config file).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredAuth {
    pub token: String,
    /// Enterprise domain this token was issued by (`None` = github.com).
    #[serde(default)]
    pub enterprise_domain: Option<String>,
    /// Discovered plan-specific Copilot API endpoint (best effort at login time).
    #[serde(default)]
    pub api_endpoint: Option<String>,
}

/// Path of the credential file: `$XDG_STATE_HOME/re/copilot-auth.json`.
pub fn auth_path() -> Option<PathBuf> {
    dirs::state_dir().map(|d| d.join("re").join("copilot-auth.json"))
}

/// On-disk shape since multi-account support: a list of logins, most recent **last**
/// (the default pick when no host is configured). The legacy single-object format is
/// still read (migrated on the next write) so existing credentials keep working.
#[derive(Serialize)]
struct AuthFile {
    sessions: Vec<StoredAuth>,
}

pub fn load_sessions(path: &std::path::Path) -> Result<Vec<StoredAuth>> {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            let v: Value = serde_json::from_str(&text).context("parsing copilot auth file")?;
            if let Some(rows) = v.get("sessions").and_then(Value::as_array) {
                Ok(rows
                    .iter()
                    .filter_map(|r| serde_json::from_value::<StoredAuth>(r.clone()).ok())
                    .collect())
            } else if v.get("token").is_some() {
                // Legacy single-login file.
                let a: StoredAuth =
                    serde_json::from_value(v).context("parsing copilot auth file")?;
                Ok(vec![a])
            } else {
                Err(anyhow!("unrecognised copilot auth file {}", path.display()))
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(anyhow!("reading {}: {e}", path.display())),
    }
}

/// Write with 0600 permissions (tmp + rename, like the config save). An empty list
/// removes the file instead of writing an empty session list.
pub fn save_sessions(path: &std::path::Path, sessions: &[StoredAuth]) -> Result<()> {
    if sessions.is_empty() {
        match std::fs::remove_file(path) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        }
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let text = serde_json::to_string_pretty(&AuthFile {
        sessions: sessions.to_vec(),
    })?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text.as_bytes())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Two credentials belong to the same account when their hosts match exactly
/// (`None` = github.com). Unlike [`same_host`] this never conflates instances.
fn same_account(a: Option<&str>, b: Option<&str>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => x.eq_ignore_ascii_case(y),
        _ => false,
    }
}

/// Insert `auth` replacing any login for the same host; the new entry goes last so it
/// becomes the default when no host is configured.
pub fn upsert_session(list: &mut Vec<StoredAuth>, auth: StoredAuth) {
    list.retain(|a| {
        !same_account(
            a.enterprise_domain.as_deref(),
            auth.enterprise_domain.as_deref(),
        )
    });
    list.push(auth);
}

/// Remove the login for `domain` (None = github.com); true when one was removed.
pub fn remove_session(list: &mut Vec<StoredAuth>, domain: Option<&str>) -> bool {
    let before = list.len();
    list.retain(|a| !same_account(a.enterprise_domain.as_deref(), domain));
    list.len() != before
}

/// The session whose credentials apply: the one for `domain` when a host is given
/// (an explicit github.com matches the hostless entry), else the most recent login.
pub fn pick_session<'a>(list: &'a [StoredAuth], domain: Option<&str>) -> Option<&'a StoredAuth> {
    match domain.map(str::trim).filter(|d| !d.is_empty()) {
        Some(d) if is_public_github(d) => list.iter().find(|a| a.enterprise_domain.is_none()),
        Some(d) => list.iter().find(|a| {
            same_account(
                a.enterprise_domain.as_deref(),
                Some(&d.to_ascii_lowercase()),
            )
        }),
        None => list.last(),
    }
}

// ---------------------------------------------------------------------------
// Token resolution (config → saved auth → `gh` CLI → $GITHUB_TOKEN)
// ---------------------------------------------------------------------------

/// True when the requested `domain` and a saved credential's host refer to the same GitHub
/// instance: no domain matches anything (including github.com), an explicit public domain
/// matches only "no enterprise host", otherwise the hosts must be equal.
pub fn same_host(domain: Option<&str>, saved_domain: Option<&str>) -> bool {
    match (
        domain.map(str::trim).filter(|d| !d.is_empty()),
        saved_domain,
    ) {
        (None, None) | (Some(_), None) => true,
        (Some(d), Some(h)) => normalize_domain(d).as_deref() == Some(h),
        (None, Some(_)) => false,
    }
}

/// Resolve a GitHub token for the configured host. Order: explicit config token,
/// saved `re auth login` credentials, the `gh` CLI's token, `$GITHUB_TOKEN`.
pub async fn resolve_token(cfg_token: &str, domain: Option<&str>) -> Result<String> {
    let t = cfg_token.trim();
    if !t.is_empty() {
        return Ok(t.to_string());
    }
    if let Some(p) = auth_path() {
        if let Ok(list) = load_sessions(&p) {
            // Only reuse saved creds when they match the configured host (most recent first).
            for a in list.iter().rev() {
                if !a.token.is_empty() && same_host(domain, a.enterprise_domain.as_deref()) {
                    return Ok(a.token.clone());
                }
            }
        }
    }
    // `gh auth token` (works for github.com and --host <ghe>).
    let mut cmd = tokio::process::Command::new("gh");
    cmd.arg("auth").arg("token");
    if let Some(d) = domain
        .map(str::trim)
        .filter(|d| !d.is_empty() && !is_public_github(d))
    {
        cmd.arg("--host").arg(d);
    }
    if let Ok(out) = cmd.output().await {
        if out.status.success() {
            let tok = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !tok.is_empty() {
                return Ok(tok);
            }
        }
    }
    if let Ok(t) = std::env::var("GITHUB_TOKEN") {
        if !t.trim().is_empty() {
            return Ok(t.trim().to_string());
        }
    }
    bail!("no GitHub token found — run `re auth login` (or set [copilot] token / $GITHUB_TOKEN)")
}

/// Everything re needs to talk to Copilot for one host: an access token and the API base that
/// belongs to it.
#[derive(Debug, Clone)]
pub struct Connection {
    pub token: String,
    pub api_base: String,
    /// GitHub REST base of the same account/tenant (`copilot_internal/user` lives here).
    pub github_api: String,
}

/// Resolve the token **and** endpoint together — the host matters to both, so they cannot be
/// resolved independently. Host: `[copilot] enterprise_domain`, else the saved `re auth login`
/// credential's host (without this fallback a GHE login would be ignored whenever the config key
/// is empty and models would silently come from github.com instead). Token: explicit config →
/// saved creds (host-checked) → `gh` CLI → `$GITHUB_TOKEN`. Endpoint: config override → the
/// saved login's discovered endpoint → probe via `copilot_internal/user` → derived from the host.
pub async fn connect(
    cfg_token: &str,
    cfg_domain: Option<&str>,
    cfg_api_endpoint: Option<&str>,
) -> Result<Connection> {
    let sessions = match auth_path() {
        Some(p) => load_sessions(&p)?,
        None => Vec::new(),
    };
    // Host: the configured one wins; else the most recent login's (a GHE login must not
    // fall back to github.com just because [copilot] enterprise_domain is empty).
    let cfg_host = normalize_domain(cfg_domain.unwrap_or(""));
    let session = pick_session(&sessions, cfg_host.as_deref());
    let domain = cfg_host.or_else(|| session.and_then(|a| a.enterprise_domain.clone()));
    // Token, tracking whether it came from the saved login: only then is its discovered
    // endpoint (if any) guaranteed to belong to the same account.
    let (token, saved_used) = match cfg_token.trim() {
        "" => match session.filter(|a| !a.token.is_empty()) {
            Some(a) => (a.token.clone(), true),
            None => (resolve_token(cfg_token, domain.as_deref()).await?, false),
        },
        t => (t.to_string(), false),
    };
    let api_base = match cfg_api_endpoint.map(str::trim).filter(|s| !s.is_empty()) {
        Some(ep) => ep.to_string(),
        None => {
            let from_login = saved_used
                .then(|| session.and_then(|a| a.api_endpoint.clone()))
                .flatten();
            match from_login {
                Some(ep) => ep,
                None => detect_api_endpoint(&token, &github_api_base(domain.as_deref()))
                    .await
                    .unwrap_or_else(|| copilot_base_url(domain.as_deref())),
            }
        }
    };
    let github_api = github_api_base(domain.as_deref());
    Ok(Connection {
        token,
        api_base,
        github_api,
    })
}

// ---------------------------------------------------------------------------
// Network: device flow, endpoint discovery, model listing
// ---------------------------------------------------------------------------

fn http() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .build()
        .expect("reqwest client")
}

/// Identity headers every Copilot API request carries. `integration_id` selects
/// the chat surface (`copilot-chat`) or discovery (`copilot-developer-cli`).
pub fn identity_headers(integration_id: &str) -> Vec<(String, String)> {
    vec![
        ("User-Agent".into(), format!("copilot/{CLI_VERSION}")),
        ("Editor-Version".into(), format!("copilot/{CLI_VERSION}")),
        ("Copilot-Integration-Id".into(), integration_id.into()),
        ("Openai-Intent".into(), "conversation-agent".into()),
    ]
}

#[derive(Debug, Clone)]
pub struct DeviceCode {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    /// Seconds between polls (GitHub says ≥ 5; slow_down adds 5).
    pub interval: u64,
    pub expires_in: u64,
}

/// Percent-encode one `application/x-www-form-urlencoded` value (avoids pulling in a
/// url-encoding dependency for four known-safe fields).
fn form_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn post_form(
    http: &reqwest::Client,
    url: &str,
    fields: &[(&str, &str)],
) -> reqwest::RequestBuilder {
    let body = fields
        .iter()
        .map(|(k, v)| format!("{}={}", form_encode(k), form_encode(v)))
        .collect::<Vec<_>>()
        .join("&");
    http.post(url)
        .header("Accept", "application/json")
        .header(
            reqwest::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        )
        .body(body)
}

/// POST `{login_base}/login/device/code` — e.g. `https://github.com`, or a GHE
/// host for enterprise logins (they run their own OAuth registry).
pub async fn start_device_flow(login_base: &str, client_id: &str) -> Result<DeviceCode> {
    let resp = post_form(
        &http(),
        &format!("{}/login/device/code", login_base.trim_end_matches('/')),
        &[("client_id", client_id), ("scope", OAUTH_SCOPE)],
    )
    .send()
    .await
    .with_context(|| format!("cannot reach {login_base} for device login"))?;
    let status = resp.status();
    let body: Value = resp.json().await.context("bad device-code response")?;
    if !status.is_success() {
        bail!(
            "device code request failed (HTTP {}): {}",
            status.as_u16(),
            body.get("error_description")
                .or_else(|| body.get("error"))
                .and_then(Value::as_str)
                .unwrap_or("?")
        );
    }
    let field = |k: &str| {
        body.get(k)
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| anyhow!("device-code response missing `{k}`"))
    };
    Ok(DeviceCode {
        device_code: field("device_code")?,
        user_code: field("user_code")?,
        verification_uri: field("verification_uri")?,
        interval: body.get("interval").and_then(Value::as_u64).unwrap_or(5),
        expires_in: body
            .get("expires_in")
            .and_then(Value::as_u64)
            .unwrap_or(900),
    })
}

/// Poll `{login_base}/login/oauth/access_token` until the user approves.
/// `on_tick` reports progress (printed by the CLI); returns the access token.
pub async fn poll_device_token<F>(
    login_base: &str,
    client_id: &str,
    code: &DeviceCode,
    mut on_tick: F,
) -> Result<String>
where
    F: FnMut(&str),
{
    let http = http();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(code.expires_in.max(30));
    let mut interval = code.interval.max(1);
    loop {
        tokio::time::sleep(Duration::from_secs(interval)).await;
        if tokio::time::Instant::now() > deadline {
            bail!("device login timed out — run `re auth login` again");
        }
        let resp = post_form(
            &http,
            &format!(
                "{}/login/oauth/access_token",
                login_base.trim_end_matches('/')
            ),
            &[
                ("client_id", client_id),
                ("device_code", code.device_code.as_str()),
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
            ],
        )
        .send()
        .await?;
        let body: Value = resp.json().await.context("bad token response")?;
        match classify_poll(&body) {
            PollOutcome::Success(tok) => return Ok(tok),
            PollOutcome::Pending => on_tick("waiting for you to approve in the browser…"),
            PollOutcome::SlowDown => {
                interval += 5;
                on_tick("slowing down polling (server asked)");
            }
            PollOutcome::Fatal(e) => bail!("device login failed: {e}"),
        }
    }
}

/// Discover the plan-specific Copilot endpoint via `copilot_internal/user`.
/// Best effort — None when the probe fails or the shape is unexpected.
pub async fn detect_api_endpoint(token: &str, github_api: &str) -> Option<String> {
    let resp = http()
        .get(format!(
            "{}/copilot_internal/user",
            github_api.trim_end_matches('/')
        ))
        .header("Accept", "application/json")
        .header("Authorization", format!("Bearer {token}"))
        .header("User-Agent", format!("copilot/{CLI_VERSION}"))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let body: Value = resp.json().await.ok()?;
    parse_account_endpoint(&body)
}

/// Premium-request consumption for the billing period, from `copilot_internal/user`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Quota {
    /// Requests consumed so far (`entitlement - remaining`; may exceed `limit` on overage).
    pub used: u64,
    /// The plan's allowance. Meaningless when `unlimited`.
    pub limit: u64,
    pub unlimited: bool,
}

/// Read `quota_snapshots.premium_interactions`. None when the account reports no such
/// quota (e.g. org-managed seats) or the shape is unexpected — the caller hides the bar
/// rather than inventing a limit.
pub fn parse_quota(json: &Value) -> Option<Quota> {
    let q = json.pointer("/quota_snapshots/premium_interactions")?;
    if q.get("unlimited").and_then(Value::as_bool) == Some(true) {
        return Some(Quota {
            used: 0,
            limit: 0,
            unlimited: true,
        });
    }
    let limit = q.get("entitlement").and_then(Value::as_f64)?;
    if limit <= 0.0 {
        return None;
    }
    // `credits_used` (token-based billing tenants) is the exact figure the billing page shows;
    // otherwise derive it from `remaining`.
    let used = match q.get("credits_used").and_then(Value::as_f64) {
        Some(c) => c,
        None => limit - q.get("remaining").and_then(Value::as_f64)?,
    };
    Some(Quota {
        used: used.max(0.0).round() as u64,
        limit: limit.round() as u64,
        unlimited: false,
    })
}

/// `GET {github_api}/copilot_internal/user` → premium quota. Best effort: None on any failure.
pub async fn fetch_quota(token: &str, github_api: &str) -> Option<Quota> {
    let resp = http()
        .get(format!(
            "{}/copilot_internal/user",
            github_api.trim_end_matches('/')
        ))
        .header("Accept", "application/json")
        .header("Authorization", format!("Bearer {token}"))
        .header("User-Agent", format!("copilot/{CLI_VERSION}"))
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    parse_quota(&resp.json::<Value>().await.ok()?)
}

/// List Copilot models (`GET {api_base}/models`) with the CLI discovery identity.
pub async fn list_models(api_base: &str, token: &str) -> Result<Vec<ModelInfo>> {
    let mut req = http()
        .get(format!("{}/models", api_base.trim_end_matches('/')))
        .header("Accept", "application/json")
        .header("Authorization", format!("Bearer {token}"));
    for (k, v) in identity_headers("copilot-developer-cli") {
        req = req.header(k, v);
    }
    let resp = req.send().await.context("cannot reach the Copilot API")?;
    let status = resp.status();
    if !status.is_success() {
        let text = resp.text().await.unwrap_or_default();
        bail!(
            "Copilot /models failed (HTTP {}): {}",
            status.as_u16(),
            text.chars().take(300).collect::<String>()
        );
    }
    let body: Value = resp.json().await.context("bad /models response")?;
    Ok(parse_models(&body))
}

/// Full login orchestration for `re auth login`: device flow → endpoint probe.
/// Returns the credentials to persist. `login_base`/`github_api` default to
/// github.com unless an enterprise domain is given (tests pass local bases).
pub async fn login(domain: Option<&str>, login_base: &str, github_api: &str) -> Result<StoredAuth> {
    let client_id = client_id_for(domain);
    let code = start_device_flow(login_base, client_id).await?;
    println!(
        "open {} and enter code: {}",
        code.verification_uri, code.user_code
    );
    let token = poll_device_token(login_base, client_id, &code, |m| {
        println!("{m}");
    })
    .await?;
    println!("authorized.");

    // Best-effort endpoint discovery (GHE instances may not expose the probe).
    let api_endpoint = detect_api_endpoint(&token, github_api).await;
    Ok(StoredAuth {
        token,
        enterprise_domain: normalize_host(domain),
        api_endpoint,
    })
}

/// Build the credential to store for a freshly issued token: probe the plan-specific
/// endpoint (best effort — GHE instances may not expose it) and normalise the host.
/// `domain` None or public = github.com. Used by the TUI `/login` flow (the CLI's
/// [`login`] takes an injectable API base for its offline tests instead).
pub async fn stored_for(token: String, domain: Option<&str>) -> StoredAuth {
    let api_endpoint = detect_api_endpoint(&token, &github_api_base(domain)).await;
    StoredAuth {
        token,
        enterprise_domain: normalize_host(domain),
        api_endpoint,
    }
}

/// The host a login belongs to, normalised: `None` for github.com (and blanks).
fn normalize_host(domain: Option<&str>) -> Option<String> {
    domain
        .map(str::trim)
        .filter(|d| !d.is_empty() && !is_public_github(d))
        .map(str::to_lowercase)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn domain_normalization() {
        assert_eq!(
            normalize_domain("GHE.Corp.example.com").as_deref(),
            Some("ghe.corp.example.com")
        );
        assert_eq!(
            normalize_domain("https://git.corp.io/some/path/").as_deref(),
            Some("git.corp.io")
        );
        assert_eq!(normalize_domain(""), None);
        assert_eq!(normalize_domain("   "), None);
    }

    #[test]
    fn public_vs_enterprise_classification() {
        for h in [
            "github.com",
            "www.github.com",
            "api.github.com",
            " GitHub.COM ",
        ] {
            assert!(is_public_github(h), "{h}");
        }
        assert!(!is_public_github("ghe.corp.io"));
    }

    #[test]
    fn base_url_derivation() {
        assert_eq!(copilot_base_url(None), "https://api.githubcopilot.com");
        assert_eq!(
            copilot_base_url(Some("github.com")),
            "https://api.githubcopilot.com"
        );
        assert_eq!(
            copilot_base_url(Some("ghe.corp.io")),
            "https://copilot-api.ghe.corp.io"
        );
        // already-prefixed domains are kept as-is (no double prefix)
        assert_eq!(
            copilot_base_url(Some("copilot-api.ghe.corp.io")),
            "https://copilot-api.ghe.corp.io"
        );
        assert_eq!(github_api_base(None), "https://api.github.com");
        assert_eq!(
            github_api_base(Some("ghe.corp.io")),
            "https://ghe.corp.io/api/v3"
        );
        assert_eq!(
            github_api_base(Some("acme.ghe.com")),
            "https://api.acme.ghe.com"
        );
        assert_eq!(
            github_api_base(Some("api.acme.ghe.com")),
            "https://api.acme.ghe.com/api/v3"
        );
    }

    #[test]
    fn quota_is_parsed_defensively() {
        let j = json!({"quota_snapshots":{"premium_interactions":
            {"entitlement":300,"remaining":158,"unlimited":false}}});
        assert_eq!(
            parse_quota(&j),
            Some(Quota {
                used: 142,
                limit: 300,
                unlimited: false
            })
        );
        // overage: remaining below zero → used above the limit
        let j =
            json!({"quota_snapshots":{"premium_interactions":{"entitlement":300,"remaining":-12}}});
        assert_eq!(parse_quota(&j).map(|q| q.used), Some(312));
        let j = json!({"quota_snapshots":{"premium_interactions":{"unlimited":true}}});
        assert!(parse_quota(&j).unwrap().unlimited);
        // token-based billing: the exact credits_used wins over the derived figure
        let j = json!({"quota_snapshots":{"premium_interactions":
            {"entitlement":50000,"remaining":42551,"credits_used":7449,"quota_remaining":42551.3}}});
        assert_eq!(
            parse_quota(&j),
            Some(Quota {
                used: 7449,
                limit: 50000,
                unlimited: false
            })
        );
        // no quota / zero entitlement / missing fields → nothing to show
        assert_eq!(parse_quota(&json!({})), None);
        assert_eq!(
            parse_quota(
                &json!({"quota_snapshots":{"premium_interactions":{"entitlement":0,"remaining":0}}})
            ),
            None
        );
        assert_eq!(
            parse_quota(&json!({"quota_snapshots":{"premium_interactions":{"entitlement":10}}})),
            None
        );
    }

    #[test]
    fn saved_credentials_match_the_requested_host() {
        // No host requested: anything matches (including a GHE-saved login).
        assert!(same_host(None, None));
        assert!(same_host(Some("github.com"), None));
        // A GHE-saved login never matches a github.com (or unspecified-host) request: the token
        // must not leak to a different instance. connect() resolves the host from the saved
        // login first, so this only guards direct resolve_token callers.
        assert!(!same_host(Some(""), Some("ghe.corp.io")));
        assert!(!same_host(None, Some("aptv.ghe.com")));
        assert!(!same_host(Some("github.com"), Some("aptv.ghe.com")));
        // … but matches its own tenant (case- and URL-insensitive).
        assert!(same_host(Some("APTV.GHE.com"), Some("aptv.ghe.com")));
        assert!(same_host(
            Some("https://aptv.ghe.com/"),
            Some("aptv.ghe.com")
        ));
    }

    #[test]
    fn client_id_switches_for_enterprise() {
        assert_eq!(client_id_for(None), CLIENT_ID_PUBLIC);
        assert_eq!(client_id_for(Some("github.com")), CLIENT_ID_PUBLIC);
        assert_eq!(client_id_for(Some("ghe.corp.io")), CLIENT_ID_ENTERPRISE);
    }

    #[test]
    fn account_endpoint_extraction() {
        let j = json!({"endpoints": {"api": "https://copilot-api.ghe.corp.io/"}});
        assert_eq!(
            parse_account_endpoint(&j).as_deref(),
            Some("https://copilot-api.ghe.corp.io")
        );
        // missing / malformed → None (best effort)
        assert_eq!(parse_account_endpoint(&json!({})), None);
        assert_eq!(
            parse_account_endpoint(&json!({"endpoints": {"api": "http://x"}})),
            None
        );
    }

    #[test]
    fn url_validation() {
        assert_eq!(
            normalize_https_url("https://a.io/x/"),
            Some("https://a.io/x".into())
        );
        assert_eq!(normalize_https_url("http://a.io"), None);
        assert_eq!(normalize_https_url("not a url"), None);
    }

    #[test]
    fn poll_classification() {
        assert!(matches!(
            classify_poll(&json!({"access_token": "gho_x"})),
            PollOutcome::Success(t) if t == "gho_x"
        ));
        assert_eq!(
            classify_poll(&json!({"error": "authorization_pending"})),
            PollOutcome::Pending
        );
        assert_eq!(
            classify_poll(&json!({"error": "slow_down"})),
            PollOutcome::SlowDown
        );
        assert!(matches!(
            classify_poll(&json!({"error": "expired_token"})),
            PollOutcome::Fatal(e) if e == "expired_token"
        ));
        // 200 with neither token nor error → fatal (unexpected shape)
        assert!(matches!(classify_poll(&json!({})), PollOutcome::Fatal(_)));
    }

    #[test]
    fn models_payload_mapping() {
        let j = json!({"data": [
            {"id": "gpt-4o", "name": "GPT-4o",
             "capabilities": {"limits": {"max_context_window_tokens": 128000, "max_output_tokens": 16384}}},
            {"id": "claude-sonnet-4.5", "name": "",
             "capabilities": {"limits": {"max_input_tokens": 200000}}},
            {"id": "no-caps"},                       // name falls back to id, no ctx length
            {"name": "missing id"}                   // dropped entirely
        ]});
        let models = parse_models(&j);
        assert_eq!(models.len(), 3);
        assert_eq!(models[0].id, "gpt-4o");
        assert_eq!(models[0].display_name, "GPT-4o");
        assert_eq!(models[0].context_length, Some(128_000));
        assert_eq!(models[1].display_name, "claude-sonnet-4.5"); // empty name → id
        assert_eq!(models[1].context_length, Some(200_000)); // max_input_tokens fallback
        assert_eq!(models[2].context_length, None);
        assert!(models.iter().all(|m| m.loaded));
        // No supported_endpoints in the fixture → flagged unusable (conservative default).
        assert!(models.iter().all(|m| !m.chat_completions));
        assert!(parse_models(&json!({})).is_empty());
    }

    #[test]
    fn models_flag_chat_completions_support() {
        // re speaks /chat/completions only; the picker/sidebar dim models that don't serve it.
        let j = json!({"data": [
            {"id": "claude-sonnet-5", "supported_endpoints": ["/v1/messages", "/chat/completions"]},
            {"id": "gpt-5.6-luna",    "supported_endpoints": ["/responses", "ws:/responses"]},
            {"id": "kimi-k3",         "supported_endpoints": ["/chat/completions"]}
        ]});
        let models = parse_models(&j);
        assert!(models[0].chat_completions, "claude: has /chat/completions");
        assert!(!models[1].chat_completions, "gpt-5.6-luna: /responses only");
        assert!(models[2].chat_completions);
    }

    fn auth(token: &str, host: Option<&str>) -> StoredAuth {
        StoredAuth {
            token: token.into(),
            enterprise_domain: host.map(Into::into),
            api_endpoint: None,
        }
    }

    #[test]
    fn auth_store_roundtrip_is_private() {
        let dir = std::env::temp_dir().join("re-copilot-auth-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("copilot-auth.json");
        let sessions = vec![auth("gho_test", Some("ghe.corp.io")), auth("gho_pub", None)];
        save_sessions(&path, &sessions).unwrap();
        let back = load_sessions(&path).unwrap();
        assert_eq!(back.len(), 2);
        assert_eq!(back[0].token, "gho_test");
        assert_eq!(back[1].enterprise_domain, None);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "credential file must be owner-only");
        }
        // An empty list removes the file rather than writing an empty one.
        save_sessions(&path, &[]).unwrap();
        assert!(!path.exists());
        assert!(
            load_sessions(&path).unwrap().is_empty(),
            "a missing file is no sessions"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn legacy_single_login_file_is_read() {
        let dir = std::env::temp_dir().join("re-copilot-auth-legacy");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("copilot-auth.json");
        // The pre-multi-account shape: one bare StoredAuth object.
        std::fs::write(
            &path,
            r#"{"token":"gho_old","enterprise_domain":"aptv.ghe.com","api_endpoint":"https://copilot-api.aptv.ghe.com"}"#,
        )
        .unwrap();
        let back = load_sessions(&path).unwrap();
        assert_eq!(back.len(), 1);
        assert_eq!(back[0].token, "gho_old");
        // …and a write migrates it to the list format.
        save_sessions(&path, &back).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"sessions\""), "{text}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn sessions_upsert_replace_pick_and_remove_by_host() {
        let mut list = vec![auth("gho_pub", None), auth("gho_ghe", Some("ghe.corp.io"))];
        // Re-login to ghe replaces in place of the old entry and moves it last (the default).
        upsert_session(&mut list, auth("gho_ghe2", Some("ghe.corp.io")));
        assert_eq!(list.len(), 2);
        assert_eq!(list[1].token, "gho_ghe2");
        // No host configured → the most recent login wins.
        assert_eq!(pick_session(&list, None).unwrap().token, "gho_ghe2");
        // Explicit hosts pick their own session (github.com matches the hostless entry).
        assert_eq!(
            pick_session(&list, Some("github.com")).unwrap().token,
            "gho_pub"
        );
        assert_eq!(
            pick_session(&list, Some("ghe.corp.io")).unwrap().token,
            "gho_ghe2"
        );
        assert!(pick_session(&list, Some("other.corp.io")).is_none());
        // Removal is host-exact: github.com never loses to a GHE request.
        assert!(remove_session(&mut list, Some("ghe.corp.io")));
        assert!(!remove_session(&mut list, Some("ghe.corp.io")));
        assert_eq!(list.len(), 1);
        assert!(
            remove_session(&mut list, None),
            "github.com session removed"
        );
        assert!(list.is_empty());
    }

    #[test]
    fn identity_headers_carry_cli_version() {
        let h = identity_headers("copilot-chat");
        assert!(h.contains(&("User-Agent".into(), format!("copilot/{CLI_VERSION}"))));
        assert!(
            h.iter()
                .any(|(k, v)| k == "Copilot-Integration-Id" && v == "copilot-chat")
        );
        assert!(h.iter().any(|(k, _)| k == "Openai-Intent"));
    }
}
