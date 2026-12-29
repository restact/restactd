//! restact#486 (T8): unit tests for the pure helpers behind `history`, `rollback` and `events tail`
//! (grammar: docs/cli.md).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use restact::history::{History, HistoryError, TargetError};
use restact::sse::{is_event_stream, SseError, SseEvent, SseParser};

fn ev(id: Option<&str>, event: &str, data: &str) -> SseEvent {
    SseEvent { id: id.map(String::from), event: event.into(), data: data.into() }
}

fn feed_all(p: &mut SseParser, s: &[u8]) -> Vec<SseEvent> {
    p.feed(s).unwrap()
}

#[test]
fn sse_parser_events_framing_chunking_and_fields() {
    let cases: &[(&str, &[u8], Vec<SseEvent>)] = &[
        ("id+event+data", b"id: 1\nevent: ping\ndata: hello\n\n", vec![ev(Some("1"), "ping", "hello")]),
        ("default event", b"data: x\n\n", vec![ev(None, "message", "x")]),
        (
            "multiline data",
            b"data: line1\ndata: line2\ndata:\ndata: line4\n\n",
            vec![ev(None, "message", "line1\nline2\n\nline4")],
        ),
        ("comment only", b": keepalive\n\n", vec![]),
        ("comment and unknown field", b": note\nfoo: bar\ndata: x\n\n", vec![ev(None, "message", "x")]),
        ("blank lines", b"\n\n\n", vec![]),
        ("event without data", b"event: lonely\n\n", vec![]),
        ("crlf", b"id: 1\r\nevent: a\r\ndata: x\r\n\r\n", vec![ev(Some("1"), "a", "x")]),
        ("bare cr", b"data: y\r\r", vec![ev(None, "message", "y")]),
        ("field no colon data", b"data\n\n", vec![ev(None, "message", "")]),
        ("field no colon event", b"event\ndata: x\n\n", vec![ev(None, "message", "x")]),
        ("two spaces after colon", b"data:  two\n\n", vec![ev(None, "message", " two")]),
        ("no space after colon", b"data:x\n\n", vec![ev(None, "message", "x")]),
        ("inner colon preserved", b"data: a:b\n\n", vec![ev(None, "message", "a:b")]),
    ];
    for (label, raw, want) in cases {
        let mut p = SseParser::new(1 << 20);
        assert_eq!(feed_all(&mut p, raw), *want, "{label}");
    }

    // Any byte split produces identical events.
    let whole: &[u8] = b"retry: 100\r\nid: 5\nevent: e\r\ndata: a\ndata: b\r\n\r\n: c\n\nid: 6\ndata: z\n\n";
    let mut p = SseParser::new(1 << 20);
    let want = feed_all(&mut p, whole);
    assert_eq!(want, vec![ev(Some("5"), "e", "a\nb"), ev(Some("6"), "message", "z")]);
    for step in [1usize, 2, 3, 7] {
        let mut p = SseParser::new(1 << 20);
        let mut got = Vec::new();
        for c in whole.chunks(step) {
            got.extend(p.feed(c).unwrap());
        }
        assert_eq!(got, want, "chunk size {step}");
    }
}

#[test]
fn sse_parser_retry_cursor_control_chars_and_utf8() {
    let mut p = SseParser::new(1 << 20);
    feed_all(&mut p, b"retry: 250\n\n");
    assert_eq!(p.retry_ms(), Some(250));
    feed_all(&mut p, b"retry: soon\n\n");
    assert_eq!(p.retry_ms(), Some(250), "a non-numeric retry is ignored");
    feed_all(&mut p, b"retry: -5\n\n");
    assert_eq!(p.retry_ms(), Some(250));

    // last_event_id persists across events without id, ignores control chars.
    let a = feed_all(&mut p, b"id: 1\ndata: a\n\ndata: b\n\n");
    assert_eq!(a, vec![ev(Some("1"), "message", "a"), ev(None, "message", "b")]);
    assert_eq!(p.last_event_id(), Some("1"));
    for bad in [
        &b"id: 2\x00x\ndata: b\n\n"[..],
        b"id: 2\x01x\ndata: b\n\n",
        b"id: 2\x1b[31m\ndata: b\n\n",
        b"id: 2\x7f\ndata: b\n\n",
    ] {
        assert_eq!(feed_all(&mut p, bad).len(), 1);
        assert_eq!(p.last_event_id(), Some("1"), "{bad:?}");
    }

    // Invalid UTF-8 replaced, not fatal.
    let got = feed_all(&mut p, b"data: a\xffb\n\n");
    assert_eq!(got.len(), 1);
    assert!(got[0].data.contains('\u{fffd}'), "{:?}", got[0].data);
}

#[test]
fn sse_parser_per_event_size_cap_and_content_type() {
    let mut p = SseParser::new(100);
    let mut line = b"data: ".to_vec();
    line.extend(std::iter::repeat_n(b'a', 200));
    assert_eq!(p.feed(&line), Err(SseError::EventTooLarge));

    let mut p = SseParser::new(1000);
    let mut err = None;
    for _ in 0..50 {
        match p.feed(b"data: 0123456789012345678901234567890123456789\n") {
            Ok(v) => assert!(v.is_empty()),
            Err(e) => {
                err = Some(e);
                break;
            }
        }
    }
    assert_eq!(err, Some(SseError::EventTooLarge));

    // Per-event cap, not per-stream.
    let mut p = SseParser::new(100);
    let mut n = 0;
    for i in 0..500 {
        n += p.feed(format!("id: {i}\ndata: 0123456789012345678901234567890123456789\n\n").as_bytes()).unwrap().len();
    }
    assert_eq!(n, 500);

    for (ct, want) in [
        ("text/event-stream", true),
        ("text/event-stream; charset=utf-8", true),
        ("Text/Event-Stream", true),
        ("text/event-streamx", false),
        ("application/json", false),
        ("text/plain", false),
        ("application/x-text/event-stream", false),
        ("", false),
    ] {
        assert_eq!(is_event_stream(ct), want, "{ct:?}");
    }
}

const CUR: &str = "cafe000000000000000000000000000000000000000000000000000000000000";
const E1S: &str = "c0de111111111111111111111111111111111111111111111111111111111111";
const E1R: &str = "ba5e000000000000000000000000000000000000000000000000000000000000";
const E2: &str = "aaaa222222222222222222222222222222222222222222222222222222222222";
const E3: &str = "aaaa333333333333333333333333333333333333333333333333333333333333";

fn hist() -> History {
    let doc = serde_json::json!({
        "route": "docs:rec", "kind": "action", "sha256": CUR, "owner": "alice", "deployedBy": "alice",
        "unknownMember": [1, 2],
        "history": [
            {"sha256": E1R, "sourceSha256": E1S, "sourceMediaType": "text/javascript", "kind": "action", "deployedBy": "alice", "supersededAtUnix": 1700000300u64},
            {"sha256": E2, "kind": "action", "deployedBy": "alice", "supersededAtUnix": 1700000200u64},
            {"sha256": E3, "kind": "action", "supersededAtUnix": 1700000100u64}
        ]
    }).to_string();
    History::parse(doc.as_bytes()).unwrap()
}

fn with_media_type(m: &str) -> Vec<u8> {
    serde_json::json!({"sha256": CUR, "history": [{"sha256": E2, "sourceSha256": E1S, "sourceMediaType": m}]})
        .to_string()
        .into_bytes()
}

#[test]
fn history_parsing_validation_and_media_type_bounds() {
    let h = hist();
    assert_eq!(
        (
            h.entries.len(),
            h.entries[0].display_hash(),
            h.entries[1].display_hash(),
            h.entries[2].deployed_by.as_deref()
        ),
        (3, E1S, E2, None)
    );

    let ringless =
        serde_json::json!({"route": "docs:rec", "kind": "action", "sha256": CUR, "owner": "alice"}).to_string();
    assert!(History::parse(ringless.as_bytes()).unwrap().entries.is_empty());

    for bad in [&b"not json"[..], b"[]", b"{}", b"{\"sha256\": 5}", b"null"] {
        assert!(matches!(History::parse(bad), Err(HistoryError::Malformed(_))), "{}", String::from_utf8_lossy(bad));
    }
    for bad_h in ["zz\u{1b}[31m", "abc", &"g".repeat(64), &"A".repeat(65)] {
        let d =
            serde_json::json!({"sha256": CUR, "history": [{"sha256": bad_h, "kind": "action", "supersededAtUnix": 1}]})
                .to_string();
        assert!(matches!(History::parse(d.as_bytes()), Err(HistoryError::Malformed(_))), "{bad_h:?}");
    }

    assert!(matches!(History::parse(&with_media_type(&"a".repeat(257))), Err(HistoryError::Malformed(_))));
    let m256 = "a".repeat(256);
    assert_eq!(
        History::parse(&with_media_type(&m256)).unwrap().resolve("1").unwrap().rollback_body()["sourceMediaType"],
        m256.as_str()
    );
}

#[test]
fn history_resolve_rows_prefixes_errors_and_rollback_body() {
    let h = hist();
    for (target, want) in [("1", E1R), ("2", E2), ("3", E3), ("c0de", E1R), ("aaaa22", E2), ("AAAA33", E3), (E2, E2)] {
        assert_eq!(h.resolve(target).unwrap().sha256, want, "{target}");
    }
    for t in ["0", "4", "999"] {
        assert!(matches!(h.resolve(t), Err(TargetError::OutOfRange)), "{t}");
    }
    assert!(matches!(h.resolve("aaaa"), Err(TargetError::Ambiguous)));
    for t in ["zzzz", "dead", "", "a", "ba5e0000"] {
        assert!(matches!(h.resolve(t), Err(TargetError::Unknown)), "{t:?}");
    }
    assert!(matches!(h.resolve("cafe00"), Err(TargetError::Current)));

    assert_eq!(
        h.entries[0].rollback_body(),
        serde_json::json!({"sha256": E1R, "sourceSha256": E1S, "sourceMediaType": "text/javascript"})
    );
    assert_eq!(h.entries[1].rollback_body(), serde_json::json!({"sha256": E2}));
}
