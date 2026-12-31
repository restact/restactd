//! The framed query/answer channel between an isolation parent and its worker
//!
//! The length-prefixed parent-worker frame protocol: the worker asks the parent, over its stdio, for
//! what it does not hold.
//! Both directions are bounded before anything is allocated, and one deadline covers the whole exchange.
//!
//! Wire: `u32` big-endian length (counting the type byte and the payload), a type byte, the payload.
//! Worker to parent carries `query`, `commit`, `forfeit`, `mark` and `reply`; parent to worker carries `request` and `answer`.
//! The site checks add `checked request` from the parent and `judge` and `prepare` from the worker ([`site`]).

use std::collections::BTreeSet;
use std::io::{self, Read, Write};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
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
/// The first step in which a payload that is not an answer is read; each later step is at most what has arrived.
const READ_CHUNK: usize = 64 * 1024;

/// How far a granted `commit` request moves the kill deadline past its arrival (ADR-0185): long enough for a slow disk to
/// finish a batch, short enough that a worker which never finishes is still killed. Not configurable.
pub(crate) const COMMIT_GRACE: Duration = Duration::from_secs(5);
/// The kill deadline never moves past the original plus this, however many requests arrive, so a compromised
/// worker gains at most this much wall clock.
pub(crate) const COMMIT_GRACE_CAP: Duration = Duration::from_secs(10);
const _: () = assert!(COMMIT_GRACE_CAP.as_secs() >= COMMIT_GRACE.as_secs());
/// An exchange may make this many commit requests; one more is a protocol violation. A legal call tree commits a
/// frame and its hooks one at a time, and the one deadline bounds the rest.
pub(crate) const COMMIT_REQUEST_CAP: usize = 1024;
/// The parent's answer to a commit request: one byte, `1` to write and `0` for too late.
const COMMIT_GRANT: u8 = 1;
const COMMIT_LATE: u8 = 0;
/// A `forfeit` frame's payload: one big-endian `u64`.
const FORFEIT_PAYLOAD: usize = 8;
/// How long the reader keeps tallying while the kill lands, which also bounds a flood from a process that escaped the
/// worker and holds the pipe. A 64 KiB pipe holds about 5,000 13-byte frames, which the reader clears in milliseconds.
const TALLY_DRAIN: Duration = Duration::from_millis(250);
/// How long past the grace a kill still counts as cutting a granted commit (the parent polls for the exit).
const COMMIT_KILL_SLACK: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FrameType {
    Request,
    Query,
    Answer,
    Reply,
    /// Worker to parent, empty: the worker asks leave to write its atomic write set; the parent answers with a
    /// one-byte `answer` (ADR-0185).
    Commit,
    /// Worker to parent, one big-endian `u64`: fuel a trapped frame left unmeasured, which the parent charges if it
    /// has to kill the worker before a reply reports it (ADR-0180).
    Forfeit,
    /// Worker to parent, an object path: the worker is about to store a `pending` mark on that object, which the
    /// parent replaces if the worker ends with no usable reply (ADR-0158 D11).
    Mark,
    /// Parent to worker: the scopes the site's rules cover, then the ordinary request ([`site`]).
    CheckedRequest,
    /// Worker to parent, answered: a result for the parent's checks.
    Judge,
    /// Worker to parent, answered: a call for the parent's preparation.
    Prepare,
}

impl FrameType {
    pub(crate) fn byte(self) -> u8 {
        match self {
            FrameType::Request => 0,
            FrameType::Query => 1,
            FrameType::Answer => 2,
            FrameType::Reply => 3,
            FrameType::Commit => 4,
            FrameType::Forfeit => 5,
            FrameType::Mark => 6,
            FrameType::CheckedRequest => 7,
            FrameType::Judge => 8,
            FrameType::Prepare => 9,
        }
    }

    pub(crate) fn from_byte(b: u8) -> Option<FrameType> {
        match b {
            0 => Some(FrameType::Request),
            1 => Some(FrameType::Query),
            2 => Some(FrameType::Answer),
            3 => Some(FrameType::Reply),
            4 => Some(FrameType::Commit),
            5 => Some(FrameType::Forfeit),
            6 => Some(FrameType::Mark),
            7 => Some(FrameType::CheckedRequest),
            8 => Some(FrameType::Judge),
            9 => Some(FrameType::Prepare),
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
    TooLarge {
        ty: FrameType,
        len: usize,
        cap: usize,
    },
    Malformed(&'static str),
    /// The kind's query count is spent.
    Budget(QueryKind),
}

impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FrameError::Io(e) => write!(f, "frame i/o: {e}"),
            FrameError::UnknownType(b) => write!(f, "unknown frame type {b}"),
            FrameError::TooLarge { ty, len, cap } => {
                write!(f, "{ty:?} frame of {len} bytes exceeds its {cap}-byte cap")
            }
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
    let mut payload = Vec::new();
    read_payload(r, ty, payload_len, &mut payload)?;
    Ok(Frame { ty, payload })
}

/// Reads `len` bytes, already checked against the cap, into `payload`.
pub(crate) fn read_payload<R: Read>(
    r: &mut R,
    ty: FrameType,
    len: usize,
    payload: &mut Vec<u8>,
) -> Result<(), FrameError> {
    while payload.len() < len {
        let left = len - payload.len();
        // Only the server writes an answer, so its length is trusted and taken at once. Any other frame grows by at
        // most what has arrived: a peer that claims a large frame and sends little costs one chunk, not the claim.
        let step = match ty {
            FrameType::Answer => left,
            _ => left.min(payload.len().max(READ_CHUNK)),
        };
        payload.try_reserve_exact(step).map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))?;
        if r.by_ref().take(step as u64).read_to_end(payload)? < step {
            return Err(FrameError::Io(io::ErrorKind::UnexpectedEof.into()));
        }
    }
    Ok(())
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
    let len = payload_len.checked_add(1).and_then(|n| u32::try_from(n).ok()).ok_or(FrameError::TooLarge {
        ty,
        len: payload_len,
        cap: u32::MAX as usize - 1,
    })?;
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
    let id = obj.remove("id").and_then(|i| i.as_u64()).ok_or(FrameError::Malformed("query has no integer id"))?;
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

/// An answer's tail, read in place: the buffer that arrived and where the tail starts in it.
#[derive(Clone, Debug, Default)]
pub(crate) struct Tail {
    buf: Vec<u8>,
    at: usize,
}

impl Tail {
    /// The tail alone; this moves its bytes to the front of the buffer.
    pub(crate) fn into_vec(mut self) -> Vec<u8> {
        self.buf.drain(..self.at);
        self.buf
    }
}

impl std::ops::Deref for Tail {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.buf[self.at..]
    }
}

#[cfg(test)]
impl From<Vec<u8>> for Tail {
    fn from(buf: Vec<u8>) -> Self {
        Tail { buf, at: 0 }
    }
}

/// What the worker reads: the same answer with the tail in the buffer it arrived in.
#[derive(Debug)]
pub(crate) enum DecodedAnswer {
    Ok { id: u64, fields: Value, tail: Tail },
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
    serde_json::to_writer(&mut prefix, &Value::Object(json))
        .map_err(|_| FrameError::Malformed("answer is not JSON"))?;
    let size = prefix.len().saturating_add(tail.len());
    if size > cap {
        return Err(FrameError::TooLarge { ty: FrameType::Answer, len: size, cap });
    }
    let json_len = u32::try_from(prefix.len() - 4).map_err(|_| FrameError::TooLarge {
        ty: FrameType::Answer,
        len: prefix.len() - 4,
        cap: u32::MAX as usize,
    })?;
    prefix[..4].copy_from_slice(&json_len.to_be_bytes());
    Ok(EncodedAnswer { prefix, tail })
}

/// Splits the payload in place: the JSON is parsed off its front and the tail stays where it arrived,
/// neither copied nor moved.
pub(crate) fn decode_answer(raw: Vec<u8>) -> Result<DecodedAnswer, FrameError> {
    let json_len = raw
        .first_chunk::<4>()
        .map(|b| u32::from_be_bytes(*b) as usize)
        .ok_or(FrameError::Malformed("answer shorter than its length prefix"))?;
    let json_end = 4usize
        .checked_add(json_len)
        .filter(|&end| end <= raw.len())
        .ok_or(FrameError::Malformed("answer json length past the payload"))?;
    let v: Value =
        serde_json::from_slice(&raw[4..json_end]).map_err(|_| FrameError::Malformed("answer is not JSON"))?;
    let id = v.get("id").and_then(Value::as_u64).ok_or(FrameError::Malformed("answer has no integer id"))?;
    let ok = v.get("ok").and_then(Value::as_bool).ok_or(FrameError::Malformed("answer has no ok flag"))?;
    if ok {
        return Ok(DecodedAnswer::Ok { id, fields: v, tail: Tail { buf: raw, at: json_end } });
    }
    let code =
        v.get("code").and_then(Value::as_str).ok_or(FrameError::Malformed("ok:false answer has no code"))?.to_string();
    Ok(DecodedAnswer::Err { id, code })
}

// ---- the site checks' payloads ----

/// The payloads of `checked request`, `judge` and `prepare`, and the verdicts that answer the last two (ADR-0229). Each
/// payload is `u32 head_len | JSON head | raw tail`. None carries a hook, a subject or a credential.
pub(crate) mod site {
    use std::sync::Arc;

    use serde::de::{DeserializeOwned, IgnoredAny};
    use serde::{Deserialize, Serialize};
    use serde_json::json;

    use super::{Answer, DecodedAnswer, FrameError, FrameType};
    use crate::http_verb::response::MAX_HEADER_BYTES;
    use crate::process_exec::{StoreFaultKind, WORKER_CODE_MAX_BYTES, WORKER_REQUEST_CAP};
    use crate::server::listen::MAX_REQUEST_HEAD_BYTES;
    use crate::site_checks::{SiteKind, Skip};
    use crate::MAX_REQUEST_BODY_BYTES;

    pub(crate) const MAX_SCOPES: usize = crate::site_checks::registry::MAX_REGISTRATIONS;
    pub(crate) const MAX_SCOPE_BYTES: usize = crate::wasm_exec::MAX_OBJECT_PATH_BYTES;
    /// Every scope at its cap and at JSON's widest escape, with room for its other members.
    pub(crate) const SCOPES_HEAD_CAP: usize = MAX_SCOPES * (6 * MAX_SCOPE_BYTES + 256);
    pub(crate) const CHECKED_REQUEST_CAP: usize = 4 + SCOPES_HEAD_CAP + WORKER_REQUEST_CAP;
    /// At JSON's widest escape: a route, a media type and a hook route, each as long as a request head; the header
    /// fields a verb may set and its `Location` text; an error's code as a reply carries it. Then one header pair's
    /// punctuation per header byte, and the other members. An error's message is the tail.
    pub(crate) const SITE_HEAD_CAP: usize =
        6 * (3 * MAX_REQUEST_HEAD_BYTES + 2 * MAX_HEADER_BYTES + WORKER_CODE_MAX_BYTES) + 8 * MAX_HEADER_BYTES + 1024;
    pub(crate) const SITE_FRAME_CAP: usize = 4 + SITE_HEAD_CAP + MAX_REQUEST_BODY_BYTES;

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "lowercase")]
    pub(crate) enum ScopeKind {
        Route,
        Under,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "lowercase")]
    pub(crate) enum HookType {
        Check,
        Prepare,
    }

    /// [`Skip`] as the scope list names it.
    #[derive(Serialize, Deserialize)]
    #[serde(remote = "Skip", rename_all = "lowercase")]
    enum SkipName {
        Errors,
        Objects,
        Listings,
        Responses,
        Actions,
        Events,
    }

    mod skips {
        use serde::{Deserialize, Deserializer, Serialize, Serializer};

        use super::{Skip, SkipName};

        #[derive(Serialize, Deserialize)]
        struct Named(#[serde(with = "SkipName")] Skip);

        pub(super) fn serialize<S: Serializer>(skips: &[Skip], to: S) -> Result<S::Ok, S::Error> {
            to.collect_seq(skips.iter().map(|skip| Named(*skip)))
        }

        pub(super) fn deserialize<'de, D: Deserializer<'de>>(from: D) -> Result<Vec<Skip>, D::Error> {
            Ok(Vec::<Named>::deserialize(from)?.into_iter().map(|named| named.0).collect())
        }
    }

    /// One registration as a worker needs it, to decide whether to ask the parent.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub(crate) struct CoveredScope {
        pub(crate) scope: ScopeKind,
        pub(crate) at: String,
        pub(crate) hook: HookType,
        #[serde(with = "skips")]
        pub(crate) skip: Vec<Skip>,
    }

    /// Whose principal the hooks see. The parent looks it up itself, so a worker cannot name one.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "lowercase")]
    pub(crate) enum HookCaller {
        /// The request's principal.
        Request,
        /// The registrant of the hook that started this frame's tree, named by that hook's route (`object:onChange`).
        Registrant { hook: String },
    }

    /// [`SiteKind`] as a head names it.
    #[derive(Serialize, Deserialize)]
    #[serde(remote = "SiteKind", rename_all = "lowercase")]
    enum KindName {
        Function,
        Error,
        Object,
        Response,
        Event,
        Action,
    }

    /// The head of a `judge` payload; the tail is the result's bytes, or an error's message.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub(crate) struct JudgeHead {
        pub(crate) id: u64,
        pub(crate) route: String,
        /// Whether this is the request's root frame. It is the worker's claim: check it against the request's route
        /// before relying on it.
        pub(crate) root: bool,
        #[serde(with = "KindName")]
        pub(crate) kind: SiteKind,
        pub(crate) media_type: String,
        pub(crate) status: Option<u16>,
        pub(crate) headers: Option<Vec<(String, String)>>,
        /// The verb's own `Location` text of a root's answer, which the parent resolves against its own target.
        pub(crate) location: Option<String>,
        pub(crate) code: Option<String>,
        pub(crate) caller: HookCaller,
        pub(crate) left_ms: u64,
        /// Set when a preparation ran for this call.
        pub(crate) ticket: Option<u64>,
    }

    /// The head of a `prepare` payload; the tail is the input's bytes.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub(crate) struct PrepareHead {
        pub(crate) id: u64,
        pub(crate) route: String,
        /// Whether this is the request's root frame. It is the worker's claim: check it against the request's route
        /// before relying on it.
        pub(crate) root: bool,
        pub(crate) caller: HookCaller,
        pub(crate) left_ms: u64,
    }

    fn within(ty: FrameType, len: usize, cap: usize) -> Result<(), FrameError> {
        if len > cap {
            return Err(FrameError::TooLarge { ty, len, cap });
        }
        Ok(())
    }

    /// The head with its length prefix. The caller writes the tail after it, so it is never copied.
    fn prefix<T: Serialize + ?Sized>(
        ty: FrameType,
        head: &T,
        head_cap: usize,
        tail: &[u8],
        tail_cap: usize,
    ) -> Result<Vec<u8>, FrameError> {
        within(ty, tail.len(), tail_cap)?;
        let mut out = vec![0u8; 4];
        serde_json::to_writer(&mut out, head).map_err(|_| FrameError::Malformed("a frame head is not JSON"))?;
        let len = out.len() - 4;
        within(ty, len, head_cap)?;
        let len = u32::try_from(len).map_err(|_| FrameError::Malformed("a frame head is too long"))?;
        out[..4].copy_from_slice(&len.to_be_bytes());
        Ok(out)
    }

    /// The head, and the tail left in the buffer that arrived.
    fn split<T: DeserializeOwned>(
        ty: FrameType,
        mut raw: Vec<u8>,
        head_cap: usize,
        tail_cap: usize,
    ) -> Result<(T, Vec<u8>), FrameError> {
        let len = raw
            .first_chunk::<4>()
            .map(|b| u32::from_be_bytes(*b) as usize)
            .ok_or(FrameError::Malformed("a payload shorter than its length prefix"))?;
        within(ty, len, head_cap)?;
        let end = 4 + len;
        let json = raw.get(4..end).ok_or(FrameError::Malformed("a head length past the payload"))?;
        within(ty, raw.len() - end, tail_cap)?;
        // The parser's message can quote the peer's bytes, so it is dropped.
        let head = serde_json::from_slice(json).map_err(|_| FrameError::Malformed("a frame head does not parse"))?;
        raw.drain(..end);
        Ok((head, raw))
    }

    /// The path of a scope as the registry reads it; a route's verb name has no limit of its own.
    fn scope_path(s: &CoveredScope) -> &str {
        match s.scope {
            ScopeKind::Under => crate::wasm_exec::without_leading_slash(&s.at),
            ScopeKind::Route => crate::wasm_exec::split_route(crate::wasm_exec::without_leading_slash(&s.at)).0,
        }
    }

    fn check_scopes(scopes: &[CoveredScope]) -> Result<(), FrameError> {
        if scopes.len() > MAX_SCOPES {
            return Err(FrameError::Malformed("too many scopes"));
        }
        if scopes.iter().any(|s| scope_path(s).len() > MAX_SCOPE_BYTES) {
            return Err(FrameError::Malformed("a scope is over its cap"));
        }
        Ok(())
    }

    /// The head of a `checked request`: what a worker needs to know when to ask, and the time the site adds.
    #[derive(Serialize)]
    struct CheckedHeadRef<'a> {
        scopes: &'a [CoveredScope],
        time_ms: u32,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct CheckedHead {
        scopes: Vec<CoveredScope>,
        time_ms: u32,
    }

    /// Whether the scope list fits its head, for the startup check.
    pub(crate) fn scopes_fit(scopes: &[CoveredScope]) -> bool {
        encode_checked_request(scopes, u32::MAX, b"").is_ok()
    }

    pub(crate) fn encode_checked_request(
        scopes: &[CoveredScope],
        time_ms: u32,
        request: &[u8],
    ) -> Result<Vec<u8>, FrameError> {
        check_scopes(scopes)?;
        let head = CheckedHeadRef { scopes, time_ms };
        prefix(FrameType::CheckedRequest, &head, SCOPES_HEAD_CAP, request, WORKER_REQUEST_CAP)
    }

    /// The scopes, the site's extra time in milliseconds, and the ordinary request.
    pub(crate) fn decode_checked_request(raw: Vec<u8>) -> Result<(Vec<CoveredScope>, u32, Vec<u8>), FrameError> {
        let (head, request): (CheckedHead, _) =
            split(FrameType::CheckedRequest, raw, SCOPES_HEAD_CAP, WORKER_REQUEST_CAP)?;
        check_scopes(&head.scopes)?;
        Ok((head.scopes, head.time_ms, request))
    }

    pub(crate) fn encode_judge(head: &JudgeHead, result: &[u8]) -> Result<Vec<u8>, FrameError> {
        prefix(FrameType::Judge, head, SITE_HEAD_CAP, result, MAX_REQUEST_BODY_BYTES)
    }

    pub(crate) fn decode_judge(raw: Vec<u8>) -> Result<(JudgeHead, Vec<u8>), FrameError> {
        split(FrameType::Judge, raw, SITE_HEAD_CAP, MAX_REQUEST_BODY_BYTES)
    }

    pub(crate) fn encode_prepare(head: &PrepareHead, input: &[u8]) -> Result<Vec<u8>, FrameError> {
        prefix(FrameType::Prepare, head, SITE_HEAD_CAP, input, MAX_REQUEST_BODY_BYTES)
    }

    pub(crate) fn decode_prepare(raw: Vec<u8>) -> Result<(PrepareHead, Vec<u8>), FrameError> {
        split(FrameType::Prepare, raw, SITE_HEAD_CAP, MAX_REQUEST_BODY_BYTES)
    }

    /// What answers a `judge`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "lowercase")]
    pub(crate) enum Verdict {
        Accepted,
        Refused,
        Failed,
        Late,
    }

    /// What answers a `prepare`. `B` holds the replacement input.
    #[derive(Debug, PartialEq, Eq)]
    pub(crate) enum PrepareVerdict<B> {
        Accepted {
            input: Option<B>,
            max_bytes: Option<usize>,
            ticket: u64,
        },
        Refused,
        Failed,
        Late,
        /// The replacement input is larger than a request may be.
        TooLarge,
        /// The scoped read's own fault.
        Fault(StoreFaultKind),
    }

    /// An answer's members: a verdict's own, and the two every answer has.
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct VerdictFields {
        #[serde(rename = "id")]
        _id: IgnoredAny,
        #[serde(rename = "ok")]
        _ok: IgnoredAny,
        verdict: Verdict,
        /// The tail is a replacement input.
        #[serde(default)]
        input: bool,
        max_bytes: Option<usize>,
        ticket: Option<u64>,
        /// The replacement input is larger than a request may be.
        #[serde(default)]
        too_large: bool,
        /// The scoped read's own fault.
        fault: Option<StoreFaultKind>,
    }

    impl VerdictFields {
        fn read(answer: DecodedAnswer) -> Result<(Self, super::Tail), FrameError> {
            let DecodedAnswer::Ok { fields, tail, .. } = answer else {
                return Err(FrameError::Malformed("a verdict is never an error answer"));
            };
            let fields =
                serde_json::from_value(fields).map_err(|_| FrameError::Malformed("a verdict answer does not parse"))?;
            Ok((fields, tail))
        }

        /// Whether the answer holds more than the verdict.
        fn has_more(&self, tail: &[u8]) -> bool {
            self.input || self.max_bytes.is_some() || self.ticket.is_some() || !tail.is_empty() || self.adds()
        }

        /// Whether the answer names one of the two ends only a preparation has.
        fn adds(&self) -> bool {
            self.too_large || self.fault.is_some()
        }
    }

    pub(crate) fn judge_answer(id: u64, verdict: Verdict) -> Answer {
        Answer::Ok { id, fields: json!({ "verdict": verdict }), tail: Arc::from(Vec::new()) }
    }

    pub(crate) fn read_judge_answer(answer: DecodedAnswer) -> Result<Verdict, FrameError> {
        let (fields, tail) = VerdictFields::read(answer)?;
        if fields.has_more(&tail) {
            return Err(FrameError::Malformed("a judge answer carries a verdict alone"));
        }
        Ok(fields.verdict)
    }

    pub(crate) fn prepare_answer(id: u64, verdict: PrepareVerdict<Arc<[u8]>>) -> Answer {
        match verdict {
            PrepareVerdict::Accepted { input, max_bytes, ticket } => Answer::Ok {
                id,
                fields: json!({
                    "verdict": Verdict::Accepted,
                    "input": input.is_some(),
                    "max_bytes": max_bytes,
                    "ticket": ticket,
                }),
                tail: input.unwrap_or_else(|| Arc::from(Vec::new())),
            },
            PrepareVerdict::Refused => judge_answer(id, Verdict::Refused),
            PrepareVerdict::Failed => judge_answer(id, Verdict::Failed),
            PrepareVerdict::Late => judge_answer(id, Verdict::Late),
            PrepareVerdict::TooLarge => Answer::Ok {
                id,
                fields: json!({ "verdict": Verdict::Refused, "too_large": true }),
                tail: Arc::from(Vec::new()),
            },
            PrepareVerdict::Fault(kind) => Answer::Ok {
                id,
                fields: json!({ "verdict": Verdict::Failed, "fault": kind }),
                tail: Arc::from(Vec::new()),
            },
        }
    }

    pub(crate) fn read_prepare_answer(answer: DecodedAnswer) -> Result<PrepareVerdict<Vec<u8>>, FrameError> {
        let (fields, tail) = VerdictFields::read(answer)?;
        let alone = || FrameError::Malformed("a preparation that did not accept carries a verdict alone");
        match fields.verdict {
            Verdict::Accepted if !fields.adds() => {
                let ticket = fields.ticket.ok_or(FrameError::Malformed("an accepted preparation has a ticket"))?;
                if !fields.input && !tail.is_empty() {
                    return Err(FrameError::Malformed("bytes that are no replacement input"));
                }
                within(FrameType::Answer, tail.len(), MAX_REQUEST_BODY_BYTES)?;
                Ok(PrepareVerdict::Accepted {
                    input: fields.input.then(|| tail.into_vec()),
                    max_bytes: fields.max_bytes,
                    ticket,
                })
            }
            _ if fields.input || fields.max_bytes.is_some() || fields.ticket.is_some() || !tail.is_empty() => {
                Err(alone())
            }
            verdict => match (verdict, fields.too_large, fields.fault) {
                (Verdict::Refused, false, None) => Ok(PrepareVerdict::Refused),
                (Verdict::Refused, true, None) => Ok(PrepareVerdict::TooLarge),
                (Verdict::Failed, false, None) => Ok(PrepareVerdict::Failed),
                (Verdict::Failed, false, Some(kind)) => Ok(PrepareVerdict::Fault(kind)),
                (Verdict::Late, false, None) => Ok(PrepareVerdict::Late),
                _ => Err(alone()),
            },
        }
    }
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

/// The one deadline that covers an exchange and the worker's kill. A granted `commit` request moves it later,
/// within a cap fixed at construction (ADR-0185); the caller reads the final value after the exchange to time the kill.
#[derive(Debug, Clone)]
pub(crate) struct ExchangeDeadline {
    state: Arc<Mutex<DeadlineState>>,
    /// Signalled when the reader has read its last frame.
    read_out: Arc<Condvar>,
}

#[derive(Debug)]
struct DeadlineState {
    at: Instant,
    /// The latest `at` a request may reach; equal to `at` when the exchange takes no request.
    cap: Instant,
    grace: Duration,
    /// When the last grant was given, and whether any grant moved `at`.
    last_grant: Option<Instant>,
    moved: bool,
    /// The sum of the `forfeit` frames the worker has sent, saturating.
    forfeited: u64,
    /// The objects the worker's `mark` frames named, at most `MAX_PENDING_MARKS`.
    marks: BTreeSet<String>,
    /// Whether a reader thread is still reading the worker's stdout.
    reading: bool,
    /// When `serve_exchange` returned; the reader stops tallying a short while after.
    ended: Option<Instant>,
}

impl DeadlineState {
    /// A refused worker is blocked on its answer and writes nothing, so an earlier grant no longer has a commit in flight.
    fn refuse(&mut self) {
        self.last_grant = None;
        self.moved = false;
    }
}

impl ExchangeDeadline {
    /// A deadline a granted `commit` request moves to now plus `grace`, never past `at` plus `max_extra`.
    pub(crate) fn with_commit_grace(at: Instant, grace: Duration, max_extra: Duration) -> Self {
        ExchangeDeadline {
            state: Arc::new(Mutex::new(DeadlineState {
                at,
                cap: at + max_extra,
                grace,
                last_grant: None,
                moved: false,
                forfeited: 0,
                marks: BTreeSet::new(),
                reading: false,
                ended: None,
            })),
            read_out: Arc::new(Condvar::new()),
        }
    }

    /// Adds one worker-reported forfeit. The figure is untrusted, so it saturates and can only raise the bill.
    fn add_forfeit(&self, fuel: u64) {
        let mut st = self.state.lock_safe();
        st.forfeited = st.forfeited.saturating_add(fuel);
    }

    /// Keeps one object a `mark` frame named. The name is untrusted: the replacement checks it and changes only a mark
    /// that is still `pending`.
    pub(crate) fn add_mark(&self, path: String) {
        let mut st = self.state.lock_safe();
        if st.marks.len() < crate::events::MAX_PENDING_MARKS {
            st.marks.insert(path);
        }
    }

    /// The objects the worker named, for a caller that has no usable reply. Call it once the worker is gone: it waits
    /// for the reader to finish what the pipe still held, no longer than the reader itself goes on after the exchange.
    pub(crate) fn take_marks(&self) -> BTreeSet<String> {
        let st = self.state.lock_safe();
        let (mut st, _) = self
            .read_out
            .wait_timeout_while(st, TALLY_DRAIN, |st| st.reading)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        std::mem::take(&mut st.marks)
    }

    fn set_reading(&self, reading: bool) {
        self.state.lock_safe().reading = reading;
        self.read_out.notify_all();
    }

    /// Marks the exchange over; the caller kills the worker next.
    fn end(&self) {
        self.state.lock_safe().ended.get_or_insert_with(Instant::now);
    }

    /// Whether the exchange ended long enough ago for the kill to have drained the worker's pipe.
    fn drained(&self) -> bool {
        self.state.lock_safe().ended.is_some_and(|t| t.elapsed() >= TALLY_DRAIN)
    }

    /// The forfeits the worker reported, as read before the kill. A reply carries its own measure, which already
    /// includes them, so only a kill reads this.
    pub(crate) fn forfeited(&self) -> u64 {
        self.state.lock_safe().forfeited
    }

    pub(crate) fn at(&self) -> Instant {
        self.state.lock_safe().at
    }

    /// Whether a kill at `now` may cut a granted commit: the last grant is within the grace of `now`, or it moved the
    /// deadline. False when no grant was given, so a kill after plain verb work is not reported.
    pub(crate) fn commit_in_flight(&self, now: Instant) -> bool {
        let st = self.state.lock_safe();
        st.last_grant.is_some_and(|g| st.moved || now.saturating_duration_since(g) <= st.grace + COMMIT_KILL_SLACK)
    }

    /// Decides a commit request at `now`: refused at or past the deadline, else the deadline moves to `now + grace`
    /// (no later than the cap) and the request is granted only if at least the grace remains, so a granted commit is
    /// never left a sliver. Runs on the thread that also decides the kill.
    pub(crate) fn grant_commit(&self, now: Instant) -> bool {
        let mut st = self.state.lock_safe();
        if now >= st.at {
            st.refuse();
            return false;
        }
        let want = (now + st.grace).min(st.cap);
        if want > st.at {
            st.at = want;
            st.moved = true;
        }
        if st.at.saturating_duration_since(now) < st.grace {
            st.refuse();
            return false;
        }
        st.last_grant = Some(now);
        true
    }
}

/// Marks the exchange over when `serve_exchange` returns, whichever way.
struct EndOnDrop(ExchangeDeadline);

impl Drop for EndOnDrop {
    fn drop(&mut self) {
        self.0.end();
    }
}

/// Says the reader is done when its thread ends, whichever way.
struct ReadOutOnDrop(ExchangeDeadline);

impl Drop for ReadOutOnDrop {
    fn drop(&mut self) {
        self.0.set_reading(false);
    }
}

/// A plain deadline: `commit` requests are granted while it has not passed, and move nothing.
#[cfg(test)]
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

/// The one-byte answer to a commit request, as an `answer` frame's whole payload.
fn commit_answer(byte: u8) -> EncodedAnswer {
    EncodedAnswer { prefix: vec![byte], tail: Arc::from(Vec::new()) }
}

/// How long the parent waits to write a refusal before it kills the worker anyway.
const COMMIT_REFUSAL_WRITE: Duration = Duration::from_millis(200);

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

/// Records a one-way frame, a `forfeit` or a `mark`.
fn tally_frame(tally: &ExchangeDeadline, f: &mut Frame) -> Result<(), FrameError> {
    if f.ty == FrameType::Forfeit {
        let b = <[u8; FORFEIT_PAYLOAD]>::try_from(f.payload.as_slice())
            .map_err(|_| FrameError::Malformed("forfeit frame is not eight bytes"))?;
        tally.add_forfeit(u64::from_be_bytes(b));
        return Ok(());
    }
    let path = String::from_utf8(std::mem::take(&mut f.payload))
        .map_err(|_| FrameError::Malformed("mark frame is not UTF-8"))?;
    if path.is_empty() {
        return Err(FrameError::Malformed("mark frame names nothing"));
    }
    tally.add_mark(path);
    Ok(())
}

/// What answers a `judge` or `prepare` frame, given its payload and the time the worker is killed.
pub(crate) type SiteAsk<'a> = dyn FnMut(FrameType, Vec<u8>, Instant) -> Result<Answer, ExchangeError> + 'a;

/// [`serve_exchange_with_site`] for a host with no site checks, where a site frame ends the exchange.
pub(crate) fn serve_exchange<R, W>(
    child_stdout: R,
    child_stdin: W,
    deadline: ExchangeDeadline,
    limits: &ExchangeLimits,
    answer: impl FnMut(Query) -> Answer,
) -> Result<Vec<u8>, ExchangeError>
where
    R: Read + Send + 'static,
    W: Write + Send + 'static,
{
    serve_exchange_with_site(child_stdout, child_stdin, deadline, limits, answer, None)
}

/// Drives one worker's stdout until its `reply`, answering each `query`, `judge` and `prepare` on its stdin.
///
/// One query is outstanding at a time (the next is acted on only after the previous answer is
/// written), and every query is charged to the per-kind count before `answer` runs. `answer` runs on
/// the calling thread, so the caller bounds its own work (a compile on a miss) by the same deadline.
///
/// The worker's stdout is read on a helper thread so the deadline holds against a silent worker. The
/// reader runs at most two capped frames ahead (one queued, one blocked in `send`) and stops after a
/// non-query frame; after the deadline it holds the pipe and those frames until the child is killed.
pub(crate) fn serve_exchange_with_site<R, W>(
    child_stdout: R,
    child_stdin: W,
    deadline: ExchangeDeadline,
    limits: &ExchangeLimits,
    mut answer: impl FnMut(Query) -> Answer,
    mut ask_site: Option<&mut SiteAsk<'_>>,
) -> Result<Vec<u8>, ExchangeError>
where
    R: Read + Send + 'static,
    W: Write + Send + 'static,
{
    let reply_cap = limits.reply_cap;
    let asks = ask_site.is_some();
    let site_cap = if asks { site::SITE_FRAME_CAP } else { 0 };
    // Only `query`, `commit`, `forfeit`, `mark`, `reply` and, with site checks, `judge` and `prepare` may arrive from
    // the worker; a cap of 0 refuses a payload on the others from the header (a `commit` carries none), and an empty
    // one is rejected below.
    let worker_cap = move |ty: FrameType| match ty {
        FrameType::Query => QUERY_JSON_CAP,
        FrameType::Reply => reply_cap,
        FrameType::Forfeit => FORFEIT_PAYLOAD,
        FrameType::Mark => crate::wasm_exec::MAX_OBJECT_PATH_BYTES,
        FrameType::Judge | FrameType::Prepare => site_cap,
        FrameType::Request | FrameType::Answer | FrameType::Commit | FrameType::CheckedRequest => 0,
    };
    let tally = deadline.clone();
    let _end = EndOnDrop(deadline.clone());
    let (tx, rx) = sync_channel::<Result<Frame, FrameError>>(1);
    deadline.set_reading(true);
    let read_out = ReadOutOnDrop(deadline.clone());
    thread::Builder::new()
        .name("frames-reader".into())
        .spawn(move || {
            let _read_out = read_out;
            let mut out = child_stdout;
            loop {
                let mut res = read_frame(&mut out, worker_cap);
                // Tallied here, never queued, so a kill still finds what the pipe delivered (ADR-0180).
                if let Ok(f) = &mut res {
                    if matches!(f.ty, FrameType::Forfeit | FrameType::Mark) {
                        if tally.drained() {
                            break;
                        }
                        match tally_frame(&tally, f) {
                            Ok(()) => continue,
                            Err(e) => {
                                let _ = tx.send(Err(e));
                                break;
                            }
                        }
                    }
                }
                let more = matches!(&res, Ok(f) if matches!(f.ty, FrameType::Query | FrameType::Commit)
                    || (asks && matches!(f.ty, FrameType::Judge | FrameType::Prepare)));
                if tx.send(res).is_err() || !more {
                    break;
                }
            }
        })
        .map_err(|e| ExchangeError::Frame(FrameError::Io(e)))?;

    let mut budget = QueryBudget::new();
    let mut commits = 0usize;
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
            FrameType::Request | FrameType::CheckedRequest | FrameType::Answer => {
                return Err(ExchangeError::Violation("worker sent a parent-only frame type"));
            }
            FrameType::Judge | FrameType::Prepare => {
                let Some(ask) = ask_site.as_mut() else {
                    return Err(ExchangeError::Violation(
                        "worker asked for a site verdict this exchange does not give",
                    ));
                };
                let at = deadline.at();
                if Instant::now() >= at {
                    return Err(ExchangeError::Deadline);
                }
                let ans = ask(frame.ty, frame.payload, at)?;
                let encoded = encode_answer(ans, site::SITE_FRAME_CAP).map_err(ExchangeError::Frame)?;
                writer.send(encoded, deadline.at())?;
                continue;
            }
            // The reader tallies these and never queues one.
            FrameType::Forfeit | FrameType::Mark => continue,
            FrameType::Commit => {
                commits += 1;
                if commits > COMMIT_REQUEST_CAP {
                    return Err(ExchangeError::Violation("worker sent too many commit requests"));
                }
                if !deadline.grant_commit(Instant::now()) {
                    // Too late: the worker discards its batch. The exchange ends here, since the deadline is
                    // past or nearly so; the answer is best effort and the kill follows.
                    let _ = writer.send(commit_answer(COMMIT_LATE), Instant::now() + COMMIT_REFUSAL_WRITE);
                    return Err(ExchangeError::Deadline);
                }
                writer.send(commit_answer(COMMIT_GRANT), deadline.at())?;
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
    /// A request or query went unanswered or was answered wrongly, so the pipe's position is lost: nothing more is
    /// read from it, whatever the parent sends later (ADR-0180 D4). The reply still writes.
    broken: bool,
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
        AskChannel { io: Mutex::new(AskIo { reader, writer, next_id: 0, broken: false }), answer_cap }
    }

    /// Writes one query and reads frames until its answer. A wrong id, any other frame type, EOF or an answer
    /// over the cap (refused from its header) is an error: the exchange is broken and the worker must end.
    /// An `ok:false` answer is data for the caller.
    pub(crate) fn ask(&self, kind: QueryKind, body: &Value) -> Result<DecodedAnswer, FrameError> {
        let mut io = self.io.lock_safe();
        if io.broken {
            return Err(FrameError::Malformed("the exchange is broken"));
        }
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

    /// Writes one `judge` or `prepare` and reads its answer, as [`Self::ask`] does, under the site frames' own cap.
    /// `head` is the frame's head for the id it is given; `tail` is written as it is, never copied. Any failure breaks
    /// the exchange.
    pub(crate) fn ask_site(
        &self,
        ty: FrameType,
        head: &dyn Fn(u64) -> Result<Vec<u8>, FrameError>,
        tail: &[u8],
    ) -> Result<DecodedAnswer, FrameError> {
        let mut io = self.io.lock_safe();
        if io.broken {
            return Err(FrameError::Malformed("the exchange is broken"));
        }
        io.next_id += 1;
        let id = io.next_id;
        // A head that cannot be built has written nothing.
        let head = head(id)?;
        let answer = (|| {
            write_frame_parts(&mut io.writer, ty, &[&head, tail])?;
            let cap = site::SITE_FRAME_CAP;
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
        })();
        if answer.is_err() {
            io.broken = true;
        }
        answer
    }

    /// Asks the parent's leave to write a batch (ADR-0185) and waits for its one-byte answer. `ready(wait)` says
    /// whether an answer arrived within `wait`, so a parent that never answers cannot hold the worker. Anything but
    /// a grant (too late, a wrong frame, EOF, no answer in time) is an error and the caller writes nothing.
    pub(crate) fn commit_request(
        &self,
        wait: Duration,
        ready: &dyn Fn(Duration) -> io::Result<bool>,
    ) -> Result<(), FrameError> {
        let mut io = self.io.lock_safe();
        if io.broken {
            return Err(FrameError::Malformed("the exchange is broken"));
        }
        write_frame(&mut io.writer, FrameType::Commit, &[])?;
        // From here the request is outstanding: an error that leaves its answer unread would let a later request
        // take that answer as its own, so every error but a clean refusal breaks the exchange.
        let answer = (|| {
            if !ready(wait)? {
                return Err(FrameError::Malformed("no answer to the commit request in time"));
            }
            let frame = read_frame(&mut io.reader, |ty| usize::from(ty == FrameType::Answer))?;
            if frame.ty != FrameType::Answer || frame.payload.len() != 1 {
                return Err(FrameError::Malformed("a commit answer is one byte"));
            }
            Ok(frame.payload[0])
        })();
        match answer {
            Ok(COMMIT_GRANT) => Ok(()),
            Ok(COMMIT_LATE) => Err(FrameError::Malformed("the parent refused the commit as past its deadline")),
            Ok(_) => {
                io.broken = true;
                Err(FrameError::Malformed("unknown commit answer"))
            }
            Err(e) => {
                io.broken = true;
                Err(e)
            }
        }
    }

    /// Writes one `forfeit` frame under the io lock. A failed write is dropped: the verb's outcome never depends on it.
    pub(crate) fn forfeit(&self, fuel: u64) {
        let _ = write_frame(&mut self.io.lock_safe().writer, FrameType::Forfeit, &fuel.to_be_bytes());
    }

    /// Writes one `mark` frame under the io lock. A failed write is dropped, like a forfeit's.
    pub(crate) fn mark(&self, path: &str) {
        let _ = write_frame(&mut self.io.lock_safe().writer, FrameType::Mark, path.as_bytes());
    }

    /// Writes the one reply through the same handle the queries use.
    pub(crate) fn reply(&self, payload: &[u8]) -> Result<(), FrameError> {
        write_frame(&mut self.io.lock_safe().writer, FrameType::Reply, payload)
    }
}

type StdioChannel = AskChannel<io::Stdin, io::Stdout>;

static STDIO_CHANNEL: OnceLock<StdioChannel> = OnceLock::new();

/// Opens the worker's channel over its stdin and stdout, once; called after the request frame is read. A zero cap
/// means no answer is expected (nothing asks), but the channel still carries the worker's commit requests and its reply.
pub(crate) fn open_stdio_channel(answer_cap: usize) -> &'static StdioChannel {
    STDIO_CHANNEL.get_or_init(|| AskChannel::new(io::stdin(), io::stdout(), answer_cap))
}

/// [`AskChannel::ask`] over the worker's stdio channel; an error when none is open.
pub(crate) fn ask(kind: QueryKind, body: &Value) -> Result<DecodedAnswer, FrameError> {
    STDIO_CHANNEL.get().ok_or(FrameError::Malformed("no query channel is open"))?.ask(kind, body)
}

/// [`AskChannel::ask_site`] over the worker's stdio channel; an error when none is open.
pub(crate) fn ask_site(
    ty: FrameType,
    head: &dyn Fn(u64) -> Result<Vec<u8>, FrameError>,
    tail: &[u8],
) -> Result<DecodedAnswer, FrameError> {
    STDIO_CHANNEL.get().ok_or(FrameError::Malformed("no query channel is open"))?.ask_site(ty, head, tail)
}

/// The worker's reply: through the channel when one is open, so no frame interleaves with a query.
pub(crate) fn write_reply(payload: &[u8]) -> Result<(), FrameError> {
    match STDIO_CHANNEL.get() {
        Some(ch) => ch.reply(payload),
        None => write_frame(&mut io::stdout(), FrameType::Reply, payload),
    }
}

/// Names an object to the parent before the worker stores a `pending` mark on it (ADR-0158 D11). A no-op outside a
/// worker, and a send failure changes nothing.
pub(crate) fn report_mark(path: &str) {
    #[cfg(test)]
    tests_marks::record(path);
    if let Some(ch) = STDIO_CHANNEL.get() {
        ch.mark(path);
    }
}

/// Lets a test read the marks this thread reported, since no channel is open outside a worker.
#[cfg(test)]
pub(crate) mod tests_marks {
    use std::cell::RefCell;

    thread_local! {
        static LOG: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    }

    pub(crate) fn take() -> Vec<String> {
        LOG.with(|l| std::mem::take(&mut *l.borrow_mut()))
    }

    pub(super) fn record(path: &str) {
        LOG.with(|l| l.borrow_mut().push(path.to_string()));
    }
}

/// Reports a trapped frame's forfeit to the parent (ADR-0180). A no-op outside a worker, and a send failure changes nothing.
pub(crate) fn report_forfeit(fuel: u64) {
    if fuel == 0 {
        return;
    }
    #[cfg(test)]
    tests_forfeits::record(fuel);
    if let Some(ch) = STDIO_CHANNEL.get() {
        ch.forfeit(fuel);
    }
}

/// Lets a test read the forfeits this thread's trees reported, since no channel is open outside a worker.
#[cfg(test)]
pub(crate) mod tests_forfeits {
    use std::cell::RefCell;

    thread_local! {
        static LOG: RefCell<Option<Vec<u64>>> = const { RefCell::new(None) };
    }

    pub(crate) fn start() {
        LOG.with(|l| *l.borrow_mut() = Some(Vec::new()));
    }

    pub(crate) fn take() -> Vec<u64> {
        LOG.with(|l| l.borrow_mut().take().unwrap_or_default())
    }

    pub(super) fn record(fuel: u64) {
        LOG.with(|l| {
            if let Some(v) = l.borrow_mut().as_mut() {
                v.push(fuel);
            }
        });
    }
}

/// A worker's `commit` request, just before its atomic batch is written (ADR-0185): the parent moves its kill
/// deadline and grants, or refuses as too late, so the batch is never cut half written within the cap. Only host
/// code calls it, and only in a worker (the channel is open only there). An error means write nothing.
pub(crate) fn request_commit() -> Result<(), FrameError> {
    #[cfg(test)]
    if let Some(e) = tests_refusal::take() {
        return Err(e);
    }
    match STDIO_CHANNEL.get() {
        Some(ch) => ch.commit_request(COMMIT_GRANT_WAIT, &stdin_ready),
        None => Ok(()),
    }
}

/// The parent answers at once, so a wait this long means it is gone or stuck.
const COMMIT_GRANT_WAIT: Duration = COMMIT_GRACE;

/// Whether the worker's stdin has data or hung up within `wait`. The channel never has bytes buffered at this
/// point: the parent sends only in answer to what the worker wrote.
fn stdin_ready(wait: Duration) -> io::Result<bool> {
    use rustix::event::{poll, PollFd, PollFlags, Timespec};
    let stdin = io::stdin();
    let limit = Timespec { tv_sec: wait.as_secs() as _, tv_nsec: wait.subsec_nanos() as _ };
    loop {
        let mut fds = [PollFd::new(&stdin, PollFlags::IN)];
        match poll(&mut fds, Some(&limit)) {
            Ok(n) => return Ok(n > 0),
            Err(rustix::io::Errno::INTR) => continue,
            Err(e) => return Err(e.into()),
        }
    }
}

/// Lets a test make the next `request_commit` fail, standing in for a refusal or a dead channel.
#[cfg(test)]
pub(crate) mod tests_refusal {
    use super::FrameError;
    use std::cell::RefCell;

    thread_local! {
        static NEXT: RefCell<Option<FrameError>> = const { RefCell::new(None) };
    }

    pub(crate) fn refuse_next(e: FrameError) {
        NEXT.with(|n| *n.borrow_mut() = Some(e));
    }

    pub(super) fn take() -> Option<FrameError> {
        NEXT.with(|n| n.borrow_mut().take())
    }
}
