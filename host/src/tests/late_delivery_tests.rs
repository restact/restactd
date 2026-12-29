//! ADR-0158 D7 (restactd#1278): what a late authorization refusal tells a subscriber. A subscriber who may
//! not read the topic is told nothing, as in-process delivery tells it nothing (ADR-0083), and a topic's
//! own gap never rides its subtree channel.

use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::{header, Request, StatusCode};
use tokio_stream::StreamExt as _;
use tower::ServiceExt as _;

use crate::auth::Principal;
use crate::events::Event;
use crate::tests::replay_floor_tests::{policy, Fx};

type Open = Pin<Box<dyn futures_util::Stream<Item = Result<Bytes, axum::Error>> + Send>>;

fn fx() -> Fx {
    Fx::on(Arc::new(crate::store::MemStore::new()), false)
}

/// An open SSE stream that stays open while the test changes the world around it.
async fn open(fx: &Fx, who: &str, uri: &str) -> Open {
    let req = Request::builder()
        .method("GET")
        .uri(uri)
        .header(header::ACCEPT, "text/event-stream")
        .header(header::AUTHORIZATION, format!("Bearer {who}"))
        .body(Body::empty())
        .unwrap();
    let resp = crate::grants::test_router(&fx.st).oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "open {uri}");
    Box::pin(resp.into_body().into_data_stream())
}

/// Everything the stream delivers until it has been quiet for a moment.
async fn quiet(s: &mut Open) -> String {
    let mut text = String::new();
    while let Ok(Some(Ok(c))) = tokio::time::timeout(Duration::from_millis(500), s.next()).await {
        text.push_str(&String::from_utf8_lossy(&c));
    }
    text
}

fn gaps(text: &str) -> usize {
    text.matches("event: gap").count()
}

fn principal(sub: &str) -> Principal {
    Principal { subject: Some(sub.to_string()), ..Default::default() }
}

/// A topic readable by alice and bob, with some earlier events on the bus so a later mark is above zero.
async fn narrowed(fx: &Fx) -> String {
    for i in 0..3 {
        fx.publish(&fx.p("noise"), &format!("n{i}"));
    }
    let topic = fx.p("room/x");
    fx.must_put(&fx.alice, &fx.p("room"), r#"{"k":"anchor"}"#).await;
    fx.must_put(&fx.alice, &topic, &format!(r#"{{"k":"v",{}"#, &policy(&["owner", "sub:bob"], false)[1..])).await;
    topic
}

async fn revoke_bob(fx: &Fx, topic: &str) -> u64 {
    fx.must_put(&fx.alice, topic, &policy(&["owner"], false)).await;
    fx.mark(topic).expect("the narrowing stamps a mark").1
}

/// An event on `topic` with a seq, held to the topic's floor when a gate judges it.
fn late(topic: &str, seq: u64, marker: &str) -> Event {
    Event {
        seq,
        topic: topic.to_string(),
        name: "note".to_string(),
        data: format!(r#"{{"m":"{marker}"}}"#),
        pre_delete_read: None,
        trimmed_to: 0,
        floor_gap: false,
    }
}

/// The read gate asks "may this principal read the topic" before "did a change overtake the event": a
/// principal who cannot read it is `not-readable` whatever the floor says, and one who can is `below-floor`.
/// Kills: a gate that tests the late floor first (bob gets `below-floor`, which the SSE branch shows as a gap).
#[tokio::test]
async fn the_late_gate_refuses_an_unreadable_subscriber_as_not_readable() {
    let fx = fx();
    let topic = narrowed(&fx).await;
    let floor = revoke_bob(&fx, &topic).await;
    assert!(floor > 0, "setup: the narrowing's mark is above zero");
    let gate = |ev: &Event, who: &str| crate::registrations::event_read_gate(&*fx.st.exec, ev, &principal(who));
    assert_eq!(
        gate(&late(&topic, floor, "L"), "alice"),
        Err(crate::registrations::BELOW_FLOOR),
        "control: a reader is held to the floor"
    );
    assert_eq!(
        gate(&late(&topic, floor, "L"), "bob"),
        Err("not-readable"),
        "a subscriber who cannot read the topic is not told of a floor"
    );
    assert_eq!(gate(&late(&topic, floor + 1, "L"), "alice"), Ok(()), "control: above the floor a reader is admitted");
    assert_eq!(gate(&late(&topic, floor + 1, "L"), "bob"), Err("not-readable"), "and bob still is not");
}

/// An event drained after a change at or above its seq gives a reader one gap and a revoked subscriber
/// nothing at all.
/// Kills: a late refusal turned into a gap frame for every exact subscriber.
#[tokio::test]
async fn a_late_event_below_the_floor_sends_a_revoked_exact_subscriber_nothing() {
    let fx = fx();
    let topic = narrowed(&fx).await;
    let mut bob = open(&fx, &fx.bob, &format!("/act/{topic}")).await;
    let mut alice = open(&fx, &fx.alice, &format!("/act/{topic}")).await;
    let floor = revoke_bob(&fx, &topic).await;
    let _ = quiet(&mut bob).await;
    let _ = quiet(&mut alice).await;
    fx.st.event_bus.publish_local(late(&topic, floor, "LATE-SECRET"));
    let a = quiet(&mut alice).await;
    assert_eq!(
        gaps(&a),
        1,
        "control: the reader is told of the withheld event with one gap (the late event reached the stream): {a:?}"
    );
    assert!(!a.contains("LATE-SECRET"), "the late event itself is withheld from the reader: {a:?}");
    let b = quiet(&mut bob).await;
    assert!(
        !b.contains("event:"),
        "a subscriber revoked since the stream opened learns nothing from a late event: {b:?}"
    );
}

/// The isolation path's gap is held to the same rule: it reaches the subscribers who may read the topic.
/// Kills: a seq-0 gap exempted from every read check (bob learns activity happened on an object he cannot read).
#[tokio::test]
async fn the_topic_gap_reaches_readers_and_not_a_revoked_exact_subscriber() {
    let fx = fx();
    let topic = narrowed(&fx).await;
    let mut bob = open(&fx, &fx.bob, &format!("/act/{topic}")).await;
    let mut alice = open(&fx, &fx.alice, &format!("/act/{topic}")).await;
    revoke_bob(&fx, &topic).await;
    let _ = quiet(&mut bob).await;
    let _ = quiet(&mut alice).await;
    fx.st.event_bus.signal_topic_gap(&topic);
    let a = quiet(&mut alice).await;
    assert_eq!(gaps(&a), 1, "control: the reader gets the gap (the signal reached the stream): {a:?}");
    let b = quiet(&mut bob).await;
    assert!(!b.contains("event:"), "a revoked subscriber is sent no gap: {b:?}");
}

/// A topic's gap is for its exact subscribers: no subtree channel carries it, neither the topic's own
/// (which carries its descendants) nor an ancestor's.
/// Kills: a gap sent on the topic's `subtree_tx` (ADR-0083: a subtree stream gets nothing for withheld events).
#[tokio::test]
async fn the_topic_gap_is_sent_on_no_subtree_channel() {
    let fx = fx();
    let topic = narrowed(&fx).await;
    let bus = &fx.st.event_bus;
    let (_, mut exact) = bus.subscribe(&topic, 0);
    let mut own_subtree = bus.subscribe_subtree(&topic);
    let mut ancestor_subtree = bus.subscribe_subtree(&fx.p("room"));
    bus.signal_topic_gap(&topic);
    let got = exact.try_recv().expect("control: the exact channel carries the gap");
    assert_eq!((got.seq, got.name.as_str()), (0, "gap"), "the gap is the seq-0 frame");
    assert!(own_subtree.try_recv().is_err(), "the topic's own subtree channel carried the gap");
    assert!(ancestor_subtree.try_recv().is_err(), "an ancestor's subtree channel carried the gap");
}

/// The same at the wire: a `?scope=subtree` stream on an ancestor gets no frame. One on the topic itself also
/// carries the topic's own events, so it gets the gap once, as the exact stream does, never twice.
/// Kills: a subtree stream shown a `gap` frame for events it never carried.
#[tokio::test]
async fn a_subtree_stream_sees_no_frame_for_the_topic_gap() {
    let fx = fx();
    let topic = narrowed(&fx).await;
    let mut exact = open(&fx, &fx.alice, &format!("/act/{topic}")).await;
    let mut own = open(&fx, &fx.alice, &format!("/act/{topic}?scope=subtree")).await;
    let mut parent = open(&fx, &fx.alice, &format!("/act/{}?scope=subtree", fx.p("room"))).await;
    for s in [&mut exact, &mut own, &mut parent] {
        let _ = quiet(s).await;
    }
    fx.st.event_bus.signal_topic_gap(&topic);
    let e = quiet(&mut exact).await;
    assert_eq!(gaps(&e), 1, "control: the exact stream gets the gap (the signal reached the stream): {e:?}");
    let o = quiet(&mut own).await;
    assert_eq!(gaps(&o), 1, "a subtree stream on the topic itself gets the one gap its exact half carries, not a second from the subtree channel: {o:?}");
    let p = quiet(&mut parent).await;
    assert!(!p.contains("event:"), "a subtree stream on an ancestor was sent a frame: {p:?}");
}

/// A verb under process isolation publishes while the topic is bob's, and its own commit hands the topic to
/// carol (the worker stored a `pending` mark). The event was published under authority carol did not hold
/// then, so it reaches neither her stream nor a stream whose subscriber cannot read the topic now: the run's
/// events are dropped, carol is given one gap, and bob is given nothing at all.
/// Kills: the republish exempting a topic the run itself marked (carol is shown PLAN-FOR-BOB); an ungated
/// topic gap (bob is told something happened on a topic he cannot read).
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_isolated_verbs_plan_reaches_neither_the_new_reader_nor_a_revoked_one() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().expect("tempdir");
    let reply = dir.path().join("reply.json");
    let script = dir.path().join("stub-worker.sh");
    std::fs::write(&script, format!("#!/bin/sh\ncat '{}'\n", reply.display())).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let store: Arc<dyn crate::store::Store> =
        Arc::new(crate::store::FsStore::open(crate::store::fs_store_root(dir.path())).expect("FsStore"));
    let inner = crate::wasm_exec::WasmtimeExecutor::new(store.clone()).expect("executor");
    crate::tests::test_support::register_stub_route(&inner, "any:thing");
    let bus = inner.event_bus();
    let mut pe = crate::process_exec::ProcessExecutor::new(inner, Some(dir.path().to_str().expect("utf8").to_string()))
        .expect("process executor");
    pe.set_confinement(None);
    pe.set_exe(script);
    let pe = Arc::new(pe);
    let fx = Fx::over(store.clone(), pe.clone(), bus.clone(), false);
    let team = |who: &str| {
        serde_json::json!({"team": who, "$policy": {"read": ["owner", "prop:team"], "write": ["owner"], "delete": ["owner"]}}).to_string()
    };
    let topic = fx.p("room/x");
    let carol = fx.carol();
    fx.must_put(&fx.alice, &topic, &team("carol")).await;
    let mut carol_s = open(&fx, &carol, &format!("/act/{topic}")).await;
    fx.must_put(&fx.alice, &topic, &team("bob")).await;
    let mut bob_s = open(&fx, &fx.bob, &format!("/act/{topic}")).await;
    let _ = quiet(&mut carol_s).await;
    let _ = quiet(&mut bob_s).await;

    // The worker's commit: the topic is carol's, and the mark is `pending` because the worker cannot read this bus.
    let mut attrs = store.get_attrs(&topic).expect("attrs");
    attrs.insert("team".to_string(), "carol".into());
    let epoch = bus.replay_mark().expect("mark").0;
    attrs.insert(
        crate::replay_floor::ATTR.to_string(),
        format!("{}{epoch}", crate::replay_floor::PENDING_PREFIX).into(),
    );
    store.put_attrs(&topic, &attrs).expect("the worker's commit");
    let body = serde_json::json!({
        "ok": true, "output_b64": "", "consumed_fuel": 0,
        "events": [[topic, "note", r#"{"m":"PLAN-FOR-BOB"}"#, true], [topic, "onChange", r#"{"m":"RUN-ONCHANGE"}"#, false]],
        "pending_marks": [topic]
    });
    std::fs::write(&reply, crate::frames::reply_frame(body.to_string().as_bytes())).unwrap();
    let run = pe.clone();
    tokio::task::spawn_blocking(move || {
        use crate::executors::Executor as _;
        let _ = run.invoke("any:thing", Some(crate::wasm_exec::VerbKind::Action), &Principal::anonymous(), Vec::new());
    })
    .await
    .expect("the run");
    fx.publish(&topic, "CTRL-after");

    let c = quiet(&mut carol_s).await;
    assert!(
        c.contains("CTRL-after"),
        "control: carol's stream is live and readable now (the run finished and a later publish arrived): {c:?}"
    );
    assert!(!c.contains("PLAN-FOR-BOB"), "carol was shown an event published while the topic was bob's: {c:?}");
    assert!(!c.contains("RUN-ONCHANGE"), "carol was shown the run's own onChange: {c:?}");
    assert_eq!(gaps(&c), 1, "carol, who can read the topic now, is told of the dropped run with one gap: {c:?}");
    let b = quiet(&mut bob_s).await;
    assert!(!b.contains("event:"), "bob cannot read the topic and learns nothing of the run, not even a gap: {b:?}");
}
