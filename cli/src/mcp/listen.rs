//! `subscriptions/listen` (2026-07-28): the registry of live listen streams and the
//! `tools/list_changed` fan-out over them (restact#268).
//!
//! A 2026-07-28 request is stateless, so the bridge cannot push `tools/list_changed` on the
//! connection: the notification is only delivered on a stream the client opened with
//! `subscriptions/listen`. A deploy, rollback or delete therefore notifies every live listen
//! sink; a 2025-11-25 session keeps `Peer::notify_tool_list_changed`.
//!
//! The registry is shared (an `Arc`) by every `BridgeServer` of one bridge process. Over stdio
//! there is one server; over Streamable HTTP a 2026-07-28 request is served by a fresh server
//! each time, so the change made by one request must reach the stream another request holds
//! open. The notification carries no data and every client re-lists under its own bearer, so
//! sharing it across callers discloses nothing.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use rmcp::model::{ServerNotification, SubscriptionFilter, ToolListChangedNotification};
use rmcp::service::SubscriptionSink;

/// Most listen streams a bridge holds at once; one over this is refused rather than queued.
pub const MAX_LISTENERS: usize = 256;

/// The live listen sinks, keyed by a bridge-local counter (HTTP requests may reuse JSON-RPC ids).
#[derive(Debug, Default)]
pub struct Listeners {
    next: AtomicU64,
    sinks: Mutex<HashMap<u64, SubscriptionSink>>,
}

/// Removes its sink from the registry when dropped, so a cancelled or abandoned stream
/// cannot leave an entry behind.
pub struct Registration {
    key: u64,
    listeners: Arc<Listeners>,
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.listeners.lock().remove(&self.key);
    }
}

impl Listeners {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<u64, SubscriptionSink>> {
        self.sinks.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Register a stream's sink; `None` when `MAX_LISTENERS` streams are already open.
    pub fn register(self: &Arc<Self>, sink: SubscriptionSink) -> Option<Registration> {
        let mut sinks = self.lock();
        if sinks.len() >= MAX_LISTENERS {
            return None;
        }
        let key = self.next.fetch_add(1, Ordering::Relaxed);
        sinks.insert(key, sink);
        Some(Registration {
            key,
            listeners: Arc::clone(self),
        })
    }

    /// Send `notifications/tools/list_changed`, tagged with its subscription id, to every
    /// live stream that asked for it. A closed stream is dropped from the registry.
    pub async fn notify_tools_list_changed(&self) {
        let sinks: Vec<(u64, SubscriptionSink)> =
            self.lock().iter().map(|(k, s)| (*k, s.clone())).collect();
        for (key, sink) in sinks {
            let sent = sink
                .send(ServerNotification::ToolListChangedNotification(
                    ToolListChangedNotification::default(),
                ))
                .await;
            if let Err(rmcp::service::SubscriptionSendError::SubscriptionClosed) = sent {
                self.lock().remove(&key);
            }
        }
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
