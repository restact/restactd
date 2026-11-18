//! In-memory event bus for server-initiated events (ADR-0039, implementing
//! ADR-0014).
//!
//! A topic is an object path. Each topic has a bounded ring buffer of recent
//! events (for late-subscriber replay / `Last-Event-ID`) and a `broadcast`
//! channel for live fan-out to Server-Sent-Events subscribers.
//!
//! Two producers publish here: the `event.publish` guest capability and the host
//! itself (lifecycle auto-publish). Two cross-cutting concerns are handled here:
//!
//! * **Process isolation** (ADR-0019): a verb invocation runs in a worker
//!   subprocess with its OWN bus. The worker turns on *capture* mode so its
//!   publishes are recorded (not fanned out — it has no subscribers) and returned
//!   to the parent, which **republishes** them to the real SSE bus.
//! * **Durability** (opt-in via `RESTACT_DURABLE_EVENTS`): a bounded global log is
//!   persisted to the `Store` so SSE replay survives a restart. Off by default
//!   (events are ephemeral push notifications, and per-publish persistence is
//!   write-heavy).

use std::collections::{HashMap, VecDeque};
use crate::store::{Attrs, AttrsExt};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use tokio::sync::broadcast;

use crate::store::Store;
use crate::sync::LockExt;

/// ADR-0120 D2: an event name is 1-128 bytes with no ASCII control characters (U+0000-U+001F, U+007F), so it can
/// always be framed as an SSE `event:` field. Checked at every publish entry point.
pub fn event_name_is_valid(name: &str) -> bool {
    !name.is_empty() && name.len() <= 128 && !name.chars().any(|c| c.is_ascii_control())
}

/// The four event names only the server speaks: a verb's publish of one is refused.
pub const RESERVED_EVENT_NAMES: [&str; 4] = ["onCreate", "onChange", "onDelete", "gap"];

/// The `$publisher` value the host stamps on its own events.
pub fn host_publisher() -> serde_json::Value {
    serde_json::json!({ "kind": "host" })
}

/// The `$publisher` value for an event a verb publishes: the deployed route pattern of the publishing frame.
/// Built as structured JSON, so a `"` or `\` in the pattern stays inside one string.
pub fn verb_publisher(route_pattern: &str) -> serde_json::Value {
    serde_json::json!({ "kind": "verb", "verb": route_pattern })
}

/// Streaming check of a verb-published payload: one JSON object, no top-level key (decoded) starting with `$`,
/// every value skipped without building a tree, nothing after the object. Returns whether the object is empty.
fn validate_event_object(data: &str) -> Result<bool, ()> {
    use serde::de::{Deserializer as _, IgnoredAny, MapAccess, Visitor};
    struct V;
    impl<'de> Visitor<'de> for V {
        type Value = Result<bool, ()>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a JSON object")
        }
        fn visit_map<A: MapAccess<'de>>(self, mut m: A) -> Result<Self::Value, A::Error> {
            let mut any = false;
            while let Some(k) = m.next_key::<std::borrow::Cow<'de, str>>()? {
                if k.starts_with('$') {
                    return Ok(Err(()));
                }
                m.next_value::<IgnoredAny>()?;
                any = true;
            }
            Ok(Ok(!any))
        }
    }
    let mut de = serde_json::Deserializer::from_str(data);
    let r = de.deserialize_map(V).map_err(|_| ())??;
    de.end().map_err(|_| ())?;
    Ok(r)
}

/// Check a verb-published payload and stamp it: the data must be empty or one JSON object with no
/// top-level `$`-prefixed member, and the `"$publisher"` member is inserted right after the opening
/// brace. Every other byte stays where the verb put it.
pub fn stamp_publisher(data: &str, publisher: &serde_json::Value) -> Result<String, &'static str> {
    const BAD: &str = "event data must be empty or one JSON object with no top-level member whose name starts with '$'";
    let stamp = format!("\"$publisher\":{publisher}");
    if data.is_empty() {
        return Ok(format!("{{{stamp}}}"));
    }
    let empty = validate_event_object(data).map_err(|_| BAD)?;
    let open = data.find('{').ok_or(BAD)?;
    let (head, tail) = data.split_at(open + 1);
    let comma = if empty { "" } else { "," };
    Ok(format!("{head}{stamp}{comma}{tail}"))
}

/// Add the host's `$publisher` member to a JSON object built by a host publisher.
pub fn with_host_publisher(mut payload: serde_json::Value) -> serde_json::Value {
    if let Some(o) = payload.as_object_mut() {
        o.insert("$publisher".to_string(), host_publisher());
    }
    payload
}

/// One published event. `seq` is a process-global monotonic id used as the SSE
/// event id and the replay cursor.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Event {
    pub seq: u64,
    pub topic: String,
    /// The event name (e.g. `onEnter`, `say`) — the SSE `event:` field.
    pub name: String,
    /// Opaque payload (JSON by convention) — the SSE `data:` field.
    pub data: String,
    /// ADR-0159: for an `onDelete` only, the read policy the object had at deletion, which every delivery
    /// gate decides from instead of a store read. Never serialized, never held by the ring or durable log.
    #[serde(skip, default)]
    pub pre_delete_read: Option<std::sync::Arc<crate::policy::PreDeleteRead>>,
    /// ADR-0158 D7: set on an event drained from the shared log rather than published on this node. Its
    /// delivery gates hold it to the topic's authorization floor, computed once for all subscribers (`None`
    /// inside the cell is a failed floor read, which refuses). An empty cell on a seq-0 `gap` instead marks
    /// a floor gap, as distinct from a trim gap (`late` is `None`). Never serialized.
    #[serde(skip, default)]
    pub late: Option<std::sync::Arc<std::sync::OnceLock<Option<u64>>>>,
    /// On a catch-up `gap` only: the newest seq the shared log had already trimmed. A stream that was owed
    /// nothing at or below it (see [`live_head_for`]) drops the gap. Never serialized.
    #[serde(skip, default)]
    pub trimmed_to: u64,
}

struct Topic {
    /// Shared with the global eviction queue so an entry costs a pointer, not a copy of the name.
    name: std::sync::Arc<str>,
    /// Created on the first subscribe, never by a publish: two 256-slot channels cost tens of KB.
    tx: Option<broadcast::Sender<std::sync::Weak<Event>>>,
    ring: VecDeque<Event>,
    /// Arrival ids of the ring's events, in step with `ring`: the eviction queue is ordered by these,
    /// since a seq can arrive out of order.
    arrivals: VecDeque<u64>,
    /// Bytes the ring holds (see [`event_bytes`]), kept running so eviction never re-measures.
    ring_bytes: usize,
    /// Seqs of the most recently evicted events (newest last), at most [`EVICTED_TRACKED`], so a
    /// resuming subscriber can be told how many events it missed.
    evicted: VecDeque<u64>,
    /// Evicted events no longer in `evicted`.
    evicted_untracked: u64,
    /// Seq of the topic's last `onDelete`, kept after the ring evicts it: nothing at or below it belongs to the
    /// current incarnation, so neither the gap count nor the replay includes it (ADR-0156).
    deleted_at: u64,
    /// ADR-0083 half 2: a SEPARATE broadcast channel fed only by descendant
    /// writes/deletes under this topic (the ancestor-walk mechanism), consumed
    /// only by connections that opted into `?scope=subtree`. Kept apart from `tx`
    /// (this topic's OWN exact-match events) so an exact subscriber's stream is
    /// completely unaffected by whether anyone, anywhere, opted into subtree
    /// delivery — zero cost while nothing has opted in, per the ADR's own framing.
    subtree_tx: Option<broadcast::Sender<std::sync::Weak<Event>>>,
    /// Highest seq of an event this topic lost, kept for [`Rings::dropped_watermark`] when the topic leaves the map.
    evicted_max: u64,
    /// The bus-wide dropped watermark when this topic was created: a cursor below it may have missed
    /// events the topic lost before it was recreated.
    floor: u64,
    /// Whether the topic sits in the idle-sweep queue.
    queued: bool,
}

impl Topic {
    fn new(name: &str, floor: u64) -> Self {
        Topic {
            name: std::sync::Arc::from(name),
            tx: None,
            ring: VecDeque::new(),
            arrivals: VecDeque::new(),
            ring_bytes: 0,
            evicted: VecDeque::new(),
            evicted_untracked: 0,
            deleted_at: 0,
            subtree_tx: None,
            evicted_max: 0,
            floor,
            queued: false,
        }
    }

    /// What the topic entry itself costs the global budget apart from its events: a fixed amount and
    /// its name.
    fn overhead(&self) -> usize {
        TOPIC_BASE_BYTES + 2 * self.name.len()
    }

    /// What the topic's broadcast channels hold while they exist. Counted and reported apart from the
    /// ring budget: evicting rings frees none of it, so it never triggers eviction.
    fn channel_cost(&self, chan_cap: usize) -> usize {
        let chans = self.tx.is_some() as usize + self.subtree_tx.is_some() as usize;
        chans * chan_cap * CHANNEL_SLOT_BYTES
    }

    fn has_receivers(&self) -> bool {
        self.tx.as_ref().is_some_and(|t| t.receiver_count() > 0)
            || self.subtree_tx.as_ref().is_some_and(|t| t.receiver_count() > 0)
    }

    /// Append to the ring, evicting the oldest events past the count cap or the byte budget; returns
    /// the (bytes, events) evicted. The newest event always stays here, so one event larger than the
    /// budget is still retained alone (the global budget may still take it).
    fn push(&mut self, ev: Event, arrival: u64, count_cap: usize, byte_cap: usize) -> (usize, usize) {
        let deleted_at = (ev.name == "onDelete").then_some(ev.seq);
        self.ring_bytes += event_bytes(&ev);
        self.ring.push_back(ev);
        self.arrivals.push_back(arrival);
        let (mut bytes, mut n) = (0, 0);
        while self.ring.len() > count_cap || (self.ring_bytes > byte_cap && self.ring.len() > 1) {
            let Some(b) = self.evict_front() else { break };
            bytes += b;
            n += 1;
        }
        if let Some(at) = deleted_at {
            if at > self.deleted_at {
                self.deleted_at = at;
                // Free the tracked window for the new incarnation (ADR-0156).
                self.evicted.retain(|s| *s > at);
                self.evicted_untracked = 0;
            }
        }
        (bytes, n)
    }

    /// Drop the oldest retained event, remembering its seq for gap counting; returns its bytes.
    fn evict_front(&mut self) -> Option<usize> {
        let old = self.ring.pop_front()?;
        self.arrivals.pop_front();
        self.evicted_max = self.evicted_max.max(old.seq);
        let b = event_bytes(&old);
        self.ring_bytes -= b;
        // The earlier incarnation's leftovers are never counted, so they never reach the gap (ADR-0156).
        if old.seq <= self.deleted_at {
            return Some(b);
        }
        if self.evicted.len() >= EVICTED_TRACKED {
            self.evicted.pop_front();
            self.evicted_untracked += 1;
        }
        self.evicted.push_back(old.seq);
        Some(b)
    }

    /// How many events a subscriber resuming after `after` missed to eviction. Zero for a fresh
    /// subscriber (`after == 0`) and when the ring still reaches back to the cursor. When the
    /// cursor predates the tracked evictions the untracked ones are counted too, so the figure is
    /// an upper bound there.
    fn missed_after(&self, after: u64) -> u64 {
        if after == 0 {
            return 0;
        }
        let after = after.max(self.deleted_at);
        let tracked = self.evicted.iter().filter(|s| **s > after).count() as u64;
        let counted = match self.evicted.front() {
            Some(first) if *first > after => tracked + self.evicted_untracked,
            _ => tracked,
        };
        // A topic recreated after the host dropped it lost its own record: the distance to the drop
        // watermark bounds what it may have lost.
        counted.max(self.floor.saturating_sub(after))
    }
}

/// Evicted seqs remembered per topic for gap counting.
const EVICTED_TRACKED: usize = 4096;

/// The default cap on one event's data as stored, `$publisher` stamp included.
pub const DEFAULT_EVENT_MAX_DATA_BYTES: usize = 64 * 1024;
/// The default byte budget of one topic's replay ring (and of the durable log).
pub const DEFAULT_EVENT_RING_MAX_BYTES: usize = 4 * 1024 * 1024;
const MAX_DATA_VAR: &str = "RESTACT_EVENT_MAX_DATA_BYTES";
const RING_MAX_VAR: &str = "RESTACT_EVENT_RING_MAX_BYTES";

/// Parse one of the event byte bounds: unset is the default; anything but a positive decimal
/// integer is an error naming the variable.
fn parse_event_bound(var: &str, raw: Option<&str>, default: usize) -> Result<usize, String> {
    let Some(raw) = raw else { return Ok(default) };
    match raw.trim().parse::<usize>() {
        Ok(n) if n > 0 && !raw.trim().starts_with('+') => Ok(n),
        _ => Err(format!("{var} must be a positive integer number of bytes; got {raw:?}")),
    }
}

fn event_bound_from_env(var: &str, default: usize) -> Result<usize, String> {
    match std::env::var(var) {
        Ok(v) => parse_event_bound(var, Some(&v), default),
        Err(std::env::VarError::NotPresent) => Ok(default),
        Err(_) => Err(format!("{var} must be a positive integer number of bytes; the value is not UTF-8")),
    }
}

/// Boot check: the three event byte bounds are unset or positive integers.
pub fn check_event_bounds_env() -> Result<(), String> {
    event_bound_from_env(MAX_DATA_VAR, DEFAULT_EVENT_MAX_DATA_BYTES)?;
    event_bound_from_env(RING_MAX_VAR, DEFAULT_EVENT_RING_MAX_BYTES)?;
    event_bound_from_env(TOTAL_MAX_VAR, DEFAULT_EVENT_TOTAL_MAX_BYTES)?;
    Ok(())
}

/// The per-event data cap, `RESTACT_EVENT_MAX_DATA_BYTES`. The boot check refuses a bad value, so
/// the fallback here only covers a process that skipped it.
pub fn max_event_data_bytes() -> usize {
    static CAP: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *CAP.get_or_init(|| event_bound_from_env(MAX_DATA_VAR, DEFAULT_EVENT_MAX_DATA_BYTES).unwrap_or(DEFAULT_EVENT_MAX_DATA_BYTES))
}

/// Refuse a payload of `payload_len` bytes whose stamped form must pass the per-event cap: the stamp
/// alone adds `"$publisher":<value>` to whatever the verb sent.
pub fn check_event_data_floor(payload_len: usize, publisher: &serde_json::Value) -> Result<(), String> {
    let stamp = "\"$publisher\":".len() + publisher.to_string().len();
    let cap = max_event_data_bytes();
    if payload_len.saturating_add(stamp) > cap {
        return Err(format!("event data is {payload_len} bytes before the host stamps it; limit is {cap} stamped"));
    }
    Ok(())
}

/// Refuse stored event data (stamp included) over the per-event cap.
pub fn check_event_data_len(data: &str) -> Result<(), String> {
    let cap = max_event_data_bytes();
    if data.len() > cap {
        return Err(format!("event data is {} bytes; limit is {cap}", data.len()));
    }
    Ok(())
}

/// What an empty topic entry costs: the struct, its map slot, its name held three times and the queue bookkeeping. Measured at about 1 KB of RSS per topic (100k one-event topics).
const TOPIC_BASE_BYTES: usize = 1024;
/// One slot of a broadcast channel: the slot itself, and the shared allocation its weak reference keeps alive
/// (the `Event` struct and the `Arc`'s counts) until every receiver has read it or it is overwritten (ADR-0169).
const CHANNEL_SLOT_BYTES: usize = std::mem::size_of::<Event>() + 72;

/// What the shared allocation, the window entry and the strings' allocation headers cost beyond the ring's
/// own measure.
const LIVE_ALLOC_BYTES: usize = 256;

/// What the live window charges an event (ADR-0169): the ring's measure, the allocation, and for an
/// event that carries a read set sixteen times its encoding (an atom encodes to at least 12 bytes and holds at most
/// about 160 bytes of heap, and the memoized encoding adds its own length).
pub(crate) fn live_measure(ev: &Event) -> usize {
    let set = ev.pre_delete_read.as_ref().map_or(0, |p| 16 * p.encode().len().max(8));
    event_bytes(ev) + LIVE_ALLOC_BYTES + set
}

/// A fixed charge per retained event, for the ring slot and its queue entry.
const EVENT_OVERHEAD: usize = 64;

/// What an event costs against a byte budget: its data, name and topic plus a fixed charge, measured
/// without serialising. All of it is immutable once stored, so running totals stay exact.
pub(crate) fn event_bytes(ev: &Event) -> usize {
    event_charge(&ev.topic, &ev.name, &ev.data)
}

/// The charge of an event's data, name and topic: the ring's per-event cost, and the part of the durable
/// PostgreSQL log's charge that does not depend on a read set.
pub(crate) fn event_charge(topic: &str, name: &str, data: &str) -> usize {
    EVENT_OVERHEAD + data.len() + name.len() + topic.len()
}

/// SHA-256 of the topic's UTF-8 bytes: the fixed-width key of a topic's prune mark in the PostgreSQL event
/// log. The migration computes the same in SQL (`sha256(convert_to(topic, 'UTF8'))`).
#[cfg(any(feature = "postgres", test))]
pub(crate) fn topic_key(topic: &str) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::digest(topic.as_bytes()).into()
}

/// The longest topic a verb may publish to.
pub const MAX_TOPIC_BYTES: usize = crate::wasm_exec::MAX_OBJECT_PATH_BYTES;

/// The default byte budget across every topic's ring.
pub const DEFAULT_EVENT_TOTAL_MAX_BYTES: usize = 64 * 1024 * 1024;
const TOTAL_MAX_VAR: &str = "RESTACT_EVENT_TOTAL_MAX_BYTES";

/// `RESTACT_EVENT_TOTAL_MAX_BYTES`, the budget across every topic's ring.
pub fn total_max_bytes() -> usize {
    event_bound_from_env(TOTAL_MAX_VAR, DEFAULT_EVENT_TOTAL_MAX_BYTES).unwrap_or(DEFAULT_EVENT_TOTAL_MAX_BYTES)
}

/// `RESTACT_EVENT_RING_MAX_BYTES`, read once: the per-topic ring budget, the durable log's budget and the
/// total one invocation may publish.
pub fn ring_max_bytes() -> usize {
    static CAP: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *CAP.get_or_init(|| event_bound_from_env(RING_MAX_VAR, DEFAULT_EVENT_RING_MAX_BYTES).unwrap_or(DEFAULT_EVENT_RING_MAX_BYTES))
}

thread_local! {
    /// Bytes the invocation running on this thread has published so far, and how many scopes are open.
    static INVOCATION_EVENT_BYTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static INVOCATION_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Marks an invocation tree on this thread. The outermost scope starts the published-bytes total at
/// zero; a tree entered inside it (a lifecycle hook a verb's write fires) shares that total, so a verb
/// and its hooks answer to one cap. A hook fired by a plain data-plane write has no enclosing scope and
/// starts its own.
pub struct InvocationEventScope;

impl InvocationEventScope {
    pub fn enter() -> Self {
        INVOCATION_DEPTH.with(|d| {
            if d.get() == 0 {
                INVOCATION_EVENT_BYTES.with(|c| c.set(0));
            }
            d.set(d.get() + 1);
        });
        Self
    }
}

impl Drop for InvocationEventScope {
    fn drop(&mut self) {
        INVOCATION_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
    }
}

/// Count one publish against the running invocation's total, refusing it when that would pass the ring
/// budget. A refused publish adds nothing.
pub fn charge_invocation_event(topic: &str, name: &str, data: &str) -> Result<(), String> {
    let cost = topic.len() + name.len() + data.len();
    let cap = ring_max_bytes();
    INVOCATION_EVENT_BYTES.with(|c| {
        let total = c.get().saturating_add(cost);
        if total > cap {
            return Err(format!("this invocation has published {total} bytes of events; limit is {cap}"));
        }
        c.set(total);
        Ok(())
    })
}

/// The reserved store key holding the durable event log (opt-in). In the `@`
/// namespace, so it is not a client-addressable object and is filtered from
/// listings (ADR-0028).
const DURABLE_KEY: &str = "@events/log";

/// The sizes a push is bounded by.
#[derive(Clone, Copy)]
struct Limits {
    chan_cap: usize,
    ring_cap: usize,
    ring_max_bytes: usize,
    total_max_bytes: usize,
}

/// Every topic's ring plus the global byte ledger. `fifo` lists retained events in arrival order so the
/// globally oldest can be evicted in O(1); entries a per-topic eviction already removed are skipped when
/// they reach the front, and compacted away when they outnumber the live ones. Entries carry an arrival id
/// assigned under this lock, never the event's seq, which may arrive out of order.
struct Rings {
    map: HashMap<String, Topic>,
    fifo: VecDeque<(std::sync::Arc<str>, u64, usize)>,
    /// Retained events plus each topic's own overhead: what the budget bounds.
    bytes: usize,
    /// Memory held by live broadcast channels, bounded by `RESTACT_MAX_SSE_STREAMS`.
    chan_bytes: usize,
    /// The live window (ADR-0169): the one strong copy of each recently published event, oldest first with
    /// its measure. Channels hold only weak references, so this is all the event data the channels pin.
    window: VecDeque<(std::sync::Arc<Event>, usize)>,
    window_bytes: usize,
    live: usize,
    next_arrival: u64,
    /// The highest seq lost with a topic that left the map; a topic created later inherits it as its floor.
    dropped_watermark: u64,
    /// Topics holding a channel, checked a few at a time for idleness as new ones appear.
    channeled: VecDeque<std::sync::Arc<str>>,
}

impl Rings {
    fn new() -> Self {
        Rings {
            map: HashMap::new(),
            fifo: VecDeque::new(),
            bytes: 0,
            chan_bytes: 0,
            window: VecDeque::new(),
            window_bytes: 0,
            live: 0,
            next_arrival: 0,
            dropped_watermark: 0,
            channeled: VecDeque::new(),
        }
    }

    /// Take `ev` into the live window and evict the oldest entries past `max`. The newest always stays, so an
    /// event larger than the window is still deliverable until the next publish.
    fn hold(&mut self, ev: Event, max: usize) -> std::sync::Arc<Event> {
        let m = live_measure(&ev);
        let arc = std::sync::Arc::new(ev);
        self.window.push_back((arc.clone(), m));
        self.window_bytes += m;
        while self.window_bytes > max && self.window.len() > 1 {
            if let Some((_, m)) = self.window.pop_front() {
                self.window_bytes -= m;
            }
        }
        // A flood of small events grows the queue; give the capacity back once the window holds few.
        if self.window.capacity() > 4 * self.window.len() + 1024 {
            self.window.shrink_to_fit();
        }
        arc
    }

    fn topic(&mut self, name: &str) -> &mut Topic {
        match self.map.entry(name.to_string()) {
            std::collections::hash_map::Entry::Occupied(o) => o.into_mut(),
            std::collections::hash_map::Entry::Vacant(v) => {
                let t = Topic::new(name, self.dropped_watermark);
                self.bytes += t.overhead();
                v.insert(t)
            }
        }
    }

    /// Run `f` on `name`'s topic (created if absent), keeping the ledger in step with the topic's overhead
    /// and sweeping a few idle channeled topics.
    fn with_topic<R>(&mut self, name: &str, lim: Limits, f: impl FnOnce(&mut Topic) -> R) -> R {
        self.sweep_idle(lim);
        let t = self.topic(name);
        let before = t.channel_cost(lim.chan_cap);
        let r = f(t);
        let after = t.channel_cost(lim.chan_cap);
        let has_chan = t.tx.is_some() || t.subtree_tx.is_some();
        let enqueue = has_chan && !t.queued;
        if enqueue {
            t.queued = true;
        }
        let arc = t.name.clone();
        self.chan_bytes = self.chan_bytes + after - before;
        if enqueue {
            self.channeled.push_back(arc);
        }
        self.enforce_total(lim);
        r
    }

    /// Release up to a few queued topics whose subscribers are all gone.
    fn sweep_idle(&mut self, lim: Limits) {
        for _ in 0..4 {
            let Some(name) = self.channeled.pop_front() else { return };
            let Some(t) = self.map.get_mut(&*name) else { continue };
            if t.has_receivers() {
                self.channeled.push_back(name);
                continue;
            }
            self.chan_bytes -= t.channel_cost(lim.chan_cap);
            t.tx = None;
            t.subtree_tx = None;
            t.queued = false;
            if t.ring.is_empty() {
                self.remove_topic(&name, lim.chan_cap);
            }
        }
    }

    /// Whether `topic` was deleted after `mark`, or may have lost history after it.
    fn deleted_since(&self, topic: &str, mark: u64) -> bool {
        match self.map.get(topic) {
            Some(t) => t.deleted_at > mark || t.floor > mark,
            None => self.dropped_watermark > mark,
        }
    }

    /// Take an empty, unwatched topic out of the map, remembering how far back it lost events.
    fn remove_topic(&mut self, name: &str, chan_cap: usize) {
        if let Some(t) = self.map.remove(name) {
            self.bytes -= t.overhead();
            self.chan_bytes -= t.channel_cost(chan_cap);
            self.dropped_watermark = self.dropped_watermark.max(t.evicted_max);
        }
    }

    /// Retain `ev` on its topic and hold the whole set within the global budget.
    fn push(&mut self, ev: &Event, lim: Limits) {
        let b = event_bytes(ev);
        let arrival = self.next_arrival;
        self.next_arrival += 1;
        let t = self.topic(&ev.topic);
        let name = t.name.clone();
        // The ring outlives the delete, so it never keeps the read set (ADR-0159 D2).
        let mut stored = ev.clone();
        stored.pre_delete_read = None;
        let (evicted_bytes, evicted) = t.push(stored, arrival, lim.ring_cap, lim.ring_max_bytes);
        self.bytes = self.bytes + b - evicted_bytes;
        self.live = self.live + 1 - evicted;
        self.fifo.push_back((name, arrival, b));
        self.enforce_total(lim);
        if self.fifo.len() > 2 * self.live + 1024 {
            let map = &self.map;
            self.fifo.retain(|(name, arr, _)| {
                map.get(&**name).and_then(|t| t.arrivals.front()).map(|f| *arr >= *f).unwrap_or(false)
            });
        }
    }

    /// Evict the globally oldest events until the total is back under budget. A topic emptied this way
    /// leaves the map unless a subscriber holds its channel; the subscriber count is capped by
    /// `RESTACT_MAX_SSE_STREAMS`, so what stays is bounded.
    fn enforce_total(&mut self, lim: Limits) {
        while self.bytes > lim.total_max_bytes {
            let Some((name, arr, _)) = self.fifo.pop_front() else { break };
            let Some(t) = self.map.get_mut(&*name) else { continue };
            if t.arrivals.front() != Some(&arr) {
                continue;
            }
            if let Some(b) = t.evict_front() {
                self.bytes -= b;
                self.live -= 1;
            }
            if t.ring.is_empty() && !t.has_receivers() {
                self.remove_topic(&name, lim.chan_cap);
            }
        }
    }
}

/// Cross-node event transport (ADR-0050): persist + broadcast cluster-wide. `None`
/// in-process (today's local-only bus). The PostgreSQL impl INSERTs into `event_log`
/// (allocating the cluster-wide seq) + `NOTIFY`s a seq pointer; a per-node LISTEN
/// loop SELECTs the row and re-injects it via [`EventBus::publish_local`], so SSE
/// subscribers + the subscription-delivery loop on EVERY node see it.
pub trait EventTransport: Send + Sync {
    /// Persist + broadcast `topic`/`name`/`data` cluster-wide; return the cluster seq. 0 means the event was
    /// NOT recorded (a failed append); [`EventBus::publish_delete_checked`] relies on that to fail closed.
    fn publish(&self, topic: &str, name: &str, data: &str, pre_delete_read: Option<&crate::policy::PreDeleteRead>) -> u64;
    /// Persisted events on `topic` with `seq > after` (cross-node replay history): the newest at most
    /// `max_events` of them within `max_bytes`, oldest first, and how many events after the cursor were
    /// cut to stay in those bounds (zero without a cursor).
    fn replay(&self, topic: &str, after: u64, max_events: usize, max_bytes: usize) -> (Vec<Event>, u64);
    /// [`Self::replay`] plus the newest committed seq in the same snapshot (`0` when the transport cannot
    /// say): every row at or below it was visible to the replay, which delivered, cut or counted it, so a
    /// live event at or below it is one the stream already has (ADR-0156 D6).
    fn replay_head(&self, topic: &str, after: u64, max_events: usize, max_bytes: usize) -> (Vec<Event>, u64, u64) {
        let (events, missed) = self.replay(topic, after, max_events, max_bytes);
        (events, missed, 0)
    }
    /// The newest committed seq now, which a stream that replays nothing takes at subscribe; `None` when the read
    /// failed, so a stream that cannot learn its snapshot head is refused rather than opened against a head of
    /// `0`, which would let a stale `onDelete` through. A transport with no log reports `Some(0)`.
    fn try_head(&self) -> Option<u64> {
        Some(0)
    }
    /// [`Self::publish`] unless `topic` was deleted after `mark`. `None` when dropped; `Some(0)` when the append
    /// failed. A transport whose delete can commit between the check and the append overrides this to hold one
    /// lock across both; this default does not, and is atomic only where the transport has no concurrent delete.
    fn publish_unless_deleted_since(&self, topic: &str, name: &str, data: &str, mark: u64) -> Option<u64> {
        match self.deleted_since(&[topic.to_string()], mark) {
            Some(found) if found.is_empty() => Some(self.publish(topic, name, data, None)),
            _ => None,
        }
    }
    /// Which of `topics` had an `onDelete` committed with a seq above `mark`, or may have lost history past it
    /// (a prune mark above it, or the marks floor above it, which answers every topic). `None` when the log
    /// cannot be read, which callers treat as deleted.
    fn deleted_since(&self, topics: &[String], mark: u64) -> Option<Vec<String>>;
    /// Whether an `onDelete` of `topic` was committed with a seq above `seq`, deletions only: an eviction or a
    /// trim is not one. `true` when the log cannot be read. The claim decides this in its own transaction; this
    /// read is the independent answer the claim tests compare it with.
    #[cfg_attr(not(test), allow(dead_code))]
    fn deleted_after(&self, topic: &str, seq: u64) -> bool;
    /// The sequence space's `(epoch, high-water)` for an authorization mark (ADR-0158 D2): an upper bound on every
    /// seq allocated so far, committed or not, the same on every node. `None` when it cannot be read, which
    /// the caller treats as a refusal.
    fn replay_mark(&self) -> Option<(String, u64)>;

    /// Take the next sequence value without publishing an event under it (ADR-0158 D7): a mark read after
    /// this call is at or above the value, one read before it is below. `None` when unsupported or failed.
    fn reserve_seq(&self) -> Option<u64> {
        None
    }
    /// The epoch alone, for a caller that needs no high-water. A transport whose epoch is a constant answers
    /// without I/O; the default reads the mark.
    fn epoch(&self) -> Option<String> {
        self.replay_mark().map(|(e, _)| e)
    }
    /// Whether a retained event at or under `path` (the topic itself or one below it) has `seq <= up_to`: what a
    /// replay-floor tombstone could withhold (ADR-0158 D4). `None` when the transport cannot say, which keeps
    /// the tombstone.
    fn retains_under(&self, _path: &str, _up_to: u64) -> Option<bool> {
        None
    }
}

/// A live receiver over weak references into the bus's window (ADR-0169). It has tokio's receiver's `recv`,
/// `try_recv` and error types. A reference whose event the window let go is a lag, and a run of them, with
/// any count tokio reports, comes back as one `Lagged(n)`. The owed count and the look-ahead live here, not
/// in a `recv` future, so a cancelled `recv` loses nothing.
pub struct LiveReceiver {
    rx: broadcast::Receiver<std::sync::Weak<Event>>,
    owed: u64,
    /// The first live reference after a run, held weak so a reader that stops pins no event data.
    ahead: Option<std::sync::Weak<Event>>,
}

impl LiveReceiver {
    fn new(rx: broadcast::Receiver<std::sync::Weak<Event>>) -> Self {
        Self { rx, owed: 0, ahead: None }
    }

    /// The receiver as a stream of `recv` results, ending when the channel closes.
    pub fn into_stream(self) -> impl futures_util::Stream<Item = Result<Event, broadcast::error::RecvError>> {
        futures_util::stream::unfold(self, |mut r| async move {
            match r.recv().await {
                Err(broadcast::error::RecvError::Closed) => None,
                item => Some((item, r)),
            }
        })
    }

    /// The next event without waiting. While a count is owed it never reports `Empty`: the lag comes first.
    pub fn try_recv(&mut self) -> Result<Event, broadcast::error::TryRecvError> {
        use broadcast::error::TryRecvError as E;
        loop {
            let item = match self.ahead.take() {
                Some(w) => Ok(w),
                None => self.rx.try_recv(),
            };
            match item {
                Ok(w) => match w.upgrade() {
                    Some(a) if self.owed == 0 => return Ok((*a).clone()),
                    Some(_) => {
                        self.ahead = Some(w);
                        return Err(E::Lagged(std::mem::take(&mut self.owed)));
                    }
                    None => self.owed += 1,
                },
                Err(E::Lagged(n)) => self.owed += n,
                Err(e) if self.owed == 0 => return Err(e),
                Err(_) => return Err(E::Lagged(std::mem::take(&mut self.owed))),
            }
        }
    }

    /// The next event, waiting for one. A count that is already owed is returned without waiting.
    pub async fn recv(&mut self) -> Result<Event, broadcast::error::RecvError> {
        use broadcast::error::{RecvError as R, TryRecvError as E};
        loop {
            if self.ahead.is_some() || self.owed > 0 {
                match self.try_recv() {
                    Ok(ev) => return Ok(ev),
                    Err(E::Lagged(n)) => return Err(R::Lagged(n)),
                    Err(E::Closed) => return Err(R::Closed),
                    Err(E::Empty) => {}
                }
            }
            match self.rx.recv().await {
                Ok(w) => match w.upgrade() {
                    Some(a) => return Ok((*a).clone()),
                    None => self.owed += 1,
                },
                Err(R::Lagged(n)) => self.owed += n,
                Err(R::Closed) => return Err(R::Closed),
            }
        }
    }
}

/// Per-topic ring buffer + broadcast fan-out. Cheap to share via `Arc`.
pub struct EventBus {
    seq: AtomicU64,
    /// Names this bus's sequence space (ADR-0158 D2): a mark taken in another epoch is ignored.
    epoch: String,
    /// The highest seq this bus resumed at boot, which only a durable bus has: the retained events at or below
    /// it were published before this boot, so a mark of another epoch withholds up to it (ADR-0158 D2).
    boot_seq: u64,
    /// Cross-node transport (ADR-0050), set once at startup on the PostgreSQL
    /// backend. When present, the cluster seq + fan-out flow through it + the LISTEN
    /// loop; when absent the bus is local-only (the `seq` counter + immediate fan-out).
    transport: std::sync::OnceLock<std::sync::Arc<dyn EventTransport>>,
    topics: Mutex<Rings>,
    /// Recent events retained per topic for replay.
    ring_cap: usize,
    /// Byte budget of one topic's ring.
    ring_max_bytes: usize,
    /// Byte budget across every topic's ring.
    total_max_bytes: usize,
    /// Broadcast channel capacity per topic (lagging subscribers drop oldest).
    chan_cap: usize,
    /// When `Some`, publishes are RECORDED here instead of fanned out (the
    /// process-isolation worker path); the parent drains + republishes them.
    capture: Mutex<Option<Vec<CapturedEvent>>>,
    /// A worker's record of what it stamped `pending` and the parent epoch that qualifies it (ADR-0158 D11).
    pending: Mutex<PendingMarks>,
    /// Durable global log (opt-in): the bounded recent events + the backing store.
    /// `None` when durability is off (the default).
    durable: Option<DurableLog>,
    /// Global tap (ADR-0045): every non-captured publish is ALSO sent here, so
    /// the subscription-delivery loop observes all topics through one receiver.
    /// Worker-captured publishes reach it when the parent republishes them.
    tap: broadcast::Sender<Event>,
    /// The highest seq fanned out locally or noted at start: the PostgreSQL bus's `seq` counter is unused,
    /// so [`Self::deletion_mark`] reads this too.
    head: AtomicU64,
}

/// The transport could not read the log head a new stream is measured against.
#[derive(Debug, Clone, Copy)]
pub struct HeadUnavailable;

/// What [`EventBus::subscribe_live`] hands a stream: the replay, the live receiver, the evicted count, and the
/// newest seq the replay's snapshot already covered (`0` in-process), and the newest committed seq from before
/// the receiver existed (`0` in-process).
pub struct LiveSubscription {
    pub replay: Vec<Event>,
    pub rx: LiveReceiver,
    pub missed: u64,
    pub head: u64,
    pub pre_head: u64,
}

/// The head a live event is measured against. A replay never carries a topic's last `onDelete` (it sits at
/// the deletion floor it starts after), so one that committed after the receiver existed is the stream's to
/// deliver even when the replay snapshot, taken later, already covers its seq (ADR-0156 D6). A catch-up `gap`
/// stands in for such a row too, so it is measured against the same earlier head.
pub fn live_head_for(ev: &Event, snapshot_head: u64, pre_head: u64) -> u64 {
    if ev.name == "onDelete" || ev.seq == 0 {
        pre_head.min(snapshot_head)
    } else {
        snapshot_head
    }
}

/// The most objects one worker run reports as stamped `pending`; a run past it leaves the rest for the
/// epoch-qualified mark to bound.
pub const MAX_PENDING_MARKS: usize = 1024;

#[derive(Default)]
struct PendingMarks {
    epoch: Option<String>,
    paths: Vec<String>,
}

/// A captured publish: `(topic, name, data, by_verb)`.
pub type CapturedEvent = (String, String, String, bool);

struct DurableLog {
    store: std::sync::Arc<dyn Store>,
    epoch: String,
    /// The retained events and their running byte total.
    recent: Mutex<(VecDeque<Event>, usize)>,
    cap: usize,
    max_bytes: usize,
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new()
    }
}

impl EventBus {
    pub fn new() -> Self {
        Self::with_budgets(
            ring_max_bytes(),
            event_bound_from_env(TOTAL_MAX_VAR, DEFAULT_EVENT_TOTAL_MAX_BYTES).unwrap_or(DEFAULT_EVENT_TOTAL_MAX_BYTES),
        )
    }

    /// A bus with explicit per-topic and across-topic byte budgets.
    pub fn with_budgets(ring_max_bytes: usize, total_max_bytes: usize) -> Self {
        Self {
            seq: AtomicU64::new(0),
            epoch: mint_epoch(),
            boot_seq: 0,
            transport: std::sync::OnceLock::new(),
            topics: Mutex::new(Rings::new()),
            ring_cap: 256,
            ring_max_bytes,
            total_max_bytes,
            chan_cap: 256,
            capture: Mutex::new(None),
            pending: Mutex::new(PendingMarks::default()),
            durable: None,
            tap: broadcast::channel(256).0,
            head: AtomicU64::new(0),
        }
    }

    fn limits(&self) -> Limits {
        Limits {
            chan_cap: self.chan_cap,
            ring_cap: self.ring_cap,
            ring_max_bytes: self.ring_max_bytes,
            total_max_bytes: self.total_max_bytes,
        }
    }

    /// A bus that persists a bounded global log to `store` (opt-in, ADR-0039), and
    /// repopulates the rings + the seq counter from it on construction so SSE
    /// replay survives a restart.
    pub fn with_store(store: std::sync::Arc<dyn Store>) -> Self {
        let mut bus = Self::new();
        let cap = bus.ring_cap;
        let max_bytes = bus.ring_max_bytes;
        let mut recent = (VecDeque::new(), 0usize);
        // One read gives the log and its epoch together (ADR-0158 D2). A read that fails, or a log that does
        // not parse, adopts neither and writes nothing: this boot keeps its minted epoch, so every mark made
        // under the old one is foreign next boot and withholds what predates it.
        if let Ok(stored) = store.get_attrs(DURABLE_KEY) {
            let log = match stored.str_of("log") {
                None => Some(Vec::new()),
                Some(s) => serde_json::from_str::<Vec<Event>>(s).ok(),
            };
            if let Some(log) = log {
                for ev in log {
                    DurableLog::push_bounded(&mut recent, ev, cap, max_bytes);
                }
                match stored.str_of("epoch") {
                    Some(e) if !e.is_empty() => bus.epoch = e.to_string(),
                    _ => persist_epoch(&*store, &bus.epoch, stored),
                }
            }
        }
        // Resume the seq counter past the highest persisted id (monotonic cursors).
        let max_seq = recent.0.iter().map(|e| e.seq).max().unwrap_or(0);
        bus.seq = AtomicU64::new(max_seq);
        bus.boot_seq = max_seq;
        // Repopulate per-topic rings so a fresh subscriber replays the backlog.
        {
            let lim = bus.limits();
            let mut rings = bus.topics.lock_safe();
            for ev in &recent.0 {
                rings.push(ev, lim);
            }
        }
        bus.durable = Some(DurableLog {
            store,
            epoch: bus.epoch.clone(),
            recent: Mutex::new(recent),
            cap,
            max_bytes,
        });
        bus
    }

    /// Turn on capture mode (the process-isolation worker): subsequent publishes
    /// are recorded for the parent to republish, not fanned out.
    pub fn start_capture(&self) {
        *self.capture.lock_safe() = Some(Vec::new());
    }

    /// Name the parent's epoch, which a worker's `pending` marks carry (ADR-0158 D11).
    pub fn set_parent_epoch(&self, epoch: Option<String>) {
        self.pending.lock_safe().epoch = epoch;
    }

    /// The stored form of a worker's `pending` mark: qualified by the parent's epoch when it sent one, so a
    /// mark no parent replaced is bounded to one boot on the default bus (ADR-0158 D11).
    pub fn pending_mark(&self) -> String {
        match &self.pending.lock_safe().epoch {
            Some(e) => format!("{}{e}", crate::replay_floor::PENDING_PREFIX),
            None => crate::replay_floor::PENDING.to_string(),
        }
    }

    /// Record that this worker stamped `pending` on `path`, for the response to report.
    pub fn note_pending(&self, path: &str) {
        let mut p = self.pending.lock_safe();
        if p.paths.len() < MAX_PENDING_MARKS && !p.paths.iter().any(|x| x == path) {
            p.paths.push(path.to_string());
        }
    }

    /// The paths this worker stamped `pending`, for the parent to replace.
    pub fn take_pending(&self) -> Vec<String> {
        std::mem::take(&mut self.pending.lock_safe().paths)
    }

    /// Whether this bus records publishes for a parent instead of fanning them out (the isolation worker).
    pub fn is_capturing(&self) -> bool {
        self.capture.lock_safe().is_some()
    }

    /// The `(epoch, high-water)` an authorization mark records (ADR-0158 D2): the largest seq allocated so far.
    /// `None` in capture mode, whose seqs are the parent's to assign, and when a transport cannot read its own.
    pub fn replay_mark(&self) -> Option<(String, u64)> {
        if self.is_capturing() {
            return None;
        }
        match self.transport.get() {
            Some(t) => t.replay_mark(),
            None => Some((self.epoch.clone(), self.seq.load(Ordering::SeqCst))),
        }
    }

    /// The `(epoch, boot high-water)` a replay floor is read against (ADR-0158 D2, D5): a mark of this epoch
    /// withholds up to its own seq, a mark of any other up to the boot high-water (everything, for a transport
    /// whose epoch is constant). No I/O. `None` in capture
    /// mode and when a transport cannot name its epoch.
    pub fn floor_basis(&self) -> Option<(String, u64)> {
        if self.is_capturing() {
            return None;
        }
        match self.transport.get() {
            // A constant epoch keeps every boot's events, so a mark of any other epoch withholds them all.
            Some(t) => t.epoch().map(|e| (e, u64::MAX)),
            None => Some((self.epoch.clone(), self.boot_seq)),
        }
    }

    /// The retained events a tombstone sweep checks (ADR-0158 D4): this bus's rings and durable log, and the
    /// transport's log. `None` in capture mode and when a transport cannot name its epoch.
    pub(crate) fn retained(&self) -> Option<Retained> {
        if self.is_capturing() {
            return None;
        }
        let transport = match self.transport.get() {
            Some(t) => Some((t.clone(), t.epoch()?)),
            None => None,
        };
        let epoch = transport.as_ref().map_or_else(|| self.epoch.clone(), |t| t.1.clone());
        let mut rings = RetainedSource::new(Some(epoch));
        for t in self.topics.lock_safe().map.values() {
            for e in &t.ring {
                rings.add(&e.topic, e.seq);
            }
        }
        let mut r = Retained { sources: vec![rings], transport };
        if let Some(d) = &self.durable {
            let mut log = RetainedSource::new(Some(d.epoch.clone()));
            for e in &d.recent.lock_safe().0 {
                log.add(&e.topic, e.seq);
            }
            r.sources.push(log);
        }
        Some(r)
    }

    /// Drain the captured `(topic, name, data, by_verb)` records (worker → parent forward). `by_verb`
    /// is set only for events a verb published; the host's own lifecycle events carry `false`.
    pub fn drain_captured(&self) -> Vec<CapturedEvent> {
        self.capture.lock_safe().take().unwrap_or_default()
    }

    fn with_topic<R>(&self, topic: &str, f: impl FnOnce(&mut Topic) -> R) -> R {
        let lim = self.limits();
        self.topics.lock_safe().with_topic(topic, lim, f)
    }

    /// Set the cross-node transport (ADR-0050), once, at startup. A no-op if already set.
    pub fn set_transport(&self, transport: std::sync::Arc<dyn EventTransport>) {
        let _ = self.transport.set(transport);
    }

    /// Publish `name`/`data` on `topic`. In capture mode, record it for the parent
    /// (no fan-out). With a cross-node transport, the transport assigns the cluster
    /// seq + NOTIFYs and the LISTEN loop fans out on every node. Otherwise (in-process)
    /// append to the ring, fan out to live subscribers, and (when durable) persist.
    /// Returns the event.
    pub fn publish(&self, topic: &str, name: &str, data: &str) -> Event {
        self.publish_inner(topic, name, data, None, false, false).0
    }

    /// [`Self::publish`] for an event a verb published (`event.publish`): a worker records it as the
    /// verb's, which is what the parent holds to the per-invocation total and caps.
    pub fn publish_by_verb(&self, topic: &str, name: &str, data: &str) -> Event {
        self.publish_inner(topic, name, data, None, true, false).0
    }

    /// Publish an `onDelete` event carrying the object's pre-delete read set (ADR-0159), otherwise
    /// identical to [`Self::publish`]. The set rides only live receivers and the transport; the ring and
    /// the durable log never hold it.
    #[cfg(test)]
    pub fn publish_delete(
        &self,
        topic: &str,
        name: &str,
        data: &str,
        pre_delete_read: std::sync::Arc<crate::policy::PreDeleteRead>,
    ) -> Event {
        self.publish_inner(topic, name, data, Some(pre_delete_read), false, false).0
    }

    /// A deletion-boundary publish carrying the pre-delete read set, for a boundary that must be recorded before the delete proceeds
    /// (restact#983): `Err` when a cross-node transport reports the publish failed (seq 0, which the
    /// PostgreSQL transport returns after logging a failed append) or the Fs durable log could not
    /// persist it (ADR-0156). A plain in-memory bus cannot fail, and capture mode (a worker) defers to
    /// the parent's republish, so neither is an error.
    pub fn publish_delete_checked(
        &self,
        topic: &str,
        name: &str,
        data: &str,
        pre_delete_read: std::sync::Arc<crate::policy::PreDeleteRead>,
    ) -> Result<Event, ()> {
        let capturing = self.capture.lock_safe().is_some();
        let (ev, persisted) = self.publish_inner(topic, name, data, Some(pre_delete_read), false, true);
        if !capturing && (!persisted || (ev.seq == 0 && self.transport.get().is_some())) {
            return Err(());
        }
        Ok(ev)
    }

    /// Whether this bus keeps history past the process (the durable log or a cross-node transport); the
    /// deletion boundary is then recorded even with events disabled (ADR-0156).
    pub fn persists_history(&self) -> bool {
        self.durable.is_some() || self.transport.get().is_some()
    }

    fn publish_inner(
        &self,
        topic: &str,
        name: &str,
        data: &str,
        pre_delete_read: Option<std::sync::Arc<crate::policy::PreDeleteRead>>,
        by_verb: bool,
        checked: bool,
    ) -> (Event, bool) {
        // Capture (worker): record the raw triple; the parent assigns the real seq
        // on republish. No fan-out (the worker has no subscribers) and no persist
        // (the parent persists on republish). NOTE: the read set does NOT
        // survive a worker round-trip (the capture protocol forwards only
        // `(topic, name, data)` triples) — harmless today because `object_delete`
        // always runs in the parent process (never delegated to a worker; see
        // `process_exec.rs`'s `object_delete`), so `publish_delete_checked` is never called
        // from inside capture mode.
        if let Some(cap) = self.capture.lock_safe().as_mut() {
            cap.push((topic.to_string(), name.to_string(), data.to_string(), by_verb));
            return (Event {
                seq: 0,
                topic: topic.to_string(),
                name: name.to_string(),
                data: data.to_string(),
                pre_delete_read,
                late: None,
                trimmed_to: 0,
            }, true);
        }
        // Cross-node (ADR-0050): the cluster seq comes from the transport (the DB
        // bigserial), which also NOTIFYs. Fan-out then happens on EVERY node — incl.
        // this one — via the LISTEN loop → `publish_local`, so we do NOT fan out here
        // (uniform delivery, no self-vs-peer double-send).
        if let Some(t) = self.transport.get() {
            let seq = t.publish(topic, name, data, pre_delete_read.as_deref());
            return (Event {
                seq,
                topic: topic.to_string(),
                name: name.to_string(),
                data: data.to_string(),
                pre_delete_read,
                late: None,
                trimmed_to: 0,
            }, true);
        }
        // In-process: a local monotonic seq + immediate fan-out. The seq is allocated inside the rings' lock,
        // so a sweep never sees one that is allocated but not yet in a ring.
        let ev = Event { seq: 0, topic: topic.to_string(), name: name.to_string(), data: data.to_string(), pre_delete_read, late: None, trimmed_to: 0 };
        self.fan_out_with(ev, true, checked)
    }

    /// Fan out an event that ALREADY carries its (cluster-assigned) seq onto the LOCAL
    /// bus — the LISTEN loop calls this for every event NOTIFYed cluster-wide. Never
    /// re-enters the transport (so there is no INSERT/NOTIFY echo loop). PostgreSQL and tests
    /// (the LISTEN loop is the only production caller).
    #[cfg(any(test, feature = "postgres"))]
    pub fn publish_local(&self, ev: Event) {
        let _ = self.fan_out(ev, false);
    }

    /// Append to the topic ring, fan out to live SSE subscribers + the global tap,
    /// (when durable) persist, and — ADR-0083 half 2 — walk `ev.topic`'s ancestors
    /// so any `?scope=subtree` connection anchored at one of them also sees this
    /// write. The shared tail of `publish`/`publish_local`.
    /// Returns false when the durable log could not persist `ev` (ADR-0156).
    #[cfg(any(test, feature = "postgres"))]
    fn fan_out(&self, ev: Event, checked: bool) -> bool {
        self.fan_out_with(ev, false, checked).1
    }

    /// [`Self::fan_out`] that can allocate the seq inside the rings' lock (so it is in a ring before any
    /// reader of the rings can see the counter move); returns the event and whether the durable log took it.
    /// A `checked` deletion boundary is persisted FIRST, under the same lock, and if that fails goes nowhere
    /// (no ring, receiver, tap or retained-log entry; its seq is skipped, never reused): the delete is
    /// refused, so the object's history must stay intact and no phantom `onDelete` may surface later.
    fn fan_out_with(&self, ev: Event, allocate: bool, checked: bool) -> (Event, bool) {
        self.fan_out_inner(ev, allocate, checked, None)
    }

    /// An allocating fan-out that refuses (seq left 0) when the topic was deleted after `mark`.
    fn fan_out_guarded(&self, ev: Event, mark: Option<u64>) -> (Event, bool) {
        self.fan_out_inner(ev, true, false, mark)
    }

    fn fan_out_inner(&self, mut ev: Event, allocate: bool, checked: bool, unless_deleted_since: Option<u64>) -> (Event, bool) {
        let held;
        {
            let mut rings = self.topics.lock_safe();
            if unless_deleted_since.is_some_and(|m| rings.deleted_since(&ev.topic, m)) {
                return (ev, false);
            }
            if allocate {
                ev.seq = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
            }
            self.head.fetch_max(ev.seq, Ordering::SeqCst);
            if checked && self.durable.as_ref().is_some_and(|d| !d.append(&ev, true)) {
                return (ev, false);
            }
            rings.push(&ev, self.limits());
            let held_arc = rings.hold(ev.clone(), self.live_window_max());
            if let Some(tx) = rings.map.get(&ev.topic).and_then(|t| t.tx.as_ref()) {
                let _ = tx.send(std::sync::Arc::downgrade(&held_arc));
            }
            held = held_arc;
        }
        // ADR-0100 D5, §6-5: one point per publish, classified object vs.
        // anchor (`@host/...`) topic. The subscriber GAUGE is NOT sampled
        // here (review B4): recording this topic's own receiver count on
        // every publish is last-write-wins across topics and never reflects
        // subscribe/unsubscribe on a topic that stays quiet. The gauge is
        // instead kept current at subscribe/unsubscribe time —
        // `telemetry::facade::note_subscriber_connect`/`SubscriberGuard`,
        // called from `sse.rs`'s `sse_subscribe`.
        crate::telemetry::facade::record_events_published(crate::telemetry::facade::topic_class(&ev.topic));
        // Global tap (ADR-0045): the subscription-delivery loop sees every publish; a
        // lagging/absent receiver is fine (send just returns Err).
        let _ = self.tap.send(ev.clone());
        let persisted = checked || self.durable.as_ref().is_none_or(|d| d.append(&ev, false));
        // ADR-0083 half 2, the ancestor-walk (the recommended mechanism over riding
        // the lossy tap: no silent-loss mode, bounded cost, zero cost while nothing
        // has opted in). `ev` keeps its OWN seq/topic — the descendant's — so a
        // subtree subscriber tells "T itself" from "a descendant of T" via the
        // (already-normative) payload `object` field; the render layer (`sse.rs`)
        // is what omits `id:` on these frames, never this layer. Only walk ancestors
        // that ALREADY have a `Topic` entry (someone has subscribed there, exact or
        // subtree) — a write under a path nobody has ever touched costs one HashMap
        // miss per ancestor and nothing else.
        {
            let rings = self.topics.lock_safe();
            for anc in ancestors_of(&ev.topic) {
                if let Some(tx) = rings.map.get(&anc).and_then(|t| t.subtree_tx.as_ref()) {
                    if tx.receiver_count() > 0 {
                        let _ = tx.send(std::sync::Arc::downgrade(&held));
                    }
                }
            }
        }
        (ev, persisted)
    }

    /// A receiver over EVERY published event (all topics), for the
    /// subscription-delivery loop (ADR-0045).
    pub fn tap_subscribe(&self) -> broadcast::Receiver<Event> {
        self.tap.subscribe()
    }

    /// The live window's size: the larger of the two byte budgets, so at least the per-topic budget, which is
    /// also the most one invocation may publish (ADR-0169).
    fn live_window_max(&self) -> usize {
        self.ring_max_bytes.max(self.total_max_bytes)
    }

    /// The bytes the live window holds now (ADR-0169).
    #[cfg(test)]
    pub fn live_bytes(&self) -> usize {
        self.topics.lock_safe().window_bytes
    }

    /// Tell every live subscriber, and the global tap, that up to `missed` events never reached this
    /// node: a lagging node whose catch-up found the shared log trimmed past its cursor. The frame is a
    /// `gap` event with seq 0 (it is not part of any topic's history, so it is never retained and
    /// carries no SSE id). PostgreSQL-only (the only caller is the LISTEN loop).
    /// `trimmed_to` is the newest seq the log had trimmed (`0` for none), so a stream that was owed nothing
    /// at or below it drops the frame ([`Self::live_floor_refusal`]).
    #[cfg(feature = "postgres")]
    pub fn signal_gap(&self, missed: u64, trimmed_to: u64) {
        let data = with_host_publisher(serde_json::json!({ "missed": missed })).to_string();
        let gap = |topic: &str| Event { seq: 0, topic: topic.to_string(), name: "gap".to_string(), data: data.clone(), trimmed_to, ..Default::default() };
        {
            let max = self.live_window_max();
            let mut rings = self.topics.lock_safe();
            // A trim gap's topic is never read by a stream, so one window entry serves every channel.
            let held = rings.hold(gap(""), max);
            for t in rings.map.values() {
                for tx in [t.tx.as_ref(), t.subtree_tx.as_ref()].into_iter().flatten() {
                    if tx.receiver_count() > 0 {
                        let _ = tx.send(std::sync::Arc::downgrade(&held));
                    }
                }
            }
        }
        // The tap carries an empty topic, which no subscription matches.
        let _ = self.tap.send(gap(""));
    }

    /// Tell `topic`'s live exact subscribers that events on it were withheld because an authorization change
    /// overtook them (ADR-0158 D7). A seq-0 `gap` without a count, never retained, and never on a subtree
    /// channel (ADR-0083: a subtree stream gets nothing for a withheld event). The frame carries an empty
    /// `late` cell, which marks it as a floor gap so a stream sends it only to a reader of the topic.
    pub fn signal_topic_gap(&self, topic: &str) {
        let data = with_host_publisher(serde_json::json!({})).to_string();
        let max = self.live_window_max();
        let mut rings = self.topics.lock_safe();
        if rings.map.get(topic).and_then(|t| t.tx.as_ref()).is_some_and(|tx| tx.receiver_count() > 0) {
            let late = Some(std::sync::Arc::new(std::sync::OnceLock::new()));
            let held = rings.hold(Event { seq: 0, topic: topic.to_string(), name: "gap".to_string(), data, late, ..Default::default() }, max);
            if let Some(tx) = rings.map.get(topic).and_then(|t| t.tx.as_ref()) {
                let _ = tx.send(std::sync::Arc::downgrade(&held));
            }
        }
    }

    /// Subscribe to `topic`'s DESCENDANT events (ADR-0083 half 2, `?scope=subtree`):
    /// a live-only receiver fed by the ancestor-walk in [`Self::fan_out`] — no
    /// replay (subtree deliveries are never retained/replayed; see the ADR's
    /// `id:`-omission rule and its rationale). Creates `topic`'s [`Topic`] entry if
    /// this is the very first subscriber there (exact OR subtree) — mirroring
    /// [`Self::subscribe`].
    pub fn subscribe_subtree(&self, topic: &str) -> LiveReceiver {
        let chan_cap = self.chan_cap;
        self.with_topic(topic, |t| LiveReceiver::new(t.subtree_tx.get_or_insert_with(|| broadcast::channel(chan_cap).0).subscribe()))
    }

    /// Subscribe to `topic`: returns the retained events with `seq > after` (for
    /// replay / `Last-Event-ID`) plus a live receiver for everything after. With a
    /// cross-node transport (ADR-0050) the replay comes from the shared `event_log`
    /// (cluster-wide history, so a node that just started still serves the backlog);
    /// the live receiver is the local broadcast, fed by the LISTEN loop.
    #[cfg(test)]
    pub fn subscribe(&self, topic: &str, after: u64) -> (Vec<Event>, LiveReceiver) {
        // Unfloored: tests use this to inspect the whole ring, including what precedes a deletion.
        let (replay, rx, _missed, _head, _pre) = self.subscribe_snapshot(topic, after, false, 0);
        (replay, rx)
    }

    /// [`Self::subscribe`] plus how many events after the cursor were evicted from the topic's
    /// ring before the replay begins (zero without a cursor, and on a cross-node transport, whose
    /// replay comes from the shared log). The replay starts at the topic's last deletion.
    #[cfg(test)]
    pub fn subscribe_with_gap(&self, topic: &str, after: u64) -> (Vec<Event>, LiveReceiver, u64) {
        let pre_head = self.transport.get().map_or(0, |t| t.try_head().unwrap_or(0));
        let (replay, rx, missed, _head, _pre) = self.subscribe_snapshot(topic, after, true, pre_head);
        (replay, rx, missed)
    }

    /// [`Self::subscribe_with_gap`] for a live stream, which also needs the snapshot head. Refused when the
    /// transport cannot read its head, which would otherwise read as `0` and let an older `onDelete` through.
    pub fn subscribe_live(&self, topic: &str, after: u64) -> Result<LiveSubscription, HeadUnavailable> {
        // Read before the receiver exists, so a row above it can reach the receiver.
        let pre_head = self.head_now()?;
        let (replay, rx, missed, head, pre_head) = self.subscribe_snapshot(topic, after, true, pre_head);
        Ok(LiveSubscription { replay, rx, missed, head, pre_head })
    }

    fn head_now(&self) -> Result<u64, HeadUnavailable> {
        match self.transport.get() {
            Some(t) => t.try_head().ok_or(HeadUnavailable),
            None => Ok(0),
        }
    }

    fn subscribe_snapshot(&self, topic: &str, after: u64, floored: bool, pre_head: u64) -> (Vec<Event>, LiveReceiver, u64, u64, u64) {
        // Take the receiver + the local ring replay under the lock; do the (DB-backed)
        // transport replay OUTSIDE it so a query never blocks other publishes.
        let chan_cap = self.chan_cap;
        // The deletion floor is read under this same lock, so a delete cannot land between the snapshot and
        // the receiver and leave the replay filtered to nothing without a gap (ADR-0156). The `onDelete`
        // itself stays (seq == floor) so a caller still sees the boundary.
        let (ring_replay, rx, ring_missed, floor) = self.with_topic(topic, |t| {
            let floor = if floored { t.deleted_at } else { 0 };
            let replay: Vec<Event> = t.ring.iter().filter(|e| e.seq > after && e.seq >= floor).cloned().collect();
            (replay, LiveReceiver::new(t.tx.get_or_insert_with(|| broadcast::channel(chan_cap).0).subscribe()), t.missed_after(after), floor)
        });
        match self.transport.get() {
            Some(t) => {
                let (mut replay, missed, head) = t.replay_head(topic, after, self.ring_cap, self.ring_max_bytes);
                replay.retain(|e| e.seq >= floor);
                (replay, rx, missed, head, pre_head)
            }
            None => (ring_replay, rx, ring_missed, 0, 0),
        }
    }

    /// The shared live-delivery floor (ADR-0156 D6): why `ev` must not reach a subscriber, or `None`. Every
    /// delivery path asks it, so a later floor lands in one place. `snapshot_head` is the newest seq the
    /// subscriber's own replay already covered (`0` for none). A stream still unread at a delete loses its
    /// earlier events: the read gate judges them against the current object, which a re-creator may own. A
    /// seq-0 event (the bus's own `gap`) is refused only when every row it reports trimmed sits at or below
    /// `snapshot_head`. The floor is exclusive: the `onDelete` at it is delivered.
    pub fn live_floor_refusal(&self, ev: &Event, snapshot_head: u64) -> Option<&'static str> {
        if ev.seq == 0 {
            // A catch-up gap whose trimmed rows all sit at or below the head this stream was measured against
            // reports nothing the stream lacks.
            return (ev.trimmed_to > 0 && ev.trimmed_to <= snapshot_head).then_some("already-covered");
        }
        if ev.seq <= snapshot_head {
            return Some("already-delivered");
        }
        let floor = self.deletion_floor(&ev.topic);
        (ev.seq < floor).then_some("pre-delete")
    }

    /// Whether the shared log holds an `onDelete` of `topic` above `seq` that this node's own floor has not
    /// seen (ADR-0156 D7). Deletions only; history loss is D8's.
    #[cfg(test)]
    pub fn deleted_after_in_log(&self, topic: &str, seq: u64) -> bool {
        self.transport.get().is_some_and(|t| t.deleted_after(topic, seq))
    }

    /// The live receiver of a `?scope=subtree` stream and its snapshot head. The head is read before the
    /// receiver exists, so every row at or below it predates the stream.
    pub fn subscribe_subtree_live(&self, topic: &str) -> Result<(LiveReceiver, u64), HeadUnavailable> {
        let head = self.head_now()?;
        Ok((self.subscribe_subtree(topic), head))
    }

    /// The seq a worker's events are measured against: everything this node has seen so far.
    pub fn deletion_mark(&self) -> u64 {
        self.seq.load(Ordering::SeqCst).max(self.head.load(Ordering::SeqCst))
    }

    /// The seq a worker's run is dated against for the authorization floor (ADR-0158 D7), reserved so that no
    /// event ever takes it: a floor at or above it was stamped after the dispatch, one below it before. A
    /// failed reservation, and a capturing bus, date the run at 0, which every marked topic is at or above.
    pub fn dispatch_mark(&self) -> u64 {
        if self.is_capturing() {
            return 0;
        }
        if let Some(t) = self.transport.get() {
            return t.reserve_seq().unwrap_or_else(|| {
                tracing::warn!("event sequence reservation failed; the run's events on marked topics are withheld");
                0
            });
        }
        self.seq.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Raise the locally known head, so a node that starts on a long log does not read its history as new.
    #[cfg(feature = "postgres")]
    pub fn note_head(&self, seq: u64) {
        self.head.fetch_max(seq, Ordering::SeqCst);
    }

    /// Whether `topic` was deleted after `mark`, or may have lost history after it (so it fails closed): its
    /// last `onDelete` or its ring floor is past the mark, or, for a topic the bus no longer holds, the
    /// bus's drop watermark is.
    pub fn deleted_since(&self, topic: &str, mark: u64) -> bool {
        self.topics.lock_safe().deleted_since(topic, mark)
    }

    /// Republish one event a worker captured, unless its topic was deleted after `mark` (ADR-0156 D8). In-process
    /// the check and the seq allocation share the rings' lock, so a delete cannot land between them. With a
    /// transport the check here is this node's account only; the transport decides again under its append lock.
    /// `false` when the event was dropped.
    pub fn publish_unless_deleted_since(&self, topic: &str, name: &str, data: &str, mark: u64) -> bool {
        if self.transport.get().is_some() || self.is_capturing() {
            if self.deleted_since(topic, mark) {
                return false;
            }
            return match self.transport.get() {
                Some(t) => t.publish_unless_deleted_since(topic, name, data, mark).is_some(),
                None => {
                    self.publish(topic, name, data);
                    true
                }
            };
        }
        let ev = Event { seq: 0, topic: topic.to_string(), name: name.to_string(), data: data.to_string(), pre_delete_read: None, late: None, trimmed_to: 0 };
        self.fan_out_guarded(ev, Some(mark)).0.seq != 0
    }

    /// Of `topics`, those deleted after `mark` by this bus's own account or by the transport's log.
    pub fn topics_deleted_since(&self, topics: &[String], mark: u64) -> std::collections::HashSet<String> {
        let mut gone: std::collections::HashSet<String> = topics.iter().filter(|t| self.deleted_since(t, mark)).cloned().collect();
        if let Some(t) = self.transport.get() {
            let rest: Vec<String> = topics.iter().filter(|t| !gone.contains(*t)).cloned().collect();
            if !rest.is_empty() {
                match t.deleted_since(&rest, mark) {
                    Some(found) => gone.extend(found),
                    None => gone.extend(rest),
                }
            }
        }
        gone
    }

    /// Seq of the topic's last `onDelete` seen by this bus's ring (0 if none): the replay drops anything below it.
    pub fn deletion_floor(&self, topic: &str) -> u64 {
        self.topics.lock_safe().map.get(topic).map_or(0, |t| t.deleted_at)
    }

    #[cfg(test)]
    fn retained_bytes(&self) -> usize {
        self.topics.lock_safe().bytes
    }

    #[cfg(test)]
    fn channel_bytes(&self) -> usize {
        self.topics.lock_safe().chan_bytes
    }

    #[cfg(test)]
    fn topic_count(&self) -> usize {
        self.topics.lock_safe().map.len()
    }

    #[cfg(test)]
    fn channel_count(&self) -> usize {
        self.topics.lock_safe().map.values().map(|t| t.tx.is_some() as usize + t.subtree_tx.is_some() as usize).sum()
    }

    #[cfg(test)]
    fn topic_exists(&self, name: &str) -> bool {
        self.topics.lock_safe().map.contains_key(name)
    }

    #[cfg(test)]
    fn fifo_covers_every_live_event(&self) -> bool {
        let r = self.topics.lock_safe();
        let queued: std::collections::HashSet<u64> = r.fifo.iter().map(|e| e.1).collect();
        r.map.values().all(|t| t.arrivals.iter().all(|a| queued.contains(a)))
    }

    #[cfg(test)]
    fn fifo_len(&self) -> usize {
        self.topics.lock_safe().fifo.len()
    }

    /// The operator clean-reset (ADR-0047): drop every topic — replay rings gone,
    /// and dropping each `broadcast::Sender` ends its live SSE streams (receivers
    /// see `Closed`; an `EventSource` auto-reconnects with `Last-Event-ID`) — and
    /// clear the durable log, BOTH the in-memory `recent` ring and the persisted
    /// store key: `append` re-persists the whole ring on every publish, so wiping
    /// only the store key would resurrect pre-reset events on the next publish.
    /// The `seq` counter deliberately SURVIVES: replay filters on `seq > after`,
    /// so resetting it to 0 would silently skip all post-reset events for every
    /// client holding an old `Last-Event-ID` (the same reason `with_store`
    /// resumes it past the persisted max).
    pub fn reset(&self) {
        *self.topics.lock_safe() = Rings::new();
        if let Some(d) = &self.durable {
            *d.recent.lock_safe() = (VecDeque::new(), 0);
            let _ = d.store.delete_attrs(DURABLE_KEY);
            // The executor reset wipes the objects and their marks; the epoch stays valid because the seq counter
            // survives, so a mark written after the reset never meets a reused number (ADR-0158 D2).
            persist_epoch(&*d.store, &d.epoch, Attrs::new());
        }
    }
}

impl DurableLog {
    /// Append to a (events, bytes) log, dropping the oldest past the count cap or byte budget; the
    /// newest event always stays.
    fn push_bounded(log: &mut (VecDeque<Event>, usize), ev: Event, cap: usize, max_bytes: usize) {
        log.1 += event_bytes(&ev);
        log.0.push_back(ev);
        while log.0.len() > cap || (log.1 > max_bytes && log.0.len() > 1) {
            match log.0.pop_front() {
                Some(old) => log.1 -= event_bytes(&old),
                None => break,
            }
        }
    }

    /// Append `ev` to the bounded global log and write it back. A persist failure
    /// is logged (stderr; worker-stdout is sacred) and returned as `false`: an
    /// ordinary publish ignores it (best-effort), a delete boundary fails closed
    /// on it (ADR-0156).
    /// With `rollback`, a failure leaves the retained list as it was.
    fn append(&self, ev: &Event, rollback: bool) -> bool {
        let mut guard = self.recent.lock_safe();
        let before = rollback.then(|| guard.clone());
        let ok = self.append_locked(&mut guard, ev);
        if let (false, Some(b)) = (ok, before) {
            *guard = b;
        }
        ok
    }

    fn append_locked(&self, guard: &mut (VecDeque<Event>, usize), ev: &Event) -> bool {
        Self::push_bounded(guard, ev.clone(), self.cap, self.max_bytes);
        let json = match serde_json::to_string(&guard.0.iter().collect::<Vec<_>>()) {
            Ok(j) => j,
            Err(e) => {
                tracing::warn!(
                    target: crate::telemetry::facade::TARGET_EVENTS,
                    "warning: durable event log encode failed: {e}"
                );
                return false;
            }
        };
        let mut attrs = std::collections::BTreeMap::new();
        attrs.insert("log".to_string(), json.into());
        attrs.insert("epoch".to_string(), self.epoch.clone().into());
        if let Err(e) = self.store.put_attrs(DURABLE_KEY, &attrs) {
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_EVENTS,
                "warning: durable event log persist failed: {e}"
            );
            return false;
        }
        true
    }
}

/// Every proper ancestor prefix of `path` (segment-bounded, deepest first,
/// EXCLUDING `path` itself and the empty string) — e.g. `"a/b/c"` yields
/// `["a/b", "a"]`; a single-segment path yields nothing. ADR-0083 half 2's
/// ancestor-walk: bounded by path depth (single-digit for every real workspace
/// path), so this is O(depth) per publish, never a scan.
fn ancestors_of(path: &str) -> Vec<String> {
    let segs: Vec<&str> = path.split('/').collect();
    (1..segs.len()).rev().map(|n| segs[..n].join("/")).collect()
}

/// A fresh sequence-space name (ADR-0158 D2): random, so two boots never share one.
fn mint_epoch() -> String {
    let mut b = [0u8; 12];
    // A failing CSPRNG leaves a zero epoch, which still differs from every minted one with overwhelming odds.
    let _ = getrandom::fill(&mut b);
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Record `epoch` into `attrs`, the record read from beside the durable log, and write it back, so a log
/// already there survives. Best effort: a failure only makes the next boot mint a new epoch, which ignores
/// older marks and so withholds more, never less.
fn persist_epoch(store: &dyn Store, epoch: &str, mut attrs: Attrs) {
    attrs.insert("epoch".to_string(), epoch.to_string().into());
    if let Err(e) = store.put_attrs(DURABLE_KEY, &attrs) {
        tracing::warn!(target: crate::telemetry::facade::TARGET_EVENTS, "warning: durable event epoch persist failed: {e}");
    }
}

/// The events held in the durable log record on `store`, which a later durable boot serves (ADR-0158 D4), under
/// the epoch recorded beside them. `Ok(None)` when there is no log. Read only: a boot that keeps no log never
/// writes the record. `Err` when the record cannot be read or parsed, so the caller keeps every tombstone.
pub(crate) fn stored_log(store: &dyn Store) -> std::io::Result<Option<RetainedSource>> {
    let attrs = store.get_attrs(DURABLE_KEY)?;
    let Some(log) = attrs.str_of("log") else { return Ok(None) };
    let events: Vec<Event> = serde_json::from_str(log).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let mut src = RetainedSource::new(attrs.str_of("epoch").filter(|e| !e.is_empty()).map(str::to_string));
    for e in &events {
        src.add(&e.topic, e.seq);
    }
    Ok(Some(src))
}

/// The retained events of one epoch, as the lowest seq held on each topic.
#[derive(Clone)]
pub(crate) struct RetainedSource {
    /// The epoch the seqs belong to; `None` when it is not recorded, so no tombstone's seq is comparable.
    epoch: Option<String>,
    lowest: std::collections::BTreeMap<String, u64>,
}

impl RetainedSource {
    pub(crate) fn new(epoch: Option<String>) -> Self {
        Self { epoch, lowest: Default::default() }
    }

    pub(crate) fn add(&mut self, topic: &str, seq: u64) {
        match self.lowest.get_mut(topic) {
            Some(s) => *s = (*s).min(seq),
            None => {
                self.lowest.insert(topic.to_string(), seq);
            }
        }
    }

    /// Whether an event at or under `path` is held that a tombstone `(mark_epoch, up_to)` withholds: one of the
    /// mark's epoch at or below its seq, or any of another epoch, whose seqs cannot be compared.
    fn withholds(&self, path: &str, mark_epoch: &str, up_to: u64) -> bool {
        let bound = if self.epoch.as_deref() == Some(mark_epoch) { up_to } else { u64::MAX };
        // `/` + 1 is `0`: the topics strictly under `path` are `path/` up to `path0`.
        let below = self.lowest.range(format!("{path}/")..format!("{path}0"));
        self.lowest.get(path).into_iter().chain(below.map(|(_, s)| s)).any(|s| *s <= bound)
    }
}

/// Every retained event a replay-floor tombstone could withhold (ADR-0158 D4): the sources held in memory,
/// and the transport's log when there is one.
#[derive(Clone)]
pub(crate) struct Retained {
    sources: Vec<RetainedSource>,
    transport: Option<(std::sync::Arc<dyn EventTransport>, String)>,
}

impl Retained {
    #[cfg(test)]
    pub(crate) fn new(sources: Vec<RetainedSource>) -> Self {
        Self { sources, transport: None }
    }

    pub(crate) fn add_source(&mut self, s: RetainedSource) {
        self.sources.push(s);
    }

    /// Whether any retained event at or under `path` is one the tombstone `(mark_epoch, up_to)` withholds.
    /// `None` when that cannot be told, which keeps the tombstone.
    pub(crate) fn withholds(&self, path: &str, mark_epoch: &str, up_to: u64) -> Option<bool> {
        if self.sources.iter().any(|s| s.withholds(path, mark_epoch, up_to)) {
            return Some(true);
        }
        match &self.transport {
            Some((t, epoch)) => t.retains_under(path, if epoch == mark_epoch { up_to } else { u64::MAX }),
            None => Some(false),
        }
    }
}

/// The `(epoch, high-water)` a durable log on `store` implies, for a command that runs with no bus (ADR-0158 D3):
/// the stored epoch and the largest retained seq, from one read. `Ok(None)` when there is no log, so nothing
/// retained needs a mark; `Err` when the store cannot be read or the log cannot be parsed, so the write stops.
pub fn durable_mark(store: &dyn Store) -> Result<Option<(String, u64)>, String> {
    let attrs = store.get_attrs(DURABLE_KEY).map_err(|e| format!("the durable event log could not be read: {e}"))?;
    let Some(epoch) = attrs.str_of("epoch").filter(|e| !e.is_empty()) else { return Ok(None) };
    let high = match attrs.str_of("log") {
        None => 0,
        Some(log) => serde_json::from_str::<Vec<Event>>(log)
            .map_err(|e| format!("the durable event log could not be parsed: {e}"))?
            .iter()
            .map(|e| e.seq)
            .max()
            .unwrap_or(0),
    };
    Ok(Some((epoch.to_string(), high)))
}

/// The retained events of the object's CURRENT incarnation (restact#983). The host lifecycle names are
/// reserved, so a verb cannot forge a boundary. In seq order, the LAST boundary decides: an `onCreate` keeps
/// itself and everything after it; an `onDelete` drops itself and everything before it; no boundary keeps all.
#[cfg(test)]
pub fn current_incarnation(events: &[Event]) -> &[Event] {
    &events[current_incarnation_start(events)..]
}

/// The index at which the current incarnation starts (see the test-only `current_incarnation`), for a caller that owns the events and moves the tail.
pub fn current_incarnation_start(events: &[Event]) -> usize {
    match events.iter().rposition(|e| e.name == "onCreate" || e.name == "onDelete") {
        Some(i) if events[i].name == "onCreate" => i,
        Some(i) => i + 1,
        None => 0,
    }
}

/// Whether `events` hold a lifecycle boundary (`onCreate`/`onDelete`).
pub fn has_incarnation_boundary(events: &[Event]) -> bool {
    events.iter().any(|e| e.name == "onCreate" || e.name == "onDelete")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(seq: u64, name: &str) -> Event {
        Event { seq, topic: "rooms/r1".into(), name: name.into(), data: "{}".into(), ..Default::default() }
    }
    fn seqs(evs: &[Event]) -> Vec<u64> {
        evs.iter().map(|e| e.seq).collect()
    }

    #[test]
    fn incarnation_no_boundary_keeps_everything() {
        let evs = [ev(1, "note"), ev(2, "say"), ev(3, "onChange")];
        assert_eq!(seqs(current_incarnation(&evs)), vec![1, 2, 3]);
        assert!(current_incarnation(&[]).is_empty());
    }

    #[test]
    fn incarnation_create_only_keeps_everything() {
        let evs = [ev(1, "onCreate"), ev(2, "onChange"), ev(3, "note")];
        assert_eq!(seqs(current_incarnation(&evs)), vec![1, 2, 3]);
    }

    #[test]
    fn incarnation_delete_then_create_drops_the_earlier_owner() {
        let evs = [
            ev(1, "onCreate"), ev(2, "onChange"), ev(3, "note"), ev(4, "onDelete"),
            ev(5, "onCreate"), ev(6, "onChange"),
        ];
        assert_eq!(seqs(current_incarnation(&evs)), vec![5, 6]);
    }

    #[test]
    fn incarnation_create_lands_before_the_old_delete() {
        // The new onCreate was published before the old onDelete: the delete is the last boundary, so
        // the new incarnation's own create is dropped with the old history (the safe side).
        let evs = [ev(1, "onCreate"), ev(2, "onChange"), ev(3, "onCreate"), ev(4, "onDelete")];
        assert!(seqs(current_incarnation(&evs)).is_empty());
    }

    #[test]
    fn incarnation_delete_without_create_yet_leaves_nothing_of_the_old() {
        let evs = [ev(1, "onCreate"), ev(2, "note"), ev(3, "onDelete")];
        assert!(seqs(current_incarnation(&evs)).is_empty());
        // Events published after the delete (the new object, create not yet published) survive.
        let evs = [ev(1, "onCreate"), ev(2, "onDelete"), ev(3, "note")];
        assert_eq!(seqs(current_incarnation(&evs)), vec![3]);
    }

    #[test]
    fn incarnation_two_cycles_keep_only_the_last() {
        let evs = [
            ev(1, "onCreate"), ev(2, "note"), ev(3, "onDelete"),
            ev(4, "onCreate"), ev(5, "note"), ev(6, "onDelete"),
            ev(7, "onCreate"), ev(8, "onChange"),
        ];
        assert_eq!(seqs(current_incarnation(&evs)), vec![7, 8]);
    }

    #[test]
    fn publish_assigns_monotonic_seq_and_rings() {
        let bus = EventBus::new();
        let a = bus.publish("rooms/1", "onEnter", "{}");
        let b = bus.publish("rooms/1", "say", "hi");
        assert_eq!(a.seq + 1, b.seq);
        let (replay, _rx) = bus.subscribe("rooms/1", 0);
        assert_eq!(replay.len(), 2);
        assert_eq!(replay[0].name, "onEnter");
        let (after, _rx2) = bus.subscribe("rooms/1", a.seq);
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].name, "say");
    }

    #[test]
    fn distinct_topics_are_isolated() {
        let bus = EventBus::new();
        bus.publish("rooms/1", "x", "1");
        let (replay, _rx) = bus.subscribe("rooms/2", 0);
        assert!(replay.is_empty());
    }

    #[test]
    fn publish_local_fans_out_with_the_provided_seq() {
        // The cross-node fan-out entry (ADR-0050): the LISTEN loop injects an event
        // that ALREADY carries its cluster-assigned seq, and `publish_local` fans it
        // out using THAT seq (no local counter), so SSE ids stay the cluster seq.
        let bus = EventBus::new();
        bus.publish_local(Event {
            seq: 42,
            topic: "rooms/1".into(),
            name: "say".into(),
            data: "hi".into(),
            ..Default::default()
        });
        let (replay, _rx) = bus.subscribe("rooms/1", 0);
        assert_eq!(replay.len(), 1);
        assert_eq!(replay[0].seq, 42, "uses the provided cluster seq, not a local counter");
        assert_eq!(replay[0].name, "say");
    }

    #[test]
    fn durable_log_persists_and_repopulates_on_reopen() {
        // MOD-T3: with a store, the bounded global log is persisted; a fresh bus
        // reloads it, resumes the seq cursor, and repopulates per-topic rings so a
        // new subscriber replays the backlog (the SSE replay ring survives a restart).
        let dir = tempfile::tempdir().unwrap();
        let store: std::sync::Arc<dyn Store> =
            std::sync::Arc::new(crate::store::FsStore::open(dir.path()).unwrap());
        let last_seq = {
            let bus = EventBus::with_store(store.clone());
            bus.publish("room/1", "enter", "{}");
            bus.publish("room/1", "leave", "{}").seq
        };
        // A fresh bus over the same store reloads the durable log.
        let bus2 = EventBus::with_store(store.clone());
        let (replay, _rx) = bus2.subscribe("room/1", 0);
        assert_eq!(replay.len(), 2, "both events restored from the durable log");
        assert_eq!(replay[0].name, "enter");
        assert_eq!(replay[1].name, "leave");
        // The seq cursor resumed past the persisted max, so a new publish stays monotonic.
        assert!(bus2.publish("room/1", "again", "{}").seq > last_seq);
    }

    #[test]
    fn capture_records_without_fanout_and_drains() {
        // The process-isolation worker path: publishes are recorded for the parent
        // to republish, and do NOT populate the local ring.
        let bus = EventBus::new();
        bus.start_capture();
        bus.publish("rooms/1", "say", "hi");
        bus.publish("rooms/2", "onEnter", "{}");
        let (replay, _rx) = bus.subscribe("rooms/1", 0);
        assert!(replay.is_empty(), "capture mode must not populate the ring");
        let drained = bus.drain_captured();
        assert_eq!(drained.len(), 2);
        assert_eq!(drained[0], ("rooms/1".into(), "say".into(), "hi".into(), false));
        bus.start_capture();
        bus.publish_by_verb("rooms/4", "say", "v");
        assert!(bus.drain_captured()[0].3, "a verb's publish is recorded as the verb's");
        bus.start_capture();
        bus.publish("rooms/4", "say", "v");
        bus.drain_captured();
        // Draining clears capture mode → subsequent publishes fan out normally.
        bus.publish("rooms/3", "say", "yo");
        assert_eq!(bus.subscribe("rooms/3", 0).0.len(), 1);
    }

    #[tokio::test]
    async fn live_subscriber_receives_published_event() {
        let bus = EventBus::new();
        let (_replay, mut rx) = bus.subscribe("rooms/1", 0);
        bus.publish("rooms/1", "say", "hello");
        let ev = rx.recv().await.unwrap();
        assert_eq!(ev.name, "say");
        assert_eq!(ev.data, "hello");
    }

    // ---- ADR-0083 half 2: the ancestor-walk (subtree delivery mechanism) ------

    #[test]
    fn ancestors_of_deepest_first_excludes_self_and_empty() {
        assert_eq!(
            ancestors_of("ws/w1/pages/p1/blocks/b1"),
            vec!["ws/w1/pages/p1/blocks", "ws/w1/pages/p1", "ws/w1/pages", "ws/w1", "ws"]
        );
        assert_eq!(ancestors_of("ws"), Vec::<String>::new(), "no ancestor above the root segment");
    }

    #[tokio::test]
    async fn subtree_subscriber_at_an_ancestor_receives_a_descendant_write() {
        let bus = EventBus::new();
        let mut rx = bus.subscribe_subtree("ws/w1");
        let ev = bus.publish("ws/w1/pages/p1", "onChange", r#"{"event":"onChange","object":"ws/w1/pages/p1"}"#);
        let got = rx.recv().await.unwrap();
        assert_eq!(got.seq, ev.seq, "the descendant's own seq travels unchanged");
        assert_eq!(got.topic, "ws/w1/pages/p1", "the DESCENDANT's path, not the ancestor's");
        assert_eq!(got.name, "onChange");
    }

    #[tokio::test]
    async fn subtree_subscriber_does_not_receive_a_sibling_subtree_write() {
        let bus = EventBus::new();
        let mut rx = bus.subscribe_subtree("ws/w1/pages/p1");
        bus.publish("ws/w1/pages/p2", "onChange", "{}");
        // No descendant of p1 was written — the subtree receiver sees nothing.
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), rx.recv())
                .await
                .is_err(),
            "a write under an unrelated sibling subtree must not be delivered"
        );
    }

    #[tokio::test]
    async fn exact_subscriber_of_the_ancestor_does_not_see_a_descendant_write_on_its_own_channel() {
        // Byte-identity for non-opted-in connections: an EXACT subscription to the
        // ancestor topic itself must stay completely unaffected by a descendant
        // write — it only ever sees events published to ITS OWN topic.
        let bus = EventBus::new();
        let (_replay, mut exact_rx) = bus.subscribe("ws/w1", 0);
        bus.publish("ws/w1/pages/p1", "onChange", "{}");
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), exact_rx.recv())
                .await
                .is_err(),
            "the ancestor's own exact-topic channel must not carry descendant writes"
        );
    }

    #[tokio::test]
    async fn no_cost_ancestor_walk_when_nobody_has_subscribed() {
        // Zero cost while nothing has opted in (ADR-0083): publishing under a path
        // whose ancestors nobody has ever touched must not panic, allocate an entry
        // per ancestor, or otherwise misbehave — just a HashMap-miss walk.
        let bus = EventBus::new();
        bus.publish("never/touched/leaf", "onCreate", "{}");
        // No Topic entry should have been created for the ancestors just from the
        // walk (only the leaf's own topic is touched by fan_out's normal path).
        let (replay, _rx) = bus.subscribe("never/touched", 0);
        assert!(replay.is_empty(), "the ancestor-walk must not fabricate ring entries");
    }

    fn read_set(atoms: Vec<crate::policy::ReadAtom>) -> std::sync::Arc<crate::policy::PreDeleteRead> {
        std::sync::Arc::new(crate::policy::PreDeleteRead::from_atoms(atoms))
    }

    /// ADR-0159 D2: the set rides the live topic channel, the subtree channel and the global tap, and
    /// nothing a replay or the durable log can hand out holds it.
    #[tokio::test]
    async fn publish_delete_carries_the_read_set_live_and_never_into_replay() {
        use crate::policy::ReadAtom::Sub;
        let bus = EventBus::new();
        let set = read_set(vec![Sub("alice".into())]);
        let (_replay, mut topic_rx) = bus.subscribe("ws/w1/secret", 0);
        let mut subtree_rx = bus.subscribe_subtree("ws");
        let mut tap = bus.tap_subscribe();
        let ev = bus.publish_delete("ws/w1/secret", "onDelete", r#"{"event":"onDelete"}"#, set.clone());
        let same = |e: &Event| e.pre_delete_read.as_ref().map(std::sync::Arc::as_ptr) == Some(std::sync::Arc::as_ptr(&set));
        assert!(same(&ev), "the returned event carries the exact set");
        for (what, got) in
            [("topic", topic_rx.try_recv()), ("subtree", subtree_rx.try_recv()), ("tap", tap.try_recv())]
        {
            let got = got.unwrap_or_else(|e| panic!("the {what} receiver got no event: {e:?}"));
            assert!(same(&got), "the {what} receiver must get the set, as the gate reads it there");
        }
        let (replay, _rx) = bus.subscribe("ws/w1/secret", 0);
        assert_eq!(replay.len(), 1, "control: the ring holds the onDelete");
        assert!(replay[0].pre_delete_read.is_none(), "the ring must not hold the set");
        let (replay, _rx, _gap) = bus.subscribe_with_gap("ws/w1/secret", 0);
        assert!(replay.iter().all(|e| e.pre_delete_read.is_none()), "a gap-aware replay carries none either");
        let json = serde_json::to_string(&ev).unwrap();
        assert!(!json.contains("pre_delete_read") && !json.contains("alice"), "the set is never serialized: {json}");
        let back: Event = serde_json::from_str(&json).unwrap();
        assert!(back.pre_delete_read.is_none(), "deserializing never resurrects it");
    }

    /// The durable log never serializes the set, and a bus rebuilt from it replays none.
    #[tokio::test]
    async fn the_durable_log_never_holds_the_read_set() {
        use crate::policy::ReadAtom::Sub;
        let store: std::sync::Arc<dyn Store> = std::sync::Arc::new(crate::store::MemStore::new());
        let bus = EventBus::with_store(store.clone());
        let mut tap = bus.tap_subscribe();
        bus.publish_delete("ws/w1/d", "onDelete", r#"{"event":"onDelete"}"#, read_set(vec![Sub("zed-the-subject".into())]));
        let live = tap.try_recv().expect("the tap got the event");
        assert!(live.pre_delete_read.is_some(), "control: the live event carries the set");
        let raw = store.get_attrs(DURABLE_KEY).expect("durable attrs");
        let log = raw.str_of("log").expect("the log is written");
        assert!(log.contains("onDelete"), "control: the event is in the log");
        assert!(!log.contains("zed-the-subject") && !log.contains("pre_delete_read"), "{log}");
        let (replay, _rx) = EventBus::with_store(store).subscribe("ws/w1/d", 0);
        assert!(replay.iter().all(|e| e.pre_delete_read.is_none()), "a restarted bus replays no set");
    }

    #[tokio::test]
    async fn reset_clears_rings_ends_streams_and_preserves_seq() {
        // ADR-0047: reset drops every topic (replay gone, live receivers see
        // Closed) but the seq counter SURVIVES — a client reconnecting with its
        // old Last-Event-ID must not silently skip post-reset events.
        let bus = EventBus::new();
        let last = bus.publish("rooms/1", "say", "before").seq;
        let (_replay, mut rx) = bus.subscribe("rooms/1", 0);
        bus.reset();
        assert!(bus.subscribe("rooms/1", 0).0.is_empty(), "ring wiped");
        assert!(
            matches!(rx.recv().await, Err(broadcast::error::RecvError::Closed)),
            "the live stream ends when its topic's sender drops"
        );
        let after = bus.publish("rooms/1", "say", "after").seq;
        assert!(
            after > last,
            "seq stays monotonic across reset ({after} > {last})"
        );
        // The post-reset event replays for a client holding the OLD cursor.
        let (replay, _rx) = bus.subscribe("rooms/1", last);
        assert_eq!(replay.len(), 1);
        assert_eq!(replay[0].data, "after");
    }

    #[test]
    fn reset_clears_the_durable_log_in_memory_and_on_disk() {
        // ADR-0047 risk: `append` re-persists the whole in-memory ring on every
        // publish, so a reset that wiped only the store key would RESURRECT
        // pre-reset events on the next publish. Both must clear.
        let dir = tempfile::tempdir().unwrap();
        let store: std::sync::Arc<dyn Store> =
            std::sync::Arc::new(crate::store::FsStore::open(dir.path()).unwrap());
        let bus = EventBus::with_store(store.clone());
        bus.publish("room/1", "say", "old");
        bus.reset();
        bus.publish("room/1", "say", "new");
        // A fresh bus over the same store sees ONLY the post-reset event.
        let bus2 = EventBus::with_store(store);
        let (replay, _rx) = bus2.subscribe("room/1", 0);
        assert_eq!(
            replay.len(),
            1,
            "pre-reset events must not resurrect: {replay:?}"
        );
        assert_eq!(replay[0].data, "new");
    }

    // ---- restact#645: the replay ring is bounded in bytes as well as in count ----

    /// The documented default per-topic ring budget (4 MiB) is what these tests exercise; the
    /// implementer's `RESTACT_EVENT_RING_MAX_BYTES` default must stay at or below it.
    const RING_BUDGET: usize = 4 * 1024 * 1024;

    fn payload(n: usize, fill: char) -> String {
        format!("{{\"p\":\"{}\"}}", fill.to_string().repeat(n))
    }

    #[test]
    fn ring_evicts_oldest_events_when_the_byte_budget_is_exceeded() {
        let bus = EventBus::new();
        // 100 x ~60 KiB is ~6 MiB: far over the budget, far under the 256-event count cap.
        let mut last = 0;
        for _ in 0..100 {
            last = bus.publish("evb/t", "big", &payload(60 * 1024, 'a')).seq;
        }
        let (replay, _rx) = bus.subscribe("evb/t", 0);
        let held: usize = replay.iter().map(|e| e.data.len()).sum();
        assert!(held <= RING_BUDGET, "the ring holds {held} bytes; budget is {RING_BUDGET}");
        assert!(replay.len() < 100, "the oldest events were evicted ({} held)", replay.len());
        assert!(replay.len() > 1, "eviction keeps the recent events, not nothing");
        assert_eq!(replay.last().unwrap().seq, last, "the newest event is kept");
        assert!(replay[0].seq > 1, "the oldest event went first");
        for w in replay.windows(2) {
            assert_eq!(w[0].seq + 1, w[1].seq, "eviction is from the old end only: {:?}", replay.iter().map(|e| e.seq).collect::<Vec<_>>());
        }
        // A subscriber resuming from an evicted seq can see it missed events: the replay does not
        // start at after+1.
        let (resumed, _rx2) = bus.subscribe("evb/t", 1);
        assert!(resumed[0].seq > 2, "the evicted range is visible as a jump in seq");
    }

    #[test]
    fn the_byte_budget_is_per_topic() {
        let bus = EventBus::new();
        bus.publish("evb/quiet", "x", "{}");
        for _ in 0..100 {
            bus.publish("evb/loud", "big", &payload(60 * 1024, 'b'));
        }
        let (quiet, _rx) = bus.subscribe("evb/quiet", 0);
        assert_eq!(quiet.len(), 1, "another topic's volume does not evict this topic's events");
    }

    #[test]
    fn the_count_cap_still_holds_for_small_events() {
        let bus = EventBus::new();
        for i in 0..400 {
            bus.publish("evb/small", "n", &format!("{{\"i\":{i}}}"));
        }
        let (replay, _rx) = bus.subscribe("evb/small", 0);
        assert_eq!(replay.len(), 256, "the 256-event count cap is unchanged");
        assert_eq!(replay[0].seq, 145);
    }

    /// restact#1020 / ADR-0156 D4: a durable bus whose persist fails cannot record a deletion boundary, so
    /// the checked publish is an error; an ordinary publish stays best-effort and still returns its event.
    #[test]
    fn publish_delete_checked_fails_when_the_durable_log_cannot_persist() {
        let fault = crate::tests::fault_store_tests::FaultStore::new(std::sync::Arc::new(crate::store::MemStore::new()));
        let bus = EventBus::with_store(fault.clone());
        fault.fail_put_attrs(DURABLE_KEY);
        let r = bus.publish_delete_checked("rooms/r1", "onDelete", "{}", read_set(vec![]));
        assert!(fault.injected() >= 1, "the persist fault must have fired");
        assert!(r.is_err(), "a boundary that did not reach the durable log must refuse the delete");
        let ev = bus.publish("rooms/r1", "note", "{}");
        assert!(ev.seq > 0, "an ordinary publish stays best-effort");
    }

    /// restact#1020 / ADR-0156: the snapshot `subscribe_with_gap` returns is already floored under the same
    /// lock as the receiver and the gap count, so a delete cannot land between them. A late entry below the
    /// deletion is dropped; the `onDelete` itself stays so callers still see the boundary. The race window
    /// itself cannot be made deterministic from outside the lock, so the locked-snapshot contract is tested.
    #[test]
    fn subscribe_with_gap_returns_a_snapshot_already_floored_at_the_deletion() {
        let bus = EventBus::new();
        bus.publish("rooms/f", "n", "{}");
        let d = bus.publish_delete("rooms/f", "onDelete", "{}", read_set(vec![])).seq;
        bus.publish_local(Event { seq: d - 1, topic: "rooms/f".into(), name: "late".into(), data: "{}".into(), ..Default::default() });
        bus.publish("rooms/f", "mine", "{}");
        let (replay, _rx, _missed) = bus.subscribe_with_gap("rooms/f", 0);
        let names: Vec<&str> = replay.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["onDelete", "mine"], "nothing below the deletion survives the snapshot");
    }

    /// restact#1020 / ADR-0156 D4: a refused checked delete leaves no trace. The boundary is persisted before it
    /// goes anywhere, so a failed persist reaches no live receiver or tap, leaves the topic's floor and history
    /// alone, and cannot be persisted later by the next ordinary publish.
    #[test]
    fn a_failed_checked_delete_leaves_no_trace_on_the_bus() {
        let fault = crate::tests::fault_store_tests::FaultStore::new(std::sync::Arc::new(crate::store::MemStore::new()));
        let bus = EventBus::with_store(fault.clone());
        let kept = bus.publish("rooms/r2", "note", "{}").seq;
        let (_replay, mut rx) = bus.subscribe("rooms/r2", 0);
        let mut tap = bus.tap_subscribe();
        fault.fail_put_attrs(DURABLE_KEY);
        let r = bus.publish_delete_checked("rooms/r2", "onDelete", "{}", read_set(vec![]));
        assert!(r.is_err());
        assert!(rx.try_recv().is_err(), "no live receiver saw the refused boundary");
        assert!(tap.try_recv().is_err(), "the tap did not see it either");
        assert_eq!(bus.deletion_floor("rooms/r2"), 0, "the floor does not hide the object's surviving history");
        let (replay, _rx) = bus.subscribe("rooms/r2", 0);
        assert_eq!(seqs(&replay), vec![kept], "the object's own history still replays, with no onDelete");
        fault.heal();
        bus.publish("rooms/r2", "later", "{}");
        let stored = fault.get_attrs(DURABLE_KEY).unwrap().str_of("log").unwrap_or_default().to_string();
        assert!(!stored.contains("onDelete"), "the next publish persisted a phantom onDelete: {stored}");
        assert!(stored.contains("later"), "the ordinary publish itself persisted");
    }

    #[test]
    fn the_durable_log_is_bounded_in_bytes_too() {
        let dir = tempfile::tempdir().unwrap();
        let store: std::sync::Arc<dyn Store> = std::sync::Arc::new(crate::store::FsStore::open(dir.path()).unwrap());
        let bus = EventBus::with_store(store.clone());
        let mut last = 0;
        for _ in 0..100 {
            last = bus.publish("evb/d", "big", &payload(60 * 1024, 'c')).seq;
        }
        // The persisted `@events/log` itself is bounded (JSON overhead included), not only the
        // ring a reopen rebuilds from it.
        let persisted = store.get_attrs(DURABLE_KEY).unwrap().str_of("log").map(|l| l.len()).unwrap_or(0);
        assert!(
            persisted <= RING_BUDGET + RING_BUDGET / 8,
            "the persisted log is {persisted} bytes; budget is {RING_BUDGET}"
        );
        let bus2 = EventBus::with_store(store);
        let (replay, _rx) = bus2.subscribe("evb/d", 0);
        let held: usize = replay.iter().map(|e| e.data.len()).sum();
        assert!(held <= RING_BUDGET, "a reopened host replays {held} bytes; budget is {RING_BUDGET}");
        assert!(!replay.is_empty() && replay.last().unwrap().seq == last, "the newest event survives the reopen");
    }

    // ---- restact#645: a resume behind the retained range is told how much it missed ----

    #[test]
    fn a_resume_behind_the_ring_learns_how_many_events_were_evicted() {
        let bus = EventBus::new();
        for _ in 0..100 {
            bus.publish("evb/g", "big", &payload(60 * 1024, 'g'));
        }
        let (replay, _rx) = bus.subscribe("evb/g", 0);
        let oldest = replay[0].seq;
        assert!(oldest > 2, "premise: the ring evicted past seq 2");
        // Cursor at seq 1: events 2..oldest were evicted.
        let (resumed, _rx, missed) = bus.subscribe_with_gap("evb/g", 1);
        assert_eq!(missed, oldest - 2, "evicted events between the cursor and the oldest retained one");
        assert_eq!(resumed[0].seq, oldest);
        // A cursor at the newest retained event, or a fresh subscriber, missed nothing.
        let newest = replay.last().unwrap().seq;
        assert_eq!(bus.subscribe_with_gap("evb/g", newest).2, 0);
        assert_eq!(bus.subscribe_with_gap("evb/g", 0).2, 0, "no cursor, no gap");
        // A cursor exactly at the last evicted event missed nothing either.
        assert_eq!(bus.subscribe_with_gap("evb/g", oldest - 1).2, 0);
    }

    // ---- ADR-0156 D5: a gap's missed count stops at the topic's last deletion ----

    /// `before` events, an `onDelete`, then `after` more on one topic, small enough that the 256-event ring
    /// evicts. Returns the delete's seq and the oldest seq the ring still holds.
    fn fill_around_a_delete(bus: &EventBus, topic: &str, before: usize, after: usize) -> (u64, u64) {
        for _ in 0..before {
            bus.publish(topic, "n", "{}");
        }
        let del = bus.publish_delete(topic, "onDelete", "{}", read_set(vec![])).seq;
        for _ in 0..after {
            bus.publish(topic, "n", "{}");
        }
        let (held, _rx) = bus.subscribe(topic, 0);
        (del, held[0].seq)
    }

    #[test]
    fn a_resume_across_an_evicted_deletion_counts_only_the_later_evictions() {
        let bus = EventBus::new();
        let (del, oldest) = fill_around_a_delete(&bus, "evb/df", 10, 300);
        assert!(oldest > del, "premise: the ring evicted the onDelete itself");
        let later = oldest - del - 1;
        assert!(later > 0, "premise: events published after the deletion were evicted too");
        // A cursor before the deletion (alice's) and one inside the old incarnation both see only what the
        // new incarnation lost.
        assert_eq!(bus.subscribe_with_gap("evb/df", 1).2, later, "the earlier incarnation's evictions are not counted");
        assert_eq!(bus.subscribe_with_gap("evb/df", del - 1).2, later);
    }

    #[test]
    fn a_resume_after_the_deletion_counts_its_own_evictions_as_before() {
        // Guard: the floor only cuts what is at or below the deletion.
        let bus = EventBus::new();
        let (del, oldest) = fill_around_a_delete(&bus, "evb/dg", 10, 300);
        let cursor = del + 5;
        assert_eq!(bus.subscribe_with_gap("evb/dg", cursor).2, oldest - 1 - cursor);
        assert_eq!(bus.subscribe_with_gap("evb/dg", del).2, oldest - del - 1);
    }

    #[test]
    fn post_deletion_evictions_past_the_tracked_window_do_not_count_the_old_incarnation() {
        // The old events still in the ring at the deletion are evicted after it; once later evictions
        // overflow the tracked window they spill into the untracked count, which must not re-add them.
        let bus = EventBus::new();
        let (del, oldest) = fill_around_a_delete(&bus, "evb/ds", 10, 256 + EVICTED_TRACKED + 200);
        let (_held, _rx, missed) = bus.subscribe_with_gap("evb/ds", 1);
        assert_eq!(missed, oldest - del - 1, "only evictions after the deletion count");
    }

    #[test]
    fn the_untracked_eviction_count_resets_at_a_deletion() {
        // More evictions than the tracked window hold before the deletion, so the old incarnation sits in
        // the untracked overflow; none of it may reach a resume's count.
        let bus = EventBus::new();
        let (del, oldest) = fill_around_a_delete(&bus, "evb/du", 256 + EVICTED_TRACKED + 200, 300);
        let (_held, _rx, missed) = bus.subscribe_with_gap("evb/du", 1);
        assert_eq!(missed, oldest - del - 1, "untracked pre-deletion evictions are not counted");
    }

    // ---- the ring budget counts the topic string, and not an onDelete's read set ----

    fn counted(e: &Event) -> usize {
        e.data.len() + e.name.len() + e.topic.len()
    }

    #[test]
    fn the_ring_budget_counts_the_topic_string() {
        let bus = EventBus::new();
        let topic = format!("evb/{}", "t".repeat(100 * 1024));
        for _ in 0..256 {
            bus.publish(&topic, "e", "{}");
        }
        let (replay, _rx) = bus.subscribe(&topic, 0);
        let held: usize = replay.iter().map(counted).sum();
        assert!(held <= RING_BUDGET, "the ring holds {held} counted bytes; budget is {RING_BUDGET}");
        assert!(!replay.is_empty(), "the newest event is kept");
    }

    /// ADR-0159 D2: the set is not part of what the ring retains, so it is not part of what the ring
    /// charges: an `onDelete` with a huge set costs what the same event with none costs.
    #[test]
    fn the_ring_budget_does_not_count_the_read_set() {
        use crate::policy::ReadAtom::Sub;
        let huge = read_set((0..5_000).map(|i| Sub(format!("subject-{i:05}"))).collect());
        let (with_set, without) = (EventBus::new(), EventBus::new());
        for _ in 0..40 {
            with_set.publish_delete("evb/del", "onDelete", "{}", huge.clone());
            without.publish("evb/del", "onDelete", "{}");
        }
        assert_eq!(with_set.retained_bytes(), without.retained_bytes(), "the ring charges topic, name and data only");
        let (replay, _rx) = with_set.subscribe("evb/del", 0);
        assert_eq!(replay.len(), 40, "control: the events are retained");
        assert!(replay.iter().all(|e| e.pre_delete_read.is_none()), "and hold no set");
    }

    // ---- the global budget across every topic ----

    #[test]
    fn the_global_budget_bounds_all_topics_and_drops_emptied_topics() {
        let bus = EventBus::with_budgets(RING_BUDGET, 1024 * 1024);
        for i in 0..50 {
            bus.publish(&format!("evb/many/{i}"), "big", &payload(60 * 1024, 'm'));
        }
        assert!(bus.retained_bytes() <= 1024 * 1024, "{} bytes retained across topics", bus.retained_bytes());
        assert!(bus.topic_count() < 50, "emptied topics left the map ({} remain)", bus.topic_count());
        let (old, _rx) = bus.subscribe("evb/many/0", 0);
        assert!(old.is_empty(), "the globally oldest event is the one evicted");
        let (new, _rx) = bus.subscribe("evb/many/49", 0);
        assert_eq!(new.len(), 1, "the newest topic keeps its event");
    }

    #[test]
    fn a_topic_with_a_live_subscriber_stays_when_global_eviction_empties_it() {
        let bus = EventBus::with_budgets(RING_BUDGET, 256 * 1024);
        let (_replay, mut rx) = bus.subscribe("evb/live", 0);
        bus.publish("evb/live", "big", &payload(60 * 1024, 'l'));
        for i in 0..20 {
            bus.publish(&format!("evb/other/{i}"), "big", &payload(60 * 1024, 'o'));
        }
        assert!(bus.retained_bytes() <= 256 * 1024);
        bus.publish("evb/live", "again", "{}");
        assert_eq!(rx.try_recv().map(|e| e.name).as_deref(), Ok("big"), "the live stream was not cut");
    }

    #[test]
    fn a_resume_after_global_eviction_learns_how_many_events_were_lost() {
        // Room for about seven 60 KiB events across all topics.
        let bus = EventBus::with_budgets(RING_BUDGET, 460 * 1024);
        let mut seqs = Vec::new();
        for _ in 0..5 {
            seqs.push(bus.publish("evb/gt", "big", &payload(60 * 1024, 'a')).seq);
        }
        // Other topics push the global total over budget, so evb/gt loses its two oldest events.
        for i in 0..4 {
            bus.publish(&format!("evb/gx/{i}"), "big", &payload(60 * 1024, 'b'));
        }
        let (kept, _rx, missed) = bus.subscribe_with_gap("evb/gt", seqs[0]);
        assert_eq!(kept.len(), 3, "premise: global eviction took evb/gt's two oldest events");
        assert_eq!(missed, 1, "the one lost event after the cursor is counted");
        assert_eq!(bus.subscribe_with_gap("evb/gt", seqs[1]).2, 0);
    }

    #[test]
    fn small_events_on_a_hot_topic_do_not_grow_the_eviction_queue_without_bound() {
        let bus = EventBus::new();
        for i in 0..20_000 {
            bus.publish("evb/hot", "n", &format!("{{\"i\":{i}}}"));
        }
        assert!(bus.fifo_len() < 4_000, "the global queue holds {} entries for 256 live events", bus.fifo_len());
    }

    // ---- restact#645 review round 3: topic count, queue integrity, dropped topics ----

    #[test]
    fn many_distinct_topics_stay_within_the_global_budget_including_the_per_topic_cost() {
        let bus = EventBus::with_budgets(RING_BUDGET, 1024 * 1024);
        for i in 0..20_000 {
            bus.publish(&format!("evb/n/{i}"), "e", "{}");
        }
        assert!(bus.retained_bytes() <= 1024 * 1024, "{} bytes retained", bus.retained_bytes());
        // Each retained topic is charged more than its event, so a megabyte holds far fewer than 20k.
        assert!(bus.topic_count() < 3_000, "{} topics retained for a 1 MiB budget", bus.topic_count());
        assert!(
            bus.retained_bytes() / bus.topic_count().max(1) >= TOPIC_BASE_BYTES,
            "every retained topic is charged its fixed cost"
        );
    }

    #[test]
    fn publishing_allocates_no_channels_and_subscribing_charges_them() {
        let bus = EventBus::new();
        for i in 0..100 {
            bus.publish(&format!("evb/lazy/{i}"), "e", "{}");
        }
        assert_eq!(bus.channel_count(), 0, "a publish-only topic holds no broadcast channel");
        assert_eq!(bus.channel_bytes(), 0);
        let (_r, _rx, _m) = bus.subscribe_with_gap("evb/lazy/0", 0);
        assert_eq!(bus.channel_count(), 1);
        assert!(bus.channel_bytes() >= CHANNEL_SLOT_BYTES * 256, "the channel is counted");
    }

    #[test]
    fn channel_memory_never_evicts_rings() {
        // A budget the channels alone would pass: two subscribers' channels exceed it.
        let bus = EventBus::with_budgets(RING_BUDGET, 100 * 1024);
        bus.publish("evb/keep", "e", "{}");
        let held: Vec<_> = (0..6).map(|i| bus.subscribe_with_gap(&format!("evb/sub/{i}"), 0).1).collect();
        assert!(bus.channel_bytes() > 100 * 1024);
        assert_eq!(bus.subscribe_with_gap("evb/keep", 0).0.len(), 1, "a ring survives channel memory");
        drop(held);
    }

    #[test]
    fn a_released_subscription_frees_its_topic() {
        let bus = EventBus::new();
        for i in 0..10_000 {
            let (_r, rx, _m) = bus.subscribe_with_gap(&format!("evb/idle/{i}"), 0);
            drop(rx);
        }
        assert!(bus.topic_count() < 100, "{} idle topics linger", bus.topic_count());
        assert!(bus.retained_bytes() < 16 * 1024 * 1024, "{} bytes held by idle topics", bus.retained_bytes());
    }

    #[test]
    fn events_arriving_out_of_seq_order_are_all_reachable_by_global_eviction() {
        let bus = EventBus::new();
        // Descending seqs on one hot topic: arrival order and seq order disagree.
        for i in 0..5_000u64 {
            bus.fan_out(Event { seq: 10_000 - i, topic: "evb/ooo".into(), name: "n".into(), data: "{}".into(), ..Default::default() }, false);
        }
        assert!(bus.fifo_covers_every_live_event(), "an event in a ring has no entry in the eviction queue");
    }

    #[test]
    fn a_resume_on_a_topic_dropped_by_global_eviction_still_learns_of_the_gap() {
        let bus = EventBus::with_budgets(RING_BUDGET, 150 * 1024);
        let first = bus.publish("evb/dt", "big", &payload(40 * 1024, 'a')).seq;
        bus.publish("evb/dt", "big", &payload(40 * 1024, 'b'));
        for i in 0..6 {
            bus.publish(&format!("evb/dx/{i}"), "big", &payload(40 * 1024, 'c'));
        }
        assert!(!bus.topic_exists("evb/dt"), "premise: the emptied topic left the map");
        let (kept, _rx, missed) = bus.subscribe_with_gap("evb/dt", first);
        assert!(kept.is_empty());
        assert!(missed > 0, "the lost event after the cursor is signalled");
    }

    #[test]
    fn a_topic_born_after_a_drop_gives_no_false_gap_to_its_own_cursor() {
        let bus = EventBus::with_budgets(RING_BUDGET, 150 * 1024);
        for i in 0..8 {
            bus.publish(&format!("evb/ft/{i}"), "big", &payload(40 * 1024, 'a'));
        }
        let own = bus.publish("evb/fresh", "e", "{}").seq;
        bus.publish("evb/fresh", "e", "{}");
        assert_eq!(bus.subscribe_with_gap("evb/fresh", own).2, 0);
    }

    #[test]
    fn nested_invocation_scopes_share_one_total() {
        let outer = InvocationEventScope::enter();
        charge_invocation_event("t", "n", &"x".repeat(ring_max_bytes() / 2)).expect("half the cap fits");
        {
            let _hook = InvocationEventScope::enter();
            let err = charge_invocation_event("t", "n", &"x".repeat(ring_max_bytes() / 2 + 8))
                .expect_err("the enclosing invocation's total carries into a nested tree");
            assert!(err.contains("limit"), "{err}");
        }
        drop(outer);
        let _again = InvocationEventScope::enter();
        charge_invocation_event("t", "n", &"x".repeat(ring_max_bytes() / 2)).expect("a fresh outer scope starts at zero");
    }

    /// restact#669: the durable log's charge is the ring's charge without a delete snapshot, so one
    /// figure bounds both. Kills a charge that drifts from `event_bytes` (a different overhead, a missed field).
    #[test]
    fn event_charge_equals_event_bytes_without_a_snapshot() {
        for (t, n, d) in [("", "", ""), ("a/b", "onChange", "{}"), ("h\u{e9}llo/\u{65e5}\u{672c}", "n", "x\u{1f600}yz")] {
            let ev = Event { topic: t.into(), name: n.into(), data: d.into(), ..Default::default() };
            assert_eq!(event_charge(t, n, d), event_bytes(&ev), "{t:?} {n:?} {d:?}");
        }
        assert_eq!(event_charge("ab", "c", "def"), 64 + 2 + 1 + 3);
    }

    /// restact#669: the prune-mark key is the SHA-256 of the topic's UTF-8 bytes (the migration computes the
    /// same in SQL; a PG test pins that).
    #[test]
    fn topic_key_is_sha256_of_the_topic() {
        let hex = |k: [u8; 32]| k.iter().map(|b| format!("{b:02x}")).collect::<String>();
        assert_eq!(hex(topic_key("")), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert_eq!(hex(topic_key("abc")), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }

    /// A durable bus resumes its epoch and the seqs of its log; a boot without the log between two durable
    /// boots changes objects in a foreign epoch, which the resumed bus must treat as covering everything that
    /// predates its boot (ADR-0158 D2).
    #[test]
    fn a_durable_boot_after_a_non_durable_one_withholds_what_predates_it() {
        use crate::store::MemStore;
        let store: std::sync::Arc<dyn Store> = std::sync::Arc::new(MemStore::new());
        let a = EventBus::with_store(store.clone());
        for _ in 0..5 {
            a.publish("doc", "note", "{}");
        }
        let (epoch_a, _) = a.replay_mark().expect("mark");
        // A boot without the durable log marks a change in its own epoch.
        let b = EventBus::new();
        let (epoch_b, k) = b.replay_mark().expect("mark");
        assert_ne!(epoch_a, epoch_b);
        let mut attrs = Attrs::new();
        crate::replay_floor::stamp(&mut attrs, &(epoch_b, k));
        let c = EventBus::with_store(store);
        let (epoch_c, boot) = c.floor_basis().expect("basis");
        assert_eq!(epoch_c, epoch_a, "the log's epoch resumes");
        assert_eq!(boot, 5);
        assert_eq!(crate::replay_floor::mark_seq(&attrs, &epoch_c, boot), 5, "the foreign mark withholds the retained history");
        // A boot with nothing retained has nothing to withhold.
        let d = EventBus::new();
        let (e, boot) = d.floor_basis().expect("basis");
        assert_eq!(crate::replay_floor::mark_seq(&attrs, &e, boot), 0);
    }

    #[test]
    fn the_durable_mark_fails_closed() {
        use crate::tests::fault_store_tests::FaultStore;
        use crate::store::MemStore;
        let inner: std::sync::Arc<dyn Store> = std::sync::Arc::new(MemStore::new());
        assert_eq!(durable_mark(&*inner), Ok(None), "no log, nothing retained to mark");
        let bus = EventBus::with_store(inner.clone());
        bus.publish("doc", "note", "{}");
        bus.publish("doc", "note", "{}");
        let (epoch, high) = durable_mark(&*inner).expect("readable").expect("a log");
        assert_eq!((epoch.is_empty(), high), (false, 2));
        let fs = FaultStore::new(inner.clone());
        fs.fail_get_attrs(DURABLE_KEY);
        assert!(durable_mark(&*fs).is_err(), "a read fault must not read as no log");
        fs.heal();
        let mut bad = inner.get_attrs(DURABLE_KEY).expect("attrs");
        bad.insert("log".to_string(), "not json".into());
        inner.put_attrs(DURABLE_KEY, &bad).expect("put");
        assert!(durable_mark(&*inner).is_err(), "an unparseable log must not read as an empty one");
    }

    /// A boot whose read of the log record fails writes nothing, so a transient fault cannot wipe the log.
    #[test]
    fn a_failed_read_at_boot_does_not_overwrite_the_log() {
        use crate::tests::fault_store_tests::FaultStore;
        use crate::store::MemStore;
        let inner: std::sync::Arc<dyn Store> = std::sync::Arc::new(MemStore::new());
        let first = EventBus::with_store(inner.clone());
        first.publish("doc", "note", "{}");
        let before = inner.get_attrs(DURABLE_KEY).expect("attrs");
        assert!(before.contains_key("log"));
        let fs = FaultStore::new(inner.clone());
        fs.fail_get_attrs(DURABLE_KEY);
        let _ = EventBus::with_store(fs.clone());
        fs.heal();
        assert_eq!(inner.get_attrs(DURABLE_KEY).expect("attrs"), before);
    }

    /// A fault on only the first read of the record adopts nothing: the bus keeps its minted epoch with
    /// nothing loaded, and the old log is left as it was, so a mark made this boot is foreign next boot.
    #[test]
    fn a_fault_on_the_only_read_of_the_log_adopts_nothing() {
        use crate::tests::fault_store_tests::FaultStore;
        use crate::store::MemStore;
        let inner: std::sync::Arc<dyn Store> = std::sync::Arc::new(MemStore::new());
        let first = EventBus::with_store(inner.clone());
        first.publish("doc", "note", "{}");
        let (stored_epoch, _) = first.replay_mark().expect("mark");
        let before = inner.get_attrs(DURABLE_KEY).expect("attrs");
        let fs = FaultStore::new(inner.clone());
        fs.fail_get_attrs_nth(DURABLE_KEY, 1);
        let bus = EventBus::with_store(fs.clone());
        let (epoch, boot) = bus.floor_basis().expect("basis");
        assert_ne!(epoch, stored_epoch, "a bus that could not read the record keeps its own epoch");
        assert_eq!(boot, 0);
        assert_eq!(inner.get_attrs(DURABLE_KEY).expect("attrs"), before, "nothing is written");
        // A mark made under that epoch is foreign to the next boot, which resumes the old epoch over the old log.
        let mut attrs = Attrs::new();
        crate::replay_floor::stamp(&mut attrs, &(epoch, 0));
        let next = EventBus::with_store(inner);
        let (e, boot) = next.floor_basis().expect("basis");
        assert_eq!(e, stored_epoch);
        assert_eq!(crate::replay_floor::mark_seq(&attrs, &e, boot), 1);
    }

    /// A transport's epoch is constant across boots and its events outlive them, so a foreign mark withholds all.
    #[test]
    fn a_constant_epoch_transport_withholds_everything_for_a_foreign_mark() {
        struct T;
        impl EventTransport for T {
            fn publish(&self, _t: &str, _n: &str, _d: &str, _p: Option<&crate::policy::PreDeleteRead>) -> u64 {
                0
            }
            fn replay(&self, _t: &str, _a: u64, _e: usize, _b: usize) -> (Vec<Event>, u64) {
                (Vec::new(), 0)
            }
            fn replay_mark(&self) -> Option<(String, u64)> {
                Some(("const".to_string(), 7))
            }
            fn deleted_since(&self, _t: &[String], _m: u64) -> Option<Vec<String>> {
                Some(Vec::new())
            }
            fn deleted_after(&self, _t: &str, _s: u64) -> bool {
                false
            }
        }
        let bus = EventBus::new();
        bus.set_transport(std::sync::Arc::new(T));
        let (epoch, boot) = bus.floor_basis().expect("basis");
        assert_eq!((epoch.as_str(), boot), ("const", u64::MAX));
        let mut attrs = Attrs::new();
        crate::replay_floor::stamp(&mut attrs, &("elsewhere".to_string(), 3));
        assert_eq!(crate::replay_floor::mark_seq(&attrs, &epoch, boot), u64::MAX);
    }

    /// An event the rings evicted but the durable log still holds counts as retained: a later boot refills the
    /// rings from the log. Kills: `retained` reading the rings alone.
    #[test]
    fn retained_counts_the_durable_log_the_rings_evicted() {
        let store: std::sync::Arc<dyn Store> = std::sync::Arc::new(crate::store::MemStore::new());
        let bus = EventBus::with_store(store);
        bus.publish("ret/a/x", "n", "{}");
        let epoch = bus.floor_basis().expect("basis").0;
        *bus.topics.lock_safe() = Rings::new();
        let r = bus.retained().expect("readable");
        assert_eq!(r.withholds("ret/a", &epoch, 1), Some(true), "the log still holds seq 1");
        assert_eq!(r.withholds("ret/b", &epoch, 1), Some(false), "a sibling path holds nothing");
    }

    /// A bus that has published nothing holds nothing, so a tombstone of any epoch goes (a host serving with
    /// events off). Kills: a retained set that is never empty.
    #[test]
    fn an_empty_in_process_bus_retains_nothing() {
        let bus = EventBus::new();
        let r = bus.retained().expect("readable");
        assert_eq!(r.withholds("ret/a", "anything", 5), Some(false));
    }

    /// A tombstone of the retained events' own epoch withholds up to its seq; any other epoch's, every retained
    /// event, since seqs of two epochs are not comparable; a path matches itself and what is below it only.
    /// Kills: an epoch-blind bound; a `starts_with` match (`t/ab` under `t/a`).
    #[test]
    fn a_tombstone_withholds_by_epoch_and_path() {
        let mut src = RetainedSource::new(Some("e1".to_string()));
        src.add("t/a/x", 7);
        src.add("t/ab", 2);
        let r = Retained::new(vec![src]);
        assert_eq!(r.withholds("t/a", "e1", 7), Some(true));
        assert_eq!(r.withholds("t/a", "e1", 6), Some(false), "the only event under t/a is past the mark");
        assert_eq!(r.withholds("t/a", "e2", 0), Some(true), "another epoch withholds whatever is retained");
        assert_eq!(r.withholds("t/ab", "e1", 2), Some(true), "the exact topic");
        assert_eq!(r.withholds("t/ab", "e1", 1), Some(false));
        assert_eq!(r.withholds("t/abc", "e2", u64::MAX), Some(false), "nothing at or under t/abc");
        assert_eq!(r.withholds("t", "e2", 0), Some(true), "any depth");
        let mut unknown = RetainedSource::new(None);
        unknown.add("u/a", 9);
        assert_eq!(Retained::new(vec![unknown]).withholds("u", "e1", 1), Some(true), "an unrecorded epoch is not comparable");
    }

    /// The durable record on the store is read as a source, with its own epoch, empty when absent.
    #[test]
    fn stored_log_reads_the_record_under_its_epoch() {
        let store = std::sync::Arc::new(crate::store::MemStore::new());
        assert!(stored_log(&*store).expect("absent").is_none());
        let first = EventBus::with_store(store.clone());
        first.publish("sl/a/x", "n", "{}");
        let epoch = first.floor_basis().expect("basis").0;
        let r = Retained::new(vec![stored_log(&*store).expect("read").expect("a log")]);
        assert_eq!(r.withholds("sl/a", &epoch, 1), Some(true));
        assert_eq!(r.withholds("sl/a", &epoch, 0), Some(false));
        let mut bad = Attrs::new();
        bad.insert("log".to_string(), serde_json::json!("not json"));
        store.put_attrs(DURABLE_KEY, &bad).expect("seed");
        assert!(stored_log(&*store).is_err(), "an unparsable record is an error, which keeps every tombstone");
    }

    /// ADR-0156 D8: the republish's check and its seq allocation share the rings' lock, so a delete that lands
    /// after the mark is seen whenever it lands, on a durable (Fs) bus too; a topic nobody deleted keeps its event.
    #[test]
    fn publish_unless_deleted_since_refuses_a_topic_deleted_after_the_mark() {
        let store: std::sync::Arc<dyn Store> = std::sync::Arc::new(crate::store::MemStore::new());
        let bus = EventBus::with_store(store);
        bus.publish_delete("rp/old", "onDelete", "{}", read_set(vec![]));
        let mark = bus.deletion_mark();
        assert!(bus.publish_unless_deleted_since("rp/old", "note", "{}", mark), "a delete before the mark is kept");
        bus.publish_delete("rp/mid", "onDelete", "{}", read_set(vec![]));
        assert!(!bus.publish_unless_deleted_since("rp/mid", "note", "{}", mark), "a delete after the mark is refused");
        assert!(bus.publish_unless_deleted_since("rp/none", "note", "{}", mark), "control: an undeleted topic keeps its event");
        let names = |t: &str| bus.subscribe(t, 0).0.into_iter().map(|e| e.name).collect::<Vec<_>>();
        assert_eq!(names("rp/mid"), vec!["onDelete"]);
        assert_eq!(names("rp/none"), vec!["note"]);
    }

    /// ADR-0156 D7: a topic the bus evicted and forgot was never deleted, so no floor refuses its event; the
    /// claim's log check goes to the transport (the PostgreSQL test pins its SQL).
    #[test]
    fn an_evicted_never_deleted_topic_is_delivered_and_the_log_is_asked() {
        let bus = EventBus::with_budgets(64 * 1024, 64 * 1024);
        let first = bus.publish("rv/a", "note", "{}");
        for i in 0..64 {
            bus.publish(&format!("rv/other{i}"), "note", &"x".repeat(4 * 1024));
        }
        assert_eq!(bus.deletion_floor("rv/a"), 0, "setup: nothing deleted it");
        assert!(bus.live_floor_refusal(&first, 0).is_none());
        struct T;
        impl EventTransport for T {
            fn publish(&self, _t: &str, _n: &str, _d: &str, _p: Option<&crate::policy::PreDeleteRead>) -> u64 {
                0
            }
            fn replay(&self, _t: &str, _a: u64, _e: usize, _b: usize) -> (Vec<Event>, u64) {
                (Vec::new(), 0)
            }
            fn replay_mark(&self) -> Option<(String, u64)> {
                None
            }
            fn deleted_since(&self, _t: &[String], _m: u64) -> Option<Vec<String>> {
                Some(Vec::new())
            }
            fn deleted_after(&self, _t: &str, _s: u64) -> bool {
                false
            }
        }
        bus.set_transport(std::sync::Arc::new(T));
        assert!(!bus.deleted_after_in_log("rv/a", first.seq), "a log with no delete of the topic says not deleted");
    }

    /// The same floor on a durable (store-backed) bus.
    #[test]
    fn a_durable_bus_refuses_an_event_below_the_floor_too() {
        let store: std::sync::Arc<dyn Store> = std::sync::Arc::new(crate::store::MemStore::new());
        let bus = EventBus::with_store(store);
        let before = bus.publish("fl/d", "note", "{}");
        let del = bus.publish_delete("fl/d", "onDelete", "{}", read_set(vec![]));
        assert_eq!(bus.live_floor_refusal(&before, 0), Some("pre-delete"));
        assert!(bus.live_floor_refusal(&del, 0).is_none());
    }

    /// ADR-0156 D6: an event below the floor is refused whatever the stream's age; the `onDelete` at it is not.
    #[test]
    fn the_floor_refuses_an_event_below_it_and_delivers_the_ondelete() {
        let bus = EventBus::new();
        let before = bus.publish("fl/t", "note", "{}");
        let del = bus.publish_delete("fl/t", "onDelete", "{}", read_set(vec![]));
        assert_eq!(bus.live_floor_refusal(&before, 0), Some("pre-delete"));
        assert!(bus.live_floor_refusal(&del, 0).is_none(), "the onDelete at the floor is delivered");
    }

    /// A catch-up gap is dropped only when every row it reports trimmed sits at or below the head the stream
    /// was measured against; one reaching past it, or one with no trim point, is delivered.
    /// Kills: dropping every catch-up gap; `<` for `<=`; measuring a gap against the replay's head, which an
    /// `onDelete` committed after the receiver existed is not covered by.
    #[test]
    fn a_catch_up_gap_is_refused_only_below_the_head_the_stream_is_measured_against() {
        let bus = EventBus::new();
        let gap = |t: u64| Event { seq: 0, topic: "gp/t".into(), name: "gap".into(), trimmed_to: t, ..Default::default() };
        let refuse = |t: u64, head: u64, pre: u64| {
            let g = gap(t);
            bus.live_floor_refusal(&g, live_head_for(&g, head, pre))
        };
        assert_eq!(refuse(10, 10, 10), Some("already-covered"), "trimmed up to the head: nothing owed is lost");
        assert_eq!(refuse(9, 10, 10), Some("already-covered"));
        assert!(refuse(11, 10, 10).is_none(), "trimmed past the head: delivered");
        assert!(refuse(0, 10, 10).is_none(), "no trim point: delivered");
        assert!(refuse(8, 10, 7).is_none(), "trimmed past the head read before the receiver existed: delivered");
        assert_eq!(refuse(7, 10, 7), Some("already-covered"));
    }

    // ---- ADR-0158 D7/D10: a worker's dispatch value is reserved, so a hole in the sequence is harmless ----

    /// Values spent by dispatches that published nothing leave holes between two events. A resume across them
    /// replays the next event and counts nothing missed: a seq no event used is not one the ring lost.
    /// Kills: a missed count measured as a distance over the sequence rather than as events lost.
    #[test]
    fn a_spent_dispatch_value_resumes_with_no_gap_in_process() {
        let bus = EventBus::new();
        let e1 = bus.publish("sp/t", "first", "{}").seq;
        let (a, b) = (bus.dispatch_mark(), bus.dispatch_mark());
        assert!(a > e1 && b > a, "setup: each dispatch spent a value of its own ({e1} < {a} < {b})");
        let e2 = bus.publish("sp/t", "second", "{}").seq;
        assert!(e2 > b, "setup: the next event is above the spent values, leaving a hole after the first ({e1}..{e2})");
        let (replay, _rx, missed) = bus.subscribe_with_gap("sp/t", e1);
        assert_eq!(replay.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), vec!["second"], "the resume replays the next event");
        assert_eq!(missed, 0, "and counts nothing missed across the holes");
    }

    /// A transport that cannot reserve a value (a failed read of its sequence) dates the run at zero, which
    /// withholds every marked topic: the dispatch never falls back to a counter that is not the cluster's.
    /// Kills: a fallback to the node-local counter or to the transport's mark (a nonzero mark a later change
    /// can sit below on another node).
    #[test]
    fn a_failed_reservation_dates_the_run_at_zero() {
        struct T;
        impl EventTransport for T {
            fn publish(&self, _t: &str, _n: &str, _d: &str, _p: Option<&crate::policy::PreDeleteRead>) -> u64 {
                0
            }
            fn replay(&self, _t: &str, _a: u64, _e: usize, _b: usize) -> (Vec<Event>, u64) {
                (Vec::new(), 0)
            }
            fn replay_mark(&self) -> Option<(String, u64)> {
                Some(("const".to_string(), 9))
            }
            fn deleted_since(&self, _t: &[String], _m: u64) -> Option<Vec<String>> {
                Some(Vec::new())
            }
            fn deleted_after(&self, _t: &str, _s: u64) -> bool {
                false
            }
        }
        let bus = EventBus::new();
        bus.publish("rz/t", "n", "{}");
        assert!(bus.deletion_mark() > 0, "setup: the node-local counter has moved, so a fallback to it would not be zero");
        bus.set_transport(std::sync::Arc::new(T));
        assert_eq!(bus.dispatch_mark(), 0, "a transport that reserves nothing dates the run at zero");
    }

    /// A restart after dispatches spent values resumes the counter at the last persisted event, below a mark
    /// stamped at the spent high-water. The mark still withholds the earlier event: the loss is of events that
    /// follow the restart, never a leak of one that precedes it.
    /// Kills: a resume that lands above or ignores a mark so that a pre-mark event replays.
    #[test]
    fn a_durable_restart_after_spent_values_never_replays_an_event_from_before_a_mark() {
        let store: std::sync::Arc<dyn Store> = std::sync::Arc::new(crate::store::MemStore::new());
        let bus = EventBus::with_store(store.clone());
        let e1 = bus.publish("dr/t", "first", "{}").seq;
        for _ in 0..3 {
            bus.dispatch_mark();
        }
        let mark = bus.replay_mark().expect("an in-process bus has a mark");
        assert!(mark.1 > e1, "setup: the mark sits at the spent high-water, above the last event ({} <= {e1})", mark.1);
        let mut attrs = Attrs::new();
        crate::replay_floor::stamp(&mut attrs, &mark);
        let next = EventBus::with_store(store);
        let (epoch, boot) = next.floor_basis().expect("basis");
        assert_eq!(epoch, mark.0, "setup: the durable bus resumed its epoch");
        assert_eq!(next.replay_mark().expect("mark").1, e1, "the counter resumes at the last persisted event");
        let floor = crate::replay_floor::mark_seq(&attrs, &epoch, boot);
        assert!(floor >= e1, "the mark still withholds the event from before it ({floor} < {e1})");
    }
}
