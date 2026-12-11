//! The web_fetch tool: keyless web search (Bing → DuckDuckGo HTML endpoints via curl) and
//! single-page fetching with SSRF guards. Async-native like bash; a fixed timeout keeps the
//! agent loop responsive when the network is slow or blocked. curl is used because its
//! TLS/HTTP2 fingerprint matches real browsers more closely than an embedded client; SERP
//! providers challenge non-browser fingerprints (some answer 202 with a JS page instead).

use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use serde_json::Value;

use super::fsops::arg_str;
use super::websearch::{
    collapse_ws, html_to_text, is_public_ip, parse_bing_results, parse_ddg_results,
    percent_encode, split_http_url, WebResult,
};
use super::{Registry, ToolOutcome, cap, first_line_capped};

const WEB_FETCH_DEFAULT_RESULTS: usize = 8;
pub(super) const WEB_FETCH_MAX_RESULTS_CAP: usize = 20;
const WEB_FETCH_TIMEOUT_SECS: u64 = 30;
/// A browser-like UA; bare client UAs get challenged more often. Sent verbatim by curl,
/// which keeps the request byte-identical to what a real browser sends.
const WEB_FETCH_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Safari/537.36";
const WEB_SNIPPET_CAP_CHARS: usize = 300; // per-result snippet cap, before the global OUTPUT_CAP_CHARS

impl Registry {
    /// Web search over keyless HTML endpoints via curl. Provider chain: Bing first (works
    /// from most networks, incl. datacenter), DuckDuckGo as fallback — both are best-effort
    /// and can be rate-limited per IP.
    pub(super) async fn run_web_fetch(&self, args: &Value) -> ToolOutcome {
        if let Some(url) = args.get("url").and_then(Value::as_str) {
            if args.get("query").and_then(Value::as_str).is_some_and(|q| !q.trim().is_empty()) {
                return ToolOutcome::err("give exactly one of `url` or `query`, not both");
            }
            return self.fetch_page(url.trim()).await;
        }
        let query = match arg_str(args, "query") {
            Ok(q) => q.to_string(),
            Err(e) => return ToolOutcome::err(format!("{e:#}")),
        };
        if query.trim().is_empty() {
            return ToolOutcome::err("query is empty");
        }
        let max_results = (args
            .get("max_results")
            .and_then(Value::as_u64)
            .unwrap_or(WEB_FETCH_DEFAULT_RESULTS as u64) as usize)
            .clamp(1, WEB_FETCH_MAX_RESULTS_CAP);

        // (name, url with query already percent-encoded) per provider, tried in order.
        let q = percent_encode(query.as_bytes());
        let providers: [(&str, String); 2] = [
            ("bing", format!("https://www.bing.com/search?q={q}")),
            (
                "duckduckgo",
                format!("https://html.duckduckgo.com/html/?q={q}"),
            ),
        ];

        let mut blocked: Vec<String> = Vec::new();
        for (name, url) in providers {
            match self.curl_get(&url).await {
                Err(e) => {
                    blocked.push(format!("{name}: {e}"));
                    continue;
                }
                Ok(body) => {
                    // known bot-challenge markers → treat as blocked, not "no results"
                    let challenged = body.contains("challenge-form") || body.contains("anomaly.js");
                    let results = if name == "bing" {
                        parse_bing_results(&body)
                    } else {
                        parse_ddg_results(&body)
                    };
                    if !results.is_empty() {
                        return self.format_web_results(&query, &results, max_results);
                    }
                    if challenged {
                        blocked.push(format!("{name}: bot challenge"));
                        continue;
                    }
                    // clean 200 with zero results — a genuine "no results" from this provider
                    return ToolOutcome {
                        ok: true,
                        output: format!("no results for `{query}`"),
                        diff: None,
                        summary: "web_fetch: no results".into(),
                        lsp_before: None,
                    };
                }
            }
        }

        ToolOutcome::err(format!(
            "web search unavailable ({}) — retry later",
            blocked.join("; ")
        ))
    }

    /// Fetch one page and return readable text. Guards: http(s) only; every hop (including
    /// redirects, followed manually, max 5) must resolve to public addresses only, and curl is
    /// pinned to the vetted IP with `--resolve` so DNS can't change between check and use.
    async fn fetch_page(&self, start: &str) -> ToolOutcome {
        let mut url = start.to_string();
        for _hop in 0..=5 {
            match self.fetch_one_hop(&url).await {
                Hop::Redirect(next) => url = next,
                Hop::Err(msg) => return ToolOutcome::err(msg),
                Hop::Page(out) => return out,
            }
        }
        ToolOutcome::err("too many redirects (max 5)")
    }

    /// One hop of [`Self::fetch_page`]: resolve + vet the host, curl with `--resolve`, follow
    /// one redirect or hand back the page text.
    async fn fetch_one_hop(&self, url: &str) -> Hop {
        let (host, port) = match split_http_url(url) {
            Ok(hp) => hp,
            Err(e) => return Hop::Err(e),
        };
        let addrs: Vec<std::net::IpAddr> = match tokio::net::lookup_host((host.as_str(), port)).await {
            Ok(it) => it.map(|a| a.ip()).collect(),
            Err(e) => return Hop::Err(format!("cannot resolve {host}: {e}")),
        };
        if addrs.is_empty() {
            return Hop::Err(format!("cannot resolve {host}"));
        }
        if let Some(bad) = addrs.iter().find(|ip| !is_public_ip(ip)) {
            return Hop::Err(format!(
                "refusing to fetch {host}: resolves to non-public address {bad}"
            ));
        }
        let out = match self.curl_pinned(&host, port, addrs[0], url).await {
            Err(msg) => return Hop::Err(msg),
            Ok(out) => out,
        };
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Hop::Err(format!("curl exit {}: {}", out.status.code().unwrap_or(-1), collapse_ws(stderr.trim())));
        }
        self.classify_response(url, &out)
    }

    /// curl one URL pinned to a vetted IP (`--resolve`): DNS cannot change between the check
    /// above and this request. Returns stdout with the `-w` status trailer appended.
    async fn curl_pinned(
        &self,
        host: &str,
        port: u16,
        ip: std::net::IpAddr,
        url: &str,
    ) -> std::result::Result<std::process::Output, String> {
        let pin = format!("{host}:{port}:{ip}");
        let max_time = WEB_FETCH_TIMEOUT_SECS.to_string();
        let fut = tokio::process::Command::new("curl")
            .args([
                "-sS", "--max-time", &max_time, "--max-filesize", "5000000",
                "--proto", "=http,https", "--resolve", &pin, "-A", WEB_FETCH_UA,
                "-w", "\n%{http_code}\n%{redirect_url}\n%{content_type}", url,
            ])
            .kill_on_drop(true)
            .output();
        tokio::time::timeout(Duration::from_secs(WEB_FETCH_TIMEOUT_SECS), fut)
            .await
            .map_err(|_| format!("fetch timed out after {max_time}s"))
            .and_then(|r| r.map_err(|e| format!("failed to run curl: {e}")))
    }

    /// Split a finished hop into redirect / error / page. The `-w` trailer carries the status
    /// code, redirect target and content type as the last three lines of stdout.
    fn classify_response(&self, url: &str, out: &std::process::Output) -> Hop {
        let raw = String::from_utf8_lossy(&out.stdout).into_owned();
        let mut tail = raw.rsplitn(4, '\n');
        let ctype = tail.next().unwrap_or("").to_string();
        let redirect = tail.next().unwrap_or("").to_string();
        let code: u32 = tail.next().unwrap_or("").trim().parse().unwrap_or(0);
        let body = tail.next().unwrap_or("").to_string();
        if (300..400).contains(&code) && !redirect.is_empty() {
            return Hop::Redirect(redirect);
        }
        if !(200..=299).contains(&code) {
            return Hop::Err(format!("HTTP {code} fetching {url}"));
        }
        let is_html = ctype.to_ascii_lowercase().contains("html")
            || body.trim_start().get(..15).is_some_and(|h| h.to_ascii_lowercase().starts_with("<!doctype html") || h.to_ascii_lowercase().starts_with("<html"));
        let text = if is_html { html_to_text(&body) } else { body };
        Hop::Page(ToolOutcome {
            ok: true,
            output: cap(&format!("{url}\n\n{text}")),
            diff: None,
            summary: format!("web_fetch: {url}"),
            lsp_before: None,
        })
    }

    /// GET a URL with curl and return the body. `-w` appends the status code as the last line;
    /// non-2xx or missing status → error (the caller treats it as a blocked provider). `--max-time`
    /// bounds the whole transfer, so a slow drip cannot stall the agent loop.
    pub(super) async fn curl_get(&self, url: &str) -> Result<String> {
        let max_time = WEB_FETCH_TIMEOUT_SECS.to_string();
        let fut = tokio::process::Command::new("curl")
            .args([
                "-sSL", // follow redirects (DDG 302s to html.duckduckgo.com)
                "--max-time",
                &max_time,
                "-A",
                WEB_FETCH_UA,
                "-w",
                "\n%{http_code}",
                url,
            ])
            .kill_on_drop(true)
            .output(); // future; spawn errors (curl missing) surface on await as io::Error
        let out = tokio::time::timeout(Duration::from_secs(WEB_FETCH_TIMEOUT_SECS), fut)
            .await
            .map_err(|_| anyhow!("curl timed out after {max_time}s"))?
            .context("failed to run curl (is it installed?)")?;

        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(anyhow!(
                "curl exit {}: {}",
                out.status.code().unwrap_or(-1),
                collapse_ws(stderr.trim())
            ));
        }
        let body = String::from_utf8_lossy(&out.stdout).into_owned();
        // the status line is the last "\n<code>" appended by -w; split it off
        let (body, code) = match body.rfind('\n') {
            Some(i) if body[i + 1..].chars().all(|c| c.is_ascii_digit()) => {
                (&body[..i], &body[i + 1..])
            }
            _ => return Err(anyhow!("curl: no status code in response")),
        };
        let n: u32 = code.parse().unwrap_or(0); // garbage status (empty -w output) → treat as failure
        if !(200..=299).contains(&n) {
            return Err(anyhow!("HTTP {code}"));
        }
        Ok(body.to_string())
    }

    /// Numbered title/url/snippet lines for the model, capped per snippet and globally.
    fn format_web_results(
        &self,
        query: &str,
        results: &[WebResult],
        max_results: usize,
    ) -> ToolOutcome {
        let shown = results.len().min(max_results);
        let mut out = String::new();
        for (i, r) in results.iter().take(shown).enumerate() {
            out.push_str(&format!("{}. {}\n   {}\n", i + 1, r.title, r.url));
            if !r.snippet.is_empty() {
                let s: String = r.snippet.chars().take(WEB_SNIPPET_CAP_CHARS).collect();
                out.push_str(&format!("   {s}\n"));
            }
        }
        ToolOutcome {
            ok: true,
            output: cap(&out),
            diff: None,
            summary: format!(
                "web_fetch: {} result{} for `{}`",
                shown,
                if shown == 1 { "" } else { "s" },
                first_line_capped(query, 40)
            ),
            lsp_before: None,
        }
    }
}

/// Outcome of one redirect hop while fetching a page.
enum Hop {
    /// Follow this URL next.
    Redirect(String),
    /// A clean error message for the tool result.
    Err(String),
    /// The finished page (or non-HTML body) as a successful outcome.
    Page(ToolOutcome),
}