//! The framed query/answer channel between an isolation parent and its worker (restact#1511 B5,
//! restact#1495 T5; ADR-0119 amendment). A worker holds no key and no cache, so it asks the parent
//! over this channel. Both directions are bounded before anything is allocated, and one deadline
//! covers the whole exchange.
//!
//! Wire: `u32` big-endian length (counting the type byte and the payload), a type byte, the payload.
//! Worker to parent carries `query` and `reply`; parent to worker carries `request` and `answer`.

use std::io::{self, Read, Write};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender};
use std::thread;
use std::time::Instant;

use serde_json::{Map, Value};

/// A query's JSON may not exceed this, so a worker cannot make the parent parse or buffer more.
pub(crate) const QUERY_JSON_CAP: usize = 4 * 1024;
/// Each kind's cap counts every query, not only distinct ones, because a well-behaved worker
/// memoizes: the cap bounds the parent's work even before the deadline.
pub(crate) const PAIRWISE_QUERY_CAP: usize = 256;
pub(crate) const ARTIFACT_QUERY_CAP: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FrameType {
    Request,
    Query,
    Answer,
    Reply,
}

impl FrameType {
    pub(crate) fn byte(self) -> u8 {
        match self {
            FrameType::Request => 0,
            FrameType::Query => 1,
            FrameType::Answer => 2,
            FrameType::Reply => 3,
        }
    }

    pub(crate) fn from_byte(b: u8) -> Option<FrameType> {
        match b {
            0 => Some(FrameType::Request),
            1 => Some(FrameType::Query),
            2 => Some(FrameType::Answer),
            3 => Some(FrameType::Reply),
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
    // `take` grows the buffer as bytes arrive, so a peer that claims a large frame and sends nothing
    // costs nothing up front.
    let mut payload = Vec::new();
    r.by_ref().take(payload_len as u64).read_to_end(&mut payload)?;
    if payload.len() != payload_len {
        return Err(FrameError::Io(io::ErrorKind::UnexpectedEof.into()));
    }
    Ok(Frame { ty, payload })
}

pub(crate) fn write_frame<W: Write>(w: &mut W, ty: FrameType, payload: &[u8]) -> Result<(), FrameError> {
    let len = u32::try_from(payload.len() + 1)
        .map_err(|_| FrameError::TooLarge { ty, len: payload.len(), cap: u32::MAX as usize - 1 })?;
    let mut head = [0u8; 5];
    head[..4].copy_from_slice(&len.to_be_bytes());
    head[4] = ty.byte();
    w.write_all(&head)?;
    w.write_all(payload)?;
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

/// An answer is `u32 json_len | json | raw tail`. The JSON is `{id, ok:true, ...}` or
/// `{id, ok:false, code}`; the worker traps the asking frame `internal` on `ok:false`.
#[derive(Debug)]
pub(crate) enum Answer {
    Ok { id: u64, fields: Value, tail: Vec<u8> },
    Err { id: u64, code: String },
}

impl Answer {
    fn id(&self) -> u64 {
        match self {
            Answer::Ok { id, .. } | Answer::Err { id, .. } => *id,
        }
    }
}

/// `id` and `ok` are always taken from the variant, never from `fields`.
pub(crate) fn encode_answer(a: &Answer) -> Vec<u8> {
    let (json, tail): (Map<String, Value>, &[u8]) = match a {
        Answer::Ok { id, fields, tail } => {
            let mut m = fields.as_object().cloned().unwrap_or_default();
            m.insert("id".into(), (*id).into());
            m.insert("ok".into(), true.into());
            (m, tail)
        }
        Answer::Err { id, code } => {
            let mut m = Map::new();
            m.insert("id".into(), (*id).into());
            m.insert("ok".into(), false.into());
            m.insert("code".into(), code.clone().into());
            (m, &[])
        }
    };
    // Serializing a `Value` cannot fail; an empty result would fail `decode_answer` loudly anyway.
    let json = serde_json::to_vec(&Value::Object(json)).unwrap_or_default();
    let mut out = Vec::with_capacity(4 + json.len() + tail.len());
    out.extend_from_slice(&(json.len() as u32).to_be_bytes());
    out.extend_from_slice(&json);
    out.extend_from_slice(tail);
    out
}

pub(crate) fn decode_answer(raw: &[u8]) -> Result<Answer, FrameError> {
    let (len, rest) = raw
        .split_first_chunk::<4>()
        .ok_or(FrameError::Malformed("answer shorter than its length prefix"))?;
    let json_len = u32::from_be_bytes(*len) as usize;
    if json_len > rest.len() {
        return Err(FrameError::Malformed("answer json length past the payload"));
    }
    let (json, tail) = rest.split_at(json_len);
    let v: Value = serde_json::from_slice(json).map_err(|_| FrameError::Malformed("answer is not JSON"))?;
    let id = v.get("id").and_then(Value::as_u64).ok_or(FrameError::Malformed("answer has no integer id"))?;
    let ok = v.get("ok").and_then(Value::as_bool).ok_or(FrameError::Malformed("answer has no ok flag"))?;
    if ok {
        return Ok(Answer::Ok { id, fields: v, tail: tail.to_vec() });
    }
    let code = v
        .get("code")
        .and_then(Value::as_str)
        .ok_or(FrameError::Malformed("ok:false answer has no code"))?
        .to_string();
    Ok(Answer::Err { id, code })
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
        let (used, cap) = match kind {
            QueryKind::Pairwise => (&mut self.pairwise, PAIRWISE_QUERY_CAP),
            QueryKind::Artifact => (&mut self.artifact, ARTIFACT_QUERY_CAP),
        };
        if *used >= cap {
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

#[derive(Debug)]
pub(crate) enum ExchangeError {
    /// The request deadline passed before the reply, or before a query could be answered.
    Deadline,
    /// A read or write failed, a frame was oversize or of an unknown type, a query was malformed or
    /// over its kind's count, or the worker closed its stdout before a reply.
    Frame(FrameError),
    /// The worker sent a frame type that only the parent may send.
    Violation(&'static str),
    /// The answerer produced more than the kind's cap, or answered a different id.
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
/// past its deadline. The thread ends when the exchange drops its sender or the pipe breaks.
struct AnswerWriter {
    tx: SyncSender<Vec<u8>>,
    done: Receiver<Result<(), FrameError>>,
}

struct LazyWriter<W> {
    idle: Option<W>,
    running: Option<AnswerWriter>,
}

impl<W: Write + Send + 'static> LazyWriter<W> {
    fn send(&mut self, payload: Vec<u8>, deadline: Instant) -> Result<(), ExchangeError> {
        if self.running.is_none() {
            let mut w = self.idle.take().ok_or_else(broken_pipe)?;
            let (tx, rx) = sync_channel::<Vec<u8>>(1);
            let (done_tx, done) = sync_channel::<Result<(), FrameError>>(1);
            thread::Builder::new()
                .name("frames-writer".into())
                .spawn(move || {
                    for payload in rx {
                        let res = write_frame(&mut w, FrameType::Answer, &payload);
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
        run.tx.send(payload).map_err(|_| broken_pipe())?;
        match run.done.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(ExchangeError::Frame(e)),
            Err(RecvTimeoutError::Timeout) => Err(ExchangeError::Deadline),
            Err(RecvTimeoutError::Disconnected) => Err(broken_pipe()),
        }
    }
}

/// Drives one worker's stdout until its `reply`, answering each `query` on its stdin.
///
/// One query is outstanding at a time (the next is read only after the previous answer is written),
/// every query is charged to the per-kind count before `answer` runs, and `answer` is never called at
/// or after `deadline`. `answer` runs on the calling thread, so the caller bounds its own work (a
/// compile on a miss) by the same deadline.
///
/// The worker's stdout is read on a helper thread so the deadline holds against a silent worker. On
/// the deadline this returns and the helper ends at EOF, when the caller kills or reaps the child; it
/// holds nothing but the pipe until then.
pub(crate) fn serve_exchange<R, W>(
    child_stdout: R,
    child_stdin: W,
    deadline: Instant,
    limits: &ExchangeLimits,
    mut answer: impl FnMut(Query) -> Answer,
) -> Result<Vec<u8>, ExchangeError>
where
    R: Read + Send + 'static,
    W: Write + Send + 'static,
{
    let reply_cap = limits.reply_cap;
    // Only `query` and `reply` may arrive from the worker; a cap of 0 refuses a payload on the others
    // from the header, and an empty one is rejected below.
    let worker_cap = move |ty: FrameType| match ty {
        FrameType::Query => QUERY_JSON_CAP,
        FrameType::Reply => reply_cap,
        FrameType::Request | FrameType::Answer => 0,
    };
    // One frame of read-ahead at most: a worker that streams queries blocks the reader, not memory.
    let (tx, rx) = sync_channel::<Result<Frame, FrameError>>(1);
    thread::Builder::new()
        .name("frames-reader".into())
        .spawn(move || {
            let mut out = child_stdout;
            loop {
                let res = read_frame(&mut out, worker_cap);
                let more = matches!(&res, Ok(f) if f.ty == FrameType::Query);
                if tx.send(res).is_err() || !more {
                    break;
                }
            }
        })
        .map_err(|e| ExchangeError::Frame(FrameError::Io(e)))?;

    let mut budget = QueryBudget::new();
    let mut writer = LazyWriter { idle: Some(child_stdin), running: None };
    loop {
        let frame = match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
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
            FrameType::Query => {}
        }
        if Instant::now() >= deadline {
            return Err(ExchangeError::Deadline);
        }
        let q = decode_query(&frame.payload)?;
        budget.charge(q.kind)?;
        let (id, kind) = (q.id, q.kind);
        let cap = match kind {
            QueryKind::Pairwise => limits.pairwise_answer_cap,
            QueryKind::Artifact => limits.artifact_answer_cap,
        };
        let ans = answer(q);
        if ans.id() != id {
            return Err(ExchangeError::BadAnswer("answer id differs from the query's"));
        }
        let payload = encode_answer(&ans);
        // The worker refuses an answer over its cap; sending one only wastes the pipe.
        if payload.len() > cap {
            return Err(ExchangeError::BadAnswer("answer over the kind's cap"));
        }
        if Instant::now() >= deadline {
            return Err(ExchangeError::Deadline);
        }
        writer.send(payload, deadline)?;
    }
}
