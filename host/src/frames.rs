//! The framed query/answer channel between an isolation parent and its worker
//!
//! The length-prefixed parent-worker frame protocol: the worker asks the parent, over its stdio, for
//! what it does not hold.
//! Both directions are bounded before anything is allocated, and one deadline covers the whole exchange.
//!
//! Wire: `u32` big-endian length (counting the type byte and the payload), a type byte, the payload.
//! Worker to parent carries `query`, `commit` and `reply`; parent to worker carries `request` and `answer`.

use std::io::{self, Read, Write};
use std::sync::{Arc, Mutex, OnceLock};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Map, Value};

use crate::sync::LockExt as _;

/// A query's JSON may not exceed this, so a worker cannot make the parent parse or buffer more.
pub(crate) const QUERY_JSON_CAP: usize = 4 * 1024;
/// Each kind's cap counts every query, not only distinct ones, because a well-behaved worker
/// memoizes: the cap bounds the parent's work even before the deadline.
pub(crate) const PAIRWISE_QUERY_CAP: usize = 256;
/// Covers a legal call tree (compose depth 8 times fan-out 16, wasm_exec.rs) plus the two runners;
/// the one deadline bounds the rest. One answer is in flight at a time.
pub(crate) const ARTIFACT_QUERY_CAP: usize = 256;
/// A frame's payload is read in steps of this size, so the buffer tracks the bytes that arrived.
const READ_CHUNK: usize = 64 * 1024;

/// How far a `commit` notice moves the kill deadline past its arrival (ADR-0183): long enough for a slow disk to
/// finish a batch, short enough that a worker which never finishes is still killed. Not configurable.
pub(crate) const COMMIT_GRACE: Duration = Duration::from_secs(5);
/// The kill deadline never moves past the original plus this, however many notices arrive, so a compromised
/// worker gains at most this much wall clock.
pub(crate) const COMMIT_GRACE_CAP: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FrameType {
    Request,
    Query,
    Answer,
    Reply,
    /// Worker to parent, empty: the worker is about to write its atomic write set (ADR-0183).
    Commit,
}

impl FrameType {
    pub(crate) fn byte(self) -> u8 {
        match self {
            FrameType::Request => 0,
            FrameType::Query => 1,
            FrameType::Answer => 2,
            FrameType::Reply => 3,
            FrameType::Commit => 4,
        }
    }

    pub(crate) fn from_byte(b: u8) -> Option<FrameType> {
        match b {
            0 => Some(FrameType::Request),
            1 => Some(FrameType::Query),
            2 => Some(FrameType::Answer),
            3 => Some(FrameType::Reply),
            4 => Some(FrameType::Commit),
            _ => None,
        }
    }
}

/// `payload` excludes the type byte.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Frame {
    pub(crate) ty: FrameType,
    pub(crate) payload: Vec<u8>,
}

#[derive(Debug)]
pub(crate) enum FrameError {
    Io(io::Error),
    UnknownType(u8),
    TooLarge { ty: FrameType, len: usize, cap: usize },
    Malformed(&'static str),
    /// The kind's query count is spent.
    Budget(QueryKind),
}

impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FrameError::Io(e) => write!(f, "frame i/o: {e}"),
            FrameError::UnknownType(b) => write!(f, "unknown frame type {b}"),
            FrameError::TooLarge { ty, len, cap } => write!(f, "{ty:?} frame of {len} bytes exceeds its {cap}-byte cap"),
            FrameError::Malformed(why) => write!(f, "malformed frame: {why}"),
            FrameError::Budget(kind) => write!(f, "{} query count exhausted", kind.as_str()),
        }
    }
}

impl From<io::Error> for FrameError {
    fn from(e: io::Error) -> Self {
        FrameError::Io(e)
    }
}

/// Reads one frame. The type byte and the per-type cap are checked from the 5-byte header alone, so
/// a hostile length never reaches an allocation.
pub(crate) fn read_frame<R: Read>(r: &mut R, cap_for: impl Fn(FrameType) -> usize) -> Result<Frame, FrameError> {
    let mut head = [0u8; 4];
    r.read_exact(&mut head)?;
    let len = u32::from_be_bytes(head) as usize;
    if len == 0 {
        return Err(FrameError::Malformed("zero-length frame has no type byte"));
    }
    let mut tb = [0u8; 1];
    r.read_exact(&mut tb)?;
    let ty = FrameType::from_byte(tb[0]).ok_or(FrameError::UnknownType(tb[0]))?;
    let payload_len = len - 1;
    let cap = cap_for(ty);
    if payload_len > cap {
        return Err(FrameError::TooLarge { ty, len: payload_len, cap });
    }
    // Grow by what is about to be read, never by the claimed length: a peer that claims a large frame
    // and sends little costs one chunk, not the claim.
    let mut payload = Vec::new();
    let mut chunk = vec![0u8; payload_len.min(READ_CHUNK)];
    while payload.len() < payload_len {
        let want = (payload_len - payload.len()).min(READ_CHUNK);
        match r.read(&mut chunk[..want]) {
            Ok(0) => return Err(FrameError::Io(io::ErrorKind::UnexpectedEof.into())),
            Ok(n) => payload.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(Frame { ty, payload })
}

/// A reply frame as a worker writes it, for tests that stand in for a worker.
#[cfg(test)]
pub(crate) fn reply_frame(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    write_frame(&mut out, FrameType::Reply, payload).expect("a Vec takes any frame");
    out
}

pub(crate) fn write_frame<W: Write>(w: &mut W, ty: FrameType, payload: &[u8]) -> Result<(), FrameError> {
    write_frame_parts(w, ty, &[payload])
}

/// Writes one frame whose payload is the concatenation of `parts`, each as its own write, so a large
/// part is never joined with another into a second buffer.
pub(crate) fn write_frame_parts<W: Write>(w: &mut W, ty: FrameType, parts: &[&[u8]]) -> Result<(), FrameError> {
    let payload_len = parts.iter().fold(0usize, |n, p| n.saturating_add(p.len()));
    let len = payload_len
        .checked_add(1)
        .and_then(|n| u32::try_from(n).ok())
        .ok_or(FrameError::TooLarge { ty, len: payload_len, cap: u32::MAX as usize - 1 })?;
    let mut head = [0u8; 5];
    head[..4].copy_from_slice(&len.to_be_bytes());
    head[4] = ty.byte();
    w.write_all(&head)?;
    for p in parts {
        w.write_all(p)?;
    }
    w.flush()?;
    Ok(())
}

// ---- queries ----

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum QueryKind {
    Pairwise,
    Artifact,
}

impl QueryKind {
    fn as_str(self) -> &'static str {
        match self {
            QueryKind::Pairwise => "pairwise",
            QueryKind::Artifact => "artifact",
        }
    }

    /// How many queries of this kind one exchange may make.
    fn count_cap(self) -> usize {
        match self {
            QueryKind::Pairwise => PAIRWISE_QUERY_CAP,
            QueryKind::Artifact => ARTIFACT_QUERY_CAP,
        }
    }

    fn parse(s: &str) -> Option<QueryKind> {
        match s {
            "pairwise" => Some(QueryKind::Pairwise),
            "artifact" => Some(QueryKind::Artifact),
            _ => None,
        }
    }
}

/// `body` is the query's remaining members once `id` and `kind` are taken out.
#[derive(Debug, Clone)]
pub(crate) struct Query {
    pub(crate) id: u64,
    pub(crate) kind: QueryKind,
    pub(crate) body: Value,
}

/// A query is the JSON `{id, kind, ...body}`; `body` must be an object (or null) that does not itself
/// name `id` or `kind`.
pub(crate) fn encode_query(id: u64, kind: QueryKind, body: &Value) -> Result<Vec<u8>, FrameError> {
    let mut obj = match body {
        Value::Object(m) => m.clone(),
        Value::Null => Map::new(),
        _ => return Err(FrameError::Malformed("query body is not an object")),
    };
    if obj.contains_key("id") || obj.contains_key("kind") {
        return Err(FrameError::Malformed("query body names a reserved member"));
    }
    obj.insert("id".into(), id.into());
    obj.insert("kind".into(), kind.as_str().into());
    let bytes = serde_json::to_vec(&Value::Object(obj)).map_err(|_| FrameError::Malformed("query is not JSON"))?;
    if bytes.len() > QUERY_JSON_CAP {
        return Err(FrameError::TooLarge { ty: FrameType::Query, len: bytes.len(), cap: QUERY_JSON_CAP });
    }
    Ok(bytes)
}

pub(crate) fn decode_query(raw: &[u8]) -> Result<Query, FrameError> {
    if raw.len() > QUERY_JSON_CAP {
        return Err(FrameError::TooLarge { ty: FrameType::Query, len: raw.len(), cap: QUERY_JSON_CAP });
    }
    let mut v: Value = serde_json::from_slice(raw).map_err(|_| FrameError::Malformed("query is not JSON"))?;
    let obj = v.as_object_mut().ok_or(FrameError::Malformed("query is not an object"))?;
    let id = obj
        .remove("id")
        .and_then(|i| i.as_u64())
        .ok_or(FrameError::Malformed("query has no integer id"))?;
    let kind = obj
        .remove("kind")
        .and_then(|k| k.as_str().and_then(QueryKind::parse))
        .ok_or(FrameError::Malformed("query kind is unknown"))?;
    Ok(Query { id, kind, body: v })
}

// ---- answers ----

/// What the parent sends. On the wire an answer is `u32 json_len | json | raw tail`: the JSON is
/// `{id, ok:true, ...fields}` or `{id, ok:false, code}`, and the worker traps the asking frame
/// `internal` on `ok:false`. `fields` must be an object.
#[derive(Debug)]
pub(crate) enum Answer {
    Ok { id: u64, fields: Value, tail: Arc<[u8]> },
    Err { id: u64, code: String },
}

impl Answer {
    fn id(&self) -> u64 {
        match self {
            Answer::Ok { id, .. } | Answer::Err { id, .. } => *id,
        }
    }
}

/// What the worker reads: the same answer with the tail as the buffer it arrived in.
#[derive(Debug)]
pub(crate) enum DecodedAnswer {
    Ok { id: u64, fields: Value, tail: Vec<u8> },
    Err { id: u64, code: String },
}

/// An answer ready to write: the small length-prefixed JSON and the tail, which is shared, never copied.
#[derive(Debug)]
pub(crate) struct EncodedAnswer {
    prefix: Vec<u8>,
    tail: Arc<[u8]>,
}

impl EncodedAnswer {
    fn parts(&self) -> [&[u8]; 2] {
        [&self.prefix, &self.tail]
    }

    #[cfg(test)]
    pub(crate) fn to_vec(&self) -> Vec<u8> {
        [&self.prefix[..], &self.tail[..]].concat()
    }
}

/// `id` and `ok` are always taken from the variant, never from `fields`. The encoded size is checked
/// against `cap` once the JSON is serialized and before anything is built around the tail.
pub(crate) fn encode_answer(a: Answer, cap: usize) -> Result<EncodedAnswer, FrameError> {
    let (json, tail): (Map<String, Value>, Arc<[u8]>) = match a {
        Answer::Ok { id, fields, tail } => {
            let Value::Object(mut m) = fields else {
                return Err(FrameError::Malformed("answer fields are not an object"));
            };
            m.insert("id".into(), id.into());
            m.insert("ok".into(), true.into());
            (m, tail)
        }
        Answer::Err { id, code } => {
            let mut m = Map::new();
            m.insert("id".into(), id.into());
            m.insert("ok".into(), false.into());
            m.insert("code".into(), code.into());
            (m, Arc::from(Vec::new()))
        }
    };
    let mut prefix = vec![0u8; 4];
    serde_json::to_writer(&mut prefix, &Value::Object(json)).map_err(|_| FrameError::Malformed("answer is not JSON"))?;
    let size = prefix.len().saturating_add(tail.len());
    if size > cap {
        return Err(FrameError::TooLarge { ty: FrameType::Answer, len: size, cap });
    }
    let json_len = u32::try_from(prefix.len() - 4)
        .map_err(|_| FrameError::TooLarge { ty: FrameType::Answer, len: prefix.len() - 4, cap: u32::MAX as usize })?;
    prefix[..4].copy_from_slice(&json_len.to_be_bytes());
    Ok(EncodedAnswer { prefix, tail })
}

/// Splits the payload in place: the JSON is parsed off its front and the tail stays in the buffer
/// that arrived, never copied out.
pub(crate) fn decode_answer(mut raw: Vec<u8>) -> Result<DecodedAnswer, FrameError> {
    let json_len = raw
        .first_chunk::<4>()
        .map(|b| u32::from_be_bytes(*b) as usize)
        .ok_or(FrameError::Malformed("answer shorter than its length prefix"))?;
    let json_end = 4usize
        .checked_add(json_len)
        .filter(|&end| end <= raw.len())
        .ok_or(FrameError::Malformed("answer json length past the payload"))?;
    let v: Value = serde_json::from_slice(&raw[4..json_end]).map_err(|_| FrameError::Malformed("answer is not JSON"))?;
    let id = v.get("id").and_then(Value::as_u64).ok_or(FrameError::Malformed("answer has no integer id"))?;
    let ok = v.get("ok").and_then(Value::as_bool).ok_or(FrameError::Malformed("answer has no ok flag"))?;
    if ok {
        raw.drain(..json_end);
        return Ok(DecodedAnswer::Ok { id, fields: v, tail: raw });
    }
    let code = v
        .get("code")
        .and_then(Value::as_str)
        .ok_or(FrameError::Malformed("ok:false answer has no code"))?
        .to_string();
    Ok(DecodedAnswer::Err { id, code })
}

// ---- the per-kind count ----

#[derive(Debug, Default)]
pub(crate) struct QueryBudget {
    pairwise: usize,
    artifact: usize,
}

impl QueryBudget {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Counts one query of `kind`, refusing the one past the kind's cap.
    pub(crate) fn charge(&mut self, kind: QueryKind) -> Result<(), FrameError> {
        let used = match kind {
            QueryKind::Pairwise => &mut self.pairwise,
            QueryKind::Artifact => &mut self.artifact,
        };
        if *used >= kind.count_cap() {
            return Err(FrameError::Budget(kind));
        }
        *used += 1;
        Ok(())
    }
}

// ---- the exchange driver ----

/// The caps the parent applies, per direction: `reply_cap` to what the worker sends, the answer caps
/// to what the parent sends (the same numbers the worker applies to its own reads).
#[derive(Debug, Clone, Copy)]
pub(crate) struct ExchangeLimits {
    pub(crate) reply_cap: usize,
    pub(crate) pairwise_answer_cap: usize,
    pub(crate) artifact_answer_cap: usize,
}

impl ExchangeLimits {
    fn answer_cap(&self, kind: QueryKind) -> usize {
        match kind {
            QueryKind::Pairwise => self.pairwise_answer_cap,
            QueryKind::Artifact => self.artifact_answer_cap,
        }
    }
}

/// The one deadline that covers an exchange and the worker's kill. A `commit` notice moves it later, within a
/// cap fixed at construction (ADR-0183); the caller reads the final value after the exchange to time the kill.
#[derive(Debug, Clone)]
pub(crate) struct ExchangeDeadline {
    state: Arc<Mutex<DeadlineState>>,
}

#[derive(Debug)]
struct DeadlineState {
    at: Instant,
    /// The latest `at` a notice may reach; equal to `at` when the exchange takes no notice.
    cap: Instant,
    grace: Duration,
    notified: bool,
}

impl ExchangeDeadline {
    /// A deadline a `commit` notice moves to now plus `grace`, never past `at` plus `max_extra`.
    pub(crate) fn with_commit_grace(at: Instant, grace: Duration, max_extra: Duration) -> Self {
        ExchangeDeadline { state: Arc::new(Mutex::new(DeadlineState { at, cap: at + max_extra, grace, notified: false })) }
    }

    pub(crate) fn at(&self) -> Instant {
        self.state.lock_safe().at
    }

    /// Whether a `commit` notice arrived, so a kill at the deadline may have cut a write in progress.
    pub(crate) fn commit_noticed(&self) -> bool {
        self.state.lock_safe().notified
    }

    /// Moves the deadline to `now + grace` when that is later, and no later than the cap. A notice after the
    /// deadline moves nothing: the exchange has ended by then.
    pub(crate) fn commit_notice(&self, now: Instant) {
        let mut st = self.state.lock_safe();
        st.notified = true;
        if now >= st.at {
            return;
        }
        let want = (now + st.grace).min(st.cap);
        if want > st.at {
            st.at = want;
        }
    }
}

/// A plain deadline: `commit` notices are accepted and move nothing.
impl From<Instant> for ExchangeDeadline {
    fn from(at: Instant) -> Self {
        ExchangeDeadline::with_commit_grace(at, Duration::ZERO, Duration::ZERO)
    }
}

#[derive(Debug)]
pub(crate) enum ExchangeError {
    /// The request deadline passed before the reply, or before a query could be answered or its
    /// answer written.
    Deadline,
    /// A read or write failed, a frame was oversize or of an unknown type, a query was malformed or
    /// over its kind's count, or the worker closed its stdout before a reply.
    Frame(FrameError),
    /// The worker sent a frame type that only the parent may send.
    Violation(&'static str),
    /// The answerer produced an answer over the kind's cap or not encodable, or answered a different id.
    BadAnswer(&'static str),
}

impl std::fmt::Display for ExchangeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ExchangeError::Deadline => f.write_str("request deadline passed during the worker exchange"),
            ExchangeError::Frame(e) => e.fmt(f),
            ExchangeError::Violation(why) | ExchangeError::BadAnswer(why) => f.write_str(why),
        }
    }
}

impl From<FrameError> for ExchangeError {
    fn from(e: FrameError) -> Self {
        ExchangeError::Frame(e)
    }
}

fn eof() -> ExchangeError {
    ExchangeError::Frame(FrameError::Io(io::ErrorKind::UnexpectedEof.into()))
}

fn broken_pipe() -> ExchangeError {
    ExchangeError::Frame(FrameError::Io(io::ErrorKind::BrokenPipe.into()))
}

/// Writes answers on its own thread so a worker that stops reading stdin cannot hold the exchange
/// past its deadline. A write blocked on a full pipe keeps its answer and the pipe's write end until
/// the last reader closes, so the caller must kill the worker and anything it forked.
struct AnswerWriter {
    tx: SyncSender<EncodedAnswer>,
    done: Receiver<Result<(), FrameError>>,
}

struct LazyWriter<W> {
    idle: Option<W>,
    running: Option<AnswerWriter>,
}

impl<W: Write + Send + 'static> LazyWriter<W> {
    fn send(&mut self, answer: EncodedAnswer, deadline: Instant) -> Result<(), ExchangeError> {
        if self.running.is_none() {
            let mut w = self.idle.take().ok_or_else(broken_pipe)?;
            let (tx, rx) = sync_channel::<EncodedAnswer>(1);
            let (done_tx, done) = sync_channel::<Result<(), FrameError>>(1);
            thread::Builder::new()
                .name("frames-writer".into())
                .spawn(move || {
                    for answer in rx {
                        let res = write_frame_parts(&mut w, FrameType::Answer, &answer.parts());
                        drop(answer);
                        let failed = res.is_err();
                        if done_tx.send(res).is_err() || failed {
                            break;
                        }
                    }
                })
                .map_err(|e| ExchangeError::Frame(FrameError::Io(e)))?;
            self.running = Some(AnswerWriter { tx, done });
        }
        let run = self.running.as_ref().ok_or_else(broken_pipe)?;
        run.tx.send(answer).map_err(|_| broken_pipe())?;
        match run.done.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(ExchangeError::Frame(e)),
            Err(RecvTimeoutError::Timeout) => Err(ExchangeError::Deadline),
            Err(RecvTimeoutError::Disconnected) => Err(broken_pipe()),
        }
    }
}

/// Handles one `query` payload: decode, charge, check the deadline, run `answer`, encode under the
/// kind's cap. `answer` is never called at or after `deadline`, and an answer that finishes after it
/// is dropped unsent.
pub(crate) fn answer_query(
    payload: &[u8],
    budget: &mut QueryBudget,
    deadline: Instant,
    limits: &ExchangeLimits,
    answer: &mut impl FnMut(Query) -> Answer,
) -> Result<EncodedAnswer, ExchangeError> {
    let q = decode_query(payload)?;
    budget.charge(q.kind)?;
    if Instant::now() >= deadline {
        return Err(ExchangeError::Deadline);
    }
    let (id, cap) = (q.id, limits.answer_cap(q.kind));
    let ans = answer(q);
    if ans.id() != id {
        return Err(ExchangeError::BadAnswer("answer id differs from the query's"));
    }
    // The worker refuses an answer over its cap; sending one only wastes the pipe.
    let encoded = encode_answer(ans, cap).map_err(|e| match e {
        FrameError::TooLarge { .. } => ExchangeError::BadAnswer("answer over the kind's cap"),
        FrameError::Malformed(why) => ExchangeError::BadAnswer(why),
        other => ExchangeError::Frame(other),
    })?;
    if Instant::now() >= deadline {
        return Err(ExchangeError::Deadline);
    }
    Ok(encoded)
}

/// Drives one worker's stdout until its `reply`, answering each `query` on its stdin.
///
/// One query is outstanding at a time (the next is acted on only after the previous answer is
/// written), and every query is charged to the per-kind count before `answer` runs. `answer` runs on
/// the calling thread, so the caller bounds its own work (a compile on a miss) by the same deadline.
///
/// The worker's stdout is read on a helper thread so the deadline holds against a silent worker. The
/// reader runs at most two capped frames ahead (one queued, one blocked in `send`) and stops after a
/// non-query frame; after the deadline it holds the pipe and those frames until the child is killed.
pub(crate) fn serve_exchange<R, W>(
    child_stdout: R,
    child_stdin: W,
    deadline: impl Into<ExchangeDeadline>,
    limits: &ExchangeLimits,
    mut answer: impl FnMut(Query) -> Answer,
) -> Result<Vec<u8>, ExchangeError>
where
    R: Read + Send + 'static,
    W: Write + Send + 'static,
{
    let deadline: ExchangeDeadline = deadline.into();
    let reply_cap = limits.reply_cap;
    // Only `query`, `commit` and `reply` may arrive from the worker; a cap of 0 refuses a payload on the others
    // from the header (a `commit` carries none), and an empty one is rejected below.
    let worker_cap = move |ty: FrameType| match ty {
        FrameType::Query => QUERY_JSON_CAP,
        FrameType::Reply => reply_cap,
        FrameType::Request | FrameType::Answer | FrameType::Commit => 0,
    };
    let (tx, rx) = sync_channel::<Result<Frame, FrameError>>(1);
    thread::Builder::new()
        .name("frames-reader".into())
        .spawn(move || {
            let mut out = child_stdout;
            loop {
                let res = read_frame(&mut out, worker_cap);
                let more = matches!(&res, Ok(f) if matches!(f.ty, FrameType::Query | FrameType::Commit));
                if tx.send(res).is_err() || !more {
                    break;
                }
            }
        })
        .map_err(|e| ExchangeError::Frame(FrameError::Io(e)))?;

    let mut budget = QueryBudget::new();
    let mut writer = LazyWriter { idle: Some(child_stdin), running: None };
    loop {
        let at = deadline.at();
        let frame = match rx.recv_timeout(at.saturating_duration_since(Instant::now())) {
            Ok(Ok(f)) => f,
            Ok(Err(e)) => return Err(ExchangeError::Frame(e)),
            Err(RecvTimeoutError::Timeout) => return Err(ExchangeError::Deadline),
            Err(RecvTimeoutError::Disconnected) => return Err(eof()),
        };
        match frame.ty {
            FrameType::Reply => return Ok(frame.payload),
            FrameType::Request | FrameType::Answer => {
                return Err(ExchangeError::Violation("worker sent a parent-only frame type"));
            }
            FrameType::Commit => {
                deadline.commit_notice(Instant::now());
                continue;
            }
            FrameType::Query => {}
        }
        let at = deadline.at();
        let encoded = answer_query(&frame.payload, &mut budget, at, limits, &mut answer)?;
        writer.send(encoded, at)?;
    }
}

// ---- the worker's ask ----

struct AskIo<R, W> {
    reader: R,
    writer: W,
    next_id: u64,
}

/// The worker's end of the exchange over its stdin and stdout. One handle pair behind one mutex, so a query and
/// its answer (and the reply, which shares the writer) never interleave with another thread's frames.
pub(crate) struct AskChannel<R: Read, W: Write> {
    io: Mutex<AskIo<R, W>>,
    /// The most answer payload bytes (JSON prefix plus tail) one answer may carry.
    answer_cap: usize,
}

impl<R: Read, W: Write> AskChannel<R, W> {
    pub(crate) fn new(reader: R, writer: W, answer_cap: usize) -> Self {
        AskChannel { io: Mutex::new(AskIo { reader, writer, next_id: 0 }), answer_cap }
    }

    /// Writes one query and reads frames until its answer. A wrong id, any other frame type, EOF or an answer
    /// over the cap (refused from its header) is an error: the exchange is broken and the worker must end.
    /// An `ok:false` answer is data for the caller.
    pub(crate) fn ask(&self, kind: QueryKind, body: &Value) -> Result<DecodedAnswer, FrameError> {
        let mut io = self.io.lock_safe();
        io.next_id += 1;
        let id = io.next_id;
        write_frame(&mut io.writer, FrameType::Query, &encode_query(id, kind, body)?)?;
        let cap = self.answer_cap;
        let frame = read_frame(&mut io.reader, |ty| if ty == FrameType::Answer { cap } else { 0 })?;
        if frame.ty != FrameType::Answer {
            return Err(FrameError::Malformed("a frame that is not an answer"));
        }
        let answer = decode_answer(frame.payload)?;
        let (DecodedAnswer::Ok { id: got, .. } | DecodedAnswer::Err { id: got, .. }) = &answer;
        if *got != id {
            return Err(FrameError::Malformed("answer id differs from the query's"));
        }
        Ok(answer)
    }

    /// Tells the parent a write set is about to be written (ADR-0183), through the handle the queries use.
    pub(crate) fn commit_notice(&self) -> Result<(), FrameError> {
        write_frame(&mut self.io.lock_safe().writer, FrameType::Commit, &[])
    }

    /// Writes the one reply through the same handle the queries use.
    pub(crate) fn reply(&self, payload: &[u8]) -> Result<(), FrameError> {
        write_frame(&mut self.io.lock_safe().writer, FrameType::Reply, payload)
    }
}

type StdioChannel = AskChannel<io::Stdin, io::Stdout>;

static STDIO_CHANNEL: OnceLock<StdioChannel> = OnceLock::new();

/// Opens the worker's channel over its stdin and stdout, once; called after the request frame is read. A zero cap
/// means no answer is expected (nothing asks), but the channel still carries the worker's notices and its reply.
pub(crate) fn open_stdio_channel(answer_cap: usize) -> &'static StdioChannel {
    STDIO_CHANNEL.get_or_init(|| AskChannel::new(io::stdin(), io::stdout(), answer_cap))
}

/// [`AskChannel::ask`] over the worker's stdio channel; an error when none is open.
pub(crate) fn ask(kind: QueryKind, body: &Value) -> Result<DecodedAnswer, FrameError> {
    STDIO_CHANNEL.get().ok_or(FrameError::Malformed("no query channel is open"))?.ask(kind, body)
}

/// The worker's reply: through the channel when one is open, so no frame interleaves with a query.
pub(crate) fn write_reply(payload: &[u8]) -> Result<(), FrameError> {
    match STDIO_CHANNEL.get() {
        Some(ch) => ch.reply(payload),
        None => write_frame(&mut io::stdout(), FrameType::Reply, payload),
    }
}

/// A worker's `commit` notice, just before its atomic batch is written (ADR-0183): it moves the parent's kill
/// deadline so the batch is not cut half written. Only host code calls it, and only in a worker (the channel is
/// open only there); a notice that cannot be sent is an error the caller answers before it writes.
pub(crate) fn notify_commit() -> Result<(), FrameError> {
    match STDIO_CHANNEL.get() {
        Some(ch) => ch.commit_notice(),
        None => Ok(()),
    }
}
