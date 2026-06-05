//! In-memory event bus for server-initiated events (ADR-0030, implementing
//! ADR-0014).
//!
//! A topic is an object path. Each topic has a bounded ring buffer of recent
//! events (for late-subscriber replay / `Last-Event-ID`) and a `broadcast`
//! channel for live fan-out to Server-Sent-Events subscribers. Events are
//! ephemeral (lost on restart) — they are push notifications, not durable state,
//! so the `Store` trait is untouched.
//!
//! Two producers publish here: the `event.publish` guest capability
//! (`wasm_exec`), and the host itself, which auto-publishes a lifecycle event
//! whenever a trigger fires (create/change/enter/leave/look) so presence works
//! without any guest needing the publish capability.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use tokio::sync::broadcast;

use crate::sync::LockExt;

/// One published event. `seq` is a process-global monotonic id used as the SSE
/// event id and the replay cursor.
#[derive(Clone, Debug, serde::Serialize)]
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

/// Per-topic ring buffer + broadcast fan-out. Cheap to share via `Arc`.
pub struct EventBus {
    seq: AtomicU64,
    topics: Mutex<HashMap<String, Topic>>,
    /// Recent events retained per topic for replay.
    ring_cap: usize,
    /// Broadcast channel capacity per topic (lagging subscribers drop oldest).
    chan_cap: usize,
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new()
    }
}

impl EventBus {
    pub fn new() -> Self {
        Self { seq: AtomicU64::new(0), topics: Mutex::new(HashMap::new()), ring_cap: 256, chan_cap: 256 }
    }

    fn with_topic<R>(&self, topic: &str, f: impl FnOnce(&mut Topic) -> R) -> R {
        let mut topics = self.topics.lock_safe();
        let t = topics.entry(topic.to_string()).or_insert_with(|| Topic {
            tx: broadcast::channel(self.chan_cap).0,
            ring: VecDeque::new(),
        });
        f(t)
    }

    /// Publish `name`/`data` on `topic`. Appends to the ring and fans out to live
    /// subscribers (a send with no subscribers is fine). Returns the event.
    pub fn publish(&self, topic: &str, name: &str, data: &str) -> Event {
        let seq = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
        let ev = Event { seq, topic: topic.to_string(), name: name.to_string(), data: data.to_string() };
        let ring_cap = self.ring_cap;
        self.with_topic(topic, |t| {
            t.ring.push_back(ev.clone());
            while t.ring.len() > ring_cap {
                t.ring.pop_front();
            }
            let _ = t.tx.send(ev.clone());
        });
        ev
    }

    /// Subscribe to `topic`: returns the retained events with `seq > after` (for
    /// replay / `Last-Event-ID`) plus a live receiver for everything after.
    pub fn subscribe(&self, topic: &str, after: u64) -> (Vec<Event>, broadcast::Receiver<Event>) {
        self.with_topic(topic, |t| {
            let replay: Vec<Event> = t.ring.iter().filter(|e| e.seq > after).cloned().collect();
            (replay, t.tx.subscribe())
        })
    }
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
        // A fresh subscriber from seq 0 replays both retained events.
        let (replay, _rx) = bus.subscribe("rooms/1", 0);
        assert_eq!(replay.len(), 2);
        assert_eq!(replay[0].name, "onEnter");
        // Replay honors the cursor.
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

    #[tokio::test]
    async fn live_subscriber_receives_published_event() {
        let bus = EventBus::new();
        let (_replay, mut rx) = bus.subscribe("rooms/1", 0);
        bus.publish("rooms/1", "say", "hello");
        let ev = rx.recv().await.unwrap();
        assert_eq!(ev.name, "say");
        assert_eq!(ev.data, "hello");
    }
}
