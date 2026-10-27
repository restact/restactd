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
    /// ADR-0083 half 2 (the `onDelete` read-gate pin): for an
    /// `onDelete` event ONLY, the object's raw attrs immediately before deletion,
    /// captured under the same lock that performed the delete
    /// (`wasm_exec/data.rs`'s `object_delete`). A subtree delivery's per-connection
    /// read-gate (`lib.rs`'s `sse_subscribe`) evaluates the PRE-DELETE effective
    /// policy against this snapshot rather than a live store lookup — the object is
    /// already gone by delivery time, and a live lookup would fail-closed for every
    /// subscriber regardless of what the object's own policy actually allowed
    /// yesterday. Internal delivery-gate state only: `#[serde(skip)]` so it is
    /// never persisted to the durable log / replay ring (subtree deliveries are
    /// never replayed in any case — ADR-0083's `id:`-omission rule) and never
    /// reaches the wire (the client-visible payload stays `{event, object,
    /// subject}`, unchanged).
    #[serde(skip, default)]
    pub delete_pre_attrs: Option<std::sync::Arc<std::collections::BTreeMap<String, String>>>,
}

struct Topic {
    /// Shared with the global eviction queue so an entry costs a pointer, not a copy of the name.
    name: std::sync::Arc<str>,
    tx: broadcast::Sender<Event>,
    ring: VecDeque<Event>,
    /// Bytes the ring holds (see [`event_bytes`]), kept running so eviction never re-measures.
    ring_bytes: usize,
    /// Seqs of the most recently evicted events (newest last), at most [`EVICTED_TRACKED`], so a
    /// resuming subscriber can be told how many events it missed.
    evicted: VecDeque<u64>,
    /// Evicted events no longer in `evicted`.
    evicted_untracked: u64,
    /// ADR-0083 half 2: a SEPARATE broadcast channel fed only by descendant
    /// writes/deletes under this topic (the ancestor-walk mechanism), consumed
    /// only by connections that opted into `?scope=subtree`. Kept apart from `tx`
    /// (this topic's OWN exact-match events) so an exact subscriber's stream is
    /// completely unaffected by whether anyone, anywhere, opted into subtree
    /// delivery — zero cost while nothing has opted in, per the ADR's own framing.
    subtree_tx: broadcast::Sender<Event>,
}

impl Topic {
    fn new(name: &str, chan_cap: usize) -> Self {
        Topic {
            name: std::sync::Arc::from(name),
            tx: broadcast::channel(chan_cap).0,
            ring: VecDeque::new(),
            ring_bytes: 0,
            evicted: VecDeque::new(),
            evicted_untracked: 0,
            subtree_tx: broadcast::channel(chan_cap).0,
        }
    }

    /// Append to the ring, evicting the oldest events past the count cap or the byte budget; returns
    /// the (bytes, events) evicted. The newest event always stays here, so one event larger than the
    /// budget is still retained alone (the global budget may still take it).
    fn push(&mut self, ev: Event, count_cap: usize, byte_cap: usize) -> (usize, usize) {
        self.ring_bytes += event_bytes(&ev);
        self.ring.push_back(ev);
        let (mut bytes, mut n) = (0, 0);
        while self.ring.len() > count_cap || (self.ring_bytes > byte_cap && self.ring.len() > 1) {
            let Some(b) = self.evict_front() else { break };
            bytes += b;
            n += 1;
        }
        (bytes, n)
    }

    /// Drop the oldest retained event, remembering its seq for gap counting; returns its bytes.
    fn evict_front(&mut self) -> Option<usize> {
        let old = self.ring.pop_front()?;
        let b = event_bytes(&old);
        self.ring_bytes -= b;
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
        let tracked = self.evicted.iter().filter(|s| **s > after).count() as u64;
        match self.evicted.front() {
            Some(first) if *first > after => tracked + self.evicted_untracked,
            _ => tracked,
        }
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

/// A fixed charge per retained event, for the ring slot and its queue entry.
const EVENT_OVERHEAD: usize = 64;

/// What an event costs against a byte budget: its data, name, topic and delete snapshot plus a fixed
/// charge, measured without serialising. All of it is immutable once stored, so running totals stay exact.
fn event_bytes(ev: &Event) -> usize {
    let snapshot = ev
        .delete_pre_attrs
        .as_ref()
        .map(|m| m.iter().map(|(k, v)| k.len() + v.len() + EVENT_OVERHEAD).sum::<usize>())
        .unwrap_or(0);
    EVENT_OVERHEAD + ev.data.len() + ev.name.len() + ev.topic.len() + snapshot
}

/// The longest topic a verb may publish to.
pub const MAX_TOPIC_BYTES: usize = 1024;

/// The default byte budget across every topic's ring.
pub const DEFAULT_EVENT_TOTAL_MAX_BYTES: usize = 64 * 1024 * 1024;
const TOTAL_MAX_VAR: &str = "RESTACT_EVENT_TOTAL_MAX_BYTES";

/// `RESTACT_EVENT_RING_MAX_BYTES`, read once: the per-topic ring budget, the durable log's budget and the
/// total one invocation may publish.
pub fn ring_max_bytes() -> usize {
    static CAP: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *CAP.get_or_init(|| event_bound_from_env(RING_MAX_VAR, DEFAULT_EVENT_RING_MAX_BYTES).unwrap_or(DEFAULT_EVENT_RING_MAX_BYTES))
}

thread_local! {
    /// Bytes the invocation running on this thread has published so far.
    static INVOCATION_EVENT_BYTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Marks the start of an invocation tree on this thread: its published-bytes total starts at zero, and
/// the enclosing invocation's total (a lifecycle hook runs as its own tree) is restored on drop.
pub struct InvocationEventScope(usize);

impl InvocationEventScope {
    pub fn enter() -> Self {
        Self(INVOCATION_EVENT_BYTES.with(|c| c.replace(0)))
    }
}

impl Drop for InvocationEventScope {
    fn drop(&mut self) {
        INVOCATION_EVENT_BYTES.with(|c| c.set(self.0));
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
/// they reach the front, and compacted away when they outnumber the live ones.
struct Rings {
    map: HashMap<String, Topic>,
    fifo: VecDeque<(std::sync::Arc<str>, u64, usize)>,
    bytes: usize,
    live: usize,
}

impl Rings {
    fn new() -> Self {
        Rings { map: HashMap::new(), fifo: VecDeque::new(), bytes: 0, live: 0 }
    }

    fn topic(&mut self, name: &str, chan_cap: usize) -> &mut Topic {
        self.map.entry(name.to_string()).or_insert_with(|| Topic::new(name, chan_cap))
    }

    /// Retain `ev` on its topic and hold the whole set within the global budget.
    fn push(&mut self, ev: &Event, lim: Limits) {
        let b = event_bytes(ev);
        let t = self.topic(&ev.topic, lim.chan_cap);
        let name = t.name.clone();
        let (evicted_bytes, evicted) = t.push(ev.clone(), lim.ring_cap, lim.ring_max_bytes);
        self.bytes = self.bytes + b - evicted_bytes;
        self.live = self.live + 1 - evicted;
        self.fifo.push_back((name, ev.seq, b));
        self.enforce_total(lim.total_max_bytes);
        if self.fifo.len() > 2 * self.live + 1024 {
            let map = &self.map;
            self.fifo.retain(|(name, seq, _)| {
                map.get(&**name).and_then(|t| t.ring.front()).map(|f| *seq >= f.seq).unwrap_or(false)
            });
        }
    }

    /// Evict the globally oldest events until the total is back under budget. A topic emptied this way
    /// leaves the map unless a subscriber holds its channel.
    fn enforce_total(&mut self, total_max: usize) {
        while self.bytes > total_max {
            let Some((name, seq, _)) = self.fifo.pop_front() else { break };
            let Some(t) = self.map.get_mut(&*name) else { continue };
            if t.ring.front().map(|e| e.seq) != Some(seq) {
                continue;
            }
            if let Some(b) = t.evict_front() {
                self.bytes -= b;
                self.live -= 1;
            }
            if t.ring.is_empty() && t.tx.receiver_count() == 0 && t.subtree_tx.receiver_count() == 0 {
                self.map.remove(&*name);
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
    /// Persist + broadcast `topic`/`name`/`data` cluster-wide; return the cluster seq.
    fn publish(&self, topic: &str, name: &str, data: &str) -> u64;
    /// Persisted events on `topic` with `seq > after` (cross-node replay history): the newest at most
    /// `max_events` of them within `max_bytes`, oldest first, and how many events after the cursor were
    /// cut to stay in those bounds (zero without a cursor).
    fn replay(&self, topic: &str, after: u64, max_events: usize, max_bytes: usize) -> (Vec<Event>, u64);
}

/// Per-topic ring buffer + broadcast fan-out. Cheap to share via `Arc`.
pub struct EventBus {
    seq: AtomicU64,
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
    capture: Mutex<Option<Vec<(String, String, String)>>>,
    /// Durable global log (opt-in): the bounded recent events + the backing store.
    /// `None` when durability is off (the default).
    durable: Option<DurableLog>,
    /// Global tap (ADR-0045): every non-captured publish is ALSO sent here, so
    /// the subscription-delivery loop observes all topics through one receiver.
    /// Worker-captured publishes reach it when the parent republishes them.
    tap: broadcast::Sender<Event>,
}

struct DurableLog {
    store: std::sync::Arc<dyn Store>,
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
            transport: std::sync::OnceLock::new(),
            topics: Mutex::new(Rings::new()),
            ring_cap: 256,
            ring_max_bytes,
            total_max_bytes,
            chan_cap: 256,
            capture: Mutex::new(None),
            durable: None,
            tap: broadcast::channel(256).0,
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
        for ev in load_durable(&*store) {
            DurableLog::push_bounded(&mut recent, ev, cap, max_bytes);
        }
        // Resume the seq counter past the highest persisted id (monotonic cursors).
        let max_seq = recent.0.iter().map(|e| e.seq).max().unwrap_or(0);
        bus.seq = AtomicU64::new(max_seq);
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

    /// Drain the captured `(topic, name, data)` triples (worker → parent forward).
    pub fn drain_captured(&self) -> Vec<(String, String, String)> {
        self.capture.lock_safe().take().unwrap_or_default()
    }

    fn with_topic<R>(&self, topic: &str, f: impl FnOnce(&mut Topic) -> R) -> R {
        let mut rings = self.topics.lock_safe();
        f(rings.topic(topic, self.chan_cap))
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
        self.publish_inner(topic, name, data, None)
    }

    /// Publish an `onDelete` event carrying the object's PRE-DELETE attrs snapshot
    /// (ADR-0083's `onDelete` read-gate pin) — otherwise identical to [`Self::publish`].
    /// The snapshot travels only in-memory on the returned/fanned-out [`Event`]
    /// (`delete_pre_attrs` is `#[serde(skip)]`): it is consulted by a subtree
    /// delivery's per-connection read-gate at render time (`lib.rs`), never
    /// persisted, and never reaches the wire.
    pub fn publish_delete(
        &self,
        topic: &str,
        name: &str,
        data: &str,
        pre_attrs: std::sync::Arc<std::collections::BTreeMap<String, String>>,
    ) -> Event {
        self.publish_inner(topic, name, data, Some(pre_attrs))
    }

    fn publish_inner(
        &self,
        topic: &str,
        name: &str,
        data: &str,
        delete_pre_attrs: Option<std::sync::Arc<std::collections::BTreeMap<String, String>>>,
    ) -> Event {
        // Capture (worker): record the raw triple; the parent assigns the real seq
        // on republish. No fan-out (the worker has no subscribers) and no persist
        // (the parent persists on republish). NOTE: the delete snapshot does NOT
        // survive a worker round-trip (the capture protocol forwards only
        // `(topic, name, data)` triples) — harmless today because `object_delete`
        // always runs in the parent process (never delegated to a worker; see
        // `process_exec.rs`'s `object_delete`), so `publish_delete` is never called
        // from inside capture mode.
        if let Some(cap) = self.capture.lock_safe().as_mut() {
            cap.push((topic.to_string(), name.to_string(), data.to_string()));
            return Event {
                seq: 0,
                topic: topic.to_string(),
                name: name.to_string(),
                data: data.to_string(),
                delete_pre_attrs,
            };
        }
        // Cross-node (ADR-0050): the cluster seq comes from the transport (the DB
        // bigserial), which also NOTIFYs. Fan-out then happens on EVERY node — incl.
        // this one — via the LISTEN loop → `publish_local`, so we do NOT fan out here
        // (uniform delivery, no self-vs-peer double-send).
        if let Some(t) = self.transport.get() {
            let seq = t.publish(topic, name, data);
            return Event {
                seq,
                topic: topic.to_string(),
                name: name.to_string(),
                data: data.to_string(),
                delete_pre_attrs,
            };
        }
        // In-process: a local monotonic seq + immediate fan-out.
        let seq = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
        let ev = Event {
            seq,
            topic: topic.to_string(),
            name: name.to_string(),
            data: data.to_string(),
            delete_pre_attrs,
        };
        self.fan_out(ev.clone());
        ev
    }

    /// Fan out an event that ALREADY carries its (cluster-assigned) seq onto the LOCAL
    /// bus — the LISTEN loop calls this for every event NOTIFYed cluster-wide. Never
    /// re-enters the transport (so there is no INSERT/NOTIFY echo loop). PostgreSQL-only
    /// (the only caller is the LISTEN loop).
    #[cfg(feature = "postgres")]
    pub fn publish_local(&self, ev: Event) {
        self.fan_out(ev);
    }

    /// Append to the topic ring, fan out to live SSE subscribers + the global tap,
    /// (when durable) persist, and — ADR-0083 half 2 — walk `ev.topic`'s ancestors
    /// so any `?scope=subtree` connection anchored at one of them also sees this
    /// write. The shared tail of `publish`/`publish_local`.
    fn fan_out(&self, ev: Event) {
        {
            let mut rings = self.topics.lock_safe();
            rings.push(&ev, self.limits());
            if let Some(t) = rings.map.get(&ev.topic) {
                let _ = t.tx.send(ev.clone());
            }
        }
        // ADR-0100 D5, §6-5: one point per publish, classified object vs.
        // anchor (`@host/...`) topic. The subscriber GAUGE is NOT sampled
        // here (review B4): recording this topic's own receiver count on
        // every publish is last-write-wins across topics and never reflects
        // subscribe/unsubscribe on a topic that stays quiet. The gauge is
        // instead kept current at subscribe/unsubscribe time —
        // `telemetry::facade::note_subscriber_connect`/`SubscriberGuard`,
        // called from `lib.rs`'s `sse_subscribe`.
        crate::telemetry::facade::record_events_published(crate::telemetry::facade::topic_class(&ev.topic));
        // Global tap (ADR-0045): the subscription-delivery loop sees every publish; a
        // lagging/absent receiver is fine (send just returns Err).
        let _ = self.tap.send(ev.clone());
        if let Some(d) = &self.durable {
            d.append(&ev);
        }
        // ADR-0083 half 2, the ancestor-walk (the recommended mechanism over riding
        // the lossy tap: no silent-loss mode, bounded cost, zero cost while nothing
        // has opted in). `ev` keeps its OWN seq/topic — the descendant's — so a
        // subtree subscriber tells "T itself" from "a descendant of T" via the
        // (already-normative) payload `object` field; the render layer (`lib.rs`)
        // is what omits `id:` on these frames, never this layer. Only walk ancestors
        // that ALREADY have a `Topic` entry (someone has subscribed there, exact or
        // subtree) — a write under a path nobody has ever touched costs one HashMap
        // miss per ancestor and nothing else.
        {
            let rings = self.topics.lock_safe();
            for anc in ancestors_of(&ev.topic) {
                if let Some(t) = rings.map.get(&anc) {
                    if t.subtree_tx.receiver_count() > 0 {
                        let _ = t.subtree_tx.send(ev.clone());
                    }
                }
            }
        }
    }

    /// A receiver over EVERY published event (all topics), for the
    /// subscription-delivery loop (ADR-0045).
    pub fn tap_subscribe(&self) -> broadcast::Receiver<Event> {
        self.tap.subscribe()
    }

    /// Subscribe to `topic`'s DESCENDANT events (ADR-0083 half 2, `?scope=subtree`):
    /// a live-only receiver fed by the ancestor-walk in [`Self::fan_out`] — no
    /// replay (subtree deliveries are never retained/replayed; see the ADR's
    /// `id:`-omission rule and its rationale). Creates `topic`'s [`Topic`] entry if
    /// this is the very first subscriber there (exact OR subtree) — mirroring
    /// [`Self::subscribe`].
    pub fn subscribe_subtree(&self, topic: &str) -> broadcast::Receiver<Event> {
        self.with_topic(topic, |t| t.subtree_tx.subscribe())
    }

    /// Subscribe to `topic`: returns the retained events with `seq > after` (for
    /// replay / `Last-Event-ID`) plus a live receiver for everything after. With a
    /// cross-node transport (ADR-0050) the replay comes from the shared `event_log`
    /// (cluster-wide history, so a node that just started still serves the backlog);
    /// the live receiver is the local broadcast, fed by the LISTEN loop.
    #[cfg(test)]
    pub fn subscribe(&self, topic: &str, after: u64) -> (Vec<Event>, broadcast::Receiver<Event>) {
        let (replay, rx, _missed) = self.subscribe_with_gap(topic, after);
        (replay, rx)
    }

    /// [`Self::subscribe`] plus how many events after the cursor were evicted from the topic's
    /// ring before the replay begins (zero without a cursor, and on a cross-node transport, whose
    /// replay comes from the shared log).
    pub fn subscribe_with_gap(&self, topic: &str, after: u64) -> (Vec<Event>, broadcast::Receiver<Event>, u64) {
        // Take the receiver + the local ring replay under the lock; do the (DB-backed)
        // transport replay OUTSIDE it so a query never blocks other publishes.
        let (ring_replay, rx, ring_missed) = self.with_topic(topic, |t| {
            let replay: Vec<Event> = t.ring.iter().filter(|e| e.seq > after).cloned().collect();
            (replay, t.tx.subscribe(), t.missed_after(after))
        });
        match self.transport.get() {
            Some(t) => {
                let (replay, missed) = t.replay(topic, after, self.ring_cap, self.ring_max_bytes);
                (replay, rx, missed)
            }
            None => (ring_replay, rx, ring_missed),
        }
    }

    #[cfg(test)]
    fn retained_bytes(&self) -> usize {
        self.topics.lock_safe().bytes
    }

    #[cfg(test)]
    fn topic_count(&self) -> usize {
        self.topics.lock_safe().map.len()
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
    /// is logged (stderr; worker-stdout is sacred) and swallowed — durability is
    /// best-effort, never blocking the live publish.
    fn append(&self, ev: &Event) {
        let mut guard = self.recent.lock_safe();
        Self::push_bounded(&mut guard, ev.clone(), self.cap, self.max_bytes);
        let json = match serde_json::to_string(&guard.0.iter().collect::<Vec<_>>()) {
            Ok(j) => j,
            Err(_) => return,
        };
        let mut attrs = std::collections::BTreeMap::new();
        attrs.insert("log".to_string(), json);
        if let Err(e) = self.store.put_attrs(DURABLE_KEY, &attrs) {
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_EVENTS,
                "warning: durable event log persist failed: {e}"
            );
        }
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

/// Load the persisted global log (opt-in durability), or empty on absence/error.
fn load_durable(store: &dyn Store) -> VecDeque<Event> {
    let attrs = match store.get_attrs(DURABLE_KEY) {
        Ok(m) => m,
        Err(_) => return VecDeque::new(),
    };
    attrs
        .get("log")
        .and_then(|s| serde_json::from_str::<Vec<Event>>(s).ok())
        .map(VecDeque::from)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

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
    #[cfg(feature = "postgres")]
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
        assert_eq!(drained[0], ("rooms/1".into(), "say".into(), "hi".into()));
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

    #[tokio::test]
    async fn publish_delete_carries_the_pre_delete_snapshot_only_in_memory() {
        use std::collections::BTreeMap;
        let bus = EventBus::new();
        let mut attrs = BTreeMap::new();
        attrs.insert("$policy".to_string(), r#"{"read":["owner"]}"#.to_string());
        let snapshot = std::sync::Arc::new(attrs);
        let ev = bus.publish_delete("ws/w1/secret", "onDelete", r#"{"event":"onDelete"}"#, snapshot.clone());
        assert!(
            ev.delete_pre_attrs.as_ref().map(std::sync::Arc::as_ptr) == Some(std::sync::Arc::as_ptr(&snapshot)),
            "the returned event carries the exact snapshot"
        );
        // It never reaches (de)serialization — the durable log round-trips as if the
        // field were never set (an old durable entry deserializes with `None`).
        let json = serde_json::to_string(&ev).unwrap();
        assert!(
            !json.contains("delete_pre_attrs") && !json.contains("\"read\""),
            "the pre-delete snapshot must never be serialized: {json}"
        );
        let back: Event = serde_json::from_str(&json).unwrap();
        assert!(back.delete_pre_attrs.is_none(), "deserializing never resurrects it");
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
        let persisted = store.get_attrs(DURABLE_KEY).unwrap().get("log").map(|l| l.len()).unwrap_or(0);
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

    // ---- restact#645 review round 2: the budget counts the topic and the delete snapshot ----

    fn counted(e: &Event) -> usize {
        e.data.len()
            + e.name.len()
            + e.topic.len()
            + e.delete_pre_attrs.as_ref().map(|m| m.iter().map(|(k, v)| k.len() + v.len()).sum::<usize>()).unwrap_or(0)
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

    #[test]
    fn the_ring_budget_counts_the_delete_snapshot() {
        let bus = EventBus::new();
        let snap: std::collections::BTreeMap<String, String> =
            [("k".to_string(), "v".repeat(512 * 1024))].into_iter().collect();
        for _ in 0..256 {
            bus.publish_delete("evb/del", "onDelete", "{}", std::sync::Arc::new(snap.clone()));
        }
        let (replay, _rx) = bus.subscribe("evb/del", 0);
        let held: usize = replay.iter().map(counted).sum();
        assert!(held <= RING_BUDGET, "the ring holds {held} counted bytes; budget is {RING_BUDGET}");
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
}
