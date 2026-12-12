//! Pure parsing/URL utilities for the `web_fetch` tool: SERP scraping (Bing +
//! DuckDuckGo HTML), URL encoding/decoding, and a crude HTML → text converter.
//! Everything here is dependency-free string handling — no I/O — so it is unit-testable
//! without a network. The curl-invoking side lives in the [`super::Registry`].

use anyhow::Result;
use regex::Regex;

/// Percent-encode a query string for use in a URL (`application/x-www-form-urlencoded` rules:
/// unreserved chars pass through, everything else becomes `%XX`). Written by hand to avoid a
/// dependency — the SERP URLs are built as plain strings so curl receives them verbatim.
pub(super) fn percent_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

// ---- SERP result parsing (Bing + DuckDuckGo HTML) ------------------------------

#[derive(Debug)]
pub(super) struct WebResult {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

/// Parse organic results from Bing's HTML SERP (`www.bing.com/search`). Each result is an
/// `<li class="b_algo">` block with an `<h2><a href>` title (the href is a `bing.com/ck/a`
/// redirect carrying the real URL base64-encoded in its `u=a1…` parameter) and a snippet in
/// the first following `<p>`. Blocks are sliced between consecutive markers so page-level
/// junk outside results cannot leak in.
pub(super) fn parse_bing_results(html: &str) -> Vec<WebResult> {
    let title_re =
        Regex::new(r#"(?s)<h2[^>]*>\s*<a\b[^>]+href=["']([^"']*)["'][^>]*>(.*?)</a>"#).unwrap();
    let p_re = Regex::new(r#"(?s)<p\b[^>]*>(.*?)</p>"#).unwrap();

    // positions of result blocks
    let mut starts: Vec<usize> = Vec::new();
    let mut i = 0;
    while let Some(p) = html[i..].find("b_algo") {
        starts.push(i + p);
        i += p + "b_algo".len();
    }

    let mut out = Vec::new();
    for (idx, s) in starts.iter().enumerate() {
        // cap the block: next marker, or 20 KB if markup changed and markers vanished
        let e = starts
            .get(idx + 1)
            .copied()
            .unwrap_or_else(|| (*s).saturating_add(20_000))
            .min(html.len());
        let block = &html[*s..e];

        let Some(m) = title_re.captures(block) else {
            continue;
        };
        let url = bing_result_url(&m[1]);
        let title = collapse_ws(&strip_tags(&m[2]));
        if url.is_empty() || title.trim().is_empty() {
            continue;
        }
        // snippet: first <p> after the title anchor (skips scripts/templates before it)
        let after_title = m.get(0).unwrap().end();
        let snippet = p_re
            .captures(&block[after_title..])
            .map(|c| collapse_ws(&strip_tags(&c[1])))
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_default();
        out.push(WebResult {
            title,
            url,
            snippet,
        });
    }
    out
}

/// Resolve a Bing result href to the real URL. Redirect links (`bing.com/ck/a`) carry it in
/// `u=a1<base64url>`; anything else is used as-is, with protocol-relative fixed up.
fn bing_result_url(href_raw: &str) -> String {
    let href = decode_entities(href_raw.trim());
    if let Some(qs) = href.split('?').nth(1) {
        for pair in qs.split('&') {
            // the real URL is base64url-encoded in `u=a1…` on redirect links
            let url = pair
                .strip_prefix("u=")
                .filter(|v| v.starts_with("a1"))
                .and_then(|v| v.strip_prefix("a1"))
                .and_then(b64_url_decode);
            if let Some(url) = url {
                return url;
            }
        }
    }
    match href.strip_prefix("//") {
        Some(rest) => format!("https://{rest}"),
        None => href,
    }
}

/// Decode url-safe base64 (padding optional) to a UTF-8 string.
fn b64_url_decode(s: &str) -> Option<String> {
    let mut buf: u32 = 0;
    let mut bits = 0u32;
    let mut out: Vec<u8> = Vec::with_capacity(s.len() * 3 / 4);
    for c in s.chars() {
        let v = match c {
            'A'..='Z' => (c as u32) - ('A' as u32),
            'a'..='z' => (c as u32) - ('a' as u32) + 26,
            '0'..='9' => (c as u32) - ('0' as u32) + 52,
            '+' | '-' => 62,
            '/' | '_' => 63,
            '=' => break, // padding: stop
            _ => return None,
        };
        buf = (buf << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xFF) as u8);
        }
    }
    String::from_utf8(out).ok()
}

/// Parse organic results from DuckDuckGo's HTML endpoint (`html.duckduckgo.com/html/`).
/// Each result has a `result__a` anchor whose href wraps the real URL in the `uddg` query
/// parameter, plus an optional `result__snippet` anchor. Regex-based on purpose — no HTML
/// parser dependency for one well-known page shape; if DDG changes its markup this degrades
/// to "no results" rather than garbage output.
pub(super) fn parse_ddg_results(html: &str) -> Vec<WebResult> {
    let anchor = Regex::new(r#"(?s)<a\b([^>]*)>(.*?)</a>"#).unwrap();
    let href_re = Regex::new(r#"href=["']([^"']*)["']"#).unwrap();

    // (position, url/text) for titles and snippets in document order.
    let mut titles: Vec<(usize, String, String)> = Vec::new();
    let mut snippets: Vec<(usize, String)> = Vec::new();
    for m in anchor.captures_iter(html) {
        let attrs = &m[1];
        let text = collapse_ws(&strip_tags(&m[2]));
        if attrs.contains("result__a") {
            if let Some(h) = href_re.captures(attrs).map(|c| ddg_result_url(&c[1])) {
                if !h.is_empty() && !text.trim().is_empty() {
                    titles.push((m.get(0).unwrap().start(), h, text));
                }
            }
        } else if attrs.contains("result__snippet") && !text.trim().is_empty() {
            snippets.push((m.get(0).unwrap().start(), text));
        }
    }

    titles
        .iter()
        .enumerate()
        .map(|(i, (pos, url, title))| {
            let next = titles.get(i + 1).map(|t| t.0).unwrap_or(usize::MAX);
            // a snippet belongs to this result only if it sits between its title and the
            // next one — never steal a neighbour's snippet
            let snippet = snippets
                .iter()
                .find(|(p, _)| *p > *pos && *p < next)
                .map(|(_, s)| s.clone())
                .unwrap_or_default();
            WebResult {
                title: title.clone(),
                url: url.clone(),
                snippet,
            }
        })
        .collect()
}

/// Resolve a DDG result href to the real URL. Redirect links carry it in `uddg=`
/// (percent-encoded); anything else is used as-is, with protocol-relative fixed up.
fn ddg_result_url(href_raw: &str) -> String {
    let href = decode_entities(href_raw.trim());
    if let Some(qs) = href.split('?').nth(1) {
        for pair in qs.split('&') {
            if let Some(v) = pair.strip_prefix("uddg=") {
                return url_decode(v);
            }
        }
    }
    match href.strip_prefix("//") {
        Some(rest) => format!("https://{rest}"),
        None => href,
    }
}

/// Percent-decode a URL-encoded query value (`+` = space, form-encoding convention).
fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => match u8::from_str_radix(&s[i + 1..i + 3], 16) {
                Ok(h) => {
                    out.push(h);
                    i += 3;
                }
                Err(_) => {
                    out.push(b'%');
                    i += 1;
                }
            },
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Decode the HTML entities that appear in DDG markup: named basics + numeric refs.
fn decode_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(a) = rest.find('&') {
        out.push_str(&rest[..a]);
        let tail = &rest[a + 1..];
        if let Some(semi) = tail.find(';') {
            if let Some(decoded) = decode_entity(&tail[..semi]) {
                out.push_str(&decoded);
                rest = &tail[semi + 1..];
                continue;
            }
        }
        // not an entity — keep the '&' literally and move on
        out.push('&');
        rest = tail;
    }
    out.push_str(rest);
    out
}

fn decode_entity(ent: &str) -> Option<String> {
    if let Some(hex) = ent.strip_prefix("#x").or_else(|| ent.strip_prefix("#X")) {
        return u32::from_str_radix(hex, 16)
            .ok()
            .and_then(char::from_u32)
            .map(|c| c.to_string());
    }
    if let Some(dec) = ent.strip_prefix('#') {
        return dec
            .parse::<u32>()
            .ok()
            .and_then(char::from_u32)
            .map(|c| c.to_string());
    }
    Some(match ent {
        "amp" => "&".into(),
        "lt" => "<".into(),
        "gt" => ">".into(),
        "quot" => "\"".into(),
        "apos" => "'".into(),
        "nbsp" => " ".into(),
        _ => return None,
    })
}

/// Drop HTML tags (no nesting in DDG anchor text) and decode entities.
fn strip_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for c in s.chars() {
        match c {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    decode_entities(&out)
}

/// Parse `http(s)://host[:port]/...` → (host, port). Rejects other schemes and userinfo.
pub(super) fn split_http_url(url: &str) -> Result<(String, u16), String> {
    let (default_port, rest) = if let Some(r) = url.strip_prefix("https://") {
        (443u16, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (80u16, r)
    } else {
        return Err("only http:// and https:// URLs are supported".into());
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return Err("invalid URL (empty host or userinfo not allowed)".into());
    }
    let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
        let (h, after) = v6.split_once(']').ok_or("invalid IPv6 host")?;
        (
            h.to_string(),
            after
                .strip_prefix(':')
                .and_then(|p| p.parse().ok())
                .unwrap_or(default_port),
        )
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        (
            h.to_string(),
            p.parse().map_err(|_| "invalid port".to_string())?,
        )
    } else {
        (authority.to_string(), default_port)
    };
    Ok((host, port))
}

/// True only for globally routable addresses (no loopback/private/link-local/CGNAT/ULA).
pub(super) fn is_public_ip(ip: &std::net::IpAddr) -> bool {
    use std::net::IpAddr;
    match ip {
        IpAddr::V4(v) => {
            let o = v.octets();
            !(v.is_loopback()
                || v.is_private()
                || v.is_link_local()
                || v.is_unspecified()
                || v.is_broadcast()
                || v.is_multicast()
                || (o[0] == 100 && (64..128).contains(&o[1]))
                || o[0] == 0)
        }
        IpAddr::V6(v) => {
            if let Some(m) = v.to_ipv4_mapped() {
                return is_public_ip(&IpAddr::V4(m));
            }
            let seg0 = v.segments()[0];
            !(v.is_loopback()
                || v.is_unspecified()
                || v.is_multicast()
                || (seg0 & 0xfe00) == 0xfc00
                || (seg0 & 0xffc0) == 0xfe80)
        }
    }
}

/// Crude HTML → text: drop script/style/noscript blocks and tags, decode entities, keep line
/// breaks at block boundaries, collapse whitespace. Title (if any) is put first.
pub(super) fn html_to_text(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let title = lower.find("<title").and_then(|a| {
        let gt = lower[a..].find('>')? + a + 1;
        let end = lower[gt..].find("</title")? + gt;
        Some(collapse_ws(&decode_entities(&html[gt..end])))
    });
    let mut out = String::with_capacity(html.len() / 2);
    let mut i = 0;
    let b = html.as_bytes();
    while i < b.len() {
        if b[i] == b'<' {
            let rest = &lower[i..];
            let skip_to = ["script", "style", "noscript", "svg"].iter().find_map(|t| {
                rest.strip_prefix('<')
                    .filter(|r| r.starts_with(t))
                    .and_then(|_| rest.find(&format!("</{t}")))
            });
            if let Some(e) = skip_to {
                i += e;
            }
            let Some(close) = html[i..].find('>') else {
                break;
            };
            let tag = &lower[i + 1..i + close];
            if [
                "p", "div", "br", "li", "tr", "h1", "h2", "h3", "h4", "h5", "h6", "/p", "/div",
                "/li", "/tr", "/h1", "/h2", "/h3", "section", "article",
            ]
            .iter()
            .any(|t| {
                tag.split([' ', '/'])
                    .find(|x| !x.is_empty())
                    .is_some_and(|n| *t == n || *t == tag.trim_end_matches('/'))
            }) {
                out.push('\n');
            }
            i += close + 1;
        } else {
            let next = html[i..].find('<').map_or(html.len(), |n| i + n);
            out.push_str(&html[i..next]);
            i = next;
        }
    }
    let body: String = decode_entities(&out)
        .lines()
        .map(collapse_ws)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    match title {
        Some(t) if !t.is_empty() => format!("Title: {t}\n\n{body}"),
        _ => body,
    }
}

/// Collapse runs of whitespace (newlines/indentation from the HTML source).
pub(super) fn collapse_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bing_parse_extracts_title_url_and_snippet() {
        let html = r#"<html><body>
      <p class="js-junk">var x = 1;</p>
      <li class="b_algo" data-id iid=SERP.5359><link rel="stylesheet" href="https://r.bing.com/rp/x.css"/>
        <h2><a target="_blank" href="https://www.bing.com/ck/a?!&amp;ptn=3&amp;u=a1aHR0cHM6Ly9ydXN0LWxhbmcub3Jn&amp;ntb=1">Rust Programming Language</a></h2>
        <div class="b_caption"><p class="b_lineclamp2">Rust is a general-purpose programming language that emphasizes performance.</p></div>
      </li>
      <li class="b_algo" data-id iid=SERP.5360>
        <h2><a target="_blank" href="https://www.bing.com/ck/a?!&amp;u=a1aHR0cHM6Ly9leC5jb20vYS1iX2MrZC9l&amp;ntb=1">Second &amp; Result</a></h2>
      </li>
    </body></html>"#;
        let r = parse_bing_results(html);
        assert_eq!(r.len(), 2, "{r:?}");
        // the redirect's u=a1<base64url> parameter decodes to the real URL
        assert_eq!(r[0].title, "Rust Programming Language");
        assert_eq!(r[0].url, "https://rust-lang.org");
        assert_eq!(
            r[0].snippet,
            "Rust is a general-purpose programming language that emphasizes performance."
        );
        // url-safe alphabet round-trips; entities decoded in the title
        assert_eq!(r[1].title, "Second & Result");
        assert_eq!(r[1].url, "https://ex.com/a-b_c+d/e");
        assert!(r[1].snippet.is_empty());
    }

    #[test]
    fn b64_url_decode_handles_urlsafe_and_missing_padding() {
        assert_eq!(
            b64_url_decode("aHR0cHM6Ly9ydXN0LWxhbmcub3Jn").as_deref(),
            Some("https://rust-lang.org")
        );
        // url-safe alphabet: - and _ stand in for + and /
        assert_eq!(
            b64_url_decode("aHR0cHM6Ly9leC5jb20vYS1iX2MrZC9l").as_deref(),
            Some("https://ex.com/a-b_c+d/e")
        );
        // invalid character → None, not a panic
        assert!(b64_url_decode("abc$def").is_none());
    }

    #[test]
    fn ddg_parse_extracts_title_url_and_snippet() {
        let html = r#"<html><body>
      <div class="result results_links web-result">
        <h2 class="result__title"><a rel="nofollow" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Frust-lang.org%2Fbooks%2Frust&amp;rut=xyz123" class='result__a'>The Rust Programming Language</a></h2>
        <a class="result__snippet" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Frust-lang.org%2Fbooks%2Frust&amp;rut=xyz124">Rust is a language empowering everyone to build reliable and efficient software.</a>
      </div>
      <div class="result results_links web-result">
        <h2 class="result__title"><a rel="nofollow" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2Fa%26b%3D1&amp;rut=abc" class='result__a'>Second &amp; Result</a></h2>
      </div>
    </body></html>"#;
        let r = parse_ddg_results(html);
        assert_eq!(r.len(), 2, "{r:?}");
        assert_eq!(r[0].title, "The Rust Programming Language");
        assert_eq!(r[0].url, "https://rust-lang.org/books/rust");
        assert_eq!(
            r[0].snippet,
            "Rust is a language empowering everyone to build reliable and efficient software."
        );
        // entities decoded in the title; the & inside the URL comes from %26, not the separator
        assert_eq!(r[1].title, "Second & Result");
        assert_eq!(r[1].url, "https://example.com/a&b=1");
        // a result without its own snippet must not steal the previous one's
        assert!(r[1].snippet.is_empty());
    }

    #[test]
    fn ddg_parse_no_results_page_is_empty() {
        let html =
            r#"<html><body><div class="no-results-search">No results found</div></body></html>"#;
        assert!(parse_ddg_results(html).is_empty());
    }

    #[test]
    fn entity_decoder_handles_named_and_numeric_refs() {
        assert_eq!(
            decode_entities("a &amp; b &#x27;c&#39; &lt;d&gt;"),
            "a & b 'c' <d>"
        );
        // a bare '&' without ';' stays literal
        assert_eq!(decode_entities("5 & 6"), "5 & 6");
    }

    #[test]
    fn url_decode_handles_percent_and_plus() {
        assert_eq!(
            url_decode("https%3A%2F%2Fa.com%2Fx%2By%3D1"),
            "https://a.com/x+y=1"
        );
        assert_eq!(url_decode("a+b+c"), "a b c");
    }

    #[test]
    fn url_split_and_public_ip_rules() {
        assert_eq!(
            split_http_url("https://example.com/a?b").unwrap(),
            ("example.com".into(), 443)
        );
        assert_eq!(
            split_http_url("http://h:8080/x").unwrap(),
            ("h".into(), 8080)
        );
        assert_eq!(
            split_http_url("http://[::1]:9/x").unwrap(),
            ("::1".into(), 9)
        );
        assert!(split_http_url("file:///etc/passwd").is_err());
        assert!(split_http_url("http://user@host/").is_err());
        for bad in [
            "127.0.0.1",
            "10.1.2.3",
            "192.168.0.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "::1",
            "fc00::1",
            "fe80::1",
            "::ffff:127.0.0.1",
        ] {
            assert!(
                !is_public_ip(&bad.parse().unwrap()),
                "{bad} must be refused"
            );
        }
        for ok in ["93.184.216.34", "8.8.8.8", "2606:4700::1111"] {
            assert!(is_public_ip(&ok.parse().unwrap()), "{ok} is public");
        }
    }

    #[test]
    fn html_to_text_strips_markup() {
        let h = "<html><head><title>Hi &amp; bye</title><style>p{x:y}</style></head><body><h1>Head</h1><script>var a=1<2;</script><p>one <b>two</b></p><p>three</p></body></html>";
        let t = html_to_text(h);
        assert!(t.starts_with("Title: Hi & bye"), "{t}");
        assert!(t.contains("Head\none two\nthree"), "{t}");
        assert!(!t.contains("var a") && !t.contains("p{x"), "{t}");
    }

    #[test]
    fn percent_encode_matches_curl_data_rules() {
        assert_eq!(percent_encode(b"rust lang"), "rust%20lang");
        assert_eq!(percent_encode(b"a+b&c=d"), "a%2Bb%26c%3Dd");
        assert_eq!(percent_encode(b"~ok-_.x"), "~ok-_.x"); // unreserved pass through
    }
}
