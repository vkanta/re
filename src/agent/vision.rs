//! Vision input: image references named in a prompt are read — from disk or over HTTP(S) — and sent
//! to the model as OpenAI-style multimodal content parts, `{"type":"image_url","image_url":{"url":"data:<mime>;base64,…"}}`
//! (the same bytes `base64 -w 0 image.png` would produce, in-process). Data URLs rather than passing
//! the http URL through: local inference servers generally cannot fetch remote images themselves.
//!
//! Detection is deliberately plain:
//! - **local**: any whitespace-separated token whose extension is a common image type and which
//!   resolves to an existing file (relative to the workspace or absolute — the user typed it, so it
//!   is their choice, same trust model as the `read` tool). Paths with spaces are not supported.
//! - **remote**: any `http(s)` token that looks like an image link (an image extension appears
//!   anywhere in the URL — wikia/CDN `/revision/latest?cb=…` style included) is fetched with a
//!   20 s cap and refused early when the first bytes are not a known image, so pasting an ordinary
//!   web link costs one aborted request and a footer note, never a page download.
//!
//! The format always comes from magic-byte sniffing, never the extension or Content-Type alone, so
//! a mislabelled file is refused rather than sent with a lying MIME type.

use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};

/// Most images attached to one prompt (local and remote together) — beyond this the rest are reported as skipped.
pub const MAX_IMAGES: usize = 4;
/// Largest image read per file (raw bytes, before base64 inflation).
pub const MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024;
/// Wall-clock cap for one remote image fetch.
const URL_TIMEOUT: Duration = Duration::from_secs(20);
/// Sent as User-Agent: some CDNs refuse the default reqwest UA outright.
const FETCH_UA: &str = "re/0.10 (vision input)";

/// Extensions considered images before anything is read (the sniff below still decides the MIME).
const IMAGE_EXTS: &[&str] = &["png", "jpg", "jpeg", "gif", "webp"];

/// What a [`scan`] found: the wire-ready content parts plus what to tell the user.
#[derive(Debug, Default)]
pub struct Scan {
    /// `image_url` content parts in prompt order (empty when nothing was attached).
    pub parts: Vec<Value>,
    /// Display paths actually sent, in order.
    pub attached: Vec<String>,
    /// `(path, reason)` for image-looking tokens that could not be sent — never silent.
    pub skipped: Vec<(String, String)>,
}

/// True when `part` is an image content part of a multimodal message.
pub fn is_image_part(part: &Value) -> bool {
    part.get("type").and_then(Value::as_str) == Some("image_url")
}

/// MIME type from magic bytes, for the formats vision endpoints accept; `None` when unrecognised.
pub fn sniff_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with([0xFFu8, 0xD8, 0xFF].as_slice()) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12
        && &bytes[0..4] == b"RIFF"
        && &bytes[8..12] == b"WEBP"
    {
        Some("image/webp")
    } else {
        None
    }
}

/// Scan `text` for image references and load each one as an `image_url` content part. Local tokens
/// resolve against `root` (absolute paths are used as given); `http(s)` tokens that look like image
/// links are fetched. Anything unreadable, oversized, unreachable or not a real image is reported in
/// [`Scan::skipped`] — never dropped silently.
pub async fn scan(text: &str, root: &Path) -> Scan {
    let mut out = Scan::default();
    let mut seen_files: Vec<PathBuf> = Vec::new();
    let mut seen_urls: Vec<String> = Vec::new();
    for tok in tokens(text) {
        if out.parts.len() >= MAX_IMAGES && (is_http_url(&tok) || has_image_ext(&tok)) {
            // Checked before any I/O so an over-budget prompt does not fetch anything.
            let shown = tok.trim_start_matches('@').to_string();
            out.skipped.push((shown, "too many images".into()));
            continue;
        }
        if is_http_url(&tok) {
            scan_url(&tok, &mut out, &mut seen_urls).await;
        } else if has_image_ext(&tok) {
            scan_file(root, &tok, &mut out, &mut seen_files);
        }
    }
    out
}

/// One remote image token: fetch (gated on looking like an image link), sniff, encode.
async fn scan_url(tok: &str, out: &mut Scan, seen_urls: &mut Vec<String>) {
    if !looks_like_image_url(tok) || seen_urls.iter().any(|u| u == tok) {
        return; // ordinary web links are left alone; duplicates fetched once
    }
    seen_urls.push(tok.to_string());
    match fetch_image(tok).await {
        Ok(bytes) => attach(out, tok.trim_start_matches('@'), bytes),
        Err(why) => out.skipped.push((tok.to_string(), why)),
    }
}

/// One local image-path token: read (gated on the extension), sniff, encode.
fn scan_file(root: &Path, tok: &str, out: &mut Scan, seen_files: &mut Vec<PathBuf>) {
    let Some(abs) = resolve(root, tok) else {
        out.skipped
            .push((tok.trim_start_matches('@').to_string(), "file not found".into()));
        return;
    };
    if seen_files.contains(&abs) {
        return; // the same file mentioned twice is attached once
    }
    seen_files.push(abs.clone());
    let bytes = match std::fs::read(&abs) {
        Ok(b) => b,
        Err(e) => {
            out.skipped
                .push((tok.to_string(), format!("unreadable ({e})")));
            return;
        }
    };
    if bytes.len() > MAX_IMAGE_BYTES {
        out.skipped.push((
            tok.trim_start_matches('@').to_string(),
            format!("larger than {} MB", MAX_IMAGE_BYTES / (1024 * 1024)),
        ));
        return;
    }
    attach(out, tok.trim_start_matches('@'), bytes);
}

/// Attach already-read bytes as one content part (size budget already checked by the caller).
fn attach(out: &mut Scan, shown: &str, bytes: Vec<u8>) {
    match encode(bytes) {
        Ok((mime, b64)) => {
            out.parts.push(json!({
                "type": "image_url",
                "image_url": { "url": format!("data:{mime};base64,{b64}") },
            }));
            out.attached.push(shown.to_string());
        }
        Err(why) => out.skipped.push((shown.to_string(), why)),
    }
}

/// The user message content for a prompt plus its scanned images: the plain string when no image
/// was attached (the overwhelmingly common case — history stays byte-identical to before), or a
/// multimodal array with the text first and one `image_url` part per image.
pub fn user_content(text: &str, scan_result: &Scan) -> Value {
    if scan_result.parts.is_empty() {
        return json!(text);
    }
    let mut parts = vec![json!({ "type": "text", "text": text })];
    parts.extend(scan_result.parts.iter().cloned());
    Value::Array(parts)
}

/// One-line footer for the transcript: `image a.png · b.gif` plus any refusals.
pub fn summary(scan_result: &Scan) -> Option<String> {
    if scan_result.attached.is_empty() && scan_result.skipped.is_empty() {
        return None;
    }
    let mut parts: Vec<String> = scan_result
        .attached
        .iter()
        .map(|p| format!("{p} (image)"))
        .collect();
    parts.extend(
        scan_result
            .skipped
            .iter()
            .map(|(p, why)| format!("{p} (not sent: {why})")),
    );
    Some(format!("attached {}", parts.join(" · ")))
}

/// Candidate tokens: whitespace-separated words with `@`, quotes and wrapping brackets removed.
fn tokens(text: &str) -> Vec<String> {
    text.split_whitespace()
        .map(|w| {
            w.trim_start_matches('@')
                .trim_start_matches(['"', '(', '[', '<'])
                .trim_end_matches([',', '.', ';', ':', '!', '?', ')', ']', '>', '"', '\''])
                .to_string()
        })
        .filter(|w| !w.is_empty())
        .collect()
}

fn has_image_ext(token: &str) -> bool {
    Path::new(token)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| IMAGE_EXTS.contains(&e.to_ascii_lowercase().as_str()))
}

/// Resolve a token to an existing file: absolute paths as given, everything else under `root`.
fn resolve(root: &Path, token: &str) -> Option<PathBuf> {
    let p = Path::new(token);
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        root.join(p)
    };
    abs.is_file().then_some(abs)
}

/// Sniff the bytes and base64-encode them: `Err(reason)` when not a recognisable image.
fn encode(bytes: Vec<u8>) -> Result<(&'static str, String), String> {
    let mime = sniff_mime(&bytes).ok_or("not a PNG/JPEG/GIF/WebP image")?;
    Ok((mime, STANDARD.encode(bytes)))
}

fn is_http_url(tok: &str) -> bool {
    tok.starts_with("http://") || tok.starts_with("https://")
}

/// Whether an http(s) token plausibly points at an image: an image extension appears anywhere in
/// the URL. Catches CDN/wikia forms like `…/SMDM_201….jpg/revision/latest?cb=…` while leaving
/// ordinary web links (github, docs, …) alone — they are never fetched, so no request is spent and
/// no footer noise appears for them. Extension-less image URLs are not detected; save the file and
/// name its path instead.
fn looks_like_image_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    IMAGE_EXTS.iter().any(|ext| lower.contains(&format!(".{ext}")))
}

/// Download one image URL into memory, capped at [`MAX_IMAGE_BYTES`] and [`URL_TIMEOUT`]. The body
/// is refused as soon as its first bytes prove it is not a known image (an HTML error page or a
/// mislinked document never gets fully downloaded), so the cost of a wrong guess is one short request.
async fn fetch_image(url: &str) -> Result<Vec<u8>, String> {
    let client = reqwest::Client::builder()
        .user_agent(FETCH_UA)
        .redirect(reqwest::redirect::Policy::limited(5))
        .build()
        .map_err(|e| format!("fetch failed ({e})"))?;
    let mut resp = tokio::time::timeout(URL_TIMEOUT, client.get(url).send())
        .await
        .map_err(|_| format!("timed out after {}s", URL_TIMEOUT.as_secs()))?
        .map_err(|e| format!("fetch failed ({e})"))?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status().as_u16()));
    }
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| format!("fetch failed ({e})"))? {
        buf.extend_from_slice(&chunk);
        if buf.len() > MAX_IMAGE_BYTES {
            return Err(format!("larger than {} MB", MAX_IMAGE_BYTES / (1024 * 1024)));
        }
        // Once enough bytes have arrived to decide, a non-image never becomes one: stop early.
        if buf.len() >= 12 && sniff_mime(&buf).is_none() {
            return Err("not a PNG/JPEG/GIF/WebP image".into());
        }
    }
    if sniff_mime(&buf).is_none() {
        return Err("not a PNG/JPEG/GIF/WebP image".into());
    }
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A minimal but genuinely-sniffable "PNG": magic bytes plus filler. The sniff is what the
    /// wire format trusts, so tests use real magics rather than relying on extensions.
    fn fake_png() -> Vec<u8> {
        let mut v = b"\x89PNG\r\n\x1a\n".to_vec();
        v.extend_from_slice(&[0u8; 64]);
        v
    }

    struct Tmp(PathBuf);
    impl Tmp {
        fn new(name: &str) -> Self {
            let d = std::env::temp_dir().join(format!("re-vision-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            Tmp(d)
        }
        fn write(&self, rel: &str, bytes: &[u8]) {
            let p = self.0.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, bytes).unwrap();
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn sniff_covers_the_supported_formats_and_refuses_others() {
        assert_eq!(sniff_mime(b"\x89PNG\r\n\x1a\nxxxx"), Some("image/png"));
        assert_eq!(sniff_mime(&[0xFF, 0xD8, 0xFF, 0xE0]), Some("image/jpeg"));
        assert_eq!(sniff_mime(b"GIF89a...."), Some("image/gif"));
        assert_eq!(sniff_mime(b"RIFF\0\0\0\0WEBPVP8 "), Some("image/webp"));
        assert_eq!(sniff_mime(b"not an image at all"), None);
        assert_eq!(sniff_mime(b""), None);
    }

    #[tokio::test]
    async fn a_bare_path_and_an_at_mention_are_both_attached() {
        let t = Tmp::new("attach");
        t.write("shot.png", &fake_png());
        t.write("docs/diagram.PNG", &fake_png());
        let s = scan("what is in /abs/none.png and shot.png plus @docs/diagram.PNG?", &t.0).await;
        // The absolute path does not exist here; the two real ones do (case-insensitive ext).
        assert_eq!(s.attached, ["shot.png", "docs/diagram.PNG"]);
        assert_eq!(s.parts.len(), 2);
        let url = s.parts[0]["image_url"]["url"].as_str().unwrap();
        assert!(url.starts_with("data:image/png;base64,"), "{url}");
        assert!(s.skipped.iter().any(|(p, _)| p.contains("none.png")));
    }

    #[tokio::test]
    async fn non_images_missing_files_and_fakes_are_reported_not_sent() {
        let t = Tmp::new("refuse");
        t.write("real.txt", b"hello");
        t.write("liar.png", b"this is a text file wearing a .png name");
        let s = scan("look notes.txt liar.png gone.jpeg", &t.0).await;
        assert!(s.parts.is_empty());
        assert!(s.attached.is_empty());
        assert_eq!(s.skipped.len(), 2, "{:?}", s.skipped);
        assert!(s.skipped[0].1.contains("not a PNG"));
        assert!(s.skipped[1].1.contains("not found"));
    }

    #[tokio::test]
    async fn the_same_file_twice_is_attached_once_and_the_cap_is_reported() {
        let t = Tmp::new("caps");
        for i in 0..(MAX_IMAGES + 2) {
            t.write(&format!("i{i}.png"), &fake_png());
        }
        let mut text = String::from("a.png a.png "); // duplicate
        for i in 0..(MAX_IMAGES + 2) {
            text.push_str(&format!("i{i}.png "));
        }
        let s = scan(&text, &t.0).await;
        assert_eq!(s.parts.len(), MAX_IMAGES);
        assert_eq!(s.attached.len(), MAX_IMAGES);
        assert!(
            s.skipped
                .iter()
                .any(|(p, w)| p.starts_with('i') && w == "too many images"),
            "{:?}",
            s.skipped
        );
    }

    #[tokio::test]
    async fn user_content_is_a_plain_string_without_images_and_parts_with_them() {
        let t = Tmp::new("shape");
        t.write("a.gif", b"GIF89a filler filler filler filler");
        let plain = scan("nothing here", &t.0).await;
        assert_eq!(user_content("hello", &plain), json!("hello"));

        let s = scan("describe a.gif", &t.0).await;
        let content = user_content("describe a.gif", &s);
        let arr = content.as_array().expect("multimodal array");
        assert_eq!(arr[0], json!({ "type": "text", "text": "describe a.gif" }));
        assert!(is_image_part(&arr[1]));
        assert!(arr[1]["image_url"]["url"]
            .as_str()
            .unwrap()
            .starts_with("data:image/gif;base64,"));
    }

    #[tokio::test]
    async fn summary_names_attached_and_refused_files() {
        let t = Tmp::new("summary");
        t.write("ok.png", &fake_png());
        t.write("bad.png", b"nope");
        let s = scan("ok.png bad.png", &t.0).await;
        let line = summary(&s).unwrap();
        assert!(line.contains("ok.png (image)"), "{line}");
        assert!(line.contains("bad.png (not sent:"), "{line}");
        assert_eq!(summary(&Scan::default()), None);
    }

    /// One-shot HTTP server: answers the first connection with `body` and closes. Returns its URL.
    async fn serve_once(body: Vec<u8>) -> String {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await; // drain the request before answering
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock.write_all(&body).await;
                let _ = sock.shutdown().await;
            }
        });
        url
    }

    #[tokio::test]
    async fn a_url_serving_a_real_image_is_attached() {
        let t = Tmp::new("url-image");
        // The gate needs an image extension somewhere in the URL — here as the final segment.
        let base = serve_once(fake_png()).await;
        let s = scan(&format!("describe {base}/pic.png"), &t.0).await;
        assert_eq!(s.attached, [format!("{base}/pic.png")], "{:?}", s.skipped);
        let url = s.parts[0]["image_url"]["url"].as_str().unwrap();
        assert!(url.starts_with("data:image/png;base64,"), "{url}");
    }

    #[tokio::test]
    async fn a_html_response_is_refused_and_ordinary_links_are_never_fetched() {
        let t = Tmp::new("url-html");
        // A .jpg-shaped URL that serves HTML: refused by the magic bytes, not the Content-Type.
        let base = serve_once(b"<!DOCTYPE html><html>error page</html>".to_vec()).await;
        let s = scan(&format!("look {base}/page.jpg"), &t.0).await;
        assert!(s.parts.is_empty());
        assert_eq!(s.skipped.len(), 1, "{:?}", s.skipped);
        assert!(s.skipped[0].1.contains("not a PNG"), "{:?}", s.skipped);

        // An ordinary web link is not an image candidate at all: no fetch, no footer noise.
        let s2 = scan("read the docs at https://github.com/user/repo/wiki first", &t.0).await;
        assert!(s2.parts.is_empty() && s2.skipped.is_empty(), "{s2:?}");
    }

    #[tokio::test]
    async fn an_unreachable_url_is_reported_not_silent() {
        let t = Tmp::new("url-dead");
        // Port 1 on loopback: connection refused immediately, no test-suite slowdown.
        let s = scan("try http://127.0.0.1:1/pic.png", &t.0).await;
        assert!(s.parts.is_empty());
        assert_eq!(s.skipped.len(), 1, "{:?}", s.skipped);
        assert!(s.skipped[0].1.contains("fetch failed"), "{:?}", s.skipped);
    }
}