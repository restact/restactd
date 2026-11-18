//! A lag gap tells a stream it fell behind and never how far (ADR-0169). The bus's lag count includes events
//! the stream would have withheld: after a subscriber was narrowed out of a topic, or descendants it cannot
//! read. A subscriber that stops reading must learn nothing about their number.
//!
//! The fixture's bus is a small one of its own (the window is 256 KiB), built apart from the executor's, so
//! the window can be overrun by a handful of events. A bus is warmed with a few events first, so every
//! published seq is above any authorization mark the executor's own bus stamped.

use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

use crate::events::EventBus;
use crate::tests::grants_tests::backends;
use crate::tests::live_floor_tests::{frames, gap_frames, Live};
use crate::tests::replay_floor_tests::{policy, Fx};

const KIB: usize = 1024;

fn fixture(store: Arc<dyn crate::store::Store>) -> Fx {
    let exec = crate::wasm_exec::WasmtimeExecutor::new(store.clone()).expect("executor");
    Fx::over(store, Arc::new(exec), Arc::new(EventBus::with_budgets(64 * KIB, 256 * KIB)), false)
}

/// A body of `o` readable by `read`.
fn obj(read: &[&str]) -> String {
    format!(r#"{{"k":"v",{}"#, &policy(read, false)[1..])
}

/// Enough padded events on `topic` to push a receiver out of the 256 KiB window.
fn flood(fx: &Fx, topic: &str, marker: &str) {
    for _ in 0..30 {
        fx.publish(topic, "warm");
    }
    let pad = "x".repeat(16 * KIB);
    for _ in 0..64 {
        fx.st.event_bus.publish(topic, "note", &format!(r#"{{"m":"{marker}","pad":"{pad}"}}"#));
    }
}

/// Every gap in `text`, asserted to be there and to name no count.
fn assert_uncounted_gaps(n: &str, text: &str, secret: &str) {
    assert!(!text.contains(secret), "[{n}] an event the stream may not read reached it: {text:.300}");
    let gaps = gap_frames(text);
    assert!(!gaps.is_empty(), "[{n}] control: the reader the window left behind is told with a gap: {text:.300}");
    for g in &gaps {
        let v: Value = serde_json::from_str(g).expect("gap data is JSON");
        assert!(v.get("missed").is_none(), "[{n}] a lag gap must not count events the stream could not read: {g}");
        assert_eq!(v["$publisher"]["kind"], "host", "[{n}] the gap keeps the host stamp: {g}");
    }
}

/// bob stops reading, is narrowed out of the topic, and more events are published on it than the window
/// holds. What he learns on resuming is that he fell behind, not how many events he was shut out of.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_subscriber_narrowed_out_learns_no_count_of_the_events_it_could_not_read() {
    for b in backends() {
        let n = b.name;
        let fx = fixture(b.store.clone());
        let o = fx.p("lag1");
        fx.must_put(&fx.alice, &o, &obj(&["owner", "sub:bob"])).await;
        let mut bob = Live::open(&fx, &fx.bob, &format!("/v1/{o}")).await;
        fx.must_put(&fx.alice, &o, &obj(&["owner"])).await;
        flood(&fx, &o, "SECRET-lag1");
        bob.start();
        bob.quiet().await;
        assert_uncounted_gaps(n, &bob.text(), "SECRET-lag1");
    }
}

/// A subtree stream on `a` lags behind events on `a/secret`, which it cannot read: the write volume under the
/// prefix stays hidden.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_subtree_subscriber_learns_no_count_of_descendant_events_it_cannot_read() {
    for b in backends() {
        let n = b.name;
        let fx = fixture(b.store.clone());
        let (a, s) = (fx.p("lag2"), fx.p("lag2/secret"));
        fx.must_put(&fx.alice, &a, &obj(&["owner", "sub:bob"])).await;
        fx.must_put(&fx.alice, &s, &obj(&["owner"])).await;
        let mut bob = Live::open(&fx, &fx.bob, &format!("/v1/{a}?scope=subtree")).await;
        flood(&fx, &s, "SECRET-lag2");
        bob.start();
        bob.quiet().await;
        assert_uncounted_gaps(n, &bob.text(), "SECRET-lag2");
        let fs = frames(&bob.text());
        assert!(fs.iter().all(|(e, _)| e == "gap"), "[{n}] a subtree stream shows nothing of the unreadable events but the gap: {fs:?}");
    }
}

/// A trim gap is bus-wide, so it reaches every live stream on every topic. It carries no count either, on an
/// exact stream and on a subtree stream.
/// The frame is what is pinned: `signal_gap` takes the count today, so a changed signature changes the call
/// here and nothing else.
#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_trim_gap_carries_no_count_on_either_stream() {
    for b in backends() {
        let n = b.name;
        let fx = fixture(b.store.clone());
        let o = fx.p("lag3");
        fx.must_put(&fx.alice, &o, &obj(&["owner", "sub:bob"])).await;
        let mut exact = Live::open(&fx, &fx.bob, &format!("/v1/{o}")).await;
        let mut subtree = Live::open(&fx, &fx.bob, &format!("/v1/{o}?scope=subtree")).await;
        fx.st.event_bus.signal_gap(777, 0);
        exact.start();
        subtree.start();
        for (what, live) in [("exact", &exact), ("subtree", &subtree)] {
            assert!(live.until("event: gap", Duration::from_secs(10)).await, "[{n}] control: the {what} stream is told of the trim gap");
            let text = live.quiet().await;
            assert!(!text.contains("777") && !text.contains("missed"), "[{n}] the {what} stream's trim gap names the bus-wide count: {text}");
            assert_uncounted_gaps(&format!("{n} {what}"), &text, "no-such-secret");
        }
    }
}
