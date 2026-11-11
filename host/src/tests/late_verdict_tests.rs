//! ADR-0158 D7/D8: one comparator and one combined verdict decide what a late delivery may do with a topic's
//! events, for the republish of a worker's run and for the drain gate alike.
//!
//! This module is not declared in `tests.rs` yet: it names `replay_floor::withheld_by_floor`,
//! `replay_floor::LateVerdict` and `WasmtimeExecutor::late_verdicts`, which do not exist, and a declared
//! module that cannot compile would hide the red of every other test. The implementer adds
//! `pub(crate) mod late_verdict_tests;` to `tests.rs` with the functions.

use std::sync::Arc;

use crate::replay_floor::{withheld_by_floor, LateVerdict};
use crate::store::{MemStore, Store};

/// An unreadable floor withholds, no governing mark never does, and a mark at or above the dating withholds.
/// Kills: a comparator that fails open on a failed read, or compares `>` where the rule is `>=`.
#[test]
fn withheld_by_floor_fails_closed_and_compares_at_or_above() {
    assert!(withheld_by_floor(Err(()), 5), "a floor that cannot be read withholds");
    assert!(!withheld_by_floor(Ok(None), 5), "no governing mark never withholds");
    assert!(withheld_by_floor(Ok(Some(5)), 5), "a mark equal to the dating withholds");
    assert!(withheld_by_floor(Ok(Some(9)), 5), "a mark above the dating withholds");
    assert!(!withheld_by_floor(Ok(Some(4)), 5), "a mark below the dating does not");
    assert!(withheld_by_floor(Ok(Some(0)), 0), "dated at zero, even a mark of zero withholds");
}

fn mark(store: &MemStore, bus: &crate::events::EventBus, topic: &str) {
    let m = bus.replay_mark().expect("an in-process bus has a mark");
    let mut attrs = store.get_attrs(topic).unwrap();
    crate::replay_floor::stamp(&mut attrs, &m);
    store.put_attrs(topic, &attrs).unwrap();
}

/// A topic both deleted since the run's spawn and marked at or above its dating is `Deleted`: the deletion
/// term answers first, so the republish sends it no gap. A marked topic is `Withheld`, an unmarked one `Deliver`.
/// Kills: a floor term that answers before the deletion term (a deleted topic is told of a gap).
#[test]
fn late_verdicts_puts_the_deletion_term_first() {
    let store = Arc::new(MemStore::new());
    let exec = crate::wasm_exec::WasmtimeExecutor::new(store.clone()).expect("executor");
    let bus = exec.event_bus();
    bus.publish("lv/noise", "n", "{}");
    let (spawn_mark, s0) = (bus.deletion_mark(), bus.dispatch_mark());
    bus.publish_delete("lv/del", "onDelete", "{}", Arc::new(crate::policy::PreDeleteRead::from_atoms(vec![])));
    mark(&store, &bus, "lv/del");
    mark(&store, &bus, "lv/marked");
    let topics: Vec<String> = ["lv/del", "lv/marked", "lv/ok"].iter().map(|t| t.to_string()).collect();
    let v = exec.late_verdicts(&topics, spawn_mark, s0);
    assert!(matches!(v["lv/del"], LateVerdict::Deleted), "a topic deleted since the spawn is Deleted whatever its floor says");
    assert!(matches!(v["lv/marked"], LateVerdict::Withheld), "control: a topic marked at or above the dating is Withheld");
    assert!(matches!(v["lv/ok"], LateVerdict::Deliver), "control: an unmarked topic is delivered");
}

/// A run dated at zero (a failed reservation) withholds every marked topic and keeps unmarked ones.
/// Kills: a fail-open dating.
#[test]
fn a_run_dated_at_zero_withholds_every_marked_topic() {
    let store = Arc::new(MemStore::new());
    let exec = crate::wasm_exec::WasmtimeExecutor::new(store.clone()).expect("executor");
    let bus = exec.event_bus();
    bus.publish("lz/noise", "n", "{}");
    mark(&store, &bus, "lz/marked");
    let topics: Vec<String> = ["lz/marked", "lz/ok"].iter().map(|t| t.to_string()).collect();
    let v = exec.late_verdicts(&topics, bus.deletion_mark(), 0);
    assert!(matches!(v["lz/marked"], LateVerdict::Withheld), "a marked topic is withheld at a dating of zero");
    assert!(matches!(v["lz/ok"], LateVerdict::Deliver), "control: an unmarked topic is delivered");
}
