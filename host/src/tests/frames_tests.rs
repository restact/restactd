//! restact#1511 B5 / #1495 T5: the framed query/answer channel between an isolation parent and its
//! worker (`crate::frames`, ADR-0119 amendment). Workers hold no compile-cache key and ask the parent
//! for verified artifacts over this channel, so the layer must be bounded in both directions before it
//! allocates, and an exchange must end at the request deadline whatever the worker or parent does.
//!
//! Assumed API (the implementer adds `pub(crate) mod frames;` to lib.rs):
//!   FrameType { Request=0, Query=1, Answer=2, Reply=3 }  (`from_byte`, `byte`)
//!   Frame { ty, payload }                                  payload excludes the type byte
//!   read_frame(&mut impl Read, cap_for: impl Fn(FrameType)->usize) -> Result<Frame, FrameError>
//!   write_frame(&mut impl Write, FrameType, &[u8]) -> Result<(), FrameError>
//!   QueryKind { Pairwise, Artifact };  Query { id: u64, kind, body: serde_json::Value }
//!   encode_query / decode_query, Answer::{Ok{id, fields, tail}, Err{id, code}}, encode_answer / decode_answer
//!   QueryBudget::new().charge(kind) -> Result<(), FrameError>;  PAIRWISE_QUERY_CAP, ARTIFACT_QUERY_CAP
//!   serve_exchange(child_stdout, child_stdin, deadline, &ExchangeLimits, answer) -> Result<Vec<u8>, ExchangeError>
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::VecDeque;
use std::io::{self, Cursor, Read, Write};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde_json::json;

use crate::frames::{
    decode_answer, decode_query, encode_answer, encode_query, read_frame, serve_exchange, write_frame, Answer,
    ExchangeError, ExchangeLimits, Frame, FrameError, FrameType, Query, QueryBudget, QueryKind,
    ARTIFACT_QUERY_CAP, PAIRWISE_QUERY_CAP,
};

const ALL_TYPES: [FrameType; 4] = [FrameType::Request, FrameType::Query, FrameType::Answer, FrameType::Reply];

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
    Answer::Ok { id: q.id, fields: json!({"id": q.id, "ok": true}), tail }
}

// ================= the frame layer =================

#[test]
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

#[test]
fn type_bytes_are_the_agreed_wire_values() {
    assert_eq!(
        ALL_TYPES.map(|t| t.byte()),
        [0, 1, 2, 3],
        "request 0, query 1, answer 2, reply 3"
    );
    assert_eq!(FrameType::from_byte(4), None);
}

#[test]
fn empty_payload_round_trips() {
    let mut wire = Vec::new();
    write_frame(&mut wire, FrameType::Reply, b"").unwrap();
    let f = read_frame(&mut Cursor::new(wire), cap(0)).unwrap();
    assert!(f.payload.is_empty());
}

#[test]
fn a_payload_at_exactly_the_cap_is_read_and_one_over_is_refused() {
    let mut wire = Vec::new();
    write_frame(&mut wire, FrameType::Reply, &[7u8; 100]).unwrap();
    assert_eq!(read_frame(&mut Cursor::new(wire.clone()), cap(100)).unwrap().payload.len(), 100);
    assert!(read_frame(&mut Cursor::new(wire), cap(99)).is_err());
}

#[test]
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

#[test]
fn the_cap_is_chosen_per_frame_type() {
    // Each type is capped on its own: a 100-byte payload passes where the cap allows it and fails where not.
    for ty in ALL_TYPES {
        let mut wire = Vec::new();
        write_frame(&mut wire, ty, &[0u8; 100]).unwrap();
        let only_this = move |t: FrameType| if t == ty { 100 } else { 0 };
        assert!(read_frame(&mut Cursor::new(wire.clone()), only_this).is_ok(), "{ty:?}");
        let all_but_this = move |t: FrameType| if t == ty { 99 } else { 1 << 20 };
        assert!(read_frame(&mut Cursor::new(wire), all_but_this).is_err(), "{ty:?}");
    }
}

#[test]
fn unknown_type_byte_is_an_error() {
    for b in [4u8, 5, 0x7f, 0xff] {
        let mut wire = header(1, b);
        wire.truncate(5);
        let err = read_frame(&mut Cursor::new(wire), cap(1024)).unwrap_err();
        assert!(matches!(err, FrameError::UnknownType(x) if x == b), "{b}: {err:?}");
    }
}

#[test]
fn truncated_length_is_an_error() {
    for n in 0..4 {
        let wire = header(10, 0)[..n].to_vec();
        assert!(read_frame(&mut Cursor::new(wire), cap(1024)).is_err(), "{n} length bytes");
    }
}

#[test]
fn eof_after_the_length_but_before_the_type_or_payload_is_an_error() {
    assert!(read_frame(&mut Cursor::new(5u32.to_be_bytes().to_vec()), cap(1024)).is_err());
    let mut wire = Vec::new();
    write_frame(&mut wire, FrameType::Reply, b"0123456789").unwrap();
    wire.truncate(wire.len() - 1);
    assert!(read_frame(&mut Cursor::new(wire), cap(1024)).is_err(), "payload one byte short");
}

#[test]
fn a_zero_length_frame_has_no_type_byte_and_is_an_error() {
    assert!(read_frame(&mut Cursor::new(0u32.to_be_bytes().to_vec()), cap(1024)).is_err());
}

#[test]
fn two_frames_back_to_back_read_in_order() {
    let mut wire = Vec::new();
    write_frame(&mut wire, FrameType::Query, b"a").unwrap();
    write_frame(&mut wire, FrameType::Reply, b"bb").unwrap();
    let mut c = Cursor::new(wire);
    assert_eq!(read_frame(&mut c, cap(16)).unwrap().payload, b"a");
    assert_eq!(read_frame(&mut c, cap(16)).unwrap().payload, b"bb");
}

// ---- queries ----

#[test]
fn query_round_trips_with_its_kind_and_arguments() {
    for kind in [QueryKind::Pairwise, QueryKind::Artifact] {
        let bytes = encode_query(7, kind, &json!({"sha": "ab12", "owner": "alice"})).unwrap();
        let q = decode_query(&bytes).unwrap();
        assert_eq!((q.id, q.kind), (7, kind));
        assert_eq!(q.body["sha"], "ab12");
    }
}

#[test]
fn query_json_over_4_kib_is_refused_both_ways() {
    let big = json!({"pad": "x".repeat(4096)});
    assert!(encode_query(1, QueryKind::Artifact, &big).is_err(), "encode");
    let raw = serde_json::to_vec(&json!({"id": 1, "kind": "artifact", "pad": "x".repeat(4096)})).unwrap();
    assert!(raw.len() > 4096);
    assert!(decode_query(&raw).is_err(), "decode");
}

#[test]
fn query_of_unknown_kind_is_refused() {
    let raw = serde_json::to_vec(&json!({"id": 1, "kind": "shell"})).unwrap();
    assert!(decode_query(&raw).is_err());
    assert!(decode_query(b"not json").is_err());
    assert!(decode_query(&serde_json::to_vec(&json!({"kind": "artifact"})).unwrap()).is_err(), "missing id");
}

// ---- answers ----

#[test]
fn answer_ok_round_trips_json_and_raw_tail() {
    let a = Answer::Ok { id: 9, fields: json!({"id": 9, "ok": true, "len": 3}), tail: vec![0, 255, 1] };
    let bytes = encode_answer(&a);
    // u32 BE json_len | json | tail
    let jl = u32::from_be_bytes(bytes[..4].try_into().unwrap()) as usize;
    assert_eq!(bytes.len(), 4 + jl + 3);
    assert_eq!(&bytes[4 + jl..], &[0, 255, 1]);
    match decode_answer(&bytes).unwrap() {
        Answer::Ok { id, fields, tail } => {
            assert_eq!((id, tail), (9, vec![0, 255, 1]));
            assert_eq!(fields["len"], 3);
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn answer_not_ok_decodes_to_a_code() {
    let bytes = encode_answer(&Answer::Err { id: 4, code: "not-deployed".into() });
    match decode_answer(&bytes).unwrap() {
        Answer::Err { id, code } => assert_eq!((id, code.as_str()), (4, "not-deployed")),
        other => panic!("{other:?}"),
    }
    // A hand-built ok:false with no tail decodes the same.
    let j = serde_json::to_vec(&json!({"id": 4, "ok": false, "code": "quota"})).unwrap();
    let mut raw = (j.len() as u32).to_be_bytes().to_vec();
    raw.extend(j);
    assert!(matches!(decode_answer(&raw).unwrap(), Answer::Err { code, .. } if code == "quota"));
}

#[test]
fn answer_with_a_json_length_past_the_payload_is_an_error() {
    let mut raw = 1000u32.to_be_bytes().to_vec();
    raw.extend(b"{}");
    assert!(decode_answer(&raw).is_err());
    assert!(decode_answer(&[0, 0]).is_err(), "shorter than the length prefix");
}

// ---- the per-kind count ----

#[test]
fn the_per_kind_caps_are_the_agreed_numbers() {
    assert_eq!((PAIRWISE_QUERY_CAP, ARTIFACT_QUERY_CAP), (256, 16));
}

#[test]
fn query_budget_counts_every_query_not_distinct_ones() {
    let mut b = QueryBudget::new();
    for i in 0..PAIRWISE_QUERY_CAP {
        b.charge(QueryKind::Pairwise).unwrap_or_else(|e| panic!("query {i}: {e:?}"));
    }
    // The same (identical) query again is still counted.
    assert!(b.charge(QueryKind::Pairwise).is_err(), "257th pairwise");
}

#[test]
fn query_budget_artifact_cap_is_16_and_kinds_are_counted_separately() {
    let mut b = QueryBudget::new();
    for _ in 0..ARTIFACT_QUERY_CAP {
        b.charge(QueryKind::Artifact).unwrap();
    }
    assert!(b.charge(QueryKind::Artifact).is_err(), "17th artifact");
    assert!(b.charge(QueryKind::Pairwise).is_ok(), "an exhausted artifact budget leaves pairwise alone");
}

// ================= the exchange driver =================

#[test]
fn a_reply_as_the_only_frame_is_returned() {
    let (r, mut w) = pipe();
    let (_stdin_r, stdin_w) = pipe();
    write_frame(&mut w, FrameType::Reply, b"the-reply").unwrap();
    let out = bounded(move || {
        serve_exchange(r, stdin_w, Instant::now() + Duration::from_secs(5), &limits(), |_| panic!("no query sent"))
    });
    assert_eq!(out.unwrap(), b"the-reply");
}

#[test]
fn queries_are_answered_in_order_then_the_reply_ends_the_exchange() {
    let (r, mut w) = pipe();
    let (mut stdin_r, stdin_w) = pipe();
    let worker = std::thread::spawn(move || {
        for id in 1..=2u64 {
            write_frame(&mut w, FrameType::Query, &encode_query(id, QueryKind::Artifact, &json!({"sha": "s"})).unwrap())
                .unwrap();
            let f = read_frame(&mut stdin_r, cap(1 << 20)).unwrap();
            assert_eq!(f.ty, FrameType::Answer);
            match decode_answer(&f.payload).unwrap() {
                Answer::Ok { id: got, tail, .. } => assert_eq!((got, tail), (id, vec![id as u8; 3])),
                other => panic!("{other:?}"),
            }
        }
        write_frame(&mut w, FrameType::Reply, b"done").unwrap();
    });
    let seen = Arc::new(Mutex::new(Vec::new()));
    let s2 = seen.clone();
    let out = bounded(move || {
        serve_exchange(r, stdin_w, Instant::now() + Duration::from_secs(5), &limits(), move |q: Query| {
            s2.lock().unwrap().push((q.id, q.kind));
            ok_answer(&q, vec![q.id as u8; 3])
        })
    });
    worker.join().unwrap();
    assert_eq!(out.unwrap(), b"done");
    assert_eq!(*seen.lock().unwrap(), vec![(1, QueryKind::Artifact), (2, QueryKind::Artifact)]);
}

#[test]
fn a_worker_that_queries_then_stalls_ends_at_the_deadline() {
    let (r, mut w) = pipe();
    let (_stdin_r, stdin_w) = pipe();
    write_frame(&mut w, FrameType::Query, &encode_query(1, QueryKind::Artifact, &json!({})).unwrap()).unwrap();
    let t0 = Instant::now();
    let deadline = t0 + Duration::from_millis(400);
    // `w` stays open and silent: the worker is alive but never sends its reply.
    let out = bounded(move || {
        let res = serve_exchange(r, stdin_w, deadline, &limits(), |q| ok_answer(&q, vec![]));
        drop(w);
        res
    });
    assert!(matches!(out, Err(ExchangeError::Deadline)), "{out:?}");
    assert!(t0.elapsed() < Duration::from_secs(5), "returned at the deadline, not at some later event");
}

#[test]
fn a_query_arriving_after_the_deadline_is_not_answered() {
    let (r, mut w) = pipe();
    let (_stdin_r, stdin_w) = pipe();
    let deadline = Instant::now() + Duration::from_millis(150);
    let late = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(500));
        let _ = write_frame(&mut w, FrameType::Query, &encode_query(1, QueryKind::Artifact, &json!({})).unwrap());
        w
    });
    let calls = Arc::new(Mutex::new(0));
    let c2 = calls.clone();
    let out = bounded(move || {
        serve_exchange(r, stdin_w, deadline, &limits(), move |q| {
            *c2.lock().unwrap() += 1;
            ok_answer(&q, vec![])
        })
    });
    let _w = late.join().unwrap();
    assert!(matches!(out, Err(ExchangeError::Deadline)), "{out:?}");
    assert_eq!(*calls.lock().unwrap(), 0, "a late query must not reach the answerer (it could start a compile)");
}

#[test]
fn a_deadline_already_past_refuses_a_waiting_query() {
    let (r, mut w) = pipe();
    let (_stdin_r, stdin_w) = pipe();
    write_frame(&mut w, FrameType::Query, &encode_query(1, QueryKind::Artifact, &json!({})).unwrap()).unwrap();
    let past = Instant::now() - Duration::from_millis(1);
    let out = bounded(move || {
        let res = serve_exchange(r, stdin_w, past, &limits(), |_| panic!("answered after the deadline"));
        drop(w);
        res
    });
    assert!(matches!(out, Err(ExchangeError::Deadline)), "{out:?}");
}

#[test]
fn a_worker_that_dies_without_a_reply_is_an_error_not_an_empty_reply() {
    let (r, mut w) = pipe();
    let (_stdin_r, stdin_w) = pipe();
    write_frame(&mut w, FrameType::Query, &encode_query(1, QueryKind::Artifact, &json!({})).unwrap()).unwrap();
    drop(w);
    let out = bounded(move || {
        serve_exchange(r, stdin_w, Instant::now() + Duration::from_secs(5), &limits(), |q| ok_answer(&q, vec![]))
    });
    assert!(out.is_err(), "EOF before a reply frame");
}

#[test]
fn a_parent_that_dies_mid_query_leaves_the_worker_with_an_error() {
    // The worker side of the channel: it sent a query and waits for the answer on stdin. The parent
    // vanishing must surface as an error from read_frame, never a hang or a fabricated frame.
    let (mut stdin_r, stdin_w) = pipe();
    let worker = std::thread::spawn(move || read_frame(&mut stdin_r, cap(1 << 20)));
    std::thread::sleep(Duration::from_millis(50));
    drop(stdin_w);
    assert!(bounded(move || worker.join().unwrap()).is_err());
}

#[test]
fn a_parent_that_dies_halfway_through_an_answer_leaves_the_worker_with_an_error() {
    let (mut stdin_r, mut stdin_w) = pipe();
    let mut full = Vec::new();
    write_frame(&mut full, FrameType::Answer, &encode_answer(&Answer::Ok { id: 1, fields: json!({}), tail: vec![1; 64] }))
        .unwrap();
    stdin_w.write_all(&full[..full.len() / 2]).unwrap();
    drop(stdin_w);
    assert!(read_frame(&mut stdin_r, cap(1 << 20)).is_err());
}

#[test]
fn a_worker_that_stops_reading_answers_is_an_error_not_a_panic() {
    let (r, mut w) = pipe();
    let (stdin_r, stdin_w) = pipe();
    drop(stdin_r);
    write_frame(&mut w, FrameType::Query, &encode_query(1, QueryKind::Artifact, &json!({})).unwrap()).unwrap();
    let out = bounded(move || {
        let res = serve_exchange(r, stdin_w, Instant::now() + Duration::from_secs(5), &limits(), |q| {
            ok_answer(&q, vec![1])
        });
        drop(w);
        res
    });
    assert!(out.is_err());
}

#[test]
fn a_query_of_an_unknown_kind_is_refused_and_never_reaches_the_answerer() {
    let (r, mut w) = pipe();
    let (_stdin_r, stdin_w) = pipe();
    let raw = serde_json::to_vec(&json!({"id": 1, "kind": "shell", "cmd": "id"})).unwrap();
    write_frame(&mut w, FrameType::Query, &raw).unwrap();
    let out = bounded(move || {
        let res = serve_exchange(r, stdin_w, Instant::now() + Duration::from_secs(5), &limits(), |_| {
            panic!("an unknown kind reached the answerer")
        });
        drop(w);
        res
    });
    assert!(out.is_err());
}

#[test]
fn an_unknown_frame_type_from_the_worker_ends_the_exchange() {
    let (r, mut w) = pipe();
    let (_stdin_r, stdin_w) = pipe();
    w.write_all(&header(1, 9)).unwrap();
    let out = bounded(move || {
        let res = serve_exchange(r, stdin_w, Instant::now() + Duration::from_secs(5), &limits(), |_| panic!());
        drop(w);
        res
    });
    assert!(out.is_err());
}

#[test]
fn a_worker_may_not_send_a_request_or_answer_frame_to_the_parent() {
    // Only query and reply travel worker to parent; anything else is a protocol violation.
    for ty in [FrameType::Request, FrameType::Answer] {
        let (r, mut w) = pipe();
        let (_stdin_r, stdin_w) = pipe();
        write_frame(&mut w, ty, b"{}").unwrap();
        let out = bounded(move || {
            let res = serve_exchange(r, stdin_w, Instant::now() + Duration::from_secs(5), &limits(), |_| panic!());
            drop(w);
            res
        });
        assert!(out.is_err(), "{ty:?}");
    }
}

#[test]
fn an_oversize_query_or_reply_from_the_worker_is_refused_without_reading_the_body() {
    let (r, mut w) = pipe();
    let (_stdin_r, stdin_w) = pipe();
    w.write_all(&header(5000, FrameType::Query.byte())).unwrap(); // > 4 KiB, no body
    let out = bounded(move || {
        let res = serve_exchange(r, stdin_w, Instant::now() + Duration::from_secs(5), &limits(), |_| panic!());
        drop(w);
        res
    });
    assert!(out.is_err(), "query over 4 KiB");

    let (r, mut w) = pipe();
    let (_stdin_r, stdin_w) = pipe();
    w.write_all(&header(64 * 1024 + 2, FrameType::Reply.byte())).unwrap();
    let out = bounded(move || {
        let res = serve_exchange(r, stdin_w, Instant::now() + Duration::from_secs(5), &limits(), |_| panic!());
        drop(w);
        res
    });
    assert!(out.is_err(), "reply over the stdout limit");
}

#[test]
fn an_answer_over_the_artifact_cap_is_never_delivered() {
    let (r, mut w) = pipe();
    let (mut stdin_r, stdin_w) = pipe();
    let mut lim = limits();
    lim.artifact_answer_cap = 1024;
    write_frame(&mut w, FrameType::Query, &encode_query(1, QueryKind::Artifact, &json!({})).unwrap()).unwrap();
    let out = bounded(move || {
        let res = serve_exchange(r, stdin_w, Instant::now() + Duration::from_secs(5), &lim, |q| {
            ok_answer(&q, vec![0u8; 4096])
        });
        drop(w);
        res
    });
    assert!(out.is_err(), "the parent must not send what the worker's own cap would refuse");
    // The worker end sees either nothing or a bounded frame, never the 4 KiB tail.
    let mut got = Vec::new();
    stdin_r.read_to_end(&mut got).unwrap();
    assert!(got.len() < 4096, "oversize artifact bytes reached the worker pipe: {}", got.len());
}

#[test]
fn the_17th_artifact_query_ends_the_exchange_and_is_not_answered() {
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
        serve_exchange(r, stdin_w, Instant::now() + Duration::from_secs(5), &limits(), move |q| {
            *c2.lock().unwrap() += 1;
            ok_answer(&q, vec![])
        })
    });
    let _w = feeder.join().unwrap();
    assert!(out.is_err());
    assert_eq!(*calls.lock().unwrap(), ARTIFACT_QUERY_CAP, "exactly 16 answered, the 17th refused");
}

#[test]
fn an_ok_false_answer_is_forwarded_so_the_worker_can_trap_the_asking_frame() {
    let (r, mut w) = pipe();
    let (mut stdin_r, stdin_w) = pipe();
    let worker = std::thread::spawn(move || {
        write_frame(&mut w, FrameType::Query, &encode_query(3, QueryKind::Artifact, &json!({})).unwrap()).unwrap();
        let f = read_frame(&mut stdin_r, cap(1 << 20)).unwrap();
        let a = decode_answer(&f.payload).unwrap();
        write_frame(&mut w, FrameType::Reply, b"after-refusal").unwrap();
        a
    });
    let out = bounded(move || {
        serve_exchange(r, stdin_w, Instant::now() + Duration::from_secs(5), &limits(), |q| Answer::Err {
            id: q.id,
            code: "not-deployed".into(),
        })
    });
    assert!(matches!(worker.join().unwrap(), Answer::Err { id: 3, code } if code == "not-deployed"));
    assert_eq!(out.unwrap(), b"after-refusal");
}

// ================= end to end: need the #1393 seam in process_exec / wasm_exec =================

#[test]
#[ignore = "needs #1393's lazy.rs accessor and B5a/B5b wiring"]
fn a_worker_has_no_compile_cache_key_or_key_file_and_still_runs_a_js_verb() {
    // Spawn under process isolation: the worker env and WireRequest carry no RESTACT_COMPILE_CACHE_KEY or key
    // path, <root>/key is unreadable from it, and a JS verb still answers 200 through the artifact channel.
    unimplemented!("B5b");
}

#[test]
#[ignore = "needs #1393's lazy.rs accessor and B5a wiring"]
fn an_artifact_answer_is_sealed_under_a_per_boot_key_and_a_forged_one_fails_open() {
    // The artifact answer opens under the parent's K_b, differs from the on-disk entry's seal, and a copy
    // with one flipped byte or sealed under any other key is refused before deserialize.
    unimplemented!("B5a");
}
