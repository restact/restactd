//! ADR-0158: every delivery gate holds an event to the authorization floor, not only an event drained from the
//! shared log. A subscriber who stopped reading (or waits for a read permit) while a re-grant committed must
//! not receive what was published before it.
//!
//! The rigs are `Fx`, whose `AppState` shares the executor's event bus: an event's seq and a mark are then in
//! one sequence space. A rig with its own bus makes every floor cell meaningless.
//!
//! Two ways to hold an event unjudged: a stream that is not polled between the publish and the change, and a
//! stream whose gate waits for the only read permit.

use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::{header, Request, StatusCode};
use serde_json::Value;
use tokio_stream::StreamExt as _;
use tower::ServiceExt as _;

use crate::auth::Principal;
use crate::events::Event;
use crate::read_limiter::ReadLimiter;
use crate::registrations::event_read_gate;
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::grants_tests::backends;
use crate::tests::replay_floor_tests::{policy, Fx};

type Open = Pin<Box<dyn futures_util::Stream<Item = Result<Bytes, axum::Error>> + Send>>;

const WAIT: Duration = Duration::from_millis(50);

/// An open event stream. `open` subscribes without reading, so events pile up unjudged until `start`.
pub(crate) struct Live {
    text: Arc<Mutex<String>>,
    body: Option<Open>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl Live {
    pub(crate) async fn open(fx: &Fx, who: &str, uri: &str) -> Live {
        let req = Request::builder()
            .method("GET")
            .uri(uri)
            .header(header::ACCEPT, "text/event-stream")
            .header(header::AUTHORIZATION, format!("Bearer {who}"))
            .body(Body::empty())
            .unwrap();
        let resp = crate::grants::test_router(&fx.st).oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "open {uri}");
        Live { text: Default::default(), body: Some(Box::pin(resp.into_body().into_data_stream())), task: None }
    }

    /// Open and read from now on.
    pub(crate) async fn open_reading(fx: &Fx, who: &str, uri: &str) -> Live {
        let mut l = Live::open(fx, who, uri).await;
        l.start();
        l
    }

    pub(crate) fn start(&mut self) {
        let (mut body, text) = (self.body.take().expect("started once"), self.text.clone());
        self.task = Some(tokio::spawn(async move {
            while let Some(Ok(c)) = body.next().await {
                text.lock().unwrap().push_str(&String::from_utf8_lossy(&c));
            }
        }));
    }

    pub(crate) fn text(&self) -> String {
        self.text.lock().unwrap().clone()
    }

    /// Whether `needle` arrives within `within`.
    pub(crate) async fn until(&self, needle: &str, within: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + within;
        while tokio::time::Instant::now() < deadline {
            if self.text().contains(needle) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        self.text().contains(needle)
    }

    /// Wait until the stream has been quiet for a moment, then return everything it delivered.
    pub(crate) async fn quiet(&self) -> String {
        let mut last = self.text();
        loop {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let now = self.text();
            if now == last {
                return now;
            }
            last = now;
        }
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        if let Some(t) = &self.task {
            t.abort();
        }
    }
}

/// `(event, data)` per frame.
pub(crate) fn frames(text: &str) -> Vec<(String, String)> {
    text.split("\n\n")
        .filter_map(|b| {
            let ev = b.lines().find_map(|l| l.strip_prefix("event:")).map(|s| s.trim().to_string())?;
            let data = b
                .lines()
                .filter_map(|l| l.strip_prefix("data:"))
                .map(|s| s.trim_start())
                .collect::<Vec<_>>()
                .join("\n");
            Some((ev, data))
        })
        .collect()
}

pub(crate) fn gap_frames(text: &str) -> Vec<String> {
    frames(text).into_iter().filter(|(e, _)| e == "gap").map(|(_, d)| d).collect()
}

/// A body of `o` readable by `read`.
fn obj(read: &[&str], inherit: bool) -> String {
    format!(r#"{{"k":"v",{}"#, &policy(read, inherit)[1..])
}

/// `team` names who reads `o` through a `prop:` matcher (ADR-0158 D11).
fn team_obj(team: &str) -> String {
    serde_json::json!({"team": team, "$policy": {"read": ["owner", "prop:team"], "write": ["owner"], "delete": ["owner"]}}).to_string()
}

/// A fixture whose only read permit a test can take.
fn limited(store: Arc<dyn crate::store::Store>, inherit: bool) -> Fx {
    let mut fx = Fx::on(store, inherit);
    Arc::get_mut(&mut fx.st).expect("unshared state").read_limiter = Arc::new(ReadLimiter::new(Some(1), None, WAIT));
    fx
}

async fn until_free(fx: &Fx) {
    for _ in 0..500 {
        if fx.st.read_limiter.available().0 == 1 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the subscribe's permit was never returned: {:?}", fx.st.read_limiter.available());
}

async fn take_permit(fx: &Fx) -> crate::read_limiter::ReadPermit {
    fx.st.read_limiter.acquire(false, "").await.unwrap_or_else(|_| panic!("the only read permit"))
}

fn assert_withheld_with_one_gap(n: &str, text: &str, secret: &str) {
    assert!(!text.contains(secret), "[{n}] ADR-0158: an event published before the authorization change ({secret}) reached a subscriber whose gate ran after it: {text}");
    let gaps = gap_frames(text);
    assert_eq!(gaps.len(), 1, "[{n}] one gap for the withheld run: {text}");
    let v: Value = serde_json::from_str(&gaps[0]).expect("gap data is JSON");
    assert!(v.get("missed").is_none(), "[{n}] the gap names no count: {}", gaps[0]);
}

// ---- the live window, exact topic ---------------------------------------------------------------

/// bob is narrowed out and re-granted while his gate waits for a permit; what was published while he was
/// out is withheld and he is told with one gap.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t1_a_regrant_while_the_gate_waits_withholds_what_was_published_in_between() {
    for b in backends() {
        let n = b.name;
        let fx = limited(b.store.clone(), false);
        let o = fx.p("t1");
        fx.must_put(&fx.alice, &o, &obj(&["owner", "sub:bob"], false)).await;
        let bob = Live::open_reading(&fx, &fx.bob, &format!("/act/{o}")).await;
        until_free(&fx).await;
        fx.must_put(&fx.alice, &o, &obj(&["owner"], false)).await;
        bob.quiet().await;

        let held = take_permit(&fx).await;
        fx.publish(&o, "SECRET-t1");
        fx.must_put(&fx.alice, &o, &obj(&["owner", "sub:bob"], false)).await;
        drop(held);
        fx.publish(&o, "AFTER-t1");
        assert!(
            bob.until("AFTER-t1", Duration::from_secs(10)).await,
            "[{n}] control: the event after the re-grant arrives: {}",
            bob.text()
        );
        let text = bob.text();
        assert_withheld_with_one_gap(n, &text, "SECRET-t1");
        assert!(text.contains("event: onChange"), "[{n}] control: the re-grant's own onChange arrives: {text}");
    }
}

/// a harmless edit (a reader added) between the publish and the gate also withholds, as one gap per run.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t1b_a_harmless_edit_before_the_gate_withholds_the_run_with_one_gap() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), false);
        let o = fx.p("t1b");
        fx.must_put(&fx.alice, &o, &obj(&["owner", "sub:bob"], false)).await;
        let mut bob = Live::open(&fx, &fx.bob, &format!("/act/{o}")).await;
        fx.publish(&o, "E1-t1b");
        fx.publish(&o, "E2-t1b");
        fx.must_put(&fx.alice, &o, &obj(&["owner", "sub:bob", "sub:carol"], false)).await;
        bob.start();
        fx.publish(&o, "AFTER-t1b");
        assert!(
            bob.until("AFTER-t1b", Duration::from_secs(10)).await,
            "[{n}] control: the event after the edit arrives: {}",
            bob.text()
        );
        let text = bob.text();
        assert!(
            !text.contains("E1-t1b") && !text.contains("E2-t1b"),
            "[{n}] ADR-0158: events published before the edit reached a gate that ran after it: {text}"
        );
        assert_withheld_with_one_gap(n, &text, "E1-t1b");
        let fs = frames(&text);
        let gap_at = fs.iter().position(|(e, _)| e == "gap").expect("a gap");
        let change_at = fs.iter().position(|(e, _)| e == "onChange").expect("the edit's own onChange arrives");
        assert!(gap_at < change_at, "[{n}] the gap comes before the edit's onChange: {text}");
    }
}

/// a `prop:` matcher's property is set away from bob and back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t3_a_prop_matcher_property_set_away_and_back_withholds_what_was_published_between() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), false);
        let o = fx.p("t3");
        fx.must_put(&fx.alice, &o, &team_obj("bob")).await;
        let mut bob = Live::open(&fx, &fx.bob, &format!("/act/{o}")).await;
        fx.must_put(&fx.alice, &o, &team_obj("carol")).await;
        fx.publish(&o, "SECRET-t3");
        fx.must_put(&fx.alice, &o, &team_obj("bob")).await;
        bob.start();
        fx.publish(&o, "AFTER-t3");
        assert!(
            bob.until("AFTER-t3", Duration::from_secs(10)).await,
            "[{n}] control: the event after the re-grant arrives: {}",
            bob.text()
        );
        assert_withheld_with_one_gap(n, &bob.text(), "SECRET-t3");
    }
}

/// an ancestor anchor's policy is narrowed and widened again while the gate waits; the child inherits.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t4_an_ancestor_regrant_withholds_a_childs_events_published_in_between() {
    for b in backends() {
        let n = b.name;
        let fx = limited(b.store.clone(), true);
        let (a, c) = (fx.p("t4"), fx.p("t4/c"));
        fx.must_put(&fx.alice, &a, &obj(&["owner", "sub:bob"], true)).await;
        fx.must_put(&fx.alice, &c, r#"{"k":"v"}"#).await;
        let bob = Live::open_reading(&fx, &fx.bob, &format!("/act/{c}")).await;
        until_free(&fx).await;
        fx.must_put(&fx.alice, &a, &obj(&["owner"], true)).await;
        bob.quiet().await;

        let held = take_permit(&fx).await;
        fx.publish(&c, "SECRET-t4");
        fx.must_put(&fx.alice, &a, &obj(&["owner", "sub:bob"], true)).await;
        drop(held);
        fx.publish(&c, "AFTER-t4");
        assert!(
            bob.until("AFTER-t4", Duration::from_secs(10)).await,
            "[{n}] control: the event after the re-grant arrives: {}",
            bob.text()
        );
        assert_withheld_with_one_gap(n, &bob.text(), "SECRET-t4");
    }
}

// ---- the live window, subtree -------------------------------------------------------------------

/// the subtree branch withholds too, and sends no gap frame (a stand-in would tell what it withheld).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t2_a_subtree_stream_withholds_a_regranted_childs_events_and_sends_no_gap() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), false);
        let (a, c) = (fx.p("t2"), fx.p("t2/c"));
        fx.must_put(&fx.alice, &a, &obj(&["owner", "sub:bob"], false)).await;
        fx.must_put(&fx.alice, &c, &obj(&["owner", "sub:bob"], false)).await;
        let mut bob = Live::open(&fx, &fx.bob, &format!("/act/{a}?scope=subtree")).await;
        fx.must_put(&fx.alice, &c, &obj(&["owner"], false)).await;
        fx.publish(&c, "SECRET-t2");
        fx.must_put(&fx.alice, &c, &obj(&["owner", "sub:bob"], false)).await;
        bob.start();
        fx.publish(&c, "AFTER-t2");
        assert!(
            bob.until("AFTER-t2", Duration::from_secs(10)).await,
            "[{n}] control: the event after the re-grant arrives: {}",
            bob.text()
        );
        let text = bob.text();
        assert!(
            !text.contains("SECRET-t2"),
            "[{n}] ADR-0158: a subtree stream delivered an event published before the re-grant: {text}"
        );
        assert!(
            gap_frames(&text).is_empty(),
            "[{n}] ADR-0083: a subtree stream carries no gap for a withheld descendant event: {text}"
        );
    }
}

// ---- prompt delivery is unchanged ---------------------------------------------------------------

/// Control: a stream that keeps up sees every event and no gap across a harmless edit.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t5_a_stream_that_keeps_up_loses_nothing_across_a_harmless_edit() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), false);
        let o = fx.p("t5");
        fx.must_put(&fx.alice, &o, &obj(&["owner", "sub:bob"], false)).await;
        let bob = Live::open_reading(&fx, &fx.bob, &format!("/act/{o}")).await;
        fx.publish(&o, "E-t5");
        assert!(
            bob.until("E-t5", Duration::from_secs(10)).await,
            "[{n}] the first event arrives promptly: {}",
            bob.text()
        );
        fx.must_put(&fx.alice, &o, &obj(&["owner", "sub:bob", "sub:carol"], false)).await;
        assert!(
            bob.until("event: onChange", Duration::from_secs(10)).await,
            "[{n}] the edit's onChange arrives: {}",
            bob.text()
        );
        fx.publish(&o, "AFTER-t5");
        assert!(
            bob.until("AFTER-t5", Duration::from_secs(10)).await,
            "[{n}] the event after the edit arrives: {}",
            bob.text()
        );
        let text = bob.text();
        assert_eq!(text.matches("E-t5").count(), 1, "[{n}] the first event arrives once: {text}");
        assert!(gap_frames(&text).is_empty(), "[{n}] no gap for a stream that was never behind a change: {text}");
    }
}

// ---- the shared gate predicate ------------------------------------------------------------------

fn principal(sub: &str) -> Principal {
    Principal { subject: Some(sub.to_string()), ..Default::default() }
}

fn gate(fx: &Fx, ev: &Event, who: &str) -> Result<(), &'static str> {
    event_read_gate(&*fx.st.exec, ev, &principal(who))
}

/// The verdicts of `event_read_gate` for an event the node published itself (never drained from a log).
/// `fault` is the store under `fx`, so one cell can fail a read.
fn floor_verdicts(fx: &Fx, fault: &FaultStore, n: &str) {
    // A reader, a non-reader, an event at the mark and one after it.
    let t = fx.p("g1");
    futures_executor_block(fx.must_put(&fx.alice, &t, &obj(&["owner", "sub:bob"], false)));
    let at = fx.publish(&t, "AT");
    let at_ev =
        Event { seq: at, topic: t.clone(), name: "note".into(), data: r#"{"m":"AT"}"#.into(), ..Default::default() };
    futures_executor_block(fx.must_put(&fx.alice, &t, &obj(&["owner", "sub:bob", "sub:dave"], false)));
    assert_eq!(fx.mark(&t).expect("the edit stamps a mark").1, at, "[{n}] setup: the mark is the event's own seq");
    let after = fx.publish(&t, "AFTER");
    let after_ev = Event {
        seq: after,
        topic: t.clone(),
        name: "note".into(),
        data: r#"{"m":"AFTER"}"#.into(),
        ..Default::default()
    };
    assert_eq!(
        gate(fx, &at_ev, "bob"),
        Err("below-floor"),
        "[{n}] ADR-0158 D7: an event at the floor is withheld from a reader though it was never drained"
    );
    assert_eq!(gate(fx, &at_ev, "alice"), Err("below-floor"), "[{n}] ...and from the owner");
    assert_eq!(
        gate(fx, &at_ev, "carol"),
        Err("not-readable"),
        "[{n}] a non-reader is told not-readable, never of a floor"
    );
    assert_eq!(gate(fx, &after_ev, "bob"), Ok(()), "[{n}] an event above the floor is admitted");

    // No mark governs the topic: nothing is withheld.
    let u = fx.p("g2");
    futures_executor_block(fx.must_put(&fx.alice, &u, r#"{"k":"v"}"#));
    assert!(fx.mark(&u).is_none(), "[{n}] setup: the object carries no mark");
    let ev = Event {
        seq: fx.publish(&u, "U"),
        topic: u.clone(),
        name: "note".into(),
        data: "{}".into(),
        ..Default::default()
    };
    assert_eq!(gate(fx, &ev, "alice"), Ok(()), "[{n}] an unmarked topic never withholds");

    // A failed floor read fails closed, for a reader only.
    let a = fx.p("g3");
    let c = fx.p("g3/c");
    futures_executor_block(fx.must_put(&fx.alice, &a, &obj(&["owner", "sub:bob"], true)));
    futures_executor_block(fx.must_put(&fx.alice, &c, r#"{"k":"v"}"#));
    let ev = Event {
        seq: fx.publish(&c, "F"),
        topic: c.clone(),
        name: "note".into(),
        data: "{}".into(),
        ..Default::default()
    };
    assert_eq!(
        gate(fx, &ev, "bob"),
        Ok(()),
        "[{n}] control: above the anchor's mark and with no fault the reader is admitted"
    );
    fault.fail_get_attrs(&crate::replay_floor::tombstone_key(&a));
    assert_eq!(gate(fx, &ev, "bob"), Err("below-floor"), "[{n}] ADR-0158 D7: a failed floor read withholds");
    assert_eq!(gate(fx, &ev, "carol"), Err("not-readable"), "[{n}] ...and a non-reader is still told not-readable");
    assert!(fault.injected() > 0, "[{n}] the injected tombstone fault was never reached, so the floor was not read");
    fault.heal();
}

/// A seq-0 floor gap on a deleted topic reaches only those the delete's read set admits; one on a live object is
/// judged by the object's own read policy.
fn gap_verdicts(fx: &Fx, n: &str) {
    use crate::policy::{PreDeleteRead, ReadAtom};
    let gap = |topic: &str, set: Option<PreDeleteRead>| Event {
        seq: 0,
        topic: topic.to_string(),
        name: "gap".into(),
        data: "{}".into(),
        floor_gap: true,
        pre_delete_read: set.map(Arc::new),
        ..Default::default()
    };
    let gone = fx.p("gd-gone");
    let only_alice = gap(&gone, Some(PreDeleteRead::from_atoms(vec![ReadAtom::Sub("alice".into())])));
    assert_eq!(gate(fx, &only_alice, "alice"), Ok(()), "[{n}] a reader the delete's set admits gets the gap");
    assert_eq!(gate(fx, &only_alice, "bob"), Err("not-readable"), "[{n}] a principal the set refuses does not");
    let nobody = gap(&gone, Some(PreDeleteRead::deny_all()));
    for who in ["alice", "bob"] {
        assert!(gate(fx, &nobody, who).is_err(), "[{n}] a deny-all set admitted {who}");
    }
    let unset = gap(&gone, None);
    for who in ["alice", "bob"] {
        assert!(gate(fx, &unset, who).is_err(), "[{n}] a gap on a deleted path with no set admitted {who}");
    }
    // Regression guard: a plain floor gap on a live object is unchanged.
    let live = fx.p("gd-live");
    futures_executor_block(fx.must_put(&fx.alice, &live, &obj(&["owner", "sub:alice"], false)));
    assert_eq!(gate(fx, &gap(&live, None), "alice"), Ok(()), "[{n}] a live reader still gets a plain floor gap");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t6b_a_gap_on_a_deleted_topic_is_gated_on_the_deletes_read_set() {
    for b in backends() {
        let fx = Fx::on(b.store.clone(), true);
        gap_verdicts(&fx, b.name);
    }
}

/// Drive a future from the synchronous helper above (the gate itself is synchronous).
fn futures_executor_block<F: std::future::Future>(f: F) -> F::Output {
    tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(f))
}

/// the gate holds every event with a seq to the floor, on Mem and Fs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t6_the_gate_holds_a_node_published_event_to_the_floor() {
    for b in backends() {
        let fault = FaultStore::new(b.store.clone());
        let fx = Fx::on(fault.clone(), true);
        floor_verdicts(&fx, &fault, b.name);
    }
}

/// a `ProcessExecutor` judges like the in-process executor, with no worker involved.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t9_a_process_executor_gate_gives_the_same_verdicts() {
    let dir = tempfile::tempdir().expect("tempdir");
    let fs: Arc<dyn crate::store::Store> =
        Arc::new(crate::store::FsStore::open(crate::store::fs_store_root(dir.path())).expect("FsStore"));
    let fault = FaultStore::new(fs);
    let mut inner = crate::wasm_exec::WasmtimeExecutor::new(fault.clone()).expect("executor");
    inner.set_policy_inheritance(true);
    let bus = inner.event_bus();
    let pe = crate::process_exec::ProcessExecutor::new(inner, Some(dir.path().to_str().expect("utf8").to_string()))
        .expect("process executor");
    let fx = Fx::over(fault.clone(), Arc::new(pe), bus, true);
    floor_verdicts(&fx, &fault, "fs isolation");
}

// ---- verb subscriptions -------------------------------------------------------------------------

/// a subscription's gate runs after a re-grant that overtook the event, so the event is skipped as
/// `not-readable`; an event published after the re-grant is delivered.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t7_a_subscription_skips_an_event_a_regrant_overtook() {
    use tracing_subscriber::layer::SubscriberExt as _;
    for b in backends() {
        let n = b.name;
        let mut fx = Fx::on(b.store.clone(), false);
        let regs = Arc::new(crate::registrations::RegState::new(b.store.clone(), true, 1, 1000, 1000, 0));
        let rec = crate::store::RegistrationRecord {
            target_owner: None,
            id: format!("t7-{n}"),
            kind: "subscription".into(),
            owner: "bob".into(),
            target: "root:act".into(),
            interval_seconds: None,
            topic: None,
            event: None,
            created_at_unix: 1_700_000_000,
            last_fired_unix: 0,
            grant: None,
            outcome: Default::default(),
        };
        let o = fx.p("t7");
        let rec = crate::store::RegistrationRecord { topic: Some(o.clone()), ..rec };
        regs.test_insert(rec);
        let mut st = Arc::try_unwrap(fx.st).unwrap_or_else(|_| panic!("state already shared"));
        st.regs = regs;
        fx.st = Arc::new(st);

        fx.must_put(&fx.alice, &o, &obj(&["owner"], false)).await;
        let secret = fx.st.event_bus.publish(&o, "note", r#"{"m":"SECRET-t7"}"#);
        fx.must_put(&fx.alice, &o, &obj(&["owner", "sub:bob"], false)).await;

        let layer = crate::telemetry::test_capture::CaptureLayer::new();
        let _g = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));
        tracing::callsite::rebuild_interest_cache();
        assert_eq!(
            crate::registrations::deliver_event(&fx.st, &secret).await,
            0,
            "[{n}] ADR-0158: the event published before the re-grant is skipped"
        );
        let lines: Vec<String> = layer
            .events()
            .iter()
            .filter_map(|e| e.fields.get("message").cloned())
            .filter(|m| m.contains("delivery skipped by the read gate"))
            .collect();
        assert!(
            lines.iter().any(|m| m.contains("reason=not-readable") && m.contains(&format!("seq={}", secret.seq))),
            "[{n}] the skip is logged as not-readable: {lines:?}"
        );
        let after = fx.st.event_bus.publish(&o, "note", r#"{"m":"AFTER-t7"}"#);
        assert_eq!(
            crate::registrations::deliver_event(&fx.st, &after).await,
            1,
            "[{n}] control: an event published after the re-grant is delivered"
        );
        fx.st.regs.firings_idle().await;
    }
}

// ---- the open, exact topic ----------------------------------------------------------------------

/// The replay is read-checked against the same state the floor is read in: a subscriber narrowed out between
/// the open's read check and the bus snapshot, by a change followed by a write, is not handed that write.
/// The hook runs the narrowing and the write on the blocking pool right after the open's read check has
/// answered, which is the window between that check and the snapshot.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_subscriber_narrowed_out_between_the_open_check_and_the_snapshot_gets_no_replay() {
    for b in backends() {
        let n = b.name;
        let fs = FaultStore::new(b.store.clone());
        let fx = Arc::new(Fx::on(fs.clone(), false));
        let o = fx.p("m1");
        fx.must_put(&fx.alice, &o, &obj(&["owner", "sub:bob"], false)).await;

        let fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (hook_fx, hook_o, hook_fired, rt) =
            (fx.clone(), o.clone(), fired.clone(), tokio::runtime::Handle::current());
        fs.after_next_get_attrs(
            &o,
            Box::new(move || {
                rt.block_on(hook_fx.must_put(&hook_fx.alice, &hook_o, &obj(&["owner"], false)));
                hook_fx.publish(&hook_o, "SECRET-m1");
                hook_fired.store(true, std::sync::atomic::Ordering::SeqCst);
            }),
        );
        let req = Request::builder()
            .method("GET")
            .uri(format!("/act/{o}"))
            .header(header::ACCEPT, "text/event-stream")
            .header(header::AUTHORIZATION, format!("Bearer {}", fx.bob))
            .body(Body::empty())
            .unwrap();
        let resp = crate::grants::test_router(&fx.st).oneshot(req).await.unwrap();
        assert!(
            fired.load(std::sync::atomic::Ordering::SeqCst),
            "[{n}] setup: the hook narrowed and wrote inside the open"
        );
        let status = resp.status();
        let mut body = resp.into_body().into_data_stream();
        let mut text = String::new();
        while let Ok(Some(Ok(c))) = tokio::time::timeout(Duration::from_millis(600), body.next()).await {
            text.push_str(&String::from_utf8_lossy(&c));
        }
        assert!(
            !text.contains("SECRET-m1"),
            "[{n}] ADR-0158: a write published after the subscriber lost read reached him in the replay (status {status}): {text}"
        );
    }
}
