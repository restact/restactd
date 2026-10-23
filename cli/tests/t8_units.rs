//! restact#486 (T8): unit tests for the pure helpers behind `history`, `rollback` and `events tail`
//! (design: oss-readiness cli.md section 3.1, task T8).
//!
//! These tests do not compile until the implementer adds `pub mod sse;` and `pub mod history;` to
//! `cli/src/lib.rs` with the items used below. The names and signatures are the contract; the
//! bodies are the implementer's. The black-box suite `scripts/cli-test.sh` drives the same code
//! through the binary.
//!
//! The contract in words:
//!
//! * `SseParser::new(max_event_bytes)` is an incremental parser for a `text/event-stream` body. `feed`
//!   takes the next bytes (any split) and returns the events completed by them. LF, CRLF and bare CR
//!   all end a line. `event` defaults to `message`. One leading space after the colon is dropped.
//!   Several `data` lines join with `\n`. An `id` containing a NUL or any other control character is
//!   ignored (it never becomes the resume cursor). `retry` takes digits only. Unknown fields and
//!   comments are ignored. Invalid UTF-8 is replaced, never a panic.
//! * `max_event_bytes` bounds ONE event (its lines, buffered but not yet dispatched), not the stream:
//!   a line or an event over it is `SseError::EventTooLarge`, even before the line ends.
//! * `History::resolve(to)` maps `--to` to one superseded entry: 1-3 digits is the 1-based row of the
//!   newest-first list; anything else is a hex prefix (case-insensitive, at least 4 characters) of
//!   the entry's displayed hash, which is its source hash when it has one, else its sha256. The
//!   current version is row 0 and never a target.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use restact::history::{History, HistoryError, TargetError};
use restact::sse::{is_event_stream, SseError, SseEvent, SseParser};

fn ev(id: Option<&str>, event: &str, data: &str) -> SseEvent {
    SseEvent {
        id: id.map(String::from),
        event: event.into(),
        data: data.into(),
    }
}

fn feed_all(p: &mut SseParser, s: &[u8]) -> Vec<SseEvent> {
    p.feed(s).unwrap()
}

// ---- the SSE line parser ----------------------------------------------------------------------

#[test]
fn one_event_with_id_name_and_data() {
    let mut p = SseParser::new(1 << 20);
    assert_eq!(
        feed_all(&mut p, b"id: 1\nevent: ping\ndata: hello\n\n"),
        vec![ev(Some("1"), "ping", "hello")]
    );
    assert_eq!(p.last_event_id(), Some("1"));
}

#[test]
fn the_event_name_defaults_to_message() {
    let mut p = SseParser::new(1 << 20);
    assert_eq!(
        feed_all(&mut p, b"data: x\n\n"),
        vec![ev(None, "message", "x")]
    );
}

#[test]
fn several_data_lines_join_with_a_newline() {
    let mut p = SseParser::new(1 << 20);
    assert_eq!(
        feed_all(&mut p, b"data: line1\ndata: line2\ndata:\ndata: line4\n\n"),
        vec![ev(None, "message", "line1\nline2\n\nline4")]
    );
}

#[test]
fn comments_and_unknown_fields_are_ignored() {
    let mut p = SseParser::new(1 << 20);
    assert_eq!(feed_all(&mut p, b": keepalive\n\n"), vec![]);
    assert_eq!(
        feed_all(&mut p, b": note\nfoo: bar\ndata: x\n\n"),
        vec![ev(None, "message", "x")]
    );
}

#[test]
fn a_blank_block_dispatches_nothing() {
    let mut p = SseParser::new(1 << 20);
    assert_eq!(feed_all(&mut p, b"\n\n\n"), vec![]);
    assert_eq!(feed_all(&mut p, b"event: lonely\n\n"), vec![]);
}

#[test]
fn crlf_and_bare_cr_end_lines() {
    let mut p = SseParser::new(1 << 20);
    assert_eq!(
        feed_all(&mut p, b"id: 1\r\nevent: a\r\ndata: x\r\n\r\n"),
        vec![ev(Some("1"), "a", "x")]
    );
    assert_eq!(
        feed_all(&mut p, b"data: y\r\r"),
        vec![ev(None, "message", "y")]
    );
}

#[test]
fn any_split_of_the_bytes_gives_the_same_events() {
    let whole: &[u8] =
        b"retry: 100\r\nid: 5\nevent: e\r\ndata: a\ndata: b\r\n\r\n: c\n\nid: 6\ndata: z\n\n";
    let mut p = SseParser::new(1 << 20);
    let want = feed_all(&mut p, whole);
    assert_eq!(
        want,
        vec![ev(Some("5"), "e", "a\nb"), ev(Some("6"), "message", "z")]
    );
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
fn a_field_with_no_colon_has_an_empty_value() {
    let mut p = SseParser::new(1 << 20);
    // "data" alone is a data line with an empty value: the event dispatches with empty data.
    assert_eq!(feed_all(&mut p, b"data\n\n"), vec![ev(None, "message", "")]);
    // "event" alone sets an empty name, which means the default.
    assert_eq!(
        feed_all(&mut p, b"event\ndata: x\n\n"),
        vec![ev(None, "message", "x")]
    );
}

#[test]
fn only_one_leading_space_after_the_colon_is_dropped() {
    let mut p = SseParser::new(1 << 20);
    assert_eq!(
        feed_all(&mut p, b"data:  two\n\n"),
        vec![ev(None, "message", " two")]
    );
    assert_eq!(
        feed_all(&mut p, b"data:x\n\n"),
        vec![ev(None, "message", "x")]
    );
    assert_eq!(
        feed_all(&mut p, b"data: a:b\n\n"),
        vec![ev(None, "message", "a:b")]
    );
}

#[test]
fn retry_takes_digits_only() {
    let mut p = SseParser::new(1 << 20);
    feed_all(&mut p, b"retry: 250\n\n");
    assert_eq!(p.retry_ms(), Some(250));
    feed_all(&mut p, b"retry: soon\n\n");
    assert_eq!(p.retry_ms(), Some(250), "a non-numeric retry is ignored");
    feed_all(&mut p, b"retry: -5\n\n");
    assert_eq!(p.retry_ms(), Some(250));
}

#[test]
fn the_last_event_id_outlives_the_event_that_set_it() {
    let mut p = SseParser::new(1 << 20);
    let a = feed_all(&mut p, b"id: 1\ndata: a\n\ndata: b\n\n");
    assert_eq!(
        a,
        vec![ev(Some("1"), "message", "a"), ev(None, "message", "b")]
    );
    assert_eq!(p.last_event_id(), Some("1"));
}

#[test]
fn an_id_with_a_control_character_never_becomes_the_cursor() {
    let mut p = SseParser::new(1 << 20);
    feed_all(&mut p, b"id: 1\ndata: a\n\n");
    for bad in [
        &b"id: 2\x00x\ndata: b\n\n"[..],
        b"id: 2\x01x\ndata: b\n\n",
        b"id: 2\x1b[31m\ndata: b\n\n",
        b"id: 2\x7f\ndata: b\n\n",
    ] {
        let got = feed_all(&mut p, bad);
        assert_eq!(got.len(), 1, "the event itself is still delivered");
        assert_eq!(p.last_event_id(), Some("1"), "{bad:?}");
    }
}

#[test]
fn invalid_utf8_is_replaced_not_fatal() {
    let mut p = SseParser::new(1 << 20);
    let got = feed_all(&mut p, b"data: a\xffb\n\n");
    assert_eq!(got.len(), 1);
    assert!(got[0].data.contains('\u{fffd}'), "{:?}", got[0].data);
}

#[test]
fn a_line_over_the_cap_is_refused_before_it_ends() {
    let mut p = SseParser::new(100);
    let mut chunk = b"data: ".to_vec();
    chunk.extend(std::iter::repeat_n(b'a', 200));
    assert_eq!(
        p.feed(&chunk),
        Err(SseError::EventTooLarge),
        "no newline yet, and already over the cap"
    );
}

#[test]
fn an_event_over_the_cap_is_refused_across_many_short_lines() {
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
}

#[test]
fn the_cap_is_per_event_not_per_stream() {
    let mut p = SseParser::new(100);
    let mut n = 0;
    for i in 0..500 {
        let frame = format!("id: {i}\ndata: 0123456789012345678901234567890123456789\n\n");
        n += p.feed(frame.as_bytes()).unwrap().len();
    }
    assert_eq!(
        n, 500,
        "500 events of about 55 bytes each pass a 100-byte cap"
    );
}

#[test]
fn only_text_event_stream_is_an_event_stream() {
    assert!(is_event_stream("text/event-stream"));
    assert!(is_event_stream("text/event-stream; charset=utf-8"));
    assert!(is_event_stream("Text/Event-Stream"));
    assert!(!is_event_stream("text/event-streamx"));
    assert!(!is_event_stream("application/json"));
    assert!(!is_event_stream("text/plain"));
    assert!(!is_event_stream("application/x-text/event-stream"));
    assert!(!is_event_stream(""));
}

// ---- history and the rollback target resolver --------------------------------------------------

const CUR: &str = "cafe000000000000000000000000000000000000000000000000000000000000";
const E1S: &str = "c0de111111111111111111111111111111111111111111111111111111111111";
const E1R: &str = "ba5e000000000000000000000000000000000000000000000000000000000000";
const E2: &str = "aaaa222222222222222222222222222222222222222222222222222222222222";
const E3: &str = "aaaa333333333333333333333333333333333333333333333333333333333333";

fn doc() -> String {
    serde_json::json!({
        "route": "docs:rec", "kind": "action", "sha256": CUR, "owner": "alice", "deployedBy": "alice",
        "unknownMember": [1, 2],
        "history": [
            {"sha256": E1R, "sourceSha256": E1S, "sourceMediaType": "text/javascript", "kind": "action", "deployedBy": "alice", "supersededAtUnix": 1700000300u64},
            {"sha256": E2, "kind": "action", "deployedBy": "alice", "supersededAtUnix": 1700000200u64},
            {"sha256": E3, "kind": "action", "supersededAtUnix": 1700000100u64}
        ]
    })
    .to_string()
}

fn hist() -> History {
    History::parse(doc().as_bytes()).unwrap()
}

#[test]
fn parse_reads_the_entries_newest_first() {
    let h = hist();
    assert_eq!(h.entries.len(), 3);
    assert_eq!(
        h.entries[0].display_hash(),
        E1S,
        "a source version shows its source hash"
    );
    assert_eq!(
        h.entries[1].display_hash(),
        E2,
        "a wasm version shows its sha256"
    );
    assert_eq!(h.entries[2].deployed_by, None);
}

#[test]
fn parse_of_a_ring_less_document_has_no_entries() {
    let d =
        serde_json::json!({"route": "docs:rec", "kind": "action", "sha256": CUR, "owner": "alice"})
            .to_string();
    assert!(History::parse(d.as_bytes()).unwrap().entries.is_empty());
}

#[test]
fn parse_refuses_malformed_documents_without_panicking() {
    for bad in [&b"not json"[..], b"[]", b"{}", b"{\"sha256\": 5}", b"null"] {
        assert!(
            matches!(History::parse(bad), Err(HistoryError::Malformed(_))),
            "{}",
            String::from_utf8_lossy(bad)
        );
    }
}

#[test]
fn parse_refuses_a_hash_that_is_not_64_hex_digits() {
    // The hash goes back into a rollback body, so a hostile server cannot make the CLI echo garbage.
    for h in ["zz\u{1b}[31m", "abc", &"g".repeat(64), &"A".repeat(65)] {
        let d = serde_json::json!({"sha256": CUR, "history": [{"sha256": h, "kind": "action", "supersededAtUnix": 1}]}).to_string();
        assert!(
            matches!(
                History::parse(d.as_bytes()),
                Err(HistoryError::Malformed(_))
            ),
            "{h:?}"
        );
    }
}

#[test]
fn a_row_number_picks_the_entry() {
    let h = hist();
    assert_eq!(h.resolve("1").unwrap().sha256, E1R);
    assert_eq!(h.resolve("2").unwrap().sha256, E2);
    assert_eq!(h.resolve("3").unwrap().sha256, E3);
}

#[test]
fn a_row_outside_the_list_is_refused() {
    let h = hist();
    for t in ["0", "4", "999"] {
        assert!(matches!(h.resolve(t), Err(TargetError::OutOfRange)), "{t}");
    }
}

#[test]
fn a_hash_prefix_picks_the_entry() {
    let h = hist();
    assert_eq!(
        h.resolve("c0de").unwrap().sha256,
        E1R,
        "a source entry is found by its source hash"
    );
    assert_eq!(h.resolve("aaaa22").unwrap().sha256, E2);
    assert_eq!(h.resolve("AAAA33").unwrap().sha256, E3, "case-insensitive");
    assert_eq!(h.resolve(E2).unwrap().sha256, E2, "the whole hash");
}

#[test]
fn a_prefix_that_matches_two_is_ambiguous() {
    assert!(matches!(
        hist().resolve("aaaa"),
        Err(TargetError::Ambiguous)
    ));
}

#[test]
fn an_unknown_prefix_is_refused() {
    let h = hist();
    for t in ["zzzz", "dead", "", "a", "ba5e0000"] {
        assert!(matches!(h.resolve(t), Err(TargetError::Unknown)), "{t:?}");
    }
}

#[test]
fn the_current_version_is_never_a_target() {
    let h = hist();
    assert!(matches!(h.resolve("cafe00"), Err(TargetError::Current)));
}

#[test]
fn the_rollback_body_is_the_full_triple_and_nothing_else() {
    let h = hist();
    assert_eq!(
        h.entries[0].rollback_body(),
        serde_json::json!({"sha256": E1R, "sourceSha256": E1S, "sourceMediaType": "text/javascript"})
    );
    assert_eq!(
        h.entries[1].rollback_body(),
        serde_json::json!({"sha256": E2})
    );
}

fn with_media_type(m: &str) -> Vec<u8> {
    serde_json::json!({
        "sha256": CUR,
        "history": [{"sha256": E2, "sourceSha256": E1S, "sourceMediaType": m}]
    })
    .to_string()
    .into_bytes()
}

#[test]
fn a_source_media_type_of_257_characters_is_malformed() {
    let m = "a".repeat(257);
    assert!(matches!(
        History::parse(&with_media_type(&m)),
        Err(HistoryError::Malformed(_))
    ));
}

#[test]
fn a_source_media_type_of_256_characters_comes_back_byte_exact() {
    let m = "a".repeat(256);
    let h = History::parse(&with_media_type(&m)).unwrap();
    let body = h.resolve("1").unwrap().rollback_body();
    assert_eq!(body["sourceMediaType"], m.as_str());
}
