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

/// One published event. `seq` is a process-global monotonic id used as the SSE
/// event id and the replay cursor.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Event {
    pub seq: u64,
    pub topic: String,
    /// The event name (e.g. `onEnter`, `say`) — the SSE `event:` field.
    pub name: String,
    /// Opaque payload (JSON by convention) — the SSE `data:` field.
    pub data: String,
}

struct Topic {
    tx: broadcast::Sender<Event>,
    ring: VecDeque<Event>,
}

/// The reserved store key holding the durable event log (opt-in). In the `@`
/// namespace, so it is not a client-addressable object and is filtered from
/// listings (ADR-0028).
const DURABLE_KEY: &str = "@events/log";

/// Cross-node event transport (ADR-0050): persist + broadcast cluster-wide. `None`
/// in-process (today's local-only bus). The PostgreSQL impl INSERTs into `event_log`
/// (allocating the cluster-wide seq) + `NOTIFY`s a seq pointer; a per-node LISTEN
/// loop SELECTs the row and re-injects it via [`EventBus::publish_local`], so SSE
/// subscribers + the subscription-delivery loop on EVERY node see it.
pub trait EventTransport: Send + Sync {
    /// Persist + broadcast `topic`/`name`/`data` cluster-wide; return the cluster seq.
    fn publish(&self, topic: &str, name: &str, data: &str) -> u64;
    /// Persisted events on `topic` with `seq > after` (cross-node replay history).
    fn replay(&self, topic: &str, after: u64) -> Vec<Event>;
}

/// Per-topic ring buffer + broadcast fan-out. Cheap to share via `Arc`.
pub struct EventBus {
    seq: AtomicU64,
    /// Cross-node transport (ADR-0050), set once at startup on the PostgreSQL
    /// backend. When present, the cluster seq + fan-out flow through it + the LISTEN
    /// loop; when absent the bus is local-only (the `seq` counter + immediate fan-out).
    transport: std::sync::OnceLock<std::sync::Arc<dyn EventTransport>>,
    topics: Mutex<HashMap<String, Topic>>,
    /// Recent events retained per topic for replay.
    ring_cap: usize,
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
    recent: Mutex<VecDeque<Event>>,
    cap: usize,
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new()
    }
}

impl EventBus {
    pub fn new() -> Self {
        Self {
            seq: AtomicU64::new(0),
            transport: std::sync::OnceLock::new(),
            topics: Mutex::new(HashMap::new()),
            ring_cap: 256,
            chan_cap: 256,
            capture: Mutex::new(None),
            durable: None,
            tap: broadcast::channel(256).0,
        }
    }

    /// A bus that persists a bounded global log to `store` (opt-in, ADR-0039), and
    /// repopulates the rings + the seq counter from it on construction so SSE
    /// replay survives a restart.
    pub fn with_store(store: std::sync::Arc<dyn Store>) -> Self {
        let mut bus = Self::new();
        let cap = bus.ring_cap;
        let recent = load_durable(&*store);
        // Resume the seq counter past the highest persisted id (monotonic cursors).
        let max_seq = recent.iter().map(|e| e.seq).max().unwrap_or(0);
        bus.seq = AtomicU64::new(max_seq);
        // Repopulate per-topic rings so a fresh subscriber replays the backlog.
        {
            let mut topics = bus.topics.lock_safe();
            for ev in &recent {
                let t = topics.entry(ev.topic.clone()).or_insert_with(|| Topic {
                    tx: broadcast::channel(bus.chan_cap).0,
                    ring: VecDeque::new(),
                });
                t.ring.push_back(ev.clone());
            }
        }
        bus.durable = Some(DurableLog {
            store,
            recent: Mutex::new(recent),
            cap,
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
        let mut topics = self.topics.lock_safe();
        let t = topics.entry(topic.to_string()).or_insert_with(|| Topic {
            tx: broadcast::channel(self.chan_cap).0,
            ring: VecDeque::new(),
        });
        f(t)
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
        // Capture (worker): record the raw triple; the parent assigns the real seq
        // on republish. No fan-out (the worker has no subscribers) and no persist
        // (the parent persists on republish).
        if let Some(cap) = self.capture.lock_safe().as_mut() {
            cap.push((topic.to_string(), name.to_string(), data.to_string()));
            return Event {
                seq: 0,
                topic: topic.to_string(),
                name: name.to_string(),
                data: data.to_string(),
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
            };
        }
        // In-process: a local monotonic seq + immediate fan-out.
        let seq = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
        let ev = Event {
            seq,
            topic: topic.to_string(),
            name: name.to_string(),
            data: data.to_string(),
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

    /// Append to the topic ring, fan out to live SSE subscribers + the global tap, and
    /// (when durable) persist. The shared tail of `publish`/`publish_local`.
    fn fan_out(&self, ev: Event) {
        let ring_cap = self.ring_cap;
        self.with_topic(&ev.topic, |t| {
            t.ring.push_back(ev.clone());
            while t.ring.len() > ring_cap {
                t.ring.pop_front();
            }
            let _ = t.tx.send(ev.clone());
        });
        // Global tap (ADR-0045): the subscription-delivery loop sees every publish; a
        // lagging/absent receiver is fine (send just returns Err).
        let _ = self.tap.send(ev.clone());
        if let Some(d) = &self.durable {
            d.append(&ev);
        }
    }

    /// A receiver over EVERY published event (all topics), for the
    /// subscription-delivery loop (ADR-0045).
    pub fn tap_subscribe(&self) -> broadcast::Receiver<Event> {
        self.tap.subscribe()
    }

    /// Subscribe to `topic`: returns the retained events with `seq > after` (for
    /// replay / `Last-Event-ID`) plus a live receiver for everything after. With a
    /// cross-node transport (ADR-0050) the replay comes from the shared `event_log`
    /// (cluster-wide history, so a node that just started still serves the backlog);
    /// the live receiver is the local broadcast, fed by the LISTEN loop.
    pub fn subscribe(&self, topic: &str, after: u64) -> (Vec<Event>, broadcast::Receiver<Event>) {
        // Take the receiver + the local ring replay under the lock; do the (DB-backed)
        // transport replay OUTSIDE it so a query never blocks other publishes.
        let (ring_replay, rx) = self.with_topic(topic, |t| {
            let replay: Vec<Event> = t.ring.iter().filter(|e| e.seq > after).cloned().collect();
            (replay, t.tx.subscribe())
        });
        let replay = match self.transport.get() {
            Some(t) => t.replay(topic, after),
            None => ring_replay,
        };
        (replay, rx)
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
        self.topics.lock_safe().clear();
        if let Some(d) = &self.durable {
            d.recent.lock_safe().clear();
            let _ = d.store.delete_attrs(DURABLE_KEY);
        }
    }
}

impl DurableLog {
    /// Append `ev` to the bounded global log and write it back. A persist failure
    /// is logged (stderr; worker-stdout is sacred) and swallowed — durability is
    /// best-effort, never blocking the live publish.
    fn append(&self, ev: &Event) {
        let mut recent = self.recent.lock_safe();
        recent.push_back(ev.clone());
        while recent.len() > self.cap {
            recent.pop_front();
        }
        let json = match serde_json::to_string(&recent.iter().collect::<Vec<_>>()) {
            Ok(j) => j,
            Err(_) => return,
        };
        let mut attrs = std::collections::BTreeMap::new();
        attrs.insert("log".to_string(), json);
        if let Err(e) = self.store.put_attrs(DURABLE_KEY, &attrs) {
            eprintln!("warning: durable event log persist failed: {e}");
        }
    }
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
}
