//! The length-prefixed parent-worker frame protocol (`crate::frames`). The layer must be bounded in
//! both directions before it allocates, and an exchange must end at the request deadline whatever the
//! worker or the parent does.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::VecDeque;
use std::io::{self, Cursor, Read, Write};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde_json::json;

use crate::frames::site::{
    decode_checked_request, decode_judge, decode_prepare, encode_checked_request, encode_judge, encode_prepare,
    judge_answer, prepare_answer, read_judge_answer, read_prepare_answer, CoveredScope, HookCaller, HookType,
    JudgeHead, PrepareHead, PrepareVerdict, ScopeKind, Verdict, CHECKED_REQUEST_CAP, MAX_SCOPES, MAX_SCOPE_BYTES,
    SCOPES_HEAD_CAP, SITE_FRAME_CAP, SITE_HEAD_CAP,
};
use crate::frames::{
    answer_query, decode_answer, decode_query, encode_answer, encode_query, read_frame, read_payload, serve_exchange,
    write_frame, Answer, DecodedAnswer, ExchangeError, ExchangeLimits, Frame, FrameError, FrameType, Query,
    QueryBudget, QueryKind, ARTIFACT_QUERY_CAP, PAIRWISE_QUERY_CAP,
};
use crate::http_verb::response::MAX_HEADER_BYTES;
use crate::process_exec::{WORKER_CODE_MAX_BYTES, WORKER_REQUEST_CAP};
use crate::server::listen::MAX_REQUEST_HEAD_BYTES;
use crate::site_checks::{SiteKind, Skip};
use crate::MAX_REQUEST_BODY_BYTES;

const ALL_TYPES: [FrameType; 8] = [
    FrameType::Request,
    FrameType::Query,
    FrameType::Answer,
    FrameType::Reply,
    FrameType::Commit,
    FrameType::CheckedRequest,
    FrameType::Judge,
    FrameType::Prepare,
];

fn cap(n: usize) -> impl Fn(FrameType) -> usize {
    move |_| n
}

fn header(len: u32, ty: u8) -> Vec<u8> {
    let mut v = len.to_be_bytes().to_vec();
    v.push(ty);
    v
}

/// A reader that records how many bytes were asked of it, so a test can prove a refusal came off the
/// header alone.
struct Counting<R> {
    inner: R,
    taken: Arc<Mutex<usize>>,
}
impl<R: Read> Read for Counting<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        *self.taken.lock().unwrap() += n;
        Ok(n)
    }
}

// ---- in-memory pipe: EOF when the writer drops, BrokenPipe when the reader drops ----

#[derive(Default)]
struct PipeState {
    buf: VecDeque<u8>,
    writer_gone: bool,
    reader_gone: bool,
}
type Shared = Arc<(Mutex<PipeState>, Condvar)>;
struct PipeR(Shared);
struct PipeW(Shared);

fn pipe() -> (PipeR, PipeW) {
    let s: Shared = Arc::default();
    (PipeR(s.clone()), PipeW(s))
}
impl Read for PipeR {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let (m, cv) = &*self.0;
        let mut st = m.lock().unwrap();
        while st.buf.is_empty() && !st.writer_gone {
            st = cv.wait(st).unwrap();
        }
        let n = out.len().min(st.buf.len());
        for slot in out.iter_mut().take(n) {
            *slot = st.buf.pop_front().unwrap();
        }
        Ok(n)
    }
}
impl Write for PipeW {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let (m, cv) = &*self.0;
        let mut st = m.lock().unwrap();
        if st.reader_gone {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        st.buf.extend(data);
        cv.notify_all();
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
impl Drop for PipeW {
    fn drop(&mut self) {
        self.0 .0.lock().unwrap().writer_gone = true;
        self.0 .1.notify_all();
    }
}
impl Drop for PipeR {
    fn drop(&mut self) {
        self.0 .0.lock().unwrap().reader_gone = true;
    }
}

fn limits() -> ExchangeLimits {
    ExchangeLimits { reply_cap: 64 * 1024, pairwise_answer_cap: 4 * 1024, artifact_answer_cap: 1024 * 1024 }
}

/// Run `f` on a thread and fail rather than hang if an implementation ignores the deadline.
fn bounded<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(Duration::from_secs(10)).expect("exchange outlived its deadline by seconds")
}

fn ok_answer(q: &Query, tail: Vec<u8>) -> Answer {
    Answer::Ok { id: q.id, fields: json!({"id": q.id, "ok": true}), tail: tail.into() }
}

/// The answer as it travels: `u32 json_len | json | tail`.
fn wire(a: Answer) -> Vec<u8> {
    encode_answer(a, usize::MAX).unwrap().to_vec()
}

// ================= the frame layer =================

fn frame_round_trips_every_type() {
    for ty in ALL_TYPES {
        let mut wire = Vec::new();
        write_frame(&mut wire, ty, b"hello").unwrap();
        // u32 BE length counts the type byte and the payload.
        assert_eq!(&wire[..4], &6u32.to_be_bytes(), "{ty:?}");
        assert_eq!(wire[4], ty.byte());
        let f = read_frame(&mut Cursor::new(wire), cap(1024)).unwrap();
        assert_eq!(f, Frame { ty, payload: b"hello".to_vec() });
    }
}

fn type_bytes_are_the_agreed_wire_values() {
    assert_eq!(ALL_TYPES.map(|t| t.byte()), [0, 1, 2, 3, 4, 7, 8, 9]);
    assert_eq!(FrameType::from_byte(5), Some(FrameType::Forfeit));
    assert_eq!(FrameType::Forfeit.byte(), 5);
    assert_eq!(FrameType::from_byte(6), Some(FrameType::Mark));
    assert_eq!(FrameType::Mark.byte(), 6);
    for t in ALL_TYPES {
        assert_eq!(FrameType::from_byte(t.byte()), Some(t));
    }
    assert_eq!(FrameType::from_byte(10), None);
}

fn empty_payload_round_trips() {
    let mut wire = Vec::new();
    write_frame(&mut wire, FrameType::Reply, b"").unwrap();
    let f = read_frame(&mut Cursor::new(wire), cap(0)).unwrap();
    assert!(f.payload.is_empty());
}

fn a_payload_at_exactly_the_cap_is_read_and_one_over_is_refused() {
    let mut wire = Vec::new();
    write_frame(&mut wire, FrameType::Reply, &[7u8; 100]).unwrap();
    assert_eq!(read_frame(&mut Cursor::new(wire.clone()), cap(100)).unwrap().payload.len(), 100);
    assert!(matches!(read_frame(&mut Cursor::new(wire), cap(99)), Err(FrameError::TooLarge { len: 100, cap: 99, .. })));
}

fn oversize_frame_of_each_type_is_refused_before_allocating() {
    for ty in ALL_TYPES {
        // The header claims ~4 GiB and no body follows. An implementation that allocated or tried to
        // read the body would report truncation or abort; the refusal must be the cap.
        let taken = Arc::new(Mutex::new(0usize));
        let mut r = Counting { inner: Cursor::new(header(u32::MAX, ty.byte())), taken: taken.clone() };
        let err = read_frame(&mut r, cap(4096)).unwrap_err();
        assert!(matches!(err, FrameError::TooLarge { .. }), "{ty:?}: {err:?}");
        assert_eq!(*taken.lock().unwrap(), 5, "{ty:?}: only the 5-byte header may be consumed");
    }
}

fn the_cap_is_chosen_per_frame_type() {
    // Each type is capped on its own: a 100-byte payload passes where the cap allows it and fails where not.
    for ty in ALL_TYPES {
        let mut wire = Vec::new();
        write_frame(&mut wire, ty, &[0u8; 100]).unwrap();
        let only_this = move |t: FrameType| if t == ty { 100 } else { 0 };
        assert!(read_frame(&mut Cursor::new(wire.clone()), only_this).is_ok(), "{ty:?}");
        let all_but_this = move |t: FrameType| if t == ty { 99 } else { 1 << 20 };
        assert!(matches!(read_frame(&mut Cursor::new(wire), all_but_this), Err(FrameError::TooLarge { .. })), "{ty:?}");
    }
}

fn unknown_type_byte_is_an_error() {
    for b in [10u8, 11, 0x7f, 0xff] {
        let mut wire = header(1, b);
        wire.truncate(5);
        let err = read_frame(&mut Cursor::new(wire), cap(1024)).unwrap_err();
        assert!(matches!(err, FrameError::UnknownType(x) if x == b), "{b}: {err:?}");
    }
}

#[test]
fn frame_round_trips_agreed_exactly_cases() {
    crate::tests::test_support::run_cases!(
        frame_round_trips_every_type,
        type_bytes_are_the_agreed_wire_values,
        empty_payload_round_trips,
        a_payload_at_exactly_the_cap_is_read_and_one_over_is_refused,
        oversize_frame_of_each_type_is_refused_before_allocating,
        the_cap_is_chosen_per_frame_type,
        unknown_type_byte_is_an_error,
    );
}

fn truncated_length_is_an_error() {
    for n in 0..4 {
        let wire = header(10, 0)[..n].to_vec();
        assert!(matches!(read_frame(&mut Cursor::new(wire), cap(1024)), Err(FrameError::Io(_))), "{n} length bytes");
    }
}

fn eof_after_the_length_but_before_the_type_or_payload_is_an_error() {
    assert!(matches!(read_frame(&mut Cursor::new(5u32.to_be_bytes().to_vec()), cap(1024)), Err(FrameError::Io(_))));
    let mut wire = Vec::new();
    write_frame(&mut wire, FrameType::Reply, b"0123456789").unwrap();
    wire.truncate(wire.len() - 1);
    assert!(matches!(read_frame(&mut Cursor::new(wire), cap(1024)), Err(FrameError::Io(_))), "payload one byte short");
}

fn a_zero_length_frame_has_no_type_byte_and_is_an_error() {
    assert!(matches!(
        read_frame(&mut Cursor::new(0u32.to_be_bytes().to_vec()), cap(1024)),
        Err(FrameError::Malformed(_))
    ));
}

fn two_frames_back_to_back_read_in_order() {
    let mut wire = Vec::new();
    write_frame(&mut wire, FrameType::Query, b"a").unwrap();
    write_frame(&mut wire, FrameType::Reply, b"bb").unwrap();
    let mut c = Cursor::new(wire);
    assert_eq!(read_frame(&mut c, cap(16)).unwrap().payload, b"a");
    assert_eq!(read_frame(&mut c, cap(16)).unwrap().payload, b"bb");
}

// ---- queries ----

fn query_round_trips_with_its_kind_and_arguments() {
    for kind in [QueryKind::Pairwise, QueryKind::Artifact] {
        let bytes = encode_query(7, kind, &json!({"sha": "ab12", "owner": "alice"})).unwrap();
        let q = decode_query(&bytes).unwrap();
        assert_eq!((q.id, q.kind), (7, kind));
        assert_eq!(q.body["sha"], "ab12");
    }
}

/// The widest artifact question there can be is far inside the query's byte cap.
fn the_longest_artifact_question_fits_in_256_bytes() {
    let body = json!({"sha": "f".repeat(64), "fp": "f".repeat(64), "left_ms": u64::MAX});
    let bytes = encode_query(u64::MAX, QueryKind::Artifact, &body).unwrap();
    assert!(bytes.len() <= 256, "{} bytes", bytes.len());
    assert_eq!(decode_query(&bytes).unwrap().body["left_ms"].as_u64(), Some(u64::MAX));
}

fn query_json_over_4_kib_is_refused_both_ways() {
    let big = json!({"pad": "x".repeat(4096)});
    assert!(matches!(encode_query(1, QueryKind::Artifact, &big), Err(FrameError::TooLarge { .. })), "encode");
    let raw = serde_json::to_vec(&json!({"id": 1, "kind": "artifact", "pad": "x".repeat(4096)})).unwrap();
    assert!(raw.len() > 4096);
    assert!(matches!(decode_query(&raw), Err(FrameError::TooLarge { .. })), "decode");
}

fn query_json_of_exactly_4_kib_is_accepted_and_one_more_byte_is_refused() {
    let padded = |n: usize| json!({"id": 1, "kind": "artifact", "pad": "x".repeat(n)});
    let base = serde_json::to_vec(&padded(0)).unwrap().len();
    let at = serde_json::to_vec(&padded(4096 - base)).unwrap();
    let over = serde_json::to_vec(&padded(4097 - base)).unwrap();
    assert_eq!((at.len(), over.len()), (4096, 4097));
    assert!(decode_query(&at).is_ok(), "decode at the cap");
    assert!(matches!(decode_query(&over), Err(FrameError::TooLarge { .. })), "decode over the cap");
    let body = |n: usize| json!({"pad": "x".repeat(n)});
    assert!(encode_query(1, QueryKind::Artifact, &body(4096 - base)).is_ok(), "encode at the cap");
    assert!(
        matches!(encode_query(1, QueryKind::Artifact, &body(4097 - base)), Err(FrameError::TooLarge { .. })),
        "encode over"
    );
}

#[test]
fn truncated_length_error_before_frame_back_cases() {
    crate::tests::test_support::run_cases!(
        truncated_length_is_an_error,
        eof_after_the_length_but_before_the_type_or_payload_is_an_error,
        a_zero_length_frame_has_no_type_byte_and_is_an_error,
        two_frames_back_to_back_read_in_order,
        query_round_trips_with_its_kind_and_arguments,
        query_json_over_4_kib_is_refused_both_ways,
        the_longest_artifact_question_fits_in_256_bytes,
        query_json_of_exactly_4_kib_is_accepted_and_one_more_byte_is_refused,
    );
}

fn query_of_unknown_kind_is_refused() {
    let raw = serde_json::to_vec(&json!({"id": 1, "kind": "shell"})).unwrap();
    assert!(matches!(decode_query(&raw), Err(FrameError::Malformed(_))));
    assert!(matches!(decode_query(b"not json"), Err(FrameError::Malformed(_))));
    assert!(
        matches!(
            decode_query(&serde_json::to_vec(&json!({"kind": "artifact"})).unwrap()),
            Err(FrameError::Malformed(_))
        ),
        "missing id"
    );
}

// ---- answers ----

fn answer_ok_round_trips_json_and_raw_tail() {
    let a = Answer::Ok { id: 9, fields: json!({"id": 9, "ok": true, "len": 3}), tail: vec![0, 255, 1].into() };
    let bytes = wire(a);
    // u32 BE json_len | json | tail
    let jl = u32::from_be_bytes(bytes[..4].try_into().unwrap()) as usize;
    assert_eq!(bytes.len(), 4 + jl + 3);
    assert_eq!(&bytes[4 + jl..], &[0, 255, 1]);
    match decode_answer(bytes).unwrap() {
        DecodedAnswer::Ok { id, fields, tail } => {
            assert_eq!((id, &tail[..]), (9, &[0u8, 255, 1][..]));
            assert_eq!(fields["len"], 3);
        }
        other => panic!("{other:?}"),
    }
}

fn answer_not_ok_decodes_to_a_code() {
    let bytes = wire(Answer::Err { id: 4, code: "not-deployed".into() });
    match decode_answer(bytes).unwrap() {
        DecodedAnswer::Err { id, code } => assert_eq!((id, code.as_str()), (4, "not-deployed")),
        other => panic!("{other:?}"),
    }
    // A hand-built ok:false with no tail decodes the same.
    let j = serde_json::to_vec(&json!({"id": 4, "ok": false, "code": "quota"})).unwrap();
    let mut raw = (j.len() as u32).to_be_bytes().to_vec();
    raw.extend(j);
    assert!(matches!(decode_answer(raw).unwrap(), DecodedAnswer::Err { code, .. } if code == "quota"));
}

fn answer_with_a_json_length_past_the_payload_is_an_error() {
    let mut raw = 1000u32.to_be_bytes().to_vec();
    raw.extend(b"{}");
    assert!(matches!(decode_answer(raw), Err(FrameError::Malformed(_))));
    assert!(matches!(decode_answer(vec![0, 0]), Err(FrameError::Malformed(_))), "shorter than the length prefix");
    // A length that would overflow when added to the prefix is refused, not wrapped.
    let mut huge = u32::MAX.to_be_bytes().to_vec();
    huge.extend(b"{}");
    assert!(matches!(decode_answer(huge), Err(FrameError::Malformed(_))));
}

fn an_answer_takes_id_and_ok_from_the_variant_not_from_its_fields() {
    let a = Answer::Ok { id: 5, fields: json!({"id": 99, "ok": false, "keep": 1}), tail: Vec::new().into() };
    match decode_answer(wire(a)).unwrap() {
        DecodedAnswer::Ok { id, fields, .. } => assert_eq!((id, fields["keep"].as_u64()), (5, Some(1))),
        other => panic!("{other:?}"),
    }
}

fn answer_fields_that_are_not_an_object_are_an_error_not_dropped() {
    for fields in [json!(null), json!([1]), json!("x"), json!(3)] {
        let a = Answer::Ok { id: 1, fields: fields.clone(), tail: Vec::new().into() };
        assert!(matches!(encode_answer(a, usize::MAX), Err(FrameError::Malformed(_))), "{fields}");
    }
}

fn the_answer_cap_counts_the_whole_encoded_payload() {
    let mk = || Answer::Ok { id: 1, fields: json!({}), tail: vec![0; 100].into() };
    let size = wire(mk()).len();
    assert!(encode_answer(mk(), size).is_ok());
    assert!(matches!(
        encode_answer(mk(), size - 1),
        Err(FrameError::TooLarge { ty: FrameType::Answer, len, cap }) if (len, cap) == (size, size - 1)
    ));
}

#[test]
fn query_of_unknown_round_decodes_json_cases() {
    crate::tests::test_support::run_cases!(
        query_of_unknown_kind_is_refused,
        answer_ok_round_trips_json_and_raw_tail,
        answer_not_ok_decodes_to_a_code,
        answer_with_a_json_length_past_the_payload_is_an_error,
        an_answer_takes_id_and_ok_from_the_variant_not_from_its_fields,
        answer_fields_that_are_not_an_object_are_an_error_not_dropped,
        the_answer_cap_counts_the_whole_encoded_payload,
    );
}

fn an_answer_tail_is_shared_not_copied() {
    let tail: Arc<[u8]> = vec![7u8; 1 << 20].into();
    let a = Answer::Ok { id: 1, fields: json!({}), tail: tail.clone() };
    let enc = encode_answer(a, usize::MAX).unwrap();
    assert_eq!(Arc::strong_count(&tail), 2, "the encoded answer holds the caller's allocation");
    drop(enc);
    assert_eq!(Arc::strong_count(&tail), 1);
}

fn decode_answer_leaves_the_tail_in_the_buffer_it_arrived_in() {
    let tail = vec![9u8; 4096];
    let raw = wire(Answer::Ok { id: 1, fields: json!({}), tail: tail.clone().into() });
    let arrived = raw.as_ptr_range();
    match decode_answer(raw).unwrap() {
        DecodedAnswer::Ok { tail: got, .. } => {
            assert_eq!(&got[..], &tail[..]);
            // The end of the tail is the end of the buffer: a tail moved to the front would end earlier.
            assert_eq!(got.as_ptr_range().end, arrived.end, "the tail was moved or copied");
            assert_eq!(got.into_vec(), tail, "taken as a vector it is the same bytes");
        }
        other => panic!("{other:?}"),
    }
}

// ---- the per-kind count ----

fn the_per_kind_caps_are_the_agreed_numbers() {
    assert_eq!((PAIRWISE_QUERY_CAP, ARTIFACT_QUERY_CAP), (256, 256));
}

fn the_artifact_cap_covers_the_deepest_legal_call_tree() {
    // The compose bounds are MAX_DEPTH = 8 and MAX_FANOUT = 16 (wasm_exec.rs, private there), and each
    // of the two runners asks too. In-process has no such cap, so a lower one would break parity.
    const { assert!(ARTIFACT_QUERY_CAP >= 8 * 16 + 2) };
}

fn query_budget_counts_every_query_not_distinct_ones() {
    let mut b = QueryBudget::new();
    for i in 0..PAIRWISE_QUERY_CAP {
        b.charge(QueryKind::Pairwise).unwrap_or_else(|e| panic!("query {i}: {e:?}"));
    }
    // The same (identical) query again is still counted.
    assert!(matches!(b.charge(QueryKind::Pairwise), Err(FrameError::Budget(QueryKind::Pairwise))), "257th pairwise");
}

fn query_budget_artifact_cap_is_enforced_and_kinds_are_counted_separately() {
    let mut b = QueryBudget::new();
    for _ in 0..ARTIFACT_QUERY_CAP {
        b.charge(QueryKind::Artifact).unwrap();
    }
    assert!(matches!(b.charge(QueryKind::Artifact), Err(FrameError::Budget(QueryKind::Artifact))));
    assert!(b.charge(QueryKind::Pairwise).is_ok(), "an exhausted artifact budget leaves pairwise alone");
}

#[test]
fn an_answer_tail_leaves_kind_covers_cases() {
    crate::tests::test_support::run_cases!(
        an_answer_tail_is_shared_not_copied,
        decode_answer_leaves_the_tail_in_the_buffer_it_arrived_in,
        the_per_kind_caps_are_the_agreed_numbers,
        the_artifact_cap_covers_the_deepest_legal_call_tree,
        query_budget_counts_every_query_not_distinct_ones,
        query_budget_artifact_cap_is_enforced_and_kinds_are_counted_separately,
    );
}

// ================= the exchange driver =================

fn a_reply_as_the_only_frame_is_returned() {
    let (r, mut w) = pipe();
    let (_stdin_r, stdin_w) = pipe();
    write_frame(&mut w, FrameType::Reply, b"the-reply").unwrap();
    let out = bounded(move || {
        serve_exchange(r, stdin_w, ExchangeDeadline::from(Instant::now() + Duration::from_secs(5)), &limits(), |_| {
            panic!("no query sent")
        })
    });
    assert_eq!(out.unwrap(), b"the-reply");
}

fn queries_are_answered_in_order_then_the_reply_ends_the_exchange() {
    let (r, mut w) = pipe();
    let (mut stdin_r, stdin_w) = pipe();
    let worker = std::thread::spawn(move || {
        for id in 1..=2u64 {
            write_frame(
                &mut w,
                FrameType::Query,
                &encode_query(id, QueryKind::Artifact, &json!({"sha": "s"})).unwrap(),
            )
            .unwrap();
            let f = read_frame(&mut stdin_r, cap(1 << 20)).unwrap();
            assert_eq!(f.ty, FrameType::Answer);
            match decode_answer(f.payload).unwrap() {
                DecodedAnswer::Ok { id: got, tail, .. } => assert_eq!((got, &tail[..]), (id, &[id as u8; 3][..])),
                other => panic!("{other:?}"),
            }
        }
        write_frame(&mut w, FrameType::Reply, b"done").unwrap();
    });
    let seen = Arc::new(Mutex::new(Vec::new()));
    let s2 = seen.clone();
    let out = bounded(move || {
        serve_exchange(
            r,
            stdin_w,
            ExchangeDeadline::from(Instant::now() + Duration::from_secs(5)),
            &limits(),
            move |q: Query| {
                s2.lock().unwrap().push((q.id, q.kind));
                ok_answer(&q, vec![q.id as u8; 3])
            },
        )
    });
    worker.join().unwrap();
    assert_eq!(out.unwrap(), b"done");
    assert_eq!(*seen.lock().unwrap(), vec![(1, QueryKind::Artifact), (2, QueryKind::Artifact)]);
}

fn a_worker_that_queries_then_stalls_ends_at_the_deadline() {
    let (r, mut w) = pipe();
    let (_stdin_r, stdin_w) = pipe();
    write_frame(&mut w, FrameType::Query, &encode_query(1, QueryKind::Artifact, &json!({})).unwrap()).unwrap();
    let t0 = Instant::now();
    let deadline = t0 + Duration::from_millis(400);
    // `w` stays open and silent: the worker is alive but never sends its reply.
    let out = bounded(move || {
        let res = serve_exchange(r, stdin_w, ExchangeDeadline::from(deadline), &limits(), |q| ok_answer(&q, vec![]));
        drop(w);
        res
    });
    assert!(matches!(out, Err(ExchangeError::Deadline)), "{out:?}");
    assert!(t0.elapsed() < Duration::from_secs(5), "returned at the deadline, not at some later event");
}

fn a_query_arriving_after_the_deadline_is_not_answered() {
    let (r, mut w) = pipe();
    let (_stdin_r, stdin_w) = pipe();
    let deadline = Instant::now() + Duration::from_millis(150);
    let late = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        let _ = write_frame(&mut w, FrameType::Query, &encode_query(1, QueryKind::Artifact, &json!({})).unwrap());
        w
    });
    let calls = Arc::new(Mutex::new(0));
    let c2 = calls.clone();
    let out = bounded(move || {
        serve_exchange(r, stdin_w, ExchangeDeadline::from(deadline), &limits(), move |q| {
            *c2.lock().unwrap() += 1;
            ok_answer(&q, vec![])
        })
    });
    let _w = late.join().unwrap();
    assert!(matches!(out, Err(ExchangeError::Deadline)), "{out:?}");
    assert_eq!(*calls.lock().unwrap(), 0, "a late query must not reach the answerer (it could start a compile)");
}

fn a_query_decoded_after_the_deadline_is_charged_but_never_reaches_the_answerer() {
    // `serve_exchange` cannot make this timing deterministic, so the step it runs per query is driven
    // directly: the deadline check sits after decode and charge and before the answerer.
    let raw = encode_query(1, QueryKind::Artifact, &json!({})).unwrap();
    let past = Instant::now() - Duration::from_millis(1);
    let mut budget = QueryBudget::new();
    let out = answer_query(&raw, &mut budget, past, &limits(), &mut |_| panic!("answered after the deadline"));
    assert!(matches!(out, Err(ExchangeError::Deadline)), "{out:?}");
    for _ in 1..ARTIFACT_QUERY_CAP {
        budget.charge(QueryKind::Artifact).unwrap();
    }
    assert!(matches!(budget.charge(QueryKind::Artifact), Err(FrameError::Budget(_))), "the late query was charged");
    // A malformed or over-count query is reported as such even when the deadline has also passed.
    let out = answer_query(b"not json", &mut QueryBudget::new(), past, &limits(), &mut |_| panic!());
    assert!(matches!(out, Err(ExchangeError::Frame(FrameError::Malformed(_)))), "{out:?}");
    let out = answer_query(&raw, &mut budget, past, &limits(), &mut |_| panic!());
    assert!(matches!(out, Err(ExchangeError::Frame(FrameError::Budget(QueryKind::Artifact)))), "{out:?}");
}

fn a_deadline_already_past_ends_the_exchange_without_answering() {
    let (r, mut w) = pipe();
    let (_stdin_r, stdin_w) = pipe();
    write_frame(&mut w, FrameType::Query, &encode_query(1, QueryKind::Artifact, &json!({})).unwrap()).unwrap();
    let past = Instant::now() - Duration::from_millis(1);
    let out = bounded(move || {
        let res = serve_exchange(r, stdin_w, ExchangeDeadline::from(past), &limits(), |_| {
            panic!("answered after the deadline")
        });
        drop(w);
        res
    });
    assert!(matches!(out, Err(ExchangeError::Deadline)), "{out:?}");
}

#[test]
fn a_reply_frame_answered_queries_arriving_cases() {
    crate::tests::test_support::run_cases!(
        a_reply_as_the_only_frame_is_returned,
        queries_are_answered_in_order_then_the_reply_ends_the_exchange,
        a_worker_that_queries_then_stalls_ends_at_the_deadline,
        a_query_arriving_after_the_deadline_is_not_answered,
        a_query_decoded_after_the_deadline_is_charged_but_never_reaches_the_answerer,
        a_deadline_already_past_ends_the_exchange_without_answering,
    );
}

fn an_answer_finished_after_the_deadline_is_not_written() {
    let (r, mut w) = pipe();
    let (mut stdin_r, stdin_w) = pipe();
    write_frame(&mut w, FrameType::Query, &encode_query(1, QueryKind::Artifact, &json!({})).unwrap()).unwrap();
    let deadline = Instant::now() + Duration::from_millis(100);
    let out = bounded(move || {
        let res = serve_exchange(r, stdin_w, ExchangeDeadline::from(deadline), &limits(), |q| {
            std::thread::sleep(Duration::from_millis(300));
            ok_answer(&q, vec![1; 16])
        });
        // Let a writer that was wrongly started finish before the pipe closes.
        std::thread::sleep(Duration::from_millis(100));
        drop(w);
        res
    });
    assert!(matches!(out, Err(ExchangeError::Deadline)), "{out:?}");
    let mut got = Vec::new();
    stdin_r.read_to_end(&mut got).unwrap();
    assert!(got.is_empty(), "an answer finished after the deadline reached the worker");
}

fn a_worker_that_dies_without_a_reply_is_an_error_not_an_empty_reply() {
    let (r, mut w) = pipe();
    let (_stdin_r, stdin_w) = pipe();
    write_frame(&mut w, FrameType::Query, &encode_query(1, QueryKind::Artifact, &json!({})).unwrap()).unwrap();
    drop(w);
    let out = bounded(move || {
        serve_exchange(r, stdin_w, ExchangeDeadline::from(Instant::now() + Duration::from_secs(5)), &limits(), |q| {
            ok_answer(&q, vec![])
        })
    });
    assert!(
        matches!(out, Err(ExchangeError::Frame(FrameError::Io(ref e))) if e.kind() == io::ErrorKind::UnexpectedEof),
        "{out:?}"
    );
}

fn a_parent_that_dies_mid_query_leaves_the_worker_with_an_error() {
    // The worker side of the channel: it sent a query and waits for the answer on stdin. The parent
    // vanishing must surface as an error from read_frame, never a hang or a fabricated frame.
    let (mut stdin_r, stdin_w) = pipe();
    let worker = std::thread::spawn(move || read_frame(&mut stdin_r, cap(1 << 20)));
    drop(stdin_w);
    assert!(bounded(move || worker.join().unwrap()).is_err());
}

fn a_parent_that_dies_halfway_through_an_answer_leaves_the_worker_with_an_error() {
    let (mut stdin_r, mut stdin_w) = pipe();
    let mut full = Vec::new();
    write_frame(&mut full, FrameType::Answer, &wire(Answer::Ok { id: 1, fields: json!({}), tail: vec![1; 64].into() }))
        .unwrap();
    stdin_w.write_all(&full[..full.len() / 2]).unwrap();
    drop(stdin_w);
    assert!(read_frame(&mut stdin_r, cap(1 << 20)).is_err());
}

fn a_worker_that_stops_reading_answers_is_an_error_not_a_panic() {
    let (r, mut w) = pipe();
    let (stdin_r, stdin_w) = pipe();
    drop(stdin_r);
    write_frame(&mut w, FrameType::Query, &encode_query(1, QueryKind::Artifact, &json!({})).unwrap()).unwrap();
    let out = bounded(move || {
        let res = serve_exchange(
            r,
            stdin_w,
            ExchangeDeadline::from(Instant::now() + Duration::from_secs(5)),
            &limits(),
            |q| ok_answer(&q, vec![1]),
        );
        drop(w);
        res
    });
    assert!(matches!(out, Err(ExchangeError::Frame(FrameError::Io(_)))), "{out:?}");
}

fn a_query_of_an_unknown_kind_is_refused_and_never_reaches_the_answerer() {
    let (r, mut w) = pipe();
    let (_stdin_r, stdin_w) = pipe();
    let raw = serde_json::to_vec(&json!({"id": 1, "kind": "shell", "cmd": "id"})).unwrap();
    write_frame(&mut w, FrameType::Query, &raw).unwrap();
    let out = bounded(move || {
        let res = serve_exchange(
            r,
            stdin_w,
            ExchangeDeadline::from(Instant::now() + Duration::from_secs(5)),
            &limits(),
            |_| panic!("an unknown kind reached the answerer"),
        );
        drop(w);
        res
    });
    assert!(matches!(out, Err(ExchangeError::Frame(FrameError::Malformed(_)))), "{out:?}");
}

#[test]
fn an_answer_finished_dies_query_halfway_cases() {
    crate::tests::test_support::run_cases!(
        an_answer_finished_after_the_deadline_is_not_written,
        a_worker_that_dies_without_a_reply_is_an_error_not_an_empty_reply,
        a_parent_that_dies_mid_query_leaves_the_worker_with_an_error,
        a_parent_that_dies_halfway_through_an_answer_leaves_the_worker_with_an_error,
        a_worker_that_stops_reading_answers_is_an_error_not_a_panic,
        a_query_of_an_unknown_kind_is_refused_and_never_reaches_the_answerer,
    );
}

fn an_unknown_frame_type_from_the_worker_ends_the_exchange() {
    let (r, mut w) = pipe();
    let (_stdin_r, stdin_w) = pipe();
    w.write_all(&header(1, 10)).unwrap();
    let out = bounded(move || {
        let res = serve_exchange(
            r,
            stdin_w,
            ExchangeDeadline::from(Instant::now() + Duration::from_secs(5)),
            &limits(),
            |_| panic!(),
        );
        drop(w);
        res
    });
    assert!(matches!(out, Err(ExchangeError::Frame(FrameError::UnknownType(10)))), "{out:?}");
}

fn a_worker_may_not_send_a_request_or_answer_frame_to_the_parent() {
    // Only query and reply travel worker to parent; anything else is a protocol violation.
    let parent_only = [FrameType::Request, FrameType::Answer, FrameType::CheckedRequest];
    for ty in parent_only.into_iter().chain([FrameType::Judge, FrameType::Prepare]) {
        let (r, mut w) = pipe();
        let (_stdin_r, stdin_w) = pipe();
        write_frame(&mut w, ty, b"{}").unwrap();
        let out = bounded(move || {
            let res = serve_exchange(
                r,
                stdin_w,
                ExchangeDeadline::from(Instant::now() + Duration::from_secs(5)),
                &limits(),
                |_| panic!(),
            );
            drop(w);
            res
        });
        // The header cap for these types is 0, so a payload is refused before it is read.
        assert!(
            matches!(out, Err(ExchangeError::Frame(FrameError::TooLarge { ty: t, .. })) if t == ty),
            "{ty:?}: {out:?}"
        );
    }
}

fn an_empty_parent_only_frame_from_the_worker_is_a_violation() {
    // An empty payload passes the header cap of 0, so only the type check can refuse it.
    let parent_only = [FrameType::Request, FrameType::Answer, FrameType::CheckedRequest];
    for ty in parent_only.into_iter().chain([FrameType::Judge, FrameType::Prepare]) {
        let (r, mut w) = pipe();
        let (_stdin_r, stdin_w) = pipe();
        write_frame(&mut w, ty, b"").unwrap();
        let out = bounded(move || {
            let res = serve_exchange(
                r,
                stdin_w,
                ExchangeDeadline::from(Instant::now() + Duration::from_secs(5)),
                &limits(),
                |_| panic!(),
            );
            drop(w);
            res
        });
        assert!(matches!(out, Err(ExchangeError::Violation(_))), "{ty:?}: {out:?}");
    }
}

fn an_oversize_query_or_reply_from_the_worker_is_refused_without_reading_the_body() {
    let (r, mut w) = pipe();
    let (_stdin_r, stdin_w) = pipe();
    w.write_all(&header(5000, FrameType::Query.byte())).unwrap(); // > 4 KiB, no body
    let out = bounded(move || {
        let res = serve_exchange(
            r,
            stdin_w,
            ExchangeDeadline::from(Instant::now() + Duration::from_secs(5)),
            &limits(),
            |_| panic!(),
        );
        drop(w);
        res
    });
    assert!(
        matches!(out, Err(ExchangeError::Frame(FrameError::TooLarge { ty: FrameType::Query, cap: 4096, .. }))),
        "{out:?}"
    );

    let (r, mut w) = pipe();
    let (_stdin_r, stdin_w) = pipe();
    w.write_all(&header(64 * 1024 + 2, FrameType::Reply.byte())).unwrap();
    let out = bounded(move || {
        let res = serve_exchange(
            r,
            stdin_w,
            ExchangeDeadline::from(Instant::now() + Duration::from_secs(5)),
            &limits(),
            |_| panic!(),
        );
        drop(w);
        res
    });
    assert!(matches!(out, Err(ExchangeError::Frame(FrameError::TooLarge { ty: FrameType::Reply, .. }))), "{out:?}");
}

fn an_answer_over_the_artifact_cap_is_never_delivered() {
    let (r, mut w) = pipe();
    let (mut stdin_r, stdin_w) = pipe();
    let mut lim = limits();
    lim.artifact_answer_cap = 1024;
    write_frame(&mut w, FrameType::Query, &encode_query(1, QueryKind::Artifact, &json!({})).unwrap()).unwrap();
    let out = bounded(move || {
        let res =
            serve_exchange(r, stdin_w, ExchangeDeadline::from(Instant::now() + Duration::from_secs(5)), &lim, |q| {
                ok_answer(&q, vec![0u8; 4096])
            });
        drop(w);
        res
    });
    assert!(matches!(out, Err(ExchangeError::BadAnswer(_))), "{out:?}");
    // The worker end sees either nothing or a bounded frame, never the 4 KiB tail.
    let mut got = Vec::new();
    stdin_r.read_to_end(&mut got).unwrap();
    assert!(got.len() < 4096, "oversize artifact bytes reached the worker pipe: {}", got.len());
}

fn the_query_past_the_artifact_count_ends_the_exchange_and_is_not_answered() {
    let (r, mut w) = pipe();
    let (_stdin_r, stdin_w) = pipe();
    let feeder = std::thread::spawn(move || {
        // Identical queries on purpose: the cap counts every one.
        for _ in 0..(ARTIFACT_QUERY_CAP + 1) {
            let q = encode_query(1, QueryKind::Artifact, &json!({"sha": "same"})).unwrap();
            if write_frame(&mut w, FrameType::Query, &q).is_err() {
                break;
            }
        }
        w
    });
    let calls = Arc::new(Mutex::new(0usize));
    let c2 = calls.clone();
    let out = bounded(move || {
        serve_exchange(
            r,
            stdin_w,
            ExchangeDeadline::from(Instant::now() + Duration::from_secs(5)),
            &limits(),
            move |q| {
                *c2.lock().unwrap() += 1;
                ok_answer(&q, vec![])
            },
        )
    });
    let _w = feeder.join().unwrap();
    assert!(matches!(out, Err(ExchangeError::Frame(FrameError::Budget(QueryKind::Artifact)))), "{out:?}");
    assert_eq!(*calls.lock().unwrap(), ARTIFACT_QUERY_CAP, "every counted query answered, the next refused");
}

#[test]
fn an_unknown_frame_send_parent_query_cases() {
    crate::tests::test_support::run_cases!(
        an_unknown_frame_type_from_the_worker_ends_the_exchange,
        a_worker_may_not_send_a_request_or_answer_frame_to_the_parent,
        an_empty_parent_only_frame_from_the_worker_is_a_violation,
        an_oversize_query_or_reply_from_the_worker_is_refused_without_reading_the_body,
        an_answer_over_the_artifact_cap_is_never_delivered,
        the_query_past_the_artifact_count_ends_the_exchange_and_is_not_answered,
    );
}

fn an_ok_false_answer_is_forwarded_so_the_worker_can_trap_the_asking_frame() {
    let (r, mut w) = pipe();
    let (mut stdin_r, stdin_w) = pipe();
    let worker = std::thread::spawn(move || {
        write_frame(&mut w, FrameType::Query, &encode_query(3, QueryKind::Artifact, &json!({})).unwrap()).unwrap();
        let f = read_frame(&mut stdin_r, cap(1 << 20)).unwrap();
        let a = decode_answer(f.payload).unwrap();
        write_frame(&mut w, FrameType::Reply, b"after-refusal").unwrap();
        a
    });
    let out = bounded(move || {
        serve_exchange(r, stdin_w, ExchangeDeadline::from(Instant::now() + Duration::from_secs(5)), &limits(), |q| {
            Answer::Err { id: q.id, code: "not-deployed".into() }
        })
    });
    assert!(matches!(worker.join().unwrap(), DecodedAnswer::Err { id: 3, code } if code == "not-deployed"));
    assert_eq!(out.unwrap(), b"after-refusal");
}

// ---- answer limits ----

fn an_answer_is_checked_against_the_cap_by_its_encoded_size() {
    let enc_len = wire(Answer::Ok { id: 1, fields: json!({}), tail: vec![0; 100].into() }).len();
    for (cap, want_ok) in [(enc_len, true), (enc_len - 1, false)] {
        let (r, mut w) = pipe();
        let (mut stdin_r, stdin_w) = pipe();
        let mut lim = limits();
        lim.artifact_answer_cap = cap;
        let worker = std::thread::spawn(move || {
            write_frame(&mut w, FrameType::Query, &encode_query(1, QueryKind::Artifact, &json!({})).unwrap()).unwrap();
            // The worker applies the same cap to its own read.
            if read_frame(&mut stdin_r, |_| cap).is_ok() {
                write_frame(&mut w, FrameType::Reply, b"r").unwrap();
            }
            w
        });
        let out = bounded(move || {
            serve_exchange(r, stdin_w, ExchangeDeadline::from(Instant::now() + Duration::from_secs(5)), &lim, |q| {
                ok_answer(&q, vec![0; 100])
            })
        });
        let _w = worker.join().unwrap();
        if want_ok {
            assert_eq!(out.unwrap(), b"r", "cap {cap}");
        } else {
            assert!(matches!(out, Err(ExchangeError::BadAnswer(_))), "cap {cap}: {out:?}");
        }
    }
}

fn each_kinds_answer_cap_is_its_own() {
    let (r, mut w) = pipe();
    let (_stdin_r, stdin_w) = pipe();
    let mut lim = limits();
    lim.pairwise_answer_cap = 16;
    lim.artifact_answer_cap = 1 << 20;
    write_frame(&mut w, FrameType::Query, &encode_query(1, QueryKind::Pairwise, &json!({})).unwrap()).unwrap();
    let out = bounded(move || {
        let res =
            serve_exchange(r, stdin_w, ExchangeDeadline::from(Instant::now() + Duration::from_secs(5)), &lim, |q| {
                ok_answer(&q, vec![0; 64])
            });
        drop(w);
        res
    });
    assert!(matches!(out, Err(ExchangeError::BadAnswer(_))), "{out:?}");
}

fn an_answer_for_a_different_id_is_refused_and_not_sent() {
    let (r, mut w) = pipe();
    let (mut stdin_r, stdin_w) = pipe();
    write_frame(&mut w, FrameType::Query, &encode_query(7, QueryKind::Artifact, &json!({})).unwrap()).unwrap();
    let out = bounded(move || {
        let res = serve_exchange(
            r,
            stdin_w,
            ExchangeDeadline::from(Instant::now() + Duration::from_secs(5)),
            &limits(),
            |q| Answer::Ok { id: q.id + 1, fields: json!({}), tail: Vec::new().into() },
        );
        drop(w);
        res
    });
    assert!(matches!(out, Err(ExchangeError::BadAnswer(why)) if why.contains("id")), "{out:?}");
    let mut got = Vec::new();
    stdin_r.read_to_end(&mut got).unwrap();
    assert!(got.is_empty(), "a mismatched answer reached the worker");
}

fn an_answer_whose_fields_are_not_an_object_is_refused_and_not_sent() {
    let (r, mut w) = pipe();
    let (mut stdin_r, stdin_w) = pipe();
    write_frame(&mut w, FrameType::Query, &encode_query(1, QueryKind::Artifact, &json!({})).unwrap()).unwrap();
    let out = bounded(move || {
        let res = serve_exchange(
            r,
            stdin_w,
            ExchangeDeadline::from(Instant::now() + Duration::from_secs(5)),
            &limits(),
            |q| Answer::Ok { id: q.id, fields: json!([1, 2]), tail: Vec::new().into() },
        );
        drop(w);
        res
    });
    assert!(matches!(out, Err(ExchangeError::BadAnswer(_))), "{out:?}");
    let mut got = Vec::new();
    stdin_r.read_to_end(&mut got).unwrap();
    assert!(got.is_empty());
}

// ---- stalls and bounds on real kernel pipes ----

fn a_worker_that_stops_reading_stdin_while_holding_it_open_ends_at_the_deadline() {
    // A kernel pipe holds 64 KiB, so a 1 MiB answer blocks the write for good: the exchange must end
    // at the deadline, not when the write does.
    let (out_r, mut out_w) = std::io::pipe().unwrap();
    let (in_r, in_w) = std::io::pipe().unwrap();
    write_frame(&mut out_w, FrameType::Query, &encode_query(1, QueryKind::Artifact, &json!({})).unwrap()).unwrap();
    let mut lim = limits();
    lim.artifact_answer_cap = 4 << 20;
    let t0 = Instant::now();
    let deadline = t0 + Duration::from_millis(400);
    let out = bounded(move || {
        let res =
            serve_exchange(out_r, in_w, ExchangeDeadline::from(deadline), &lim, |q| ok_answer(&q, vec![7u8; 1 << 20]));
        // Both ends stay open past the return, as a live worker's would.
        (res, out_w, in_r, t0.elapsed())
    });
    assert!(matches!(out.0, Err(ExchangeError::Deadline)), "{:?}", out.0);
    assert!(out.3 >= Duration::from_millis(350), "returned before the deadline: {:?}", out.3);
    assert!(out.3 < Duration::from_secs(3), "returned long after the deadline: {:?}", out.3);
}

#[test]
fn an_ok_false_checked_answer_different_cases() {
    crate::tests::test_support::run_cases!(
        an_ok_false_answer_is_forwarded_so_the_worker_can_trap_the_asking_frame,
        an_answer_is_checked_against_the_cap_by_its_encoded_size,
        each_kinds_answer_cap_is_its_own,
        an_answer_for_a_different_id_is_refused_and_not_sent,
        an_answer_whose_fields_are_not_an_object_is_refused_and_not_sent,
        a_worker_that_stops_reading_stdin_while_holding_it_open_ends_at_the_deadline,
    );
}

fn the_reader_runs_a_bounded_number_of_frames_ahead() {
    let (r, mut w) = pipe();
    let (_stdin_r, stdin_w) = pipe();
    let mut one = Vec::new();
    write_frame(&mut one, FrameType::Query, &encode_query(1, QueryKind::Artifact, &json!({})).unwrap()).unwrap();
    for _ in 0..10 {
        w.write_all(&one).unwrap();
    }
    write_frame(&mut w, FrameType::Reply, b"{}").unwrap();
    let taken = Arc::new(Mutex::new(0usize));
    let reader = Counting { inner: r, taken: taken.clone() };
    let t2 = taken.clone();
    let seen = Arc::new(Mutex::new(None));
    let s2 = seen.clone();
    let out = bounded(move || {
        let res = serve_exchange(
            reader,
            stdin_w,
            ExchangeDeadline::from(Instant::now() + Duration::from_secs(5)),
            &limits(),
            move |q| {
                if s2.lock().unwrap().is_none() {
                    // While the first answer is pending, let the reader run as far ahead as it can.
                    std::thread::sleep(Duration::from_millis(300));
                    *s2.lock().unwrap() = Some(*t2.lock().unwrap());
                }
                ok_answer(&q, vec![])
            },
        );
        drop(w);
        res
    });
    assert!(out.is_ok(), "{out:?}");
    let consumed = (*seen.lock().unwrap()).expect("the first query was answered");
    // The frame being answered, one in the channel, one blocked in `send`.
    assert!(consumed <= 3 * one.len(), "read ahead {} frames", consumed / one.len());
}

/// Records the largest buffer it is asked to fill.
struct WidestRead<R> {
    inner: R,
    widest: Arc<Mutex<usize>>,
}
impl<R: Read> Read for WidestRead<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut w = self.widest.lock().unwrap();
        *w = (*w).max(buf.len());
        drop(w);
        self.inner.read(buf)
    }
}

fn a_frame_claiming_more_than_it_sends_costs_a_bounded_buffer() {
    // Within the cap, but only 10 bytes follow: the buffer offered to the reader must not be the claim.
    let mut wire = header(1 << 20, FrameType::Reply.byte());
    wire.extend([0u8; 10]);
    let widest = Arc::new(Mutex::new(0usize));
    let mut r = WidestRead { inner: Cursor::new(wire), widest: widest.clone() };
    let err = read_frame(&mut r, cap(2 << 20)).unwrap_err();
    assert!(matches!(&err, FrameError::Io(e) if e.kind() == io::ErrorKind::UnexpectedEof), "{err:?}");
    assert!(*widest.lock().unwrap() <= 64 * 1024, "asked to fill {} bytes", widest.lock().unwrap());
}

fn a_frame_from_the_worker_is_never_given_more_room_than_has_arrived() {
    // Every type a worker may send: the room offered to a read is at most what already came, or one chunk.
    struct Watch {
        inner: Cursor<Vec<u8>>,
        over: Option<(usize, usize)>,
    }
    impl Read for Watch {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let came = (self.inner.position() as usize).saturating_sub(5);
            if buf.len() > came.max(64 * 1024) {
                self.over = Some((buf.len(), came));
            }
            self.inner.read(buf)
        }
    }
    let body = vec![3u8; 1 << 20];
    for ty in ALL_TYPES.into_iter().filter(|t| *t != FrameType::Answer) {
        let mut wire = Vec::new();
        write_frame(&mut wire, ty, &body).unwrap();
        let mut r = Watch { inner: Cursor::new(wire), over: None };
        assert_eq!(read_frame(&mut r, cap(1 << 20)).unwrap().payload, body, "{ty:?}");
        assert_eq!(r.over, None, "{ty:?}: (offered, arrived)");
    }
}

fn a_claimed_length_reserves_no_memory_for_what_never_arrives() {
    let worker = [FrameType::Forfeit, FrameType::Mark];
    for ty in ALL_TYPES.into_iter().chain(worker).filter(|t| *t != FrameType::Answer) {
        for sent in [0, 10, 64 * 1024, 200 * 1024] {
            let mut got = Vec::new();
            let err = read_payload(&mut Cursor::new(vec![1u8; sent]), ty, 64 << 20, &mut got).unwrap_err();
            assert!(matches!(&err, FrameError::Io(e) if e.kind() == io::ErrorKind::UnexpectedEof), "{err:?}");
            let most = (2 * sent).max(64 * 1024);
            assert!(got.capacity() <= most, "{ty:?}: {sent} bytes came, {} reserved", got.capacity());
        }
    }
}

fn an_answer_is_read_into_one_buffer_of_its_own_size() {
    // Only the server writes an answer, so its length, once under the cap, is the buffer's size: no regrowth.
    let body = vec![5u8; (1 << 20) + 17];
    let mut wire = Vec::new();
    write_frame(&mut wire, FrameType::Answer, &body).unwrap();
    let widest = Arc::new(Mutex::new(0usize));
    let mut r = WidestRead { inner: Cursor::new(wire.clone()), widest: widest.clone() };
    let f = read_frame(&mut r, cap(2 << 20)).unwrap();
    assert_eq!(f.payload.capacity(), body.len());
    // Reads wider than one chunk: the buffer was not grown chunk by chunk.
    assert!(*widest.lock().unwrap() > 64 * 1024, "widest read: {}", widest.lock().unwrap());
    assert_eq!(f.payload, body);
    // Over the cap it is refused from the header, and cut short it is an end of file, as for any type.
    assert!(matches!(read_frame(&mut Cursor::new(wire.clone()), cap(1 << 20)), Err(FrameError::TooLarge { .. })));
    wire.pop();
    let err = read_frame(&mut Cursor::new(wire), cap(2 << 20)).unwrap_err();
    assert!(matches!(&err, FrameError::Io(e) if e.kind() == io::ErrorKind::UnexpectedEof), "{err:?}");
}

fn an_interrupted_read_is_retried_and_the_frame_still_arrives() {
    struct InterruptOnce {
        inner: Cursor<Vec<u8>>,
        // Fires on the first read of the payload (after the 4-byte length and the type byte).
        fired: bool,
    }
    impl Read for InterruptOnce {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if !self.fired && self.inner.position() >= 5 {
                self.fired = true;
                return Err(io::ErrorKind::Interrupted.into());
            }
            self.inner.read(buf)
        }
    }
    let mut wire = Vec::new();
    write_frame(&mut wire, FrameType::Reply, b"hello").unwrap();
    let mut r = InterruptOnce { inner: Cursor::new(wire), fired: false };
    let f = read_frame(&mut r, cap(1 << 20)).unwrap();
    assert!(r.fired, "the interrupt was never offered");
    assert_eq!(f.payload, b"hello");
}

fn a_large_frame_arrives_whole_through_small_reads() {
    struct Dribble(Cursor<Vec<u8>>);
    impl Read for Dribble {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = buf.len().min(1000);
            self.0.read(&mut buf[..n])
        }
    }
    let body: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    let mut wire = Vec::new();
    write_frame(&mut wire, FrameType::Reply, &body).unwrap();
    let f = read_frame(&mut Dribble(Cursor::new(wire)), cap(1 << 20)).unwrap();
    assert_eq!(f.payload, body);
}

// ================= the wiring with no query kind enabled =================

/// The caps the worker wiring sets until a kind is enabled: nothing a worker asks can be answered.
fn closed_limits() -> ExchangeLimits {
    ExchangeLimits { reply_cap: 64 * 1024, pairwise_answer_cap: 0, artifact_answer_cap: 0 }
}

fn a_worker_that_stalls_before_replying_ends_at_the_deadline() {
    let (r, w) = pipe();
    let (_stdin_r, stdin_w) = pipe();
    let t0 = Instant::now();
    let deadline = t0 + Duration::from_millis(300);
    // `w` stays open and silent: the worker is alive but sends neither a query nor a reply.
    let out = bounded(move || {
        let res = serve_exchange(r, stdin_w, ExchangeDeadline::from(deadline), &closed_limits(), |_| {
            unreachable!("no query was sent")
        });
        drop(w);
        res
    });
    assert!(matches!(out, Err(ExchangeError::Deadline)), "{out:?}");
    assert!(t0.elapsed() < Duration::from_secs(5), "returned at the deadline, not at some later event");
}

fn a_worker_that_dies_mid_reply_is_an_error_not_a_short_reply() {
    let (r, mut w) = pipe();
    let (_stdin_r, stdin_w) = pipe();
    // A complete, valid reply under a header that claims 100 more bytes; the worker is gone before they arrive.
    let reply = br#"{"ok":true,"output_b64":"","consumed_fuel":0}"#;
    w.write_all(&header(reply.len() as u32 + 101, FrameType::Reply.byte())).unwrap();
    w.write_all(reply).unwrap();
    drop(w);
    let out = bounded(move || {
        serve_exchange(
            r,
            stdin_w,
            ExchangeDeadline::from(Instant::now() + Duration::from_secs(5)),
            &closed_limits(),
            |_| unreachable!("no query was sent"),
        )
    });
    assert!(
        matches!(out, Err(ExchangeError::Frame(FrameError::Io(ref e))) if e.kind() == io::ErrorKind::UnexpectedEof),
        "{out:?}"
    );
}

#[test]
fn the_reader_runs_claiming_read_frame_cases() {
    crate::tests::test_support::run_cases!(
        the_reader_runs_a_bounded_number_of_frames_ahead,
        a_frame_claiming_more_than_it_sends_costs_a_bounded_buffer,
        a_frame_from_the_worker_is_never_given_more_room_than_has_arrived,
        a_claimed_length_reserves_no_memory_for_what_never_arrives,
        an_answer_is_read_into_one_buffer_of_its_own_size,
        an_interrupted_read_is_retried_and_the_frame_still_arrives,
        a_large_frame_arrives_whole_through_small_reads,
        a_worker_that_stalls_before_replying_ends_at_the_deadline,
        a_worker_that_dies_mid_reply_is_an_error_not_a_short_reply,
    );
}

fn a_query_while_the_answer_caps_are_zero_is_refused_and_nothing_reaches_the_worker() {
    for kind in [QueryKind::Pairwise, QueryKind::Artifact] {
        let (r, mut w) = pipe();
        let (mut stdin_r, stdin_w) = pipe();
        write_frame(&mut w, FrameType::Query, &encode_query(1, kind, &json!({})).unwrap()).unwrap();
        // The worker waits for its answer, as a real one does.
        let out = bounded(move || {
            let res = serve_exchange(
                r,
                stdin_w,
                ExchangeDeadline::from(Instant::now() + Duration::from_secs(5)),
                &closed_limits(),
                |q| Answer::Err { id: q.id, code: "internal".into() },
            );
            drop(w);
            res
        });
        assert!(matches!(out, Err(ExchangeError::BadAnswer(_))), "{kind:?}: {out:?}");
        let mut got = Vec::new();
        stdin_r.read_to_end(&mut got).unwrap();
        assert!(got.is_empty(), "{kind:?}: an answer reached the worker");
    }
}

// ---------------------------------------------------------------------------------------------- the worker's ask

/// The worker's side of the exchange (ADR-0180 D2): `AskChannel::new(reader, writer, answer_cap)` over the
/// worker's stdin and stdout, and `ask(&self, kind, body) -> Result<DecodedAnswer, FrameError>`: one query
/// outstanding, a `Query` frame written, frames read until the `Answer` that carries its id. The free
/// `frames::ask` is a thin wrapper over a stdio instance of it.
use crate::frames::AskChannel;

/// What the scripted parent does with each query it reads off the worker's writes.
#[derive(Clone, Copy)]
enum Parent {
    /// An `ok:true` answer for the query's id, echoing its `sha` as a field and carrying `tail`.
    Echo,
    /// An answer for the wrong id.
    WrongId,
    /// A frame of this type instead of an answer.
    Frame(FrameType),
    /// An `ok:false` answer for the query's id.
    Fault,
    /// An answer header that claims this payload length, and nothing after it.
    Oversize(u32),
}

/// The worker's writes, shared so a test can read them back.
#[derive(Clone, Default)]
struct Wire(Arc<Mutex<Vec<u8>>>);
impl Write for Wire {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A reader that plays the parent: each time it runs dry it parses the next query the worker wrote, and
/// yields the answer `how` says. With no unanswered query it is at EOF, as a parent that closed would be.
struct Scripted {
    wire: Wire,
    seen: usize,
    out: Cursor<Vec<u8>>,
    how: Parent,
    tail: Vec<u8>,
}
impl Read for Scripted {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let n = self.out.read(buf)?;
            if n > 0 {
                return Ok(n);
            }
            let written = self.wire.0.lock().unwrap().clone();
            let mut rest = Cursor::new(&written[self.seen..]);
            let Ok(f) = read_frame(&mut rest, cap(1 << 20)) else { return Ok(0) };
            self.seen += rest.position() as usize;
            assert_eq!(f.ty, FrameType::Query, "the worker writes only queries");
            let q = decode_query(&f.payload).unwrap();
            let mut bytes = Vec::new();
            match self.how {
                Parent::Echo | Parent::WrongId => {
                    let id = if matches!(self.how, Parent::WrongId) { q.id + 1 } else { q.id };
                    let fields = json!({"outcome": "entry", "sha": q.body["sha"].clone()});
                    let a =
                        encode_answer(Answer::Ok { id, fields, tail: Arc::from(self.tail.clone()) }, 1 << 20).unwrap();
                    write_frame(&mut bytes, FrameType::Answer, &a.to_vec()).unwrap();
                }
                Parent::Fault => {
                    let a = encode_answer(Answer::Err { id: q.id, code: "internal".into() }, 1 << 20).unwrap();
                    write_frame(&mut bytes, FrameType::Answer, &a.to_vec()).unwrap();
                }
                Parent::Frame(ty) => write_frame(&mut bytes, ty, b"{}").unwrap(),
                Parent::Oversize(len) => bytes = header(len + 1, FrameType::Answer.byte()),
            }
            self.out = Cursor::new(bytes);
        }
    }
}

fn channel(how: Parent, tail: &[u8], answer_cap: usize) -> (AskChannel<Scripted, Wire>, Wire) {
    let wire = Wire::default();
    let reader = Scripted { wire: wire.clone(), seen: 0, out: Cursor::new(Vec::new()), how, tail: tail.to_vec() };
    (AskChannel::new(reader, wire.clone(), answer_cap), wire)
}

fn sha_body(n: u8) -> serde_json::Value {
    json!({"sha": format!("{n:02x}").repeat(32), "fp": "ab".repeat(32)})
}

fn an_ask_writes_one_query_and_returns_the_answer_with_its_id_and_tail() {
    let (ch, wire) = channel(Parent::Echo, b"ENTRY-BYTES", 1 << 20);
    let got = ch.ask(QueryKind::Artifact, &sha_body(1)).expect("the matching answer");
    let DecodedAnswer::Ok { fields, tail, .. } = got else { panic!("expected ok:true: {got:?}") };
    assert_eq!(fields["outcome"], "entry");
    assert_eq!(fields["sha"], sha_body(1)["sha"], "the answer is the one to this query");
    assert_eq!(&tail[..], b"ENTRY-BYTES", "the tail comes back intact");
    let written = wire.0.lock().unwrap().clone();
    let mut r = Cursor::new(&written);
    let f = read_frame(&mut r, cap(1 << 20)).unwrap();
    assert_eq!(f.ty, FrameType::Query, "the worker wrote a query frame");
    let q = decode_query(&f.payload).unwrap();
    assert_eq!(
        (q.kind, q.body["sha"].clone(), q.body["fp"].clone()),
        (QueryKind::Artifact, sha_body(1)["sha"].clone(), sha_body(1)["fp"].clone())
    );
    assert_eq!(r.position() as usize, written.len(), "and nothing else");
}

fn successive_asks_carry_distinct_ids_and_each_gets_its_own_answer() {
    let (ch, wire) = channel(Parent::Echo, b"", 1 << 20);
    for n in 1..=3u8 {
        let DecodedAnswer::Ok { fields, .. } = ch.ask(QueryKind::Artifact, &sha_body(n)).expect("answered") else {
            panic!("ok")
        };
        assert_eq!(fields["sha"], sha_body(n)["sha"], "ask {n}");
    }
    let written = wire.0.lock().unwrap().clone();
    let mut r = Cursor::new(&written);
    let mut ids = Vec::new();
    while (r.position() as usize) < written.len() {
        ids.push(decode_query(&read_frame(&mut r, cap(1 << 20)).unwrap().payload).unwrap().id);
    }
    let mut uniq = ids.clone();
    uniq.sort_unstable();
    uniq.dedup();
    assert_eq!((ids.len(), uniq.len()), (3, 3), "three queries, three ids: {ids:?}");
}

fn concurrent_asks_never_interleave_and_each_thread_gets_its_own_answer() {
    let (ch, wire) = channel(Parent::Echo, b"", 1 << 20);
    let ch = Arc::new(ch);
    let hs: Vec<_> = (0..8u8)
        .map(|n| {
            let ch = ch.clone();
            std::thread::spawn(move || match ch.ask(QueryKind::Artifact, &sha_body(n)).expect("answered") {
                DecodedAnswer::Ok { fields, .. } => {
                    assert_eq!(fields["sha"], sha_body(n)["sha"], "thread {n} got another thread's answer")
                }
                other => panic!("{other:?}"),
            })
        })
        .collect();
    for h in hs {
        h.join().unwrap();
    }
    let written = wire.0.lock().unwrap().clone();
    let mut r = Cursor::new(&written);
    let mut n = 0;
    while (r.position() as usize) < written.len() {
        read_frame(&mut r, cap(1 << 20)).expect("every write is a whole frame");
        n += 1;
    }
    assert_eq!(n, 8);
}

fn an_ok_false_answer_is_returned_for_the_caller_to_trap_not_an_error_of_the_channel() {
    let (ch, _) = channel(Parent::Fault, b"", 1 << 20);
    match ch.ask(QueryKind::Artifact, &sha_body(1)) {
        Ok(DecodedAnswer::Err { code, .. }) => assert_eq!(code, "internal"),
        other => panic!("a protocol-fault answer is data: {other:?}"),
    }
}

fn an_answer_for_another_id_is_an_error() {
    let (ch, _) = channel(Parent::WrongId, b"", 1 << 20);
    assert!(ch.ask(QueryKind::Artifact, &sha_body(1)).is_err(), "one query is outstanding, so another id is a fault");
}

#[test]
fn a_query_while_writes_carry_interleave_cases() {
    crate::tests::test_support::run_cases!(
        a_query_while_the_answer_caps_are_zero_is_refused_and_nothing_reaches_the_worker,
        an_ask_writes_one_query_and_returns_the_answer_with_its_id_and_tail,
        successive_asks_carry_distinct_ids_and_each_gets_its_own_answer,
        concurrent_asks_never_interleave_and_each_thread_gets_its_own_answer,
        an_ok_false_answer_is_returned_for_the_caller_to_trap_not_an_error_of_the_channel,
        an_answer_for_another_id_is_an_error,
    );
}

fn a_frame_that_is_not_an_answer_is_an_error() {
    for ty in [FrameType::Reply, FrameType::Request, FrameType::Query, FrameType::Commit] {
        let (ch, _) = channel(Parent::Frame(ty), b"", 1 << 20);
        assert!(ch.ask(QueryKind::Artifact, &sha_body(1)).is_err(), "a {ty:?} frame where an answer belongs");
    }
}

fn eof_before_the_answer_is_an_error() {
    let wire = Wire::default();
    let ch = AskChannel::new(Cursor::new(Vec::new()), wire, 1 << 20);
    assert!(ch.ask(QueryKind::Artifact, &sha_body(1)).is_err());
}

fn an_answer_over_the_cap_is_refused_from_its_header_alone() {
    let cap_bytes = 4096;
    let (ch, _) = channel(Parent::Oversize(cap_bytes as u32 + 1), b"", cap_bytes);
    match ch.ask(QueryKind::Artifact, &sha_body(1)) {
        Err(FrameError::TooLarge { ty: FrameType::Answer, .. }) => {}
        other => panic!("an oversize header is TooLarge, not an EOF or a read: {other:?}"),
    }
}

fn an_answer_exactly_at_the_cap_is_taken() {
    let probe = encode_answer(
        Answer::Ok {
            id: 1,
            fields: json!({"outcome": "entry", "sha": sha_body(1)["sha"].clone()}),
            tail: Arc::from(vec![7u8; 1000]),
        },
        1 << 20,
    )
    .unwrap();
    let exact = probe.to_vec().len();
    let (ch, _) = channel(Parent::Echo, &[7u8; 1000], exact);
    assert!(
        ch.ask(QueryKind::Artifact, &sha_body(1)).is_ok(),
        "an answer of exactly {exact} bytes fits a cap of {exact}"
    );
    let (ch, _) = channel(Parent::Echo, &[7u8; 1000], exact - 1);
    assert!(
        matches!(ch.ask(QueryKind::Artifact, &sha_body(1)), Err(FrameError::TooLarge { .. })),
        "one byte over is refused"
    );
}

// ---- the commit request (ADR-0185) ----

use crate::frames::{ExchangeDeadline, COMMIT_GRACE, COMMIT_GRACE_CAP, COMMIT_REQUEST_CAP};

/// A worker's end over two in-memory pipes, and the parent's matching ends.
fn worker_ends() -> (AskChannel<PipeR, PipeW>, PipeR, PipeW) {
    let (parent_r, worker_w) = pipe();
    let (worker_r, parent_w) = pipe();
    (AskChannel::new(worker_r, worker_w, 0), parent_r, parent_w)
}

fn ready_now(_: Duration) -> io::Result<bool> {
    Ok(true)
}

fn a_grant_moves_the_deadline_to_now_plus_the_grace_and_refuses_when_less_than_the_grace_remains() {
    let start = Instant::now();
    let at = start + Duration::from_secs(1);
    let d = ExchangeDeadline::with_commit_grace(at, COMMIT_GRACE, COMMIT_GRACE_CAP);
    assert!(!d.commit_in_flight(start));
    assert!(d.grant_commit(start));
    assert_eq!(d.at(), start + COMMIT_GRACE, "now + grace is later than the original, so it wins");
    assert!(d.grant_commit(start + Duration::from_secs(4)));
    assert_eq!(d.at(), start + Duration::from_secs(4) + COMMIT_GRACE);
    // Past the cap there is less than the grace left: no grant, so the worker never starts a write it would be cut from.
    assert!(!d.grant_commit(start + Duration::from_secs(8)));
    assert_eq!(d.at(), at + COMMIT_GRACE_CAP, "capped at the original plus the cap");
    assert!(!d.grant_commit(at + COMMIT_GRACE_CAP), "at the deadline: late");
    assert_eq!(d.at(), at + COMMIT_GRACE_CAP);
}

#[test]
fn a_plain_deadline_grants_while_it_has_not_passed_and_moves_nothing() {
    let at = Instant::now() + Duration::from_secs(1);
    let d = ExchangeDeadline::from(at);
    assert!(d.grant_commit(Instant::now()));
    assert_eq!(d.at(), at);
    assert!(!d.grant_commit(at));
}

#[test]
fn a_frame_answer_error_over_exactly_cases() {
    crate::tests::test_support::run_cases!(
        a_frame_that_is_not_an_answer_is_an_error,
        eof_before_the_answer_is_an_error,
        an_answer_over_the_cap_is_refused_from_its_header_alone,
        an_answer_exactly_at_the_cap_is_taken,
        a_grant_moves_the_deadline_to_now_plus_the_grace_and_refuses_when_less_than_the_grace_remains,
    );
}

fn a_kill_counts_as_cutting_a_commit_only_near_its_grant() {
    let start = Instant::now();
    // The original deadline is far off, so the grant moves nothing and a kill at it is not a cut commit.
    let d = ExchangeDeadline::with_commit_grace(start + Duration::from_secs(60), COMMIT_GRACE, COMMIT_GRACE_CAP);
    assert!(!d.commit_in_flight(start + Duration::from_secs(60)), "no grant yet");
    assert!(d.grant_commit(start));
    assert!(d.commit_in_flight(start + Duration::from_secs(3)));
    assert!(!d.commit_in_flight(start + Duration::from_secs(30)));
    // A grant that moved the deadline makes the kill at it count.
    let d = ExchangeDeadline::with_commit_grace(start + Duration::from_secs(1), COMMIT_GRACE, COMMIT_GRACE_CAP);
    assert!(d.grant_commit(start));
    assert!(d.commit_in_flight(d.at()));
}

fn a_grant_keeps_the_exchange_open_past_the_original_deadline() {
    let (ch, r, stdin_w) = worker_ends();
    let d = ExchangeDeadline::with_commit_grace(
        Instant::now() + Duration::from_millis(300),
        COMMIT_GRACE,
        COMMIT_GRACE_CAP,
    );
    let seen = d.clone();
    let worker = std::thread::spawn(move || {
        ch.commit_request(Duration::from_secs(5), &ready_now).expect("granted");
        std::thread::sleep(Duration::from_millis(700));
        ch.reply(b"late").unwrap();
        ch
    });
    let out = bounded(move || serve_exchange(r, stdin_w, d, &limits(), |_| panic!("no query sent")));
    assert_eq!(out.unwrap(), b"late", "the reply after the original deadline is read");
    assert!(seen.commit_in_flight(seen.at()));
    drop(worker.join().unwrap());
}

fn a_request_arriving_after_the_deadline_gets_no_grant() {
    // The parent's deadline passes while the worker is still in phase A; its request finds the pipe closed.
    let (ch, r, stdin_w) = worker_ends();
    let d = ExchangeDeadline::with_commit_grace(
        Instant::now() + Duration::from_millis(100),
        COMMIT_GRACE,
        COMMIT_GRACE_CAP,
    );
    let worker = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(400));
        ch.commit_request(Duration::from_secs(5), &ready_now)
    });
    let out = bounded(move || serve_exchange(r, stdin_w, d, &limits(), |_| panic!("no query sent")));
    assert!(matches!(out, Err(ExchangeError::Deadline)), "{out:?}");
    let got = worker.join().unwrap();
    assert!(got.is_err(), "no grant: the worker writes nothing ({got:?})");
}

fn a_request_the_parent_refuses_as_late_is_answered_so_the_worker_discards() {
    // Grace 1 s with no room above the original: the request meets less than the grace left, the parent's call
    // on the exchange thread, and says so before it ends the exchange.
    let (ch, r, stdin_w) = worker_ends();
    let at = Instant::now() + Duration::from_millis(500);
    let d = ExchangeDeadline::with_commit_grace(at, Duration::from_secs(1), Duration::ZERO);
    let worker = std::thread::spawn(move || ch.commit_request(Duration::from_secs(5), &ready_now));
    let out = bounded(move || serve_exchange(r, stdin_w, d, &limits(), |_| panic!("no query sent")));
    assert!(matches!(out, Err(ExchangeError::Deadline)), "{out:?}");
    let got = worker.join().unwrap();
    assert!(
        matches!(&got, Err(FrameError::Malformed(m)) if m.contains("refused")),
        "the worker sees the refusal, not a grant: {got:?}"
    );
}

fn a_run_of_requests_never_keeps_the_exchange_past_the_cap() {
    // Grace 200 ms, cap 400 ms over a 200 ms deadline, a request every 100 ms: the deadline walks to the cap and
    // the first request that finds less than the grace left is refused, so the exchange ends well inside it.
    let (ch, r, stdin_w) = worker_ends();
    let started = Instant::now();
    let d = ExchangeDeadline::with_commit_grace(
        started + Duration::from_millis(200),
        Duration::from_millis(200),
        Duration::from_millis(400),
    );
    let worker = std::thread::spawn(move || {
        let mut granted = 0;
        while ch.commit_request(Duration::from_secs(5), &ready_now).is_ok() {
            granted += 1;
            std::thread::sleep(Duration::from_millis(100));
        }
        granted
    });
    let out = bounded(move || serve_exchange(r, stdin_w, d, &limits(), |_| panic!("no query sent")));
    let took = started.elapsed();
    assert!(matches!(out, Err(ExchangeError::Deadline)), "{out:?}");
    assert!(took < Duration::from_millis(200 + 400 + 500), "ended after {took:?}, past the original plus the cap");
    assert!(worker.join().unwrap() >= 2, "the early requests were granted");
}

fn a_silent_worker_after_a_grant_is_still_cut_at_the_moved_deadline() {
    let (ch, r, stdin_w) = worker_ends();
    let started = Instant::now();
    let d = ExchangeDeadline::with_commit_grace(
        started + Duration::from_millis(100),
        Duration::from_millis(300),
        Duration::from_millis(800),
    );
    let worker = std::thread::spawn(move || {
        ch.commit_request(Duration::from_secs(5), &ready_now).expect("granted");
        ch
    });
    let out = bounded(move || serve_exchange(r, stdin_w, d, &limits(), |_| panic!("no query sent")));
    let took = started.elapsed();
    assert!(matches!(out, Err(ExchangeError::Deadline)), "{out:?}");
    assert!(
        took >= Duration::from_millis(250) && took < Duration::from_millis(1500),
        "cut at the moved deadline, not before or long after: {took:?}"
    );
    drop(worker.join().unwrap());
}

#[test]
fn a_kill_counts_keeps_arriving_parent_cases() {
    crate::tests::test_support::run_cases!(
        a_kill_counts_as_cutting_a_commit_only_near_its_grant,
        a_grant_keeps_the_exchange_open_past_the_original_deadline,
        a_request_arriving_after_the_deadline_gets_no_grant,
        a_request_the_parent_refuses_as_late_is_answered_so_the_worker_discards,
        a_run_of_requests_never_keeps_the_exchange_past_the_cap,
        a_silent_worker_after_a_grant_is_still_cut_at_the_moved_deadline,
    );
}

fn a_request_past_the_per_exchange_count_is_a_violation() {
    let (ch, r, stdin_w) = worker_ends();
    let d = ExchangeDeadline::from(Instant::now() + Duration::from_secs(60));
    let worker = std::thread::spawn(move || {
        let mut granted = 0usize;
        while ch.commit_request(Duration::from_secs(5), &ready_now).is_ok() {
            granted += 1;
        }
        granted
    });
    let out = bounded(move || serve_exchange(r, stdin_w, d, &limits(), |_| panic!("no query sent")));
    assert!(matches!(out, Err(ExchangeError::Violation(_))), "{out:?}");
    assert_eq!(worker.join().unwrap(), COMMIT_REQUEST_CAP, "exactly the cap was granted");
}

fn a_commit_request_with_a_payload_is_refused_from_its_header() {
    let (r, mut w) = pipe();
    let (_stdin_r, stdin_w) = pipe();
    write_frame(&mut w, FrameType::Commit, b"x").unwrap();
    let out = bounded(move || {
        let res = serve_exchange(
            r,
            stdin_w,
            ExchangeDeadline::from(Instant::now() + Duration::from_secs(5)),
            &limits(),
            |_| panic!(),
        );
        drop(w);
        res
    });
    assert!(matches!(out, Err(ExchangeError::Frame(FrameError::TooLarge { ty: FrameType::Commit, .. }))), "{out:?}");
}

/// The worker's half over a scripted parent: what it writes and how it reads each kind of answer.
fn answer_wire(ty: FrameType, payload: &[u8]) -> Vec<u8> {
    let mut v = Vec::new();
    write_frame(&mut v, ty, payload).unwrap();
    v
}

fn the_worker_writes_one_empty_commit_frame_and_proceeds_only_on_a_grant() {
    let wire = Wire::default();
    let ch = AskChannel::new(Cursor::new(answer_wire(FrameType::Answer, &[1])), wire.clone(), 0);
    ch.commit_request(Duration::from_secs(1), &ready_now).expect("a grant");
    assert_eq!(wire.0.lock().unwrap().clone(), answer_wire(FrameType::Commit, b""), "one empty commit frame");
    for (what, reply) in [
        ("late", answer_wire(FrameType::Answer, &[0])),
        ("an unknown byte", answer_wire(FrameType::Answer, &[7])),
        ("two bytes", answer_wire(FrameType::Answer, &[1, 1])),
        ("no byte", answer_wire(FrameType::Answer, &[])),
        ("not an answer", answer_wire(FrameType::Reply, &[1])),
        ("eof", Vec::new()),
    ] {
        let ch = AskChannel::new(Cursor::new(reply), Wire::default(), 0);
        assert!(ch.commit_request(Duration::from_secs(1), &ready_now).is_err(), "{what}: the worker must not write");
    }
}

fn a_parent_that_never_answers_is_given_up_on() {
    let ch = AskChannel::new(Cursor::new(answer_wire(FrameType::Answer, &[1])), Wire::default(), 0);
    let r = ch.commit_request(Duration::from_millis(10), &|_| Ok(false));
    assert!(r.is_err(), "no answer within the wait: nothing is written ({r:?})");
}

fn a_commit_request_that_errs_after_its_frame_breaks_the_exchange_so_a_stale_grant_is_never_read() {
    // The parent's answer is already on the wire, but the first wait reports nothing in time: the request errs
    // with its answer unread. A second request, or a query, must not take that byte as its own.
    let wire = Wire::default();
    let reader = Counting { inner: Cursor::new(answer_wire(FrameType::Answer, &[1])), taken: Arc::default() };
    let taken = reader.taken.clone();
    let ch = AskChannel::new(reader, wire.clone(), 1 << 20);
    assert!(ch.commit_request(Duration::from_millis(10), &|_| Ok(false)).is_err(), "the wait expired");
    assert!(ch.commit_request(Duration::from_secs(1), &ready_now).is_err(), "a broken exchange grants nothing");
    assert!(ch.ask(QueryKind::Artifact, &sha_body(1)).is_err(), "nor answers a query");
    assert_eq!(*taken.lock().unwrap(), 0, "the stale answer was never read");
    assert_eq!(
        wire.0.lock().unwrap().clone(),
        answer_wire(FrameType::Commit, b""),
        "only the first request's frame was written"
    );
    ch.reply(b"r").expect("the reply still writes");
}

fn a_refusal_clears_an_earlier_grant_so_a_kill_after_it_is_not_reported_as_a_cut_commit() {
    let start = Instant::now();
    let d = ExchangeDeadline::with_commit_grace(start + Duration::from_secs(1), COMMIT_GRACE, COMMIT_GRACE_CAP);
    assert!(d.grant_commit(start));
    assert!(d.commit_in_flight(d.at()));
    assert!(!d.grant_commit(start + Duration::from_secs(8)), "less than the grace left");
    assert!(!d.commit_in_flight(d.at()), "the refused worker writes nothing");
}

#[test]
fn a_request_past_payload_writes_answers_cases() {
    crate::tests::test_support::run_cases!(
        a_request_past_the_per_exchange_count_is_a_violation,
        a_commit_request_with_a_payload_is_refused_from_its_header,
        the_worker_writes_one_empty_commit_frame_and_proceeds_only_on_a_grant,
        a_parent_that_never_answers_is_given_up_on,
        a_commit_request_that_errs_after_its_frame_breaks_the_exchange_so_a_stale_grant_is_never_read,
        a_refusal_clears_an_earlier_grant_so_a_kill_after_it_is_not_reported_as_a_cut_commit,
    );
}

// ---- forfeit frames (worker to parent: the fuel a trapped frame left unmeasured) ----

/// A forfeit frame as the wire carries it: type 5, one big-endian u64.
fn forfeit_bytes(payload: &[u8]) -> Vec<u8> {
    let mut v = ((payload.len() + 1) as u32).to_be_bytes().to_vec();
    v.push(5);
    v.extend_from_slice(payload);
    v
}

fn a_forfeit_frame_has_its_own_type_byte_and_reads_back_its_figure() {
    let ty = FrameType::from_byte(5).expect("type byte 5 is the forfeit frame");
    assert_eq!(ty.byte(), 5);
    assert!(!ALL_TYPES.contains(&ty), "it is a type of its own");
    let mut r = Cursor::new(forfeit_bytes(&123_456_789u64.to_be_bytes()));
    let frame = read_frame(&mut r, cap(8)).unwrap();
    assert_eq!(frame.ty, ty);
    assert_eq!(frame.payload, 123_456_789u64.to_be_bytes());
}

fn forfeit_frames_before_the_reply_do_not_end_the_exchange() {
    let (r, mut w) = pipe();
    let (_stdin_r, stdin_w) = pipe();
    for fuel in [1u64, u64::MAX] {
        w.write_all(&forfeit_bytes(&fuel.to_be_bytes())).unwrap();
    }
    write_frame(&mut w, FrameType::Reply, b"done").unwrap();
    let out = bounded(move || {
        let res = serve_exchange(
            r,
            stdin_w,
            ExchangeDeadline::from(Instant::now() + Duration::from_secs(5)),
            &limits(),
            |_| panic!("no query sent"),
        );
        drop(w);
        res
    });
    assert_eq!(out.expect("the reply still ends the exchange"), b"done");
}

fn a_forfeit_frame_that_is_not_eight_bytes_is_refused() {
    for len in [0usize, 7, 9, 64] {
        let (r, mut w) = pipe();
        let (_stdin_r, stdin_w) = pipe();
        // A well-formed one first, so the refusal is of the odd one and not of the type.
        w.write_all(&forfeit_bytes(&5u64.to_be_bytes())).unwrap();
        w.write_all(&forfeit_bytes(&vec![0u8; len])).unwrap();
        write_frame(&mut w, FrameType::Reply, b"done").unwrap();
        let out = bounded(move || {
            let res = serve_exchange(
                r,
                stdin_w,
                ExchangeDeadline::from(Instant::now() + Duration::from_secs(5)),
                &limits(),
                |_| panic!("no query sent"),
            );
            drop(w);
            res
        });
        assert!(matches!(out, Err(ExchangeError::Frame(_))), "a {len}-byte forfeit payload: {out:?}");
    }
}

fn an_oversized_forfeit_frame_is_refused_from_its_header_alone() {
    let (r, mut w) = pipe();
    let (_stdin_r, stdin_w) = pipe();
    w.write_all(&forfeit_bytes(&5u64.to_be_bytes())).unwrap();
    // Claims 1 GiB behind a forfeit type byte and sends nothing more.
    w.write_all(&header(1 << 30, 5)).unwrap();
    let out = bounded(move || {
        let res = serve_exchange(
            r,
            stdin_w,
            ExchangeDeadline::from(Instant::now() + Duration::from_secs(5)),
            &limits(),
            |_| panic!("no query sent"),
        );
        drop(w);
        res
    });
    assert!(matches!(out, Err(ExchangeError::Frame(FrameError::TooLarge { ty, .. })) if ty.byte() == 5), "{out:?}");
}

fn the_worker_writes_a_forfeit_as_one_eight_byte_frame_and_a_closed_pipe_changes_nothing() {
    let wire = Wire::default();
    let ch = AskChannel::new(Cursor::new(Vec::new()), wire.clone(), 0);
    ch.forfeit(0x0102_0304_0506_0708);
    let bytes = wire.0.lock().unwrap().clone();
    assert_eq!(bytes, forfeit_bytes(&0x0102_0304_0506_0708u64.to_be_bytes()));

    struct Closed;
    impl Write for Closed {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::ErrorKind::BrokenPipe.into())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    AskChannel::new(Cursor::new(Vec::new()), Closed, 0).forfeit(1);
}

/// A process that escaped the worker (a fork the kill did not reach) can hold the pipe and write forfeits for ever.
/// The reader must stop shortly after the exchange ends, not spin on it for the life of the server.
fn the_reader_stops_tallying_a_forfeit_flood_shortly_after_the_exchange_ends() {
    let (r, mut w) = pipe();
    let (_stdin_r, stdin_w) = pipe();
    let d = ExchangeDeadline::from(Instant::now() + Duration::from_millis(200));
    let seen = d.clone();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let flood = forfeit_bytes(&1u64.to_be_bytes());
    std::thread::spawn(move || {
        // A write fails once the reader has dropped its end of the pipe.
        while w.write_all(&flood).is_ok() {
            std::thread::yield_now();
        }
        let _ = done_tx.send(());
    });
    let res = serve_exchange(r, stdin_w, d, &limits(), |_| panic!("no query sent"));
    assert!(matches!(res, Err(ExchangeError::Deadline)), "{res:?}");
    assert!(
        done_rx.recv_timeout(Duration::from_secs(5)).is_ok(),
        "the reader kept reading a flood long after the exchange ended"
    );
    assert!(seen.forfeited() > 0, "the figures read before the end are kept");
}

// ---- mark frames (worker to parent: an object about to hold a `pending` mark) ----

/// A mark frame as the wire carries it: type 6, the object's path.
fn mark_bytes(payload: &[u8]) -> Vec<u8> {
    let mut v = forfeit_bytes(payload);
    v[4] = 6;
    v
}

/// Serves an exchange over `wire`, then end of file, and returns its result and the marks it kept.
fn marks_of(wire: Vec<u8>) -> (Result<Vec<u8>, ExchangeError>, std::collections::BTreeSet<String>) {
    let (_stdin_r, stdin_w) = pipe();
    let d = ExchangeDeadline::from(Instant::now() + Duration::from_secs(5));
    let seen = d.clone();
    let res = bounded(move || serve_exchange(Cursor::new(wire), stdin_w, d, &limits(), |_| panic!("no query sent")));
    (res, seen.take_marks())
}

#[test]
fn mark_frames_are_kept_once_each_and_do_not_end_the_exchange() {
    let mut wire = Vec::new();
    for p in ["a/1", "a/2", "a/1"] {
        wire.extend(mark_bytes(p.as_bytes()));
    }
    write_frame(&mut wire, FrameType::Reply, b"done").unwrap();
    let (res, marks) = marks_of(wire);
    assert_eq!(res.expect("the reply still ends the exchange"), b"done");
    assert_eq!(marks.into_iter().collect::<Vec<_>>(), ["a/1", "a/2"]);
}

#[test]
fn the_parent_keeps_at_most_the_cap_of_marks() {
    let cap = crate::events::MAX_PENDING_MARKS;
    let mut wire = Vec::new();
    for i in 0..cap + 5 {
        wire.extend(mark_bytes(format!("a/{i}").as_bytes()));
    }
    write_frame(&mut wire, FrameType::Reply, b"done").unwrap();
    let (res, marks) = marks_of(wire);
    assert!(res.is_ok(), "marks past the cap are dropped, not a fault: {res:?}");
    assert_eq!(marks.len(), cap);
}

#[test]
fn a_mark_frame_that_names_nothing_readable_or_is_oversized_is_refused() {
    let longest = vec![b'a'; crate::wasm_exec::MAX_OBJECT_PATH_BYTES];
    let over = [&longest[..], b"a"].concat();
    for (what, bad) in [("empty", &b""[..]), ("not UTF-8", &[0xff, 0xfe][..]), ("over the path cap", &over[..])] {
        let mut wire = mark_bytes(&longest);
        wire.extend(mark_bytes(bad));
        write_frame(&mut wire, FrameType::Reply, b"done").unwrap();
        let (res, marks) = marks_of(wire);
        assert!(matches!(res, Err(ExchangeError::Frame(_))), "{what}: {res:?}");
        assert_eq!(marks.len(), 1, "{what}: the one before it, of the longest legal path, is kept");
    }
}

/// The pipe of a killed worker can still hold frames when the exchange ends, so the marks are read out first.
#[test]
fn marks_still_in_the_pipe_when_the_exchange_ends_are_kept() {
    let (r, mut w) = pipe();
    let (_stdin_r, stdin_w) = pipe();
    let d = ExchangeDeadline::from(Instant::now() + Duration::from_millis(50));
    let seen = d.clone();
    let res = serve_exchange(r, stdin_w, d, &limits(), |_| panic!("no query sent"));
    assert!(matches!(res, Err(ExchangeError::Deadline)), "{res:?}");
    w.write_all(&mark_bytes(b"a/late")).unwrap();
    drop(w);
    let marks = seen.take_marks();
    assert!(marks.contains("a/late"), "{marks:?}");
}

/// A process that escaped the worker can hold the pipe open, so the wait for the reader is bounded.
#[test]
fn a_pipe_held_open_does_not_hold_the_marks_for_long() {
    let (r, w) = pipe();
    let (_stdin_r, stdin_w) = pipe();
    let d = ExchangeDeadline::from(Instant::now() + Duration::from_millis(50));
    let seen = d.clone();
    let _ = serve_exchange(r, stdin_w, d, &limits(), |_| panic!("no query sent"));
    let marks = bounded(move || seen.take_marks());
    assert!(marks.is_empty());
    drop(w);
}

#[test]
fn the_worker_names_an_object_before_the_mark_can_be_stored() {
    let wire = Wire::default();
    AskChannel::new(Cursor::new(Vec::new()), wire.clone(), 0).mark("a/1");
    assert_eq!(*wire.0.lock().unwrap(), mark_bytes(b"a/1"));

    let store = std::sync::Arc::new(crate::store::MemStore::new());
    let exec = crate::wasm_exec::WasmtimeExecutor::new(store).unwrap();
    exec.event_bus().start_capture();
    let _ = crate::frames::tests_marks::take();
    let mut fresh = crate::store::Attrs::new();
    // The stamp only fills the map its caller stores next.
    exec.ctx().stamp_prop_replay_floor("a/1", &mut fresh).unwrap();
    assert!(fresh.contains_key(crate::replay_floor::ATTR), "control: the stamp is made");
    assert_eq!(crate::frames::tests_marks::take(), ["a/1"]);
    exec.ctx().stamp_prop_replay_floor("a/1", &mut fresh).unwrap();
    assert!(crate::frames::tests_marks::take().is_empty(), "one frame per object");
}

#[test]
fn a_forfeit_frame_before_eight_refused_cases() {
    crate::tests::test_support::run_cases!(
        a_forfeit_frame_has_its_own_type_byte_and_reads_back_its_figure,
        forfeit_frames_before_the_reply_do_not_end_the_exchange,
        a_forfeit_frame_that_is_not_eight_bytes_is_refused,
        an_oversized_forfeit_frame_is_refused_from_its_header_alone,
        the_worker_writes_a_forfeit_as_one_eight_byte_frame_and_a_closed_pipe_changes_nothing,
        the_reader_stops_tallying_a_forfeit_flood_shortly_after_the_exchange_ends,
    );
}

// ================= the site exchange payloads =================

/// The payload as sent: the head prefix, then the raw tail.
fn join(prefix: Vec<u8>, tail: &[u8]) -> Vec<u8> {
    [prefix, tail.to_vec()].concat()
}

/// `u32 json_len | json | tail`, built by hand so a test can send what an encoder would refuse.
fn raw_payload(json: &str, tail: &[u8]) -> Vec<u8> {
    [&u32::try_from(json.len()).unwrap().to_be_bytes(), json.as_bytes(), tail].concat()
}

fn scope(at: String) -> CoveredScope {
    CoveredScope {
        scope: ScopeKind::Under,
        at,
        hook: HookType::Check,
        skip: vec![Skip::Errors, Skip::Objects, Skip::Listings, Skip::Responses, Skip::Actions, Skip::Events],
    }
}

fn registrant() -> HookCaller {
    HookCaller::Registrant { hook: "club/rules:onChange".into() }
}

fn a_judge_head() -> JudgeHead {
    JudgeHead {
        id: 7,
        route: "club/rules:pick".into(),
        root: true,
        kind: SiteKind::Response,
        media_type: "application/json".into(),
        status: Some(201),
        headers: Some(vec![("location".into(), "/act/x".into())]),
        location: Some("?page=2".into()),
        code: None,
        caller: HookCaller::Request,
        left_ms: 1500,
        ticket: Some(9),
    }
}

fn a_prepare_head() -> PrepareHead {
    PrepareHead { id: 8, route: "club/rules:pick".into(), root: false, caller: registrant(), left_ms: 1 }
}

fn a_checked_request_round_trips_at_both_caps() {
    assert_eq!((MAX_SCOPES, MAX_SCOPE_BYTES), (256, 1024));
    let mut scopes: Vec<_> = (0..MAX_SCOPES).map(|_| scope("a".repeat(MAX_SCOPE_BYTES))).collect();
    scopes[0] = CoveredScope { scope: ScopeKind::Route, at: "a:b".into(), hook: HookType::Prepare, skip: Vec::new() };
    // The ordinary request is the raw tail, never re-encoded: bytes that are no JSON and no UTF-8 survive.
    let request = [0u8, 0xff, b'{', 0x80];
    let sent = join(encode_checked_request(&scopes, 30_000, &request).unwrap(), &request);
    assert!(sent.len() <= CHECKED_REQUEST_CAP);
    let (got, time_ms, tail) = decode_checked_request(sent).unwrap();
    assert_eq!(got, scopes);
    assert_eq!(time_ms, 30_000);
    assert_eq!(tail, request);
    let empty = join(encode_checked_request(&[], 0, &request).unwrap(), &request);
    assert_eq!(decode_checked_request(empty).unwrap(), (Vec::new(), 0, request.to_vec()));
    // The site's time is part of the head: a head without it, or with another member, is refused.
    for head in [r#"{"scopes":[]}"#, r#"{"time_ms":1}"#, r#"{"scopes":[],"time_ms":1,"more":1}"#, "[]"] {
        assert!(decode_checked_request(raw_payload(head, b"r")).is_err(), "{head}");
    }
}

fn a_checked_request_over_a_cap_is_refused_both_ways() {
    let many: Vec<_> = (0..=MAX_SCOPES).map(|_| scope("a".into())).collect();
    let long = vec![scope("a".repeat(MAX_SCOPE_BYTES + 1))];
    for bad in [&many, &long] {
        assert!(encode_checked_request(bad, 0, b"r").is_err(), "{} scopes", bad.len());
    }
    let entry = |at: &str| format!(r#"{{"scope":"under","at":"{at}","hook":"check","skip":[]}}"#);
    let entries = vec![entry("a"); MAX_SCOPES + 1].join(",");
    let long = entry(&"a".repeat(MAX_SCOPE_BYTES + 1));
    let told = |scopes: &str| format!(r#"{{"scopes":[{scopes}],"time_ms":0}}"#);
    assert!(decode_checked_request(raw_payload(&told(&entry("a")), b"r")).is_ok());
    for json in [told(&entries), told(&long)] {
        assert!(decode_checked_request(raw_payload(&json, b"r")).is_err());
    }
    // The head's own cap, and the ordinary request's.
    let head = format!("[{}]", " ".repeat(SCOPES_HEAD_CAP));
    let got = decode_checked_request(raw_payload(&head, b"r"));
    assert!(matches!(got, Err(FrameError::TooLarge { cap: SCOPES_HEAD_CAP, .. })), "{:?}", got.err());
    let request = vec![0u8; WORKER_REQUEST_CAP + 1];
    assert!(encode_checked_request(&[], 0, &request).is_err());
    let got = decode_checked_request(raw_payload(&told(""), &request));
    assert!(matches!(got, Err(FrameError::TooLarge { cap: WORKER_REQUEST_CAP, .. })), "{:?}", got.err());
}

fn a_judge_frame_round_trips_at_the_tail_cap() {
    let head = a_judge_head();
    let tail = vec![b'x'; MAX_REQUEST_BODY_BYTES];
    let sent = join(encode_judge(&head, &tail).unwrap(), &tail);
    assert!(sent.len() <= SITE_FRAME_CAP);
    let (got, bytes) = decode_judge(sent).unwrap();
    assert_eq!((got, bytes.len()), (head, MAX_REQUEST_BODY_BYTES));
    // No ticket, no status, no headers: a function's answer.
    let bare = JudgeHead { kind: SiteKind::Function, status: None, headers: None, ticket: None, ..a_judge_head() };
    let sent = join(encode_judge(&bare, b"").unwrap(), b"");
    assert_eq!(decode_judge(sent).unwrap(), (bare, Vec::new()));
}

fn every_judged_kind_and_caller_round_trips() {
    use SiteKind as K;
    for kind in [K::Function, K::Error, K::Object, K::Response, K::Event, K::Action] {
        for caller in [HookCaller::Request, registrant()] {
            let head = JudgeHead { kind, caller: caller.clone(), ..a_judge_head() };
            let sent = join(encode_judge(&head, b"b").unwrap(), b"b");
            assert_eq!(decode_judge(sent).unwrap().0, head);
        }
    }
}

fn the_root_flag_round_trips_both_ways() {
    for root in [true, false] {
        let head = JudgeHead { root, ..a_judge_head() };
        let sent = join(encode_judge(&head, b"b").unwrap(), b"b");
        assert_eq!(decode_judge(sent).unwrap().0.root, root);
        let head = PrepareHead { root, ..a_prepare_head() };
        let sent = join(encode_prepare(&head, b"i").unwrap(), b"i");
        assert_eq!(decode_prepare(sent).unwrap().0.root, root);
    }
}

fn a_prepare_frame_round_trips_at_the_tail_cap() {
    let head = a_prepare_head();
    let tail = vec![b'x'; MAX_REQUEST_BODY_BYTES];
    let sent = join(encode_prepare(&head, &tail).unwrap(), &tail);
    assert!(sent.len() <= SITE_FRAME_CAP);
    let (got, bytes) = decode_prepare(sent).unwrap();
    assert_eq!((got, bytes.len()), (head, MAX_REQUEST_BODY_BYTES));
}

fn a_judge_or_prepare_tail_over_the_cap_is_refused_both_ways() {
    let tail = vec![0u8; MAX_REQUEST_BODY_BYTES + 1];
    assert!(encode_judge(&a_judge_head(), &tail).is_err());
    assert!(encode_prepare(&a_prepare_head(), &tail).is_err());
    let prepare = r#"{"id":1,"route":"a:b","root":true,"caller":"request","left_ms":1}"#;
    let got = decode_prepare(raw_payload(prepare, &tail));
    assert!(matches!(got, Err(FrameError::TooLarge { cap: MAX_REQUEST_BODY_BYTES, .. })), "{:?}", got.err());
    let judge =
        r#"{"id":1,"route":"a:b","root":true,"kind":"function","media_type":"a/b","caller":"request","left_ms":1}"#;
    let got = decode_judge(raw_payload(judge, &tail));
    assert!(matches!(got, Err(FrameError::TooLarge { cap: MAX_REQUEST_BODY_BYTES, .. })), "{:?}", got.err());
}

/// A frame claiming more than its cap is refused from the 5-byte header, before a buffer of the claimed size.
fn a_site_frame_over_its_cap_is_refused_from_the_header() {
    let cases = [
        (FrameType::CheckedRequest, CHECKED_REQUEST_CAP),
        (FrameType::Judge, SITE_FRAME_CAP),
        (FrameType::Prepare, SITE_FRAME_CAP),
    ];
    for (ty, limit) in cases {
        let taken = Arc::new(Mutex::new(0usize));
        let claimed = u32::try_from(limit + 2).unwrap();
        let mut r = Counting { inner: Cursor::new(header(claimed, ty.byte())), taken: taken.clone() };
        let got = read_frame(&mut r, cap(limit));
        assert!(matches!(got, Err(FrameError::TooLarge { .. })), "{ty:?}: {got:?}");
        assert_eq!(*taken.lock().unwrap(), 5, "{ty:?}");
    }
    assert_eq!(SITE_FRAME_CAP, 4 + SITE_HEAD_CAP + MAX_REQUEST_BODY_BYTES);
    assert_eq!(CHECKED_REQUEST_CAP, 4 + SCOPES_HEAD_CAP + WORKER_REQUEST_CAP);
}

/// The largest legal head fits, every byte at JSON's widest escape.
fn the_largest_legal_head_fits() {
    let wide = |n: usize| "\u{1}".repeat(n);
    let head = JudgeHead {
        id: u64::MAX,
        route: wide(MAX_REQUEST_HEAD_BYTES),
        root: false,
        kind: SiteKind::Response,
        media_type: wide(MAX_REQUEST_HEAD_BYTES),
        status: Some(u16::MAX),
        headers: Some(vec![(wide(1), String::new()); MAX_HEADER_BYTES]),
        location: Some(wide(MAX_HEADER_BYTES)),
        code: Some(wide(WORKER_CODE_MAX_BYTES)),
        caller: HookCaller::Registrant { hook: wide(MAX_REQUEST_HEAD_BYTES) },
        left_ms: u64::MAX,
        ticket: Some(u64::MAX),
    };
    let prefix = encode_judge(&head, b"").unwrap();
    assert!(prefix.len() <= 4 + SITE_HEAD_CAP);
    assert_eq!(decode_judge(prefix).unwrap().0, head);
}

fn a_head_over_the_cap_is_refused_both_ways() {
    let head = JudgeHead { route: "a".repeat(SITE_HEAD_CAP), ..a_judge_head() };
    assert!(matches!(encode_judge(&head, b""), Err(FrameError::TooLarge { cap: SITE_HEAD_CAP, .. })));
    let head = PrepareHead { route: "a".repeat(SITE_HEAD_CAP), ..a_prepare_head() };
    assert!(matches!(encode_prepare(&head, b""), Err(FrameError::TooLarge { cap: SITE_HEAD_CAP, .. })));
    let json = "x".repeat(SITE_HEAD_CAP + 1);
    let got = decode_judge(raw_payload(&json, b""));
    assert!(matches!(got, Err(FrameError::TooLarge { cap: SITE_HEAD_CAP, .. })), "{:?}", got.err());
}

/// Each refused head carries `MARK` somewhere, and no error text repeats it.
fn a_malformed_head_is_refused_and_never_echoed() {
    const MARK: &str = "s3cr3t-mark";
    let judge = |change: &dyn Fn(&mut serde_json::Value)| {
        let mut v = json!({"id":1,"route":MARK,"root":true,"kind":"function","media_type":"a/b","caller":"request",
            "left_ms":1,"headers":[["h", MARK]],"code":MARK});
        change(&mut v);
        decode_judge(raw_payload(&v.to_string(), MARK.as_bytes())).map(drop)
    };
    judge(&|_| {}).unwrap();
    let prepare = |v: serde_json::Value| decode_prepare(raw_payload(&v.to_string(), MARK.as_bytes())).map(drop);
    let scopes = |v: serde_json::Value| {
        let head = json!({"scopes": v, "time_ms": 0}).to_string();
        decode_checked_request(raw_payload(&head, b"")).map(drop)
    };
    let bad = [
        judge(&|v| v["kind"] = json!(MARK)),
        judge(&|v| v["caller"] = json!(MARK)),
        judge(&|v| v[MARK] = json!(1)),
        judge(&|v| v["subject"] = json!(MARK)),
        judge(&|v| v["token"] = json!(MARK)),
        judge(&|v| v["id"] = json!(MARK)),
        judge(&|v| {
            v.as_object_mut().unwrap().remove("id");
        }),
        judge(&|v| v["status"] = json!(70000)),
        judge(&|v| v["root"] = json!(MARK)),
        judge(&|v| v["root"] = json!(1)),
        judge(&|v| v["root"] = json!(null)),
        judge(&|v| {
            v.as_object_mut().unwrap().remove("root");
        }),
        decode_judge(raw_payload(&format!("{{{MARK}"), b"")).map(drop),
        // A length past the payload, and a payload shorter than the length itself.
        decode_judge([&100u32.to_be_bytes()[..], MARK.as_bytes()].concat()).map(drop),
        decode_judge(vec![0, 0]).map(drop),
        prepare(json!({"id":1,"route":MARK,"root":true,"caller":"request"})),
        prepare(json!({"id":1,"route":MARK,"root":true,"caller":"request","left_ms":1,"principal":MARK})),
        prepare(json!({"route":MARK,"root":true,"caller":"request","left_ms":1})),
        prepare(json!({"id":1,"route":MARK,"caller":"request","left_ms":1})),
        prepare(json!({"id":1,"route":MARK,"root":"yes","caller":"request","left_ms":1})),
        prepare(json!({"id":1,"route":MARK,"root":0,"caller":"request","left_ms":1})),
        decode_checked_request(raw_payload(MARK, b"")).map(drop),
        scopes(json!([{"scope":"under","at":MARK,"hook":MARK,"skip":[]}])),
        scopes(json!([{"scope":MARK,"at":"a","hook":"check","skip":[]}])),
        scopes(json!([{"scope":"under","at":"a","hook":"check","skip":[MARK]}])),
        scopes(json!([{"scope":"under","at":"a","hook":"check","skip":[],"revision":MARK}])),
    ];
    for (i, got) in bad.into_iter().enumerate() {
        let Err(e) = got else { panic!("case {i} was accepted") };
        assert!(!format!("{e} {e:?}").contains(MARK), "case {i}: {e}");
    }
}

/// The answer as the worker reads it: encoded, then decoded.
fn over_the_wire(a: Answer) -> DecodedAnswer {
    decode_answer(encode_answer(a, SITE_FRAME_CAP).unwrap().to_vec()).unwrap()
}

fn every_judge_answer_round_trips() {
    for verdict in [Verdict::Accepted, Verdict::Refused, Verdict::Failed, Verdict::Late] {
        let got = over_the_wire(judge_answer(3, verdict));
        assert!(matches!(got, DecodedAnswer::Ok { id: 3, .. }), "{got:?}");
        assert_eq!(read_judge_answer(got).unwrap(), verdict);
    }
}

fn every_prepare_answer_round_trips() {
    let big: Arc<[u8]> = vec![b'i'; MAX_REQUEST_BODY_BYTES].into();
    let accepted = [(Some(big), Some(7usize)), (Some(Arc::from(&b"null"[..])), None), (None, Some(1)), (None, None)];
    for (input, max_bytes) in accepted {
        let sent = PrepareVerdict::Accepted { input: input.clone(), max_bytes, ticket: 11 };
        let got = read_prepare_answer(over_the_wire(prepare_answer(4, sent))).unwrap();
        let input = input.map(|i| i.to_vec());
        assert_eq!(got, PrepareVerdict::Accepted { input, max_bytes, ticket: 11 });
    }
    fn unaccepted<B>() -> [PrepareVerdict<B>; 3] {
        [PrepareVerdict::Refused, PrepareVerdict::Failed, PrepareVerdict::Late]
    }
    for (sent, want) in unaccepted::<Arc<[u8]>>().into_iter().zip(unaccepted::<Vec<u8>>()) {
        assert_eq!(read_prepare_answer(over_the_wire(prepare_answer(5, sent))).unwrap(), want);
    }
}

/// The two ends only a preparation has: its own answers say them, a judge's answer cannot.
fn a_preparation_also_says_too_large_and_a_read_fault() {
    use crate::process_exec::StoreFaultKind;
    let faults = [
        StoreFaultKind::ListError,
        StoreFaultKind::ObjectRead,
        StoreFaultKind::ObjectIndex,
        StoreFaultKind::PolicyUnresolved,
        StoreFaultKind::Resetting,
    ];
    let too_large = read_prepare_answer(over_the_wire(prepare_answer(6, PrepareVerdict::TooLarge))).unwrap();
    assert_eq!(too_large, PrepareVerdict::TooLarge);
    assert!(read_judge_answer(over_the_wire(prepare_answer(6, PrepareVerdict::TooLarge))).is_err());
    for kind in faults {
        let got = read_prepare_answer(over_the_wire(prepare_answer(7, PrepareVerdict::Fault(kind)))).unwrap();
        assert_eq!(got, PrepareVerdict::Fault(kind));
        assert!(read_judge_answer(over_the_wire(prepare_answer(7, PrepareVerdict::Fault(kind)))).is_err());
    }
}

/// A route's verb name has no limit of its own, so the cap is on the path.
fn a_scope_cap_is_on_the_path_alone() {
    let route = |at: String| CoveredScope { scope: ScopeKind::Route, at, hook: HookType::Check, skip: vec![] };
    let long_verb = format!("{}:{}", "a".repeat(MAX_SCOPE_BYTES), "v".repeat(4096));
    let sent = [route(long_verb)];
    let prefix = encode_checked_request(&sent, 0, b"").unwrap();
    assert_eq!(decode_checked_request(prefix).unwrap().0, sent);
    let over = [route(format!("{}:v", "a".repeat(MAX_SCOPE_BYTES + 1)))];
    assert!(encode_checked_request(&over, 0, b"").is_err());
}

fn an_answer_of_another_shape_is_refused() {
    let ok = |mut fields: serde_json::Value, tail: &[u8]| {
        fields["id"] = json!(1);
        fields["ok"] = json!(true);
        DecodedAnswer::Ok { id: 1, fields, tail: tail.to_vec().into() }
    };
    let refused = || DecodedAnswer::Err { id: 1, code: "internal".into() };
    for bad in [
        refused(),
        ok(json!({}), b""),
        ok(json!({"verdict":"maybe"}), b""),
        ok(json!({"verdict":"accepted","subject":"a"}), b""),
        ok(json!({"verdict":"accepted"}), b"x"),
        ok(json!({"verdict":"accepted","ticket":1}), b""),
    ] {
        assert!(read_judge_answer(bad).is_err());
    }
    let over = vec![0u8; MAX_REQUEST_BODY_BYTES + 1];
    for bad in [
        refused(),
        ok(json!({"verdict":"accepted"}), b""),
        ok(json!({"verdict":"accepted","ticket":1}), b"x"),
        ok(json!({"verdict":"accepted","ticket":1,"input":true}), &over),
        ok(json!({"verdict":"accepted","ticket":1,"x":1}), b""),
        ok(json!({"verdict":"refused","ticket":1}), b""),
        ok(json!({"verdict":"failed","max_bytes":1}), b""),
        ok(json!({"verdict":"late","input":true}), b""),
        ok(json!({"verdict":"late"}), b"x"),
    ] {
        assert!(read_prepare_answer(bad).is_err());
    }
}

#[test]
fn site_payload_cases() {
    crate::tests::test_support::run_cases!(
        a_checked_request_round_trips_at_both_caps,
        a_checked_request_over_a_cap_is_refused_both_ways,
        a_scope_cap_is_on_the_path_alone,
        a_preparation_also_says_too_large_and_a_read_fault,
        a_judge_frame_round_trips_at_the_tail_cap,
        every_judged_kind_and_caller_round_trips,
        the_root_flag_round_trips_both_ways,
        a_prepare_frame_round_trips_at_the_tail_cap,
        a_judge_or_prepare_tail_over_the_cap_is_refused_both_ways,
        a_site_frame_over_its_cap_is_refused_from_the_header,
        the_largest_legal_head_fits,
        a_head_over_the_cap_is_refused_both_ways,
        a_malformed_head_is_refused_and_never_echoed,
        every_judge_answer_round_trips,
        every_prepare_answer_round_trips,
        an_answer_of_another_shape_is_refused,
    );
}
