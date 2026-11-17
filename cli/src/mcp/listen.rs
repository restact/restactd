//! `subscriptions/listen` (2026-07-28): the slots for live listen streams and the
//! `tools/list_changed` fan-out to them (restact#268).
//!
//! A 2026-07-28 request is stateless, so the bridge cannot push `tools/list_changed` on the
//! connection: the notification is only delivered on a stream the client opened with
//! `subscriptions/listen`. A deploy, rollback or delete bumps a generation counter
//! ([`Listeners::notify_tools_list_changed`], synchronous, never touches a stream) and each
//! `listen` task wakes and writes to its own stream. A stream that is closed, failed or
//! stalled for [`SEND_TIMEOUT`] ends and frees its slot, so a client that stops reading can
//! delay nobody's tool call. A 2025-11-25 session keeps `Peer::notify_tool_list_changed`.
//!
//! The state is shared (an `Arc`) by every `BridgeServer` of one bridge process. Over stdio
//! there is one server; over Streamable HTTP a 2026-07-28 request is served by a fresh server
//! each time, so the change made by one request must reach the stream another request holds
//! open. The notification carries no data, so sharing it across callers discloses only the
//! timing of a tool-list change, which discovery already exposes; each client re-lists under
//! its own bearer.
//!
//! The [`MAX_LISTENERS`] slots are one pool for the whole process, across all callers.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use rmcp::model::SubscriptionFilter;
use tokio::sync::watch;

/// Most listen streams a bridge holds at once; one over this is granted nothing.
pub const MAX_LISTENERS: usize = 256;

/// How long one notification may take to be written to a stream before the stream is dropped.
pub const SEND_TIMEOUT: Duration = Duration::from_secs(5);

/// The open-stream count and the tool-list generation counter.
#[derive(Debug)]
pub struct Listeners {
    slots: AtomicUsize,
    generation: watch::Sender<u64>,
    last_limited_wake: std::sync::Mutex<Option<std::time::Instant>>,
    wake_window: Duration,
}

impl Default for Listeners {
    fn default() -> Self {
        Self {
            slots: AtomicUsize::new(0),
            generation: watch::channel(0).0,
            last_limited_wake: std::sync::Mutex::new(None),
            wake_window: Duration::from_secs(1),
        }
    }
}

/// One stream's slot. Dropping it frees the slot.
pub struct Slot {
    listeners: Arc<Listeners>,
    seen: watch::Receiver<u64>,
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.listeners.slots.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Slot {
    /// Wait until the tool list changes after this slot was taken (or the last wait).
    /// `false` when the listen state is gone.
    pub async fn changed(&mut self) -> bool {
        self.seen.changed().await.is_ok()
    }
}

impl Listeners {
    /// Whether every slot is taken.
    pub fn is_full(&self) -> bool {
        self.slots.load(Ordering::Acquire) >= MAX_LISTENERS
    }

    /// Take a slot; `None` when `MAX_LISTENERS` streams are already open. A change made before
    /// this call is not delivered to the new stream.
    pub fn acquire(self: &Arc<Self>) -> Option<Slot> {
        let taken = self
            .slots
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < MAX_LISTENERS).then_some(n + 1)
            })
            .is_ok();
        if !taken {
            return None;
        }
        let seen = self.generation.subscribe();
        Some(Slot {
            listeners: Arc::clone(self),
            seen,
        })
    }

    /// Record that the tool list changed; every open stream's task wakes and writes its own
    /// notification. Never awaits, so a stalled stream cannot slow the caller.
    pub fn notify_tools_list_changed(&self) {
        self.generation.send_modify(|g| *g = g.wrapping_add(1));
    }

    /// A pool whose limited wake allows one per `window`, so a test never depends on real timing.
    #[cfg(test)]
    pub fn with_wake_window(window: Duration) -> Listeners {
        Listeners {
            wake_window: window,
            ..Listeners::default()
        }
    }

    /// `notify_tools_list_changed` at most once a second per pool, for a trigger a caller can
    /// fire at will (a call naming a stale tool). `true` when this call woke the streams.
    pub fn notify_tools_list_changed_limited(&self) -> bool {
        let mut last = self.last_limited_wake.lock().unwrap_or_else(|e| e.into_inner());
        let now = std::time::Instant::now();
        if last.is_some_and(|t| now.duration_since(t) < self.wake_window) {
            return false;
        }
        *last = Some(now);
        drop(last);
        self.notify_tools_list_changed();
        true
    }
}

/// What the bridge grants on `subscriptions/listen`: `tools/list_changed` only. The bridge
/// has no prompts, never changes its resource list on its own and does not implement
/// per-resource updates, so the accepted filter is the request intersected with this.
pub fn supported_filter() -> SubscriptionFilter {
    let mut filter = SubscriptionFilter::new();
    filter.tools_list_changed = Some(true);
    filter
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notify_is_synchronous_and_needs_no_stream() {
        // `notify_tools_list_changed` is a plain fn: it cannot await a stream. Open streams are
        // only counted, and a change with all slots taken still returns at once.
        let listeners = Arc::new(Listeners::default());
        let slots: Vec<_> = (0..MAX_LISTENERS).filter_map(|_| listeners.acquire()).collect();
        assert_eq!(slots.len(), MAX_LISTENERS);
        listeners.notify_tools_list_changed();
    }

    #[tokio::test]
    async fn an_open_stream_wakes_on_a_change_and_a_late_joiner_does_not() {
        let listeners = Arc::new(Listeners::default());
        let mut early = listeners.acquire().expect("slot");
        listeners.notify_tools_list_changed();
        let mut late = listeners.acquire().expect("slot");
        assert!(early.changed().await);
        let stale = tokio::time::timeout(Duration::from_millis(50), late.changed()).await;
        assert!(stale.is_err(), "a change before subscribing must not be delivered");
        listeners.notify_tools_list_changed();
        assert!(late.changed().await);
    }

    #[test]
    fn capacity_is_enforced_and_a_dropped_slot_is_reusable() {
        let listeners = Arc::new(Listeners::default());
        let mut slots: Vec<_> = (0..MAX_LISTENERS).filter_map(|_| listeners.acquire()).collect();
        assert!(listeners.is_full());
        assert!(listeners.acquire().is_none());
        slots.pop();
        assert!(!listeners.is_full());
        assert!(listeners.acquire().is_some());
    }
}
