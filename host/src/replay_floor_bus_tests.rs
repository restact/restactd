//! ADR-0158 D2: the event bus names its sequence space with an epoch and reports the pair
//! `(epoch, high-water)` the authorization mark is taken from. These tests name the accessor the
//! implementation adds, `EventBus::replay_mark() -> Option<(String, u64)>` (`None` in capture mode),
//! so they fail to compile until it exists.

use std::sync::Arc;

use crate::events::EventBus;
use crate::store::{MemStore, Store};

#[test]
fn two_buses_have_different_epochs_and_the_mark_tracks_the_counter() {
    let (a, b) = (EventBus::new(), EventBus::new());
    let (ea, sa) = a.replay_mark().expect("an in-process bus has a mark");
    let (eb, _) = b.replay_mark().expect("an in-process bus has a mark");
    assert_ne!(ea, eb, "each non-durable bus mints its own epoch");
    assert_eq!(sa, 0, "nothing allocated yet");
    a.publish("t/x", "e", "{}");
    let last = a.publish("t/x", "e", "{}").seq;
    assert_eq!(a.replay_mark(), Some((ea, last)), "the high-water is the largest seq allocated");
}

#[test]
fn a_capture_mode_bus_has_no_mark() {
    let bus = EventBus::new();
    bus.start_capture();
    assert_eq!(bus.replay_mark(), None, "a worker's bus never records a mark");
}

#[test]
fn a_durable_bus_resumes_its_epoch_and_counter_and_a_missing_log_mints_a_new_epoch() {
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let first = EventBus::with_store(store.clone());
    let (epoch, _) = first.replay_mark().expect("mark");
    first.publish("t/x", "e", "{}");
    let last = first.publish("t/x", "e", "{}").seq;
    drop(first);
    let second = EventBus::with_store(store.clone());
    assert_eq!(second.replay_mark(), Some((epoch.clone(), last)), "a restart over the same log keeps the epoch and the counter");
    let fresh = EventBus::with_store(Arc::new(MemStore::new()));
    let (other, seq) = fresh.replay_mark().expect("mark");
    assert_ne!(other, epoch, "a store without the record mints a new epoch");
    assert_eq!(seq, 0);
}
