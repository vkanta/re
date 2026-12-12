//! Integration tests for the GitHub Copilot provider (`src/copilot.rs`).
//!
//! A tiny Python stand-in plays both sides of the wire — github.com's OAuth
//! device flow *and* the Copilot API (`/models`, `/chat/completions`) — on a local
//! HTTP port, so the full login → discovery → chat path runs offline:
//! - device code + token polling (first poll answers `authorization_pending`)
//! - identity headers are enforced by the fake server (403 without them)
//! - `/models` payload maps to ModelInfo
//! - `LlmClient::with_copilot` talks OpenAI-compatible SSE at `/chat/completions`
//!   and sends no non-standard fields (`top_k`).

// (spawn uses fully-qualified std::process paths below)

/// The fake GitHub + Copilot API server. Prints `READY <port>` once listening.
const FAKE_SERVER: &str = r#"
import json
from urllib.parse import parse_qs
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

MODELS = {"data": [
    {"id": "gpt-4o", "name": "GPT-4o",
     "capabilities": {"limits": {"max_context_window_tokens": 128000}}},
    {"id": "claude-sonnet-4.5", "name": "Claude Sonnet 4.5",
     "capabilities": {"limits": {"max_context_window_tokens": 200000}}},
]}

poll_count = 0

class H(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def _send(self, code, body=b"", ctype="application/json"):
        self.send_response(code)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def _json(self, code, obj):
        self._send(code, json.dumps(obj).encode())

    def do_POST(self):
        global poll_count
        n = int(self.headers.get("Content-Length", "0"))
        raw = self.rfile.read(n) if n else b""  # read the body exactly once
        form = {k: v[0] for k, v in parse_qs(raw.decode()).items()} if raw else {}
        if self.path == "/login/device/code":
            assert form.get("scope") == "read:user", form
            return self._json(200, {
                "device_code": "dev_123", "user_code": "ABCD-1234",
                "verification_uri": "http://localhost/activate",
                "interval": 1, "expires_in": "900"})
        if self.path == "/login/oauth/access_token":
            poll_count += 1
            if poll_count == 1:
                return self._json(400, {"error": "authorization_pending"})
            assert form.get("device_code") == "dev_123", form
            assert form.get("grant_type") == "urn:ietf:params:oauth:grant-type:device_code"
            return self._json(200, {"access_token": "gho_fake_token"})
        if self.path == "/chat/completions":
            # Identity + auth are enforced; non-standard fields must be absent.
            if not self.headers.get("Authorization", "").startswith("Bearer gho_"):
                return self._json(401, {"error": "missing bearer token"})
            if not self.headers.get("Copilot-Integration-Id"):
                return self._json(403, {"error": "missing integration id"})
            body = json.loads(raw or b"{}")
            assert "top_k" not in body, "minimal params: top_k must not be sent"
            assert body.get("stream") is True
            chunks = [
                {"choices": [{"index": 0, "delta": {"content": "Hello"}}]},
                {"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
                 "usage": {"prompt_tokens": 3, "completion_tokens": 1}},
            ]
            out = b""
            for c in chunks:
                out += b"data: " + json.dumps(c).encode() + b"\n\n"
            out += b"data: [DONE]\n\n"
            return self._send(200, out, "text/event-stream")
        self._json(404, {"error": "not found"})

    def do_GET(self):
        auth = self.headers.get("Authorization", "")
        if self.path == "/copilot_internal/user":
            return self._json(200, {"endpoints": {}})  # no advertised endpoint
        if self.path == "/models":
            if not auth.startswith("Bearer "):
                return self._json(401, {"error": "unauthorized"})
            if self.headers.get("Copilot-Integration-Id") != "copilot-developer-cli":
                return self._json(403, {"error": "wrong surface for discovery"})
            return self._json(200, MODELS)
        self._json(404, {"error": "not found"})

srv = ThreadingHTTPServer(("127.0.0.1", 0), H)
print("READY", srv.server_address[1], flush=True)
srv.serve_forever()
"#;

fn python() -> Option<std::path::PathBuf> {
    std::env::var_os("PATH").and_then(|paths| {
        ["python3", "python"]
            .iter()
            .flat_map(|name| {
                std::env::split_paths(&paths)
                    .map(|dir| dir.join(name))
                    .collect::<Vec<_>>()
            })
            .find(|p| p.is_file())
    })
}

#[tokio::test]
async fn copilot_full_round_trip_offline() {
    let Some(py) = python() else {
        eprintln!("skipping copilot round trip: no python3 on PATH");
        return;
    };
    let dir = std::env::temp_dir().join("re-test-copilot");
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("fake_github.py");
    std::fs::write(&script, FAKE_SERVER).unwrap();

    let mut child = std::process::Command::new(py)
        .arg(&script)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    use std::io::{BufRead, BufReader};
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert!(
        line.starts_with("READY "),
        "fake server did not announce: {line:?}"
    );
    let port: u16 = line.split_whitespace().nth(1).unwrap().parse().unwrap();
    let base = format!("http://127.0.0.1:{port}");

    // 1. Device-flow login against the fake github.com (first poll → pending, second → token).
    let auth = re::copilot::login(None, &base, &base).await.unwrap();
    assert_eq!(auth.token, "gho_fake_token");
    assert_eq!(auth.enterprise_domain, None);
    // The fake advertises no endpoint ({"endpoints":{}}) → discovery yields None.
    assert_eq!(auth.api_endpoint, None);

    eprintln!("STEP: login done");
    // 2. Model listing with the CLI discovery identity (server 403s any other surface).
    let models = re::copilot::list_models(&base, &auth.token).await.unwrap();
    assert_eq!(models.len(), 2);
    assert_eq!(models[0].id, "gpt-4o");
    assert_eq!(models[1].display_name, "Claude Sonnet 4.5");
    assert_eq!(models[1].context_length, Some(200_000));

    eprintln!("STEP: models listed");
    // 3. Chat through the real client: identity headers, /chat/completions path,
    //    no top_k (the fake server asserts all of this), SSE parsed end to end.
    let llm = re::openai::LlmClient::with_copilot(&base, &auth.token);
    let params = re::openai::SamplingParams {
        temperature: 0.2,
        top_p: 0.95,
        top_k: Some(20), // must be stripped in copilot mode
        max_tokens: Some(1024),
    };
    let mut src = llm
        .chat_stream(
            "gpt-4o",
            &[serde_json::json!({"role": "user", "content": "hi"})],
            &[],
            &params,
            None,
        )
        .await
        .unwrap();
    eprintln!("STEP: chat request sent");
    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut turn = re::openai::AssistantTurn::default();
    while let Some(ev) = src.next_event(&cancel).await.unwrap() {
        turn.apply(&ev);
    }
    assert_eq!(turn.content, "Hello");
    assert_eq!(turn.finish_reason.as_deref(), Some("stop"));
    assert_eq!(turn.usage, Some((3, 1)));

    child.kill().ok();
    let _ = child.wait();
}

/// Enterprise derivation is pure logic — covered here as a wire-contract anchor:
/// GHE logins must use the GitHub-owned CLI client id and `copilot-api.<domain>`.
#[test]
fn enterprise_wire_contract() {
    assert_eq!(
        re::copilot::client_id_for(Some("ghe.corp.io")),
        re::copilot::CLIENT_ID_ENTERPRISE
    );
    assert_eq!(
        re::copilot::copilot_base_url(Some("ghe.corp.io")),
        "https://copilot-api.ghe.corp.io"
    );
    // Chat surface differs from discovery surface (orgs gate premium models per client).
    let chat = re::copilot::identity_headers("copilot-chat");
    assert!(
        chat.iter()
            .any(|(k, v)| k == "Copilot-Integration-Id" && v == "copilot-chat")
    );
}
