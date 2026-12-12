use super::*;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader, DuplexStream};
use tokio::net::TcpListener;

use crate::channel::{MAX_RESPONSE_LINE, read_line};

const SSE: &str = "data: {\"x\":1}\n\ndata: [DONE]\n\n";

/// A model server stand-in: records each request (head and body), waits `delay`, and answers
/// with a short SSE stream.
async fn upstream(delay: Duration) -> (String, Arc<Mutex<Vec<String>>>) {
    upstream_with(delay, SSE).await
}

/// [`upstream`], answering with `sse`.
async fn upstream_with(delay: Duration, sse: &'static str) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "http://{}/v1/chat/completions",
        listener.local_addr().unwrap()
    );
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                let n = sock.read(&mut chunk).await.unwrap();
                buf.extend_from_slice(&chunk[..n]);
                let text = String::from_utf8_lossy(&buf).to_string();
                let done = text.find("\r\n\r\n").is_some_and(|i| {
                    let len = text[..i]
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    buf.len() >= i + 4 + len
                });
                if n == 0 || done {
                    break;
                }
            }
            log.lock()
                .unwrap()
                .push(String::from_utf8_lossy(&buf).to_string());
            tokio::time::sleep(delay).await;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{sse}"
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.shutdown().await;
        }
    });
    (url, seen)
}

fn up(url: String, token: &str, max_requests: u64) -> Upstream {
    Upstream {
        url,
        token: token.into(),
        model: "fixed-model".into(),
        max_requests,
        timeout: Duration::from_secs(10),
        caps: Default::default(),
        meter: None,
    }
}

/// The worker's ends of the two pipes, and the host serving the other ends in a task.
struct Session {
    to_host: DuplexStream,
    from_host: BufReader<DuplexStream>,
    served: tokio::task::JoinHandle<(Result<End, Violation>, u64, u64)>,
}

fn start(up: Upstream, gap: Duration, pipe: usize) -> Session {
    let (to_host, host_in) = tokio::io::duplex(MAX_RESPONSE_LINE + 1024);
    let (mut host_out, from_host) = tokio::io::duplex(pipe);
    let served = tokio::spawn(async move {
        let mut host = Host::new(up).unwrap();
        let mut r = BufReader::new(host_in);
        let end = host.serve(&mut r, &mut host_out, gap, None).await;
        (end, host.forwarded, host.refused)
    });
    Session {
        to_host,
        from_host: BufReader::new(from_host),
        served,
    }
}

fn request(id: u64, model: &str) -> String {
    format!(
        "{}\n",
        serde_json::json!({"type": "request", "v": 1, "id": id,
            "body": {"model": model, "messages": [{"role": "user", "content": "hi"}]}})
    )
}

impl Session {
    async fn send(&mut self, line: &str) {
        self.to_host.write_all(line.as_bytes()).await.unwrap();
    }

    async fn answer(&mut self) -> ParentMsg {
        let line = read_line(&mut self.from_host, MAX_RESPONSE_LINE)
            .await
            .unwrap()
            .unwrap();
        channel::parse(&line).unwrap()
    }

    async fn end(self) -> (Result<End, Violation>, u64, u64) {
        drop(self.to_host);
        self.served.await.unwrap()
    }
}

const GAP: Duration = Duration::from_secs(5);

#[tokio::test]
async fn a_request_goes_upstream_with_the_token_and_the_real_model_and_its_answer_comes_back() {
    let (url, seen) = upstream(Duration::ZERO).await;
    let mut s = start(up(url, "tok-123", 5), GAP, 1 << 20);
    s.send(&request(1, WORKER_MODEL)).await;
    let ParentMsg::Response {
        id, status, body, ..
    } = s.answer().await;
    assert_eq!((id, status, body.as_str()), (1, 200, SSE));
    s.send("{\"type\":\"final\",\"v\":1,\"record\":{\"status\":\"answered\"}}\n")
        .await;
    let (end, forwarded, refused) = s.end().await;
    assert_eq!(
        end,
        Ok(End::Final(serde_json::json!({"status": "answered"})))
    );
    assert_eq!((forwarded, refused), (1, 0));
    let req = seen.lock().unwrap()[0].clone();
    let lower = req.to_ascii_lowercase();
    assert!(lower.contains("authorization: bearer tok-123"), "{req}");
    assert!(req.contains("\"model\":\"fixed-model\""), "{req}");
    assert!(
        req.contains("\"max_tokens\":16384"),
        "max_tokens is set: {req}"
    );
}

#[tokio::test]
async fn no_token_means_no_authorization_header_upstream() {
    let (url, seen) = upstream(Duration::ZERO).await;
    let mut s = start(up(url, "", 5), GAP, 1 << 20);
    s.send(&request(1, WORKER_MODEL)).await;
    s.answer().await;
    let _ = s.end().await;
    let req = seen.lock().unwrap()[0].to_ascii_lowercase();
    assert!(!req.contains("authorization"), "{req}");
}

#[tokio::test]
async fn an_unreachable_upstream_is_a_generic_502_that_does_not_name_it() {
    let mut s = start(
        up("http://127.0.0.1:9/secret-path".into(), "t", 5),
        GAP,
        1 << 20,
    );
    s.send(&request(1, WORKER_MODEL)).await;
    let ParentMsg::Response { status, body, .. } = s.answer().await;
    assert_eq!(status, 502);
    assert!(
        !body.contains("127.0.0.1") && !body.contains("secret-path"),
        "{body}"
    );
}

#[tokio::test]
async fn time_spent_on_the_provider_does_not_count_as_silence() {
    let (url, _) = upstream(Duration::from_millis(600)).await;
    let mut s = start(up(url, "", 5), Duration::from_millis(200), 1 << 20);
    s.send(&request(1, WORKER_MODEL)).await;
    let ParentMsg::Response { status, .. } = s.answer().await;
    assert_eq!(status, 200);
}

#[tokio::test]
async fn silence_and_a_closed_stdout_end_the_session_without_a_violation() {
    let (url, _) = upstream(Duration::ZERO).await;
    let s = start(up(url.clone(), "", 5), Duration::from_millis(100), 1 << 20);
    let (end, ..) = s.served.await.unwrap();
    assert_eq!(end, Ok(End::Silent));
    let s = start(up(url, "", 5), GAP, 1 << 20);
    assert_eq!(s.end().await.0, Ok(End::Eof));
}

/// Each break of the protocol ends the session with a violation and forwards nothing more.
async fn refused(s: Session, why: &str) -> u64 {
    let (end, forwarded, refused) = s.end().await;
    match end {
        Err(Violation(w)) => assert!(w.contains(why), "{w:?} does not say {why:?}"),
        other => panic!("expected a violation ({why}), got {other:?}"),
    }
    assert_eq!(refused, 1);
    forwarded
}

#[tokio::test]
async fn a_second_line_while_a_request_is_pending_is_a_violation() {
    let (url, _) = upstream(Duration::from_millis(500)).await;
    let mut s = start(up(url, "", 5), GAP, 1 << 20);
    s.send(&request(1, WORKER_MODEL)).await;
    s.send(&request(2, WORKER_MODEL)).await;
    assert_eq!(
        refused(s, "a second line while a request is pending").await,
        1
    );
}

#[tokio::test]
async fn an_oversized_line_is_a_violation() {
    let (url, seen) = upstream(Duration::ZERO).await;
    let mut s = start(up(url, "", 5), GAP, 1 << 20);
    let pad = "a".repeat(MAX_REQUEST_LINE);
    s.send(&format!("{{\"type\":\"request\",\"v\":1,\"id\":1,\"body\":{{\"model\":\"relay\",\"x\":\"{pad}\"}}}}\n")).await;
    assert_eq!(refused(s, "longer than").await, 0);
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_unknown_field_is_a_violation() {
    let (url, _) = upstream(Duration::ZERO).await;
    let mut s = start(up(url, "", 5), GAP, 1 << 20);
    s.send("{\"type\":\"request\",\"v\":1,\"id\":1,\"body\":{\"model\":\"relay\"},\"url\":\"http://evil\"}\n").await;
    assert_eq!(refused(s, "not a valid channel message").await, 0);
}

#[tokio::test]
async fn a_request_naming_another_model_is_a_violation() {
    let (url, seen) = upstream(Duration::ZERO).await;
    let mut s = start(up(url, "", 5), GAP, 1 << 20);
    s.send(&request(1, "mistral-large-latest")).await;
    assert_eq!(
        refused(s, "a request for model \"mistral-large-latest\"").await,
        0
    );
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_request_past_the_limit_is_a_violation() {
    let (url, seen) = upstream(Duration::ZERO).await;
    let mut s = start(up(url, "", 1), GAP, 1 << 20);
    s.send(&request(1, WORKER_MODEL)).await;
    s.answer().await;
    s.send(&request(2, WORKER_MODEL)).await;
    assert_eq!(refused(s, "a request past the limit of 1").await, 1);
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn requests_out_of_order_and_bodies_that_are_not_objects_are_violations() {
    let (url, _) = upstream(Duration::ZERO).await;
    let mut s = start(up(url.clone(), "", 5), GAP, 1 << 20);
    s.send(&request(2, WORKER_MODEL)).await;
    assert_eq!(refused(s, "request 2, expected 1").await, 0);
    let mut s = start(up(url.clone(), "", 5), GAP, 1 << 20);
    s.send("{\"type\":\"request\",\"v\":1,\"id\":1,\"body\":[1]}\n")
        .await;
    assert_eq!(refused(s, "not a JSON object").await, 0);
    let mut s = start(up(url, "", 5), GAP, 1 << 20);
    s.send("{\"type\":\"request\",\"v\":2,\"id\":1,\"body\":{}}\n")
        .await;
    assert_eq!(refused(s, "channel version 2").await, 0);
}

#[tokio::test]
async fn a_worker_that_does_not_read_its_answers_is_a_violation() {
    let (url, _) = upstream(Duration::ZERO).await;
    // A pipe smaller than the answer, which the worker never reads.
    let mut s = start(up(url, "", 5), Duration::from_millis(200), 16);
    s.send(&request(1, WORKER_MODEL)).await;
    let (end, ..) = s.served.await.unwrap();
    assert_eq!(
        end,
        Err(Violation("the worker does not read its answers".into()))
    );
}

#[tokio::test]
async fn an_upstream_that_does_not_answer_in_time_is_a_504() {
    let (url, _) = upstream(Duration::from_secs(5)).await;
    let mut u = up(url, "", 5);
    u.timeout = Duration::from_millis(300);
    let mut s = start(u, GAP, 1 << 20);
    s.send(&request(1, WORKER_MODEL)).await;
    let ParentMsg::Response { status, body, .. } = s.answer().await;
    assert_eq!((status, body.as_str()), (504, "relay: upstream timed out"));
}

#[tokio::test]
async fn the_final_record_may_come_while_a_request_is_pending() {
    let (url, _) = upstream(Duration::from_secs(5)).await;
    let mut s = start(up(url, "", 5), GAP, 1 << 20);
    s.send(&request(1, WORKER_MODEL)).await;
    s.send("{\"type\":\"final\",\"v\":1,\"record\":{\"status\":\"budget\"}}\n")
        .await;
    let (end, _, refused) = s.end().await;
    assert_eq!(end, Ok(End::Final(serde_json::json!({"status": "budget"}))));
    assert_eq!(refused, 0);
}

#[tokio::test]
async fn fields_the_provider_does_not_accept_are_dropped_before_forwarding() {
    let (url, seen) = upstream(Duration::ZERO).await;
    let mut u = up(url, "", 5);
    u.caps = crate::provider::Caps {
        stream_usage: true,
        top_k: false,
        reasoning_effort: false,
    };
    let mut s = start(u, GAP, 1 << 20);
    let body = serde_json::json!({"type": "request", "v": 1, "id": 1, "body": {
        "model": WORKER_MODEL, "top_k": 20, "reasoning_effort": "high",
        "stream_options": {"include_usage": true}, "messages": []}});
    s.send(&format!("{body}\n")).await;
    s.answer().await;
    let _ = s.end().await;
    let req = seen.lock().unwrap()[0].clone();
    assert!(
        !req.contains("top_k") && !req.contains("reasoning_effort"),
        "{req}"
    );
    assert!(
        req.contains("\"stream_options\""),
        "an accepted field stays: {req}"
    );
}

/// Serve one request with `body` (and nothing else) through a fresh host.
async fn one(body: serde_json::Value) -> (Result<End, Violation>, Vec<String>) {
    let (url, seen) = upstream(Duration::ZERO).await;
    let mut host = Host::new(up(url, "", 5)).unwrap();
    let line = format!(
        "{}\n",
        serde_json::json!({"type": "request", "v": 1, "id": 1, "body": body})
    );
    let mut r = BufReader::new(line.as_bytes());
    let mut out = Vec::new();
    let end = host.serve(&mut r, &mut out, GAP, None).await;
    let seen = seen.lock().unwrap().clone();
    (end, seen)
}

#[tokio::test]
async fn only_the_fields_re_sends_are_forwarded() {
    for field in [
        "n",
        "models",
        "provider",
        "plugins",
        "web_search_options",
        "user",
        "metadata",
        "store",
        "max_completion_tokens",
    ] {
        let mut body = serde_json::json!({"model": WORKER_MODEL, "messages": []});
        body[field] = serde_json::json!(1);
        let (end, seen) = one(body).await;
        assert!(
            matches!(&end, Err(Violation(w)) if w.contains(field)),
            "{field}: {end:?}"
        );
        assert!(seen.is_empty(), "{field} reached the provider");
    }
}

#[tokio::test]
async fn fields_of_the_wrong_shape_are_violations() {
    for body in [
        serde_json::json!({"model": WORKER_MODEL}),
        serde_json::json!({"model": WORKER_MODEL, "messages": "hi"}),
        serde_json::json!({"model": WORKER_MODEL, "messages": [], "max_tokens": -1}),
        serde_json::json!({"model": WORKER_MODEL, "messages": [], "stream": "yes"}),
        serde_json::json!({"model": WORKER_MODEL, "messages": [],
            "stream_options": {"include_usage": true, "x": 1}}),
    ] {
        let (end, seen) = one(body.clone()).await;
        assert!(end.is_err(), "{body}: {end:?}");
        assert!(seen.is_empty());
    }
}

#[tokio::test]
async fn max_tokens_is_capped() {
    let (url, seen) = upstream(Duration::ZERO).await;
    let mut s = start(up(url, "", 5), GAP, 1 << 20);
    let body = serde_json::json!({"model": WORKER_MODEL, "messages": [], "max_tokens": 999_999});
    let line = serde_json::json!({"type": "request", "v": 1, "id": 1, "body": body});
    s.send(&format!("{line}\n")).await;
    let _ = s.answer().await;
    let _ = s.end().await;
    let req = seen.lock().unwrap()[0].clone();
    assert!(
        req.contains(&format!(
            "\"max_tokens\":{}",
            super::super::shape::MAX_OUTPUT_TOKENS
        )),
        "{req}"
    );
}

/// A line cut off by the silence gap stays read in part: the next serve call (as after a
/// stop request) continues it, so its start cannot be dropped to make a valid line of the rest.
#[tokio::test]
async fn a_line_cut_off_by_a_timeout_is_continued_not_dropped() {
    let (url, seen) = upstream(Duration::ZERO).await;
    let mut host = Host::new(up(url, "", 5)).unwrap();
    let (mut to_host, host_in) = tokio::io::duplex(1 << 16);
    let mut r = BufReader::new(host_in);
    let mut out = Vec::new();
    to_host.write_all(b"GARBAGE").await.unwrap();
    let end = host
        .serve(&mut r, &mut out, Duration::from_millis(100), None)
        .await;
    assert_eq!(end, Ok(End::Silent));
    to_host
        .write_all(request(1, WORKER_MODEL).as_bytes())
        .await
        .unwrap();
    let end = host.serve(&mut r, &mut out, GAP, None).await;
    assert!(
        end.is_err(),
        "the rest of a cut-off line was read as a request: {end:?}"
    );
    assert!(seen.lock().unwrap().is_empty());
}

/// The deadline holds while a request waits on a slow provider, not only between lines.
#[tokio::test]
async fn the_deadline_ends_a_pending_request() {
    let (url, _seen) = upstream(Duration::from_secs(5)).await;
    let mut host = Host::new(up(url, "", 5)).unwrap();
    let (mut to_host, host_in) = tokio::io::duplex(1 << 16);
    let mut r = BufReader::new(host_in);
    let mut out = Vec::new();
    to_host
        .write_all(request(1, WORKER_MODEL).as_bytes())
        .await
        .unwrap();
    let started = Instant::now();
    let by = Some(Instant::now() + Duration::from_millis(300));
    let end = host.serve(&mut r, &mut out, GAP, by).await;
    assert_eq!(end, Ok(End::Silent));
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
}

/// After the stop only the final record counts: a new request is a violation, not forwarded.
#[tokio::test]
async fn a_request_after_the_stop_is_a_violation() {
    let (url, seen) = upstream(Duration::ZERO).await;
    let mut host = Host::new(up(url, "", 5)).unwrap();
    host.stop_sent();
    let (mut to_host, host_in) = tokio::io::duplex(1 << 16);
    let mut r = BufReader::new(host_in);
    let mut out = Vec::new();
    to_host
        .write_all(request(1, WORKER_MODEL).as_bytes())
        .await
        .unwrap();
    let end = host.serve(&mut r, &mut out, GAP, None).await;
    assert!(
        matches!(&end, Err(Violation(why)) if why.contains("after the stop")),
        "{end:?}"
    );
    assert!(seen.lock().unwrap().is_empty());
}

/// Duplicate keys cannot smuggle a second value past the checks: in the envelope they are a
/// violation, and in the body only the value that was checked is forwarded, since the parent
/// sends its own serialization, never the worker's bytes.
#[tokio::test]
async fn duplicate_keys_are_refused_or_collapse_to_the_checked_value() {
    let line = |s: &str| format!("{s}\n");
    for (bytes, forwarded) in [
        (
            line(
                r#"{"type":"request","v":1,"id":1,"id":2,"body":{"model":"relay","messages":[]}}"#,
            ),
            false,
        ),
        (
            line(
                r#"{"type":"request","v":1,"id":1,"body":{"model":"evil","model":"relay","messages":[]}}"#,
            ),
            true,
        ),
        (
            line(
                r#"{"type":"request","v":1,"id":1,"body":{"model":"relay","model":"evil","messages":[]}}"#,
            ),
            false,
        ),
    ] {
        let (url, seen) = upstream(Duration::ZERO).await;
        let mut host = Host::new(up(url, "", 5)).unwrap();
        let (mut to_host, host_in) = tokio::io::duplex(1 << 16);
        let mut r = BufReader::new(host_in);
        let mut out = Vec::new();
        to_host.write_all(bytes.as_bytes()).await.unwrap();
        let end = host
            .serve(&mut r, &mut out, Duration::from_millis(300), None)
            .await;
        drop(to_host);
        let seen = seen.lock().unwrap().clone();
        if forwarded {
            assert_eq!(seen.len(), 1, "{bytes} {end:?}");
            assert_eq!(seen[0].matches("\"model\"").count(), 1, "{}", seen[0]);
            assert!(!seen[0].contains("evil"), "{}", seen[0]);
        } else {
            assert!(end.is_err(), "{bytes} {end:?}");
            assert!(seen.is_empty(), "{bytes} {seen:?}");
        }
    }
}

const SSE_USAGE: &str = "data: {\"choices\":[{}],\"usage\":null}\n\n\
    data: {\"choices\":[],\"usage\":{\"prompt_tokens\":1000,\"completion_tokens\":500}}\n\n\
    data: [DONE]\n\n";

fn metered(url: String, cap: f64) -> Upstream {
    let price = super::super::meter::Price {
        input_per_mtok: 1.0,
        output_per_mtok: 2.0,
    };
    Upstream {
        meter: Some(Meter::new(price, cap).unwrap()),
        ..up(url, "", 10)
    }
}

fn streamed(id: u64) -> String {
    format!(
        "{}\n",
        serde_json::json!({"type": "request", "v": 1, "id": id,
            "body": {"model": WORKER_MODEL, "stream": true,
                     "stream_options": {"include_usage": false}, "messages": []}})
    )
}

/// Send `n` streamed requests one at a time through a fresh host; the statuses, the end and
/// the host back.
async fn serve_one_by_one(up: Upstream, n: u64) -> (Vec<u16>, Result<End, Violation>, Host) {
    let (mut to_host, host_in) = tokio::io::duplex(1 << 16);
    let (mut host_out, from_host) = tokio::io::duplex(1 << 20);
    let served = tokio::spawn(async move {
        let mut host = Host::new(up).unwrap();
        let mut r = BufReader::new(host_in);
        let end = host.serve(&mut r, &mut host_out, GAP, None).await;
        (end, host)
    });
    let mut from_host = BufReader::new(from_host);
    let mut statuses = Vec::new();
    for id in 1..=n {
        to_host.write_all(streamed(id).as_bytes()).await.unwrap();
        match read_line(&mut from_host, MAX_RESPONSE_LINE).await {
            Ok(Some(line)) => match channel::parse::<ParentMsg>(&line).unwrap() {
                ParentMsg::Response { status, .. } => statuses.push(status),
            },
            _ => break,
        }
    }
    drop(to_host);
    let (end, host) = served.await.unwrap();
    (statuses, end, host)
}

async fn metered_run(url: String, cap: f64, n: u64) -> (Vec<u16>, Host) {
    let (statuses, end, host) = serve_one_by_one(metered(url, cap), n).await;
    assert_eq!(end, Ok(End::Eof));
    (statuses, host)
}

#[tokio::test]
async fn the_cost_cap_stops_forwarding_and_the_host_asks_for_usage_itself() {
    let (url, seen) = upstream_with(Duration::ZERO, SSE_USAGE).await;
    // Each answer costs 1000 * 1 + 500 * 2 = 2000 micro; the cap is 3000.
    let (statuses, host) = metered_run(url, 0.003, 3).await;
    assert_eq!(statuses, vec![200, 200, 402]);
    assert_eq!((host.forwarded, host.capped), (2, 1));
    let m = host.meter.unwrap();
    assert_eq!(
        (m.spent_micro, m.input_tokens, m.output_tokens),
        (4000, 2000, 1000)
    );
    let first = seen.lock().unwrap()[0].clone();
    assert!(first.contains("\"include_usage\":true"), "{first}");
}

#[tokio::test]
async fn an_answer_without_usage_closes_a_metered_run() {
    let (url, _) = upstream(Duration::ZERO).await;
    let (statuses, host) = metered_run(url, 100.0, 2).await;
    assert_eq!(statuses, vec![200, 402]);
    assert_eq!(
        host.meter.unwrap().spent.as_deref(),
        Some("an answer without token usage")
    );
}

#[tokio::test]
async fn capped_requests_still_count_toward_max_requests() {
    let (url, _) = upstream(Duration::ZERO).await;
    let up = Upstream {
        max_requests: 2,
        ..metered(url, 0.000001)
    };
    let (statuses, end, _) = serve_one_by_one(up, 3).await;
    assert_eq!(statuses, vec![200, 402]);
    assert!(
        matches!(end, Err(Violation(ref w)) if w.contains("past the limit")),
        "{end:?}"
    );
}

#[tokio::test]
async fn each_metered_request_is_cut_to_the_output_the_cap_still_pays_for() {
    let (url, seen) = upstream_with(Duration::ZERO, SSE_USAGE).await;
    // Cap 3000 micro at 2 per output Mtok: 1500 tokens of room, then 500 after one answer.
    let (statuses, _) = metered_run(url, 0.003, 2).await;
    assert_eq!(statuses, vec![200, 200]);
    let seen = seen.lock().unwrap();
    assert!(seen[0].contains("\"max_tokens\":1500"), "{}", seen[0]);
    assert!(seen[1].contains("\"max_tokens\":500"), "{}", seen[1]);
}

#[tokio::test]
async fn an_answer_the_relay_could_not_read_whole_spends_the_cap() {
    let (url, _) = upstream_with(Duration::from_secs(3), SSE_USAGE).await;
    let up = Upstream {
        timeout: Duration::from_millis(200),
        ..metered(url, 100.0)
    };
    let (statuses, end, host) = serve_one_by_one(up, 2).await;
    assert_eq!(end, Ok(End::Eof));
    assert_eq!(statuses, vec![504, 402]);
    assert_eq!(
        host.meter.unwrap().spent.as_deref(),
        Some("an answer the relay could not read whole")
    );
}
