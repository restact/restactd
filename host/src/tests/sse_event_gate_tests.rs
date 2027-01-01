//! An open event stream's per-event read gate reads the store, so it runs on the blocking pool under a read
//! permit and a stream waits for that permit instead of being refused (ADR-0175 decision 2).

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use futures_util::StreamExt;
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::policy::{PreDeleteRead, ReadAtom};
use crate::read_limiter::ReadLimiter;
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::read_limiter_tests::built;
use crate::wasm_exec::registrant_principal;

pub(crate) const SECRET: &[u8] = b"read-limiter-secret";
const WAIT: Duration = Duration::from_millis(50);
/// How long an event that must not arrive is waited for.
const ABSENT: Duration = Duration::from_millis(300);
pub(crate) const ARRIVES: Duration = Duration::from_secs(5);

pub(crate) fn mint(sub: &str) -> String {
    crate::auth::mint_hs256(&serde_json::json!({"sub": sub, "exp": 9_999_999_999u64}), SECRET)
}

/// The body of an open event stream, read frame by frame; a read that times out loses nothing.
pub(crate) struct Frames {
    pub(crate) body: std::pin::Pin<Box<dyn futures_util::Stream<Item = Result<axum::body::Bytes, axum::Error>> + Send>>,
    pub(crate) seen: String,
}

impl Frames {
    /// Whether a frame naming `event` arrives within `within`.
    async fn gets(&mut self, event: &str, within: Duration) -> bool {
        let needle = format!("event: {event}");
        let deadline = tokio::time::Instant::now() + within;
        loop {
            if self.seen.contains(&needle) {
                return true;
            }
            match tokio::time::timeout_at(deadline, self.body.next()).await {
                Ok(Some(Ok(b))) => self.seen.push_str(&String::from_utf8_lossy(&b)),
                _ => return false,
            }
        }
    }
}

pub(crate) async fn open(st: &Arc<AppState>, uri: &str, who: Option<&str>, last_event_id: Option<u64>) -> Frames {
    let mut b = Request::builder()
        .method("GET")
        .uri(uri)
        .header(header::HOST, "localhost")
        .header(header::ACCEPT, "text/event-stream");
    if let Some(w) = who {
        b = b.header(header::AUTHORIZATION, format!("Bearer {}", mint(w)));
    }
    if let Some(id) = last_event_id {
        b = b.header("last-event-id", id.to_string());
    }
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(b.body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "the stream must open");
    Frames { body: Box::pin(resp.into_body().into_data_stream()), seen: String::new() }
}

async fn until_free(st: &Arc<AppState>, node: usize) {
    for _ in 0..500 {
        if st.read_limiter.available().0 == node {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the subscribe's permit was never returned: {:?}", st.read_limiter.available());
}

async fn put_json(st: &Arc<AppState>, uri: &str, who: &str, body: &'static str) {
    let req = Request::builder()
        .method("PUT")
        .uri(uri)
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, format!("Bearer {}", mint(who)))
        .body(Body::from(body))
        .unwrap();
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.unwrap();
    assert!(resp.status().is_success(), "PUT {uri}: {}", resp.status());
}

async fn delete_obj(st: &Arc<AppState>, uri: &str, who: &str) {
    let req = Request::builder()
        .method("DELETE")
        .uri(uri)
        .header(header::HOST, "localhost")
        .header(header::AUTHORIZATION, format!("Bearer {}", mint(who)))
        .body(Body::empty())
        .unwrap();
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.unwrap();
    assert!(resp.status().is_success(), "DELETE {uri}: {}", resp.status());
}

/// The gate's store reads for `path` since `record_reads`, with whether each ran on the test's thread.
fn gate_reads(store: &FaultStore, path: &str) -> Vec<bool> {
    let rt = std::thread::current().id();
    store
        .recorded_reads()
        .iter()
        .filter(|(op, p, _)| *op == "get_attrs" && p == path)
        .map(|(_, _, t)| *t == rt)
        .collect()
}

fn assert_off_runtime(reads: &[bool], what: &str) {
    assert!(!reads.is_empty(), "{what}: the event's gate read was not recorded");
    assert!(
        reads.iter().all(|on_rt| !on_rt),
        "{what}: {} of {} gate reads ran on the runtime thread",
        reads.iter().filter(|r| **r).count(),
        reads.len()
    );
}

fn public_doc() -> std::collections::BTreeMap<String, serde_json::Value> {
    [("k".to_string(), "v".into()), ("$policy".to_string(), r#"{"read":["public"]}"#.into())].into()
}

// ---- thread placement --------------------------------------------------------------------------

/// A live event's gate read parks its thread on PostgreSQL, so it must not run on a runtime worker.
async fn e1_the_object_topic_live_gate_reads_off_the_runtime_thread() {
    let (st, store) = built(false, 64, None, WAIT);
    let mut f = open(&st, "/act/doc", None, None).await;
    store.record_reads();
    st.event_bus.publish("doc", "ping", "{}");
    assert!(f.gets("ping", ARRIVES).await, "the event was not delivered");
    assert_off_runtime(&gate_reads(&store, "doc"), "object topic");
}

async fn e2_the_subtree_live_gate_reads_off_the_runtime_thread() {
    let (st, store) = built(false, 64, None, WAIT);
    st.exec.object_put("doc/child", &registrant_principal("alice"), public_doc(), None).expect("seed descendant");
    let mut f = open(&st, "/act/doc?scope=subtree", None, None).await;
    store.record_reads();
    st.event_bus.publish("doc/child", "ping", "{}");
    assert!(f.gets("ping", ARRIVES).await, "the descendant's event was not delivered");
    assert_off_runtime(&gate_reads(&store, "doc/child"), "subtree");
}

// ---- the permit --------------------------------------------------------------------------------

/// A full limiter delays the event; it neither drops nor refuses it, and the stream keeps no permit between events.
async fn e3_a_full_limiter_delays_an_event_instead_of_dropping_it() {
    let (st, _store) = built(false, 1, None, WAIT);
    let mut f = open(&st, "/act/doc", None, None).await;
    until_free(&st, 1).await;
    let held = st.read_limiter.acquire(false, "").await.expect("the test's own permit");
    st.event_bus.publish("doc", "ping", "{}");
    assert!(!f.gets("ping", ABSENT).await, "the event was gated without a read permit");
    assert!(
        !f.seen.contains("event: gap"),
        "a full limiter must delay the event, not turn it into a gap: {:?}",
        f.seen
    );
    drop(held);
    assert!(f.gets("ping", ARRIVES).await, "the event was dropped instead of waiting for the permit");
    until_free(&st, 1).await;
}

async fn e4_a_full_limiter_delays_a_subtree_event_instead_of_dropping_it() {
    let (st, _store) = built(false, 1, None, WAIT);
    st.exec.object_put("doc/child", &registrant_principal("alice"), public_doc(), None).expect("seed descendant");
    let mut f = open(&st, "/act/doc?scope=subtree", None, None).await;
    until_free(&st, 1).await;
    let held = st.read_limiter.acquire(false, "").await.expect("the test's own permit");
    st.event_bus.publish("doc/child", "ping", "{}");
    assert!(!f.gets("ping", ABSENT).await, "the event was gated without a read permit");
    drop(held);
    assert!(f.gets("ping", ARRIVES).await, "the event was dropped instead of waiting for the permit");
    until_free(&st, 1).await;
}

/// The anonymous share applies to an anonymous stream's events too: the share is held by someone else, so the event waits.
async fn e5_a_full_anonymous_share_delays_an_anonymous_streams_event() {
    let (st, _store) = built(true, 4, Some(1), WAIT);
    let mut f = open(&st, "/act/doc", None, None).await;
    until_free(&st, 4).await;
    let Ok(share) = st.read_limiter.acquire(true, "").await else { panic!("the share's one slot") };
    st.event_bus.publish("doc", "ping", "{}");
    assert!(!f.gets("ping", ABSENT).await, "an anonymous event was gated without a share slot");
    drop(share);
    assert!(f.gets("ping", ARRIVES).await, "the anonymous event was dropped instead of waiting for its share slot");
}

/// The share does not hold an authenticated stream back.
async fn e6_a_full_anonymous_share_does_not_delay_an_authenticated_streams_event() {
    let (st, store) = built(true, 4, Some(1), WAIT);
    let mut f = open(&st, "/act/doc", Some("alice"), None).await;
    until_free(&st, 4).await;
    let Ok(_share) = st.read_limiter.acquire(true, "").await else { panic!("the share's one slot") };
    store.record_reads();
    st.event_bus.publish("doc", "ping", "{}");
    assert!(f.gets("ping", ARRIVES).await, "an authenticated event waited on the anonymous share");
    assert!(!gate_reads(&store, "doc").is_empty(), "the event's gate read was not recorded");
}

// ---- no hop for a gate that reads nothing ------------------------------------------------------

/// An `onDelete` is decided from the read set it carries: no store read, no permit.
async fn e7_a_live_ondelete_reads_nothing_and_takes_no_permit() {
    let (st, store) = built(false, 1, None, WAIT);
    let mut f = open(&st, "/act/doc", None, None).await;
    until_free(&st, 1).await;
    let _held = st.read_limiter.acquire(false, "").await.expect("the test's own permit");
    store.record_reads();
    st.event_bus.publish_delete("doc", "onDelete", "{}", Arc::new(PreDeleteRead::from_atoms(vec![ReadAtom::Everyone])));
    assert!(f.gets("onDelete", ARRIVES).await, "the onDelete waited for a permit it needs not take");
    assert!(gate_reads(&store, "doc").is_empty(), "an onDelete read the store: {:?}", store.recorded_reads());
}

/// The replay is cut to the object's current incarnation, so it holds no `onDelete` for the re-gate to decide:
/// a replay with one costs the open no more store reads than one with any other event.
async fn e8_a_replayed_ondelete_adds_no_store_read() {
    async fn open_reads(with_delete: bool) -> usize {
        let (st, store) = built(false, 1, None, WAIT);
        st.event_bus.publish("doc", "before", "{}");
        if with_delete {
            st.event_bus.publish_delete(
                "doc",
                "onDelete",
                "{}",
                Arc::new(PreDeleteRead::from_atoms(vec![ReadAtom::Everyone])),
            );
        } else {
            st.event_bus.publish("doc", "other", "{}");
        }
        st.event_bus.publish("doc", "after", "{}");
        store.record_reads();
        let _f = open(&st, "/act/doc", None, Some(0)).await;
        store.recorded_reads().len()
    }
    assert_eq!(open_reads(true).await, open_reads(false).await, "a replayed onDelete read the store");
}

/// A host topic has no backing object: its events are delivered with no read and no permit.
async fn e9_a_host_topic_event_reads_nothing_and_takes_no_permit() {
    let (st, store) = built(true, 1, None, WAIT);
    let mut f = open(&st, "/act/@host/probe", Some("alice"), None).await;
    until_free(&st, 1).await;
    let _held = st.read_limiter.acquire(false, "").await.expect("the test's own permit");
    store.record_reads();
    st.event_bus.publish("@host/probe", "hostping", "{}");
    assert!(f.gets("hostping", ARRIVES).await, "a host-topic event waited for a permit it needs not take");
    assert!(store.recorded_reads().is_empty(), "a host-topic event read the store: {:?}", store.recorded_reads());
}

// ---- the live-delivery floor ---------------------------------------------------------------------

/// An event waiting for its permit across a delete and a re-create is judged against the re-created object by
/// the gate's read; the deletion floor, raised before the delete removed anything, still withholds it.
/// `mk_state` gives the `AppState` a bus of its own, so the delete's boundary is published on it here, as the
/// shared bus of a real host records it before the store delete.
async fn rv1_a_subtree_event_waiting_across_a_delete_and_recreate_is_withheld() {
    let (st, _store) = built(true, 1, None, WAIT);
    put_json(&st, "/act/doc/secret", "alice", r#"{"k":"v","$policy":{"read":["owner"]}}"#).await;
    let mut f = open(&st, "/act/doc?scope=subtree", Some("bob"), None).await;
    until_free(&st, 1).await;
    let held = st.read_limiter.acquire(false, "").await.expect("the test's own permit");
    st.event_bus.publish("doc/secret", "secret", "{}");
    assert!(!f.gets("secret", ABSENT).await, "setup: the event must wait for the permit");
    st.event_bus.publish_delete(
        "doc/secret",
        "onDelete",
        "{}",
        Arc::new(PreDeleteRead::from_atoms(vec![ReadAtom::Sub("alice".into())])),
    );
    delete_obj(&st, "/act/doc/secret", "alice").await;
    put_json(&st, "/act/doc/secret", "alice", r#"{"k":"public","$policy":{"read":["public"]}}"#).await;
    drop(held);
    st.event_bus.publish("doc/secret", "later", "{}");
    assert!(
        f.gets("later", ARRIVES).await,
        "control: a later event on the re-created object reaches bob: {:?}",
        f.seen
    );
    assert!(!f.seen.contains("event: secret"), "the deleted incarnation's event reached bob: {:?}", f.seen);
}

async fn rv2_an_object_topic_event_waiting_across_a_delete_and_recreate_is_withheld() {
    let (st, _store) = built(true, 1, None, WAIT);
    put_json(&st, "/act/sec", "alice", r#"{"k":"v","$policy":{"read":["public"]}}"#).await;
    let mut f = open(&st, "/act/sec", Some("bob"), None).await;
    until_free(&st, 1).await;
    put_json(&st, "/act/sec", "alice", r#"{"k":"v2","$policy":{"read":["owner"]}}"#).await;
    let held = st.read_limiter.acquire(false, "").await.expect("the test's own permit");
    st.event_bus.publish("sec", "secret", "{}");
    assert!(!f.gets("secret", ABSENT).await, "setup: the event must wait for the permit");
    st.event_bus.publish_delete(
        "sec",
        "onDelete",
        "{}",
        Arc::new(PreDeleteRead::from_atoms(vec![ReadAtom::Sub("alice".into())])),
    );
    delete_obj(&st, "/act/sec", "alice").await;
    put_json(&st, "/act/sec", "alice", r#"{"k":"public","$policy":{"read":["public"]}}"#).await;
    drop(held);
    st.event_bus.publish("sec", "later", "{}");
    assert!(
        f.gets("later", ARRIVES).await,
        "control: a later event on the re-created object reaches bob: {:?}",
        f.seen
    );
    assert!(!f.seen.contains("event: secret"), "the deleted incarnation's event reached bob: {:?}", f.seen);
}

// ---- a failed read task --------------------------------------------------------------------------

/// A gate read that dies withholds its event and tells the stream it missed one; the next event is gated normally.
async fn f1_a_gate_read_task_that_panics_withholds_the_event_and_sends_a_gap() {
    let (st, store) = built(false, 64, None, WAIT);
    let mut f = open(&st, "/act/doc", None, None).await;
    store.panic_next_get_attrs("doc");
    st.event_bus.publish("doc", "lost", "{}");
    assert!(f.gets("gap", ARRIVES).await, "the stream was not told of the withheld event: {:?}", f.seen);
    assert!(!f.seen.contains("event: lost"), "an event whose gate read died was delivered: {:?}", f.seen);
    st.event_bus.publish("doc", "next", "{}");
    assert!(f.gets("next", ARRIVES).await, "the stream did not carry on after the failed read");
    until_free(&st, 64).await;
}

// ---- the stream's lifetime -----------------------------------------------------------------------

/// The stream's lifetime bound ends it while an event waits for its permit, and the waiter leaves the queue.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn t1_the_lifetime_bound_ends_a_stream_waiting_for_a_permit() {
    let (st, _store) = built(false, 1, None, WAIT);
    let mut f = open(&st, "/act/doc", None, None).await;
    until_free(&st, 1).await;
    let held = st.read_limiter.acquire(false, "").await.expect("the test's own permit");
    st.event_bus.publish("doc", "ping", "{}");
    assert!(!f.gets("ping", ABSENT).await, "setup: the event must wait for the permit");
    // The default lifetime is an hour of the paused clock, which advances once every task is idle.
    assert!(!f.gets("ping", Duration::from_secs(4000)).await, "the event was gated without a permit");
    assert!(f.body.next().await.is_none(), "the stream outlived its lifetime while waiting for a permit");
    drop(f);
    drop(held);
    assert_eq!(st.read_limiter.available().0, 1, "a dropped stream's waiter took the permit");
}

// ---- revocation --------------------------------------------------------------------------------

/// A reader revoked after the stream opened stops receiving its events, through the offloaded gate.
async fn e10_a_revoked_reader_gets_no_further_events() {
    let (st, store) = built(true, 64, None, WAIT);
    put_json(&st, "/act/rev", "alice", r#"{"k":"v","$policy":{"read":["public"]}}"#).await;
    let mut f = open(&st, "/act/rev", Some("bob"), None).await;
    st.event_bus.publish("rev", "before", "{}");
    assert!(f.gets("before", ARRIVES).await, "the reader gets events while it may read");
    put_json(&st, "/act/rev", "alice", r#"{"k":"v2","$policy":{"read":["owner"]}}"#).await;
    store.record_reads();
    st.event_bus.publish("rev", "after", "{}");
    assert!(!f.gets("after", Duration::from_secs(1)).await, "an event reached a revoked reader");
    assert!(!gate_reads(&store, "rev").is_empty(), "the gate did not re-read the object's policy for the event");
}

// ---- the waiting acquire -----------------------------------------------------------------------

/// A stream's acquire has no timeout: it outlasts the request wait, and a dropped waiter leaves the queue.
async fn w1_acquire_waiting_outlasts_the_request_wait_and_is_never_refused() {
    let limiter = Arc::new(ReadLimiter::new(Some(1), None, WAIT));
    let held = limiter.acquire(false, "").await.unwrap_or_else(|_| panic!("first permit"));
    let l = limiter.clone();
    let waiter = tokio::spawn(async move { l.acquire_waiting(false).await });
    tokio::time::sleep(WAIT * 6).await;
    assert!(!waiter.is_finished(), "the waiting acquire gave up with the request wait");
    drop(held);
    let t = Instant::now();
    let permit = tokio::time::timeout(ARRIVES, waiter).await.expect("the freed permit was not taken").expect("waiter");
    assert!(t.elapsed() < ARRIVES);
    assert_eq!(limiter.available().0, 0, "the waiter holds the permit");
    drop(permit);
    assert_eq!(limiter.available().0, 1);
}

async fn w2_an_anonymous_waiting_acquire_waits_for_the_share_and_a_dropped_one_leaves_the_queue() {
    let limiter = Arc::new(ReadLimiter::new(Some(4), Some(1), WAIT));
    let slot = limiter.acquire(true, "").await.unwrap_or_else(|_| panic!("the share's slot"));
    let l = limiter.clone();
    let waiter = tokio::spawn(async move { l.acquire_waiting(true).await });
    tokio::time::sleep(WAIT * 4).await;
    assert!(!waiter.is_finished(), "an anonymous stream was refused instead of waiting for the share");
    waiter.abort();
    let _ = waiter.await;
    drop(slot);
    assert_eq!(limiter.available(), (4, 1), "the dropped waiter held a slot or a permit");
}

/// A waiter that holds the share slot while it queues for the node permit returns the slot when dropped.
async fn w3_a_dropped_waiter_holding_the_share_slot_returns_it() {
    let limiter = Arc::new(ReadLimiter::new(Some(1), Some(1), WAIT));
    let node = limiter.acquire(false, "").await.unwrap_or_else(|_| panic!("the node permit"));
    let l = limiter.clone();
    let waiter = tokio::spawn(async move { l.acquire_waiting(true).await });
    tokio::time::sleep(WAIT * 4).await;
    assert!(!waiter.is_finished());
    assert_eq!(limiter.available(), (0, 0), "the waiter does not hold the share slot while it queues");
    waiter.abort();
    let _ = waiter.await;
    assert_eq!(limiter.available(), (0, 1), "the dropped waiter kept the share slot");
    drop(node);
    assert_eq!(limiter.available(), (1, 1));
}

#[test]
fn e1_to_e6_sse_live_gate_and_limiter_delay_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        e1_the_object_topic_live_gate_reads_off_the_runtime_thread,
        e2_the_subtree_live_gate_reads_off_the_runtime_thread,
        e3_a_full_limiter_delays_an_event_instead_of_dropping_it,
        e4_a_full_limiter_delays_a_subtree_event_instead_of_dropping_it,
        e5_a_full_anonymous_share_delays_an_anonymous_streams_event,
        e6_a_full_anonymous_share_does_not_delay_an_authenticated_streams_event,
    );
}

#[test]
fn e7_to_e10_rv_and_f1_sse_delete_recreate_panic_and_revoke_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        e7_a_live_ondelete_reads_nothing_and_takes_no_permit,
        e8_a_replayed_ondelete_adds_no_store_read,
        e9_a_host_topic_event_reads_nothing_and_takes_no_permit,
        rv1_a_subtree_event_waiting_across_a_delete_and_recreate_is_withheld,
        rv2_an_object_topic_event_waiting_across_a_delete_and_recreate_is_withheld,
        f1_a_gate_read_task_that_panics_withholds_the_event_and_sends_a_gap,
        e10_a_revoked_reader_gets_no_further_events,
    );
}

#[test]
fn w1_to_w3_waiting_acquire_and_dropped_waiter_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        w1_acquire_waiting_outlasts_the_request_wait_and_is_never_refused,
        w2_an_anonymous_waiting_acquire_waits_for_the_share_and_a_dropped_one_leaves_the_queue,
        w3_a_dropped_waiter_holding_the_share_slot_returns_it,
    );
}
