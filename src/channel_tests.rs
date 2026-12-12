use super::*;
use serde_json::json;

#[test]
fn messages_round_trip_as_one_line_each() {
    let req = WorkerMsg::Request {
        v: VERSION,
        id: 1,
        body: json!({"model": "relay", "messages": []}),
    };
    let line = serde_json::to_string(&req).unwrap();
    assert!(!line.contains('\n'));
    assert_eq!(parse::<WorkerMsg>(line.as_bytes()).unwrap(), req);
    let resp = ParentMsg::Response {
        v: VERSION,
        id: 1,
        status: 200,
        body: "data: {}\n\ndata: [DONE]\n\n".into(),
    };
    let line = serde_json::to_string(&resp).unwrap();
    assert!(!line.contains('\n'), "newlines in the body are escaped");
    assert_eq!(parse::<ParentMsg>(line.as_bytes()).unwrap(), resp);
}

#[test]
fn unknown_fields_types_and_versions_are_refused() {
    for bad in [
        r#"{"type":"request","v":1,"id":1,"body":{},"extra":1}"#,
        r#"{"type":"request","v":2,"id":1,"body":{}}"#,
        r#"{"type":"request","v":1,"body":{}}"#,
        r#"{"type":"shell","v":1,"cmd":"ls"}"#,
        r#"{"type":"final","v":1,"record":{},"also":"x"}"#,
        r#"[1,2]"#,
        r#"not json"#,
    ] {
        assert!(parse::<WorkerMsg>(bad.as_bytes()).is_err(), "{bad}");
    }
}

#[tokio::test]
async fn a_line_is_read_up_to_its_limit_and_no_further() {
    let mut ok = &b"abc\nrest"[..];
    assert_eq!(read_line(&mut ok, 3).await.unwrap(), Some(b"abc".to_vec()));
    let mut long = &b"abcd\n"[..];
    let e = read_line(&mut long, 3).await.unwrap_err();
    assert!(e.to_string().contains("longer than 3"), "{e}");
    let mut cut = &b"ab"[..];
    let e = read_line(&mut cut, 3).await.unwrap_err();
    assert!(e.to_string().contains("ended inside"), "{e}");
    let mut empty = &b""[..];
    assert_eq!(read_line(&mut empty, 3).await.unwrap(), None);
}

#[tokio::test]
async fn a_line_reader_keeps_what_it_read_across_a_cancel() {
    use tokio::io::AsyncWriteExt;
    let (mut w, r) = tokio::io::duplex(64);
    let mut r = tokio::io::BufReader::new(r);
    let mut lines = LineReader::default();
    w.write_all(b"par").await.unwrap();
    let cut =
        tokio::time::timeout(std::time::Duration::from_millis(50), lines.read(&mut r, 16)).await;
    assert!(cut.is_err(), "no newline yet: the read must still wait");
    w.write_all(b"tial\nnext\n").await.unwrap();
    assert_eq!(lines.read(&mut r, 16).await.unwrap().unwrap(), b"partial");
    assert_eq!(lines.read(&mut r, 16).await.unwrap().unwrap(), b"next");
    w.write_all(&[b'x'; 17]).await.unwrap();
    let e = lines.read(&mut r, 16).await.unwrap_err();
    assert!(e.to_string().contains("longer than 16"), "{e}");
    drop(w);
}

#[tokio::test]
async fn a_line_reader_takes_exactly_max_bytes_and_reports_a_cut_end() {
    let input = b"0123456789abcdef\nend-without-newline";
    let mut r = tokio::io::BufReader::new(&input[..]);
    let mut lines = LineReader::default();
    assert_eq!(
        lines.read(&mut r, 16).await.unwrap().unwrap(),
        b"0123456789abcdef"
    );
    let e = lines.read(&mut r, 32).await.unwrap_err();
    assert!(e.to_string().contains("ended inside a line"), "{e}");
    let mut empty = tokio::io::BufReader::new(&b""[..]);
    assert!(
        LineReader::default()
            .read(&mut empty, 4)
            .await
            .unwrap()
            .is_none()
    );
}
