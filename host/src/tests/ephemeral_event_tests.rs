//! Events for open streams only (ADR-0233): who receives one, that the host keeps none, the checks it shares with
//! `publish`, and that every delivery is judged when the stream takes it.
//!
//! A native verb publishes, so no runner is needed. The order between an ephemeral event and a kept one is not
//! defined, so an ephemeral event is shown absent by a later ephemeral event of the same topic that does arrive, and
//! a kept one by a later kept one. A stream is read only when the test reads it, which is what holds an event between
//! its publish and its delivery.
//!
//! cargo test -p restactd --lib ephemeral_event
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeSet;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::{header, Request, StatusCode};
use futures_util::StreamExt;
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::auth::Principal;
use crate::events::{EventBus, MAX_TOPIC_BYTES, RESERVED_EVENT_NAMES};
use crate::policy::Policy;
use crate::read_limiter::ReadLimiter;
use crate::store::{FsStore, MemStore, Store};
use crate::tests::replay_floor_tests::{policy, Frame, Fx};
use crate::wasm_exec::{NativeCtx, NativeHandler, NativeVerbSpec, VerbKind, WasmtimeExecutor};
use crate::write_scope::{with_invoke_write_scope, WriteScope};

const ARRIVES: Duration = Duration::from_secs(15);
/// The name of every ephemeral event here.
pub(crate) const TYPING: &str = "typing";
const PUBLISH: &str = "publish";
pub(crate) const EPHEMERAL: &str = "publish-ephemeral";
const SAY: &str = "eph/1:say";
const SMALL_CAP_CHILD: &str = "RESTACT_TEST_EPHEMERAL_SMALL_CAP_CHILD";

// ---- rig --------------------------------------------------------------------------------------------

fn who(s: &str) -> Principal {
    Principal { subject: Some(s.into()), ..Default::default() }
}

/// A body read by `read` and written by its owner.
fn obj(read: &[&str]) -> String {
    format!(r#"{{"k":"v",{}"#, &policy(read, false)[1..])
}

fn marked(m: &str) -> String {
    json!({ "m": m }).to_string()
}

/// Publishes `{f, t, n, d}` with the function `f` names and answers `code|detail`, or nothing when it was accepted.
fn say_handler() -> NativeHandler {
    Arc::new(|ctx: &mut NativeCtx| {
        let a: Value = serde_json::from_slice(ctx.input()).expect("json input");
        let s = |k: &str| a[k].as_str().expect("a string member").to_string();
        let r = match s("f").as_str() {
            PUBLISH => ctx.publish(&s("t"), &s("n"), &s("d")),
            _ => ctx.publish_ephemeral(&s("t"), &s("n"), &s("d")),
        };
        Ok(r.err().map(|e| format!("{}|{}", e.code, e.message)).unwrap_or_default().into_bytes())
    })
}

/// Publishes as [`say_handler`] until one is refused, and answers how many were accepted and the refusal's code.
fn flood_handler() -> NativeHandler {
    Arc::new(|ctx: &mut NativeCtx| {
        let a: Value = serde_json::from_slice(ctx.input()).expect("json input");
        let s = |k: &str| a[k].as_str().expect("a string member").to_string();
        let (f, t, n, d) = (s("f"), s("t"), s("n"), s("d"));
        for i in 0..a["max"].as_u64().unwrap() {
            let r = if f == PUBLISH { ctx.publish(&t, &n, &d) } else { ctx.publish_ephemeral(&t, &n, &d) };
            if let Err(e) = r {
                return Ok(format!("{i} {}", e.code).into_bytes());
            }
        }
        Ok(b"never refused".to_vec())
    })
}

fn counting(n: &Arc<AtomicUsize>) -> NativeHandler {
    let n = n.clone();
    Arc::new(move |_: &mut NativeCtx| {
        n.fetch_add(1, Ordering::SeqCst);
        Ok(b"{}".to_vec())
    })
}

fn spec(kind: VerbKind, event: bool) -> NativeVerbSpec {
    let mut s = NativeVerbSpec::new(kind, Policy::default_for("alice"));
    s.granted_event = event;
    s
}

pub(crate) struct Rig {
    fx: Fx,
    exec: Arc<WasmtimeExecutor>,
}

impl Rig {
    fn new() -> Rig {
        Rig::over(Arc::new(MemStore::new()), |_| {}, |_| {})
    }

    fn over(
        store: Arc<dyn Store>,
        set: impl FnOnce(&mut WasmtimeExecutor),
        set_state: impl FnOnce(&mut AppState),
    ) -> Rig {
        let mut exec = WasmtimeExecutor::new(store.clone()).expect("executor");
        set(&mut exec);
        exec.register_native_verb("eph/{id}:say", spec(VerbKind::Action, true), say_handler());
        exec.register_native_verb("eph/{id}:flood", spec(VerbKind::Action, true), flood_handler());
        exec.register_native_verb("eph/{id}:ungranted", spec(VerbKind::Action, false), say_handler());
        exec.register_native_verb("eph/{id}:peek", spec(VerbKind::Function, true), say_handler());
        let exec = Arc::new(exec);
        let mut fx = Fx::over(store, exec.clone(), exec.event_bus(), false);
        set_state(Arc::get_mut(&mut fx.st).expect("unshared state"));
        Rig { fx, exec }
    }

    /// A rig whose stream gates share one read permit, so a test can tell when a gate is done and can hold one.
    fn one_permit() -> Rig {
        Rig::one_permit_over(Arc::new(MemStore::new()), |_| {})
    }

    pub(crate) fn one_permit_over(store: Arc<dyn Store>, set: impl FnOnce(&mut WasmtimeExecutor)) -> Rig {
        Rig::over(store, set, |st| {
            st.read_limiter = Arc::new(ReadLimiter::new(Some(1), None, Duration::from_millis(50)))
        })
    }

    pub(crate) fn bus(&self) -> Arc<EventBus> {
        self.exec.event_bus()
    }

    /// An object of alice's that bob may read.
    pub(crate) async fn topic(&self, name: &str) -> String {
        let t = self.fx.p(name);
        self.fx.must_put(&self.fx.alice, &t, &obj(&["owner", "sub:bob"])).await;
        t
    }

    fn run(&self, route: &str, principal: &str, input: &Value) -> String {
        let out = self
            .exec
            .invoke(route, None, &who(principal), input.to_string().into_bytes())
            .unwrap_or_else(|e| panic!("{route} itself runs: {e:?}"));
        String::from_utf8(out).unwrap()
    }

    pub(crate) fn say(&self, f: &str, topic: &str, name: &str, data: &str) -> String {
        self.run(SAY, "alice", &json!({"f": f, "t": topic, "n": name, "d": data}))
    }

    /// Publish an ephemeral event that carries the mark `m`; the host accepts it.
    #[track_caller]
    pub(crate) fn ephemeral(&self, topic: &str, m: &str) {
        assert_eq!(self.say(EPHEMERAL, topic, TYPING, &marked(m)), "", "the host accepts {m}");
    }

    /// The names of the events kept for replay on `topic`.
    fn kept(&self, topic: &str) -> Vec<String> {
        self.bus().subscribe(topic, 0).0.into_iter().map(|e| e.name).collect()
    }

    fn features(&self) -> Vec<String> {
        crate::discovery::refresh_advertised_features(&self.fx.st);
        let v = crate::discovery::service_config_json(&self.fx.st);
        v["features"].as_array().expect("features").iter().map(|f| f.as_str().unwrap().to_string()).collect()
    }

    pub(crate) async fn open(&self, uri: &str) -> Sub {
        Sub::open(&self.fx, uri, None).await
    }
}

/// bob's open event stream. Nothing is taken from it but by the calls below.
pub(crate) struct Sub {
    body: Pin<Box<dyn futures_util::Stream<Item = Result<Bytes, axum::Error>> + Send>>,
    unread: String,
    pub(crate) frames: Vec<Frame>,
}

impl Sub {
    async fn open(fx: &Fx, uri: &str, last_event_id: Option<u64>) -> Sub {
        let mut b = Request::builder()
            .method("GET")
            .uri(format!("/act/{uri}"))
            .header(header::ACCEPT, "text/event-stream")
            .header(header::AUTHORIZATION, format!("Bearer {}", fx.bob));
        if let Some(id) = last_event_id {
            b = b.header("last-event-id", id.to_string());
        }
        let resp = crate::grants::test_router(&fx.st).oneshot(b.body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{uri}: the stream opens");
        let ct = resp.headers()[header::CONTENT_TYPE].to_str().unwrap();
        assert!(ct.starts_with("text/event-stream"), "{uri}: {ct}");
        Sub { body: Box::pin(resp.into_body().into_data_stream()), unread: String::new(), frames: Vec::new() }
    }

    fn take(&mut self, chunk: &[u8]) {
        self.unread.push_str(&String::from_utf8_lossy(chunk));
        while let Some(end) = self.unread.find("\n\n") {
            let block: String = self.unread.drain(..end + 2).collect();
            let field = |name: &str| {
                block.lines().find_map(|l| l.strip_prefix(name)).map(|v| v.strip_prefix(' ').unwrap_or(v).to_string())
            };
            if let Some(event) = field("event:") {
                let id = field("id:").map(|v| v.parse().expect("a numeric id"));
                self.frames.push(Frame { id, event, data: field("data:").unwrap_or_default() });
            }
        }
    }

    pub(crate) fn has(&self, m: &str) -> bool {
        self.frames.iter().any(|f| mark_of(f) == m)
    }

    /// Read until the events with every one of `marks` have arrived.
    pub(crate) async fn until(&mut self, marks: &[&str]) {
        let deadline = tokio::time::Instant::now() + ARRIVES;
        while !marks.iter().all(|m| self.has(m)) {
            match tokio::time::timeout_at(deadline, self.body.next()).await {
                Ok(Some(Ok(b))) => self.take(&b),
                other => panic!("{marks:?} did not all arrive ({other:?}): {:?}", self.frames),
            }
        }
    }

    /// Read until `done` holds.
    async fn read_while_not(&mut self, what: &str, done: impl Fn() -> bool) {
        let deadline = tokio::time::Instant::now() + ARRIVES;
        while !done() {
            assert!(tokio::time::Instant::now() < deadline, "{what}: {:?}", self.frames);
            if let Ok(Some(Ok(b))) = tokio::time::timeout(Duration::from_millis(10), self.body.next()).await {
                self.take(&b);
            }
        }
    }

    /// Read until the stream has taken every ephemeral event of `topic`.
    async fn taken(&mut self, rig: &Rig, topic: &str) {
        let bus = rig.bus();
        let waiting = || bus.ephemeral_channel(topic).expect("the stream's channel").waiting;
        self.read_while_not("the stream takes what waits for it", || waiting() == 0).await;
    }

    /// [`Self::taken`], and the read gate of the last one is done ([`Rig::one_permit`]).
    pub(crate) async fn judged(&mut self, rig: &Rig, topic: &str) {
        self.taken(rig, topic).await;
        self.read_while_not("the gate returns its permit", || rig.fx.st.read_limiter.available().0 == 1).await;
    }

    /// Read until the response body ends.
    async fn ends(&mut self) {
        let deadline = tokio::time::Instant::now() + ARRIVES;
        loop {
            match tokio::time::timeout_at(deadline, self.body.next()).await {
                Ok(Some(Ok(b))) => self.take(&b),
                Ok(None) => return,
                other => panic!("the stream did not end ({other:?}): {:?}", self.frames),
            }
        }
    }

    pub(crate) fn marks(&self, event: &str) -> Vec<String> {
        self.frames.iter().filter(|f| f.event == event).map(mark_of).collect()
    }

    #[track_caller]
    fn assert_no_gap(&self, what: &str) {
        assert!(!self.frames.iter().any(|f| f.event == "gap"), "{what}: a gap was sent: {:?}", self.frames);
    }
}

/// The `m` of an event's data, or nothing.
fn mark_of(f: &Frame) -> String {
    let v: Value = serde_json::from_str(&f.data).unwrap_or(Value::Null);
    v["m"].as_str().unwrap_or_default().to_string()
}

// ---- who receives it --------------------------------------------------------------------------------

/// A stream that asked gets the event once, with its name, its data and the publisher, and with no id.
#[tokio::test]
async fn a_stream_that_asked_gets_the_event_without_an_id() {
    let rig = Rig::new();
    let t = rig.topic("room").await;
    let mut asked = rig.open(&format!("{t}?ephemeral=1")).await;
    let body = json!({"f": EPHEMERAL, "t": t, "n": TYPING, "d": marked("E1")}).to_string();
    let r = rig.fx.call("POST", &format!("/act/{SAY}"), &rig.fx.alice, Some("application/json"), body.as_bytes()).await;
    assert!(r.status.is_success() && r.body.is_empty(), "published over HTTP: {} {}", r.status, r.text());
    rig.ephemeral(&t, "E2");
    let seq = rig.fx.publish(&t, "KEPT");
    asked.until(&["E1", "E2", "KEPT"]).await;
    assert_eq!(asked.marks(TYPING), ["E1", "E2"], "each once, in order");
    let first = asked.frames.iter().find(|f| f.event == TYPING).unwrap();
    assert_eq!(first.id, None, "the client's replay cursor does not move: {first:?}");
    assert_eq!(
        serde_json::from_str::<Value>(&first.data).unwrap(),
        json!({"$publisher": {"kind": "verb", "verb": "eph/{id}:say"}, "m": "E1"})
    );
    let kept = asked.frames.iter().find(|f| f.event == "note").unwrap();
    assert_eq!(kept.id, Some(seq), "a kept event on the same stream has its id");
    asked.assert_no_gap("a stream that keeps up");
}

/// A stream that did not ask, or asked with another value, gets no ephemeral event and no channel is made for it.
#[tokio::test]
async fn a_stream_that_did_not_ask_gets_nothing() {
    for query in ["", "?ephemeral=0", "?ephemeral=", "?ephemeral", "?ephemeral=true", "?ephemeral=11"] {
        let rig = Rig::new();
        let t = rig.topic("room").await;
        let mut plain = rig.open(&format!("{t}{query}")).await;
        rig.ephemeral(&t, "E1");
        assert!(rig.bus().ephemeral_channel(&t).is_none(), "{query:?}: the host holds nothing for the topic");

        // With a channel that another stream made, this one still gets nothing from it.
        let mut asked = rig.open(&format!("{t}?ephemeral=1")).await;
        rig.ephemeral(&t, "E2");
        asked.until(&["E2"]).await;
        rig.fx.publish(&t, "KEPT");
        plain.until(&["KEPT"]).await;
        assert!(plain.marks(TYPING).is_empty(), "{query:?}: {:?}", plain.frames);
    }
}

/// A subtree stream gets the ephemeral events of the topic it is open on, once each, and none of a descendant.
#[tokio::test]
async fn a_subtree_stream_gets_only_its_own_topics_ephemeral_events() {
    let rig = Rig::new();
    let (top, child) = (rig.topic("top").await, rig.topic("top/child").await);
    let mut plain = rig.open(&format!("{top}?scope=subtree")).await;
    let mut asked = rig.open(&format!("{top}?scope=subtree&ephemeral=1")).await;
    let mut direct = rig.open(&format!("{child}?ephemeral=1")).await;
    rig.ephemeral(&child, "CHILD");
    direct.until(&["CHILD"]).await;
    rig.ephemeral(&top, "TOP");
    rig.ephemeral(&top, "TOP-END");
    rig.fx.publish(&child, "KEPT-CHILD");
    rig.fx.publish(&top, "KEPT-TOP");
    asked.until(&["TOP-END", "KEPT-CHILD", "KEPT-TOP"]).await;
    assert_eq!(asked.marks(TYPING), ["TOP", "TOP-END"], "its own topic's, once each, and not the child's");
    plain.until(&["KEPT-CHILD", "KEPT-TOP"]).await;
    assert!(plain.marks(TYPING).is_empty(), "{:?}", plain.frames);
}

/// No verb subscription runs for it and no hook, where a kept event and a write do run them.
#[tokio::test]
async fn it_runs_no_verb_subscription_and_no_hook() {
    let rig = Rig::new();
    let t = rig.topic("room").await;
    let (ticks, hooks) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    rig.exec.register_native_verb("eph/{id}:tick", spec(VerbKind::Action, false), counting(&ticks));
    for hook in ["onCreate", "onChange", "onDelete"] {
        rig.exec.register_native_verb(&format!("{t}:{hook}"), spec(VerbKind::Action, false), counting(&hooks));
    }
    let body = json!({"topic": t, "target": "eph/1:tick"}).to_string();
    let made =
        rig.fx.call("POST", "/act/subscriptions", &rig.fx.alice, Some("application/json"), body.as_bytes()).await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.text());

    let mut tap = rig.bus().tap_subscribe();
    let mut asked = rig.open(&format!("{t}?ephemeral=1")).await;
    rig.ephemeral(&t, "E1");
    asked.until(&["E1"]).await;
    rig.fx.publish(&t, "KEPT");
    let mut tapped = Vec::new();
    while let Ok(ev) = tap.try_recv() {
        crate::registrations::deliver_event(&rig.fx.st, &ev).await;
        tapped.push(ev.name);
    }
    rig.fx.st.regs.firings_idle().await;
    assert_eq!(tapped, ["note"], "the delivery loop sees the kept event alone");
    assert_eq!(ticks.load(Ordering::SeqCst), 1, "control: the subscription ran for the kept event");

    assert_eq!(hooks.load(Ordering::SeqCst), 0, "no hook ran for an event");
    rig.fx.must_put(&rig.fx.alice, &t, r#"{"k":"w"}"#).await;
    assert_eq!(hooks.load(Ordering::SeqCst), 1, "control: the write ran the hook");
}

// ---- nothing is kept --------------------------------------------------------------------------------

/// More ephemeral events than the ring has places push nothing out: a client that reconnects gets the kept message
/// it missed and no gap, and neither the ring nor the durable log holds one of them.
#[tokio::test]
async fn hundreds_of_them_take_no_place_in_the_ring_or_the_log() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn Store> = Arc::new(FsStore::open(dir.path()).unwrap());
    let durable = Arc::new(EventBus::with_store(store.clone()));
    let rig = Rig::over(store.clone(), |e| e.set_event_bus(durable), |_| {});
    let t = rig.topic("room").await;
    let mut asked = rig.open(&format!("{t}?ephemeral=1")).await;
    let seen = rig.fx.publish(&t, "K1");
    let missed = rig.fx.publish(&t, "K2");
    for i in 0..300 {
        rig.ephemeral(&t, &format!("E{i}"));
    }
    asked.until(&["E299"]).await;
    assert!(!rig.kept(&t).contains(&TYPING.to_string()), "the ring: {:?}", rig.kept(&t));

    let mut again = rig.open(&format!("{t}?after={seen}")).await;
    rig.fx.publish(&t, "K3");
    again.until(&["K3"]).await;
    assert_eq!(again.marks("note"), ["K2", "K3"]);
    assert_eq!(again.frames[0].id, Some(missed), "{:?}", again.frames);
    again.assert_no_gap("nothing was pushed out");

    let log = || {
        let attrs = store.get_attrs("@events/log").expect("read the log");
        serde_json::to_string(&attrs).unwrap()
    };
    let deadline = std::time::Instant::now() + ARRIVES;
    while !log().contains("K3") {
        assert!(std::time::Instant::now() < deadline, "control: the log holds the kept event: {}", log().len());
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!log().contains(TYPING), "the log holds an ephemeral event");
}

/// Every way to resume with `ephemeral=1` replays kept events only, and what comes next arrives live.
#[tokio::test]
async fn a_resume_replays_kept_events_only() {
    let rig = Rig::new();
    let t = rig.topic("room").await;
    let mut first = rig.open(&format!("{t}?ephemeral=1")).await;
    let k1 = rig.fx.publish(&t, "K1");
    rig.ephemeral(&t, "E1");
    let k2 = rig.fx.publish(&t, "K2");
    rig.ephemeral(&t, "E2");
    first.until(&["K1", "K2", "E1", "E2"]).await;

    let asks = format!("{t}?ephemeral=1");
    for (what, uri, last, replayed) in [
        ("Last-Event-ID", asks.clone(), Some(k1), vec!["K2"]),
        ("?after", format!("{t}?after={k1}&ephemeral=1"), None, vec!["K2"]),
        ("no cursor", asks, None, vec!["K1", "K2"]),
    ] {
        let mut s = Sub::open(&rig.fx, &uri, last).await;
        let (end_e, end_k) = (format!("E-{what}"), format!("K-{what}"));
        rig.ephemeral(&t, &end_e);
        rig.fx.publish(&t, &end_k);
        s.until(&[&end_e, &end_k]).await;
        assert_eq!(s.marks(TYPING), [end_e], "{what}: no ephemeral event is replayed");
        let mut notes = s.marks("note");
        assert_eq!(notes.pop(), Some(end_k.clone()), "{what}");
        for m in replayed {
            assert!(notes.contains(&m.to_string()), "{what}: {m} is replayed: {notes:?}");
        }
        assert!(s.frames.iter().any(|f| f.id == Some(k2)), "{what}: with its id");
        s.assert_no_gap(what);
    }
}

// ---- the topic's channel ----------------------------------------------------------------------------

/// A stream that stops reading misses the oldest: it gets the newest 32 and no gap, what waits for it stays bounded,
/// and another stream of the topic loses nothing. The channel goes with the last stream.
#[tokio::test]
async fn a_stalled_stream_gets_the_newest_32_and_no_gap() {
    let rig = Rig::new();
    let t = rig.topic("room").await;
    let mut stalled = rig.open(&format!("{t}?ephemeral=1")).await;
    let mut reading = rig.open(&format!("{t}?ephemeral=1")).await;
    let all: Vec<String> = (0..40).map(|i| format!("i{i:02}")).collect();
    for m in &all {
        let data = json!({"m": m, "pad": "x".repeat(3900)}).to_string();
        assert_eq!(rig.say(EPHEMERAL, &t, TYPING, &data), "");
        reading.until(&[m]).await;
    }
    assert_eq!(reading.marks(TYPING), all, "the stream that reads gets each one");

    let ch = rig.bus().ephemeral_channel(&t).expect("the topic's channel");
    assert_eq!((ch.streams, ch.waiting), (2, 32), "32 wait for the stalled stream and no more");
    assert!(ch.bytes >= 32 * 3900 && ch.bytes <= 32 * (4096 + 256), "one copy of 32 events: {} bytes", ch.bytes);

    rig.fx.publish(&t, "KEPT");
    stalled.until(&["i39", "KEPT"]).await;
    assert_eq!(stalled.marks(TYPING), all[8..], "the newest 32, in order");
    stalled.assert_no_gap("a stream that fell behind is not told");

    drop(stalled);
    drop(reading);
    let deadline = std::time::Instant::now() + ARRIVES;
    while rig.bus().ephemeral_channel(&t).is_some() {
        assert!(std::time::Instant::now() < deadline, "the channel outlives the last stream");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// The first receiver of a topic makes its channel and the last one takes it away; a publish makes none, and a
/// receiver never gets what was published before it.
#[tokio::test]
async fn a_channel_lives_from_the_first_receiver_to_the_last() {
    let rig = Rig::new();
    let (t, other) = (rig.topic("room").await, rig.topic("other").await);
    let bus = rig.bus();
    let streams = |topic: &str| bus.ephemeral_channel(topic).map(|c| c.streams);
    rig.ephemeral(&t, "BEFORE");
    assert_eq!(streams(&t), None, "a publish makes no channel");

    let mut a = bus.subscribe_ephemeral(&t);
    assert!(a.try_recv().is_none(), "nothing from before");
    let b = bus.subscribe_ephemeral(&t);
    assert_eq!((streams(&t), streams(&other)), (Some(2), None));
    rig.ephemeral(&other, "ELSEWHERE");
    rig.ephemeral(&t, "E1");
    assert!(a.try_recv().expect("the topic's own event").data.contains("E1"));
    drop(a);
    assert_eq!(streams(&t), Some(1), "one is left");
    drop(b);
    assert_eq!(streams(&t), None, "gone with the last");

    let mut later = bus.subscribe_ephemeral(&t);
    assert!(later.try_recv().is_none(), "a new channel holds nothing of the old one");
}

/// Two receivers get one shared copy of an event, and a receiver that is 33 behind misses exactly the oldest.
#[tokio::test]
async fn receivers_share_one_copy_and_at_most_32_wait() {
    let rig = Rig::new();
    let t = rig.topic("room").await;
    let bus = rig.bus();
    let (mut a, mut b) = (bus.subscribe_ephemeral(&t), bus.subscribe_ephemeral(&t));
    rig.ephemeral(&t, "E");
    assert!(Arc::ptr_eq(&a.try_recv().expect("a's"), &b.try_recv().expect("b's")), "one shared copy");

    for (sent, first) in [(32, "i00"), (33, "i01")] {
        for i in 0..sent {
            rig.ephemeral(&t, &format!("i{i:02}"));
        }
        let waiting = bus.ephemeral_channel(&t).expect("the channel").waiting;
        assert_eq!(waiting, 32, "{sent} sent");
        let mut got = Vec::new();
        while let Some(ev) = a.try_recv() {
            got.push(ev);
        }
        assert_eq!(got.len(), 32, "{sent} sent");
        assert!(got[0].data.contains(first), "{sent} sent: the oldest left is {first}: {}", got[0].data);
        while b.try_recv().is_some() {}
        assert_eq!(bus.ephemeral_channel(&t).expect("the channel").waiting, 0, "both have read all");
    }
}

// ---- the checks it shares with publish --------------------------------------------------------------

/// One call that both functions must refuse alike.
struct Refused {
    what: &'static str,
    route: &'static str,
    caller: &'static str,
    scope: Option<&'static str>,
    topic: String,
    name: String,
    data: &'static str,
    code: &'static str,
}

/// Each refusal of `publish` is the refusal of `publish-ephemeral`, code and detail, and a refused event reaches
/// nobody.
#[tokio::test]
async fn each_refusal_of_publish_is_a_refusal_of_publish_ephemeral() {
    let rig = Rig::new();
    let t = rig.topic("open").await;
    let listed = rig.fx.p("listed");
    let list = json!({"k": "v", "$policy": {"read": ["public"], "write": ["public"], "publish": ["owner"]}});
    rig.fx.must_put(&rig.fx.alice, &listed, &list.to_string()).await;
    let mut streams = [rig.bus().subscribe_ephemeral(&t), rig.bus().subscribe_ephemeral(&listed)];

    let row = |what, code| Refused {
        what,
        route: SAY,
        caller: "alice",
        scope: None,
        topic: t.clone(),
        name: TYPING.into(),
        data: "{}",
        code,
    };
    let mut rows = vec![
        Refused { route: "eph/1:peek", ..row("a function", "forbidden-side-effect") },
        Refused { route: "eph/1:ungranted", ..row("no grant", "forbidden") },
        Refused { scope: Some("none"), ..row("the write scope", "forbidden") },
        Refused { topic: "a/".repeat(MAX_TOPIC_BYTES), ..row("a long topic", "invalid-input") },
        Refused { topic: "@host/x".into(), ..row("a reserved topic", "invalid-input") },
        Refused { topic: String::new(), ..row("no topic", "invalid-input") },
        Refused { topic: "a\0b".into(), ..row("a topic with U+0000", "invalid-input") },
        Refused { name: String::new(), ..row("no name", "invalid-input") },
        Refused { name: "n".repeat(129), ..row("a long name", "invalid-input") },
        Refused { name: "a\nb".into(), ..row("a name with a control character", "invalid-input") },
        Refused { topic: listed.clone(), caller: "bob", ..row("the publish list", "forbidden") },
        Refused { data: "[1]", ..row("data that is no object", "invalid-input") },
        Refused { data: "hi", ..row("data that is no JSON", "invalid-input") },
        Refused { data: r#"{"$publisher":1}"#, ..row("data with a member of the host's", "invalid-input") },
    ];
    for name in RESERVED_EVENT_NAMES {
        rows.push(Refused { name: name.into(), ..row("a reserved name", "forbidden") });
    }
    for r in &rows {
        let scope = r.scope.map(|s| Arc::new(WriteScope::parse_value(s).expect("a valid scope")));
        let [kept, ephemeral] = [PUBLISH, EPHEMERAL].map(|f| {
            let input = json!({"f": f, "t": r.topic, "n": r.name, "d": r.data});
            with_invoke_write_scope(scope.clone(), || rig.run(r.route, r.caller, &input))
        });
        assert_eq!(kept.split('|').next(), Some(r.code), "{} {:?}: publish: {kept}", r.what, r.name);
        assert_eq!(ephemeral, kept, "{} {:?}: the two functions differ", r.what, r.name);
    }

    for (s, topic) in streams.iter_mut().zip([&t, &listed]) {
        rig.ephemeral(topic, "AFTER");
        let next = s.try_recv().expect("an accepted event arrives");
        assert!(next.data.contains("AFTER"), "a refused event was delivered: {next:?}");
    }
}

/// Where a call is wrong in several ways, both functions name the same fault, so the checks run in one order.
#[tokio::test]
async fn the_checks_run_in_the_order_of_publish() {
    let rig = Rig::new();
    let t = rig.topic("open").await;
    let hidden = rig.fx.p("hidden");
    rig.fx.must_put(&rig.fx.alice, &hidden, &obj(&["owner"])).await;
    let long = "a/".repeat(MAX_TOPIC_BYTES);
    let absent = rig.fx.p("absent");
    let mut answers = BTreeSet::new();
    for route in [SAY, "eph/1:ungranted", "eph/1:peek"] {
        for caller in ["alice", "bob"] {
            for scope in [None, Some("none")] {
                for topic in [t.as_str(), &hidden, &absent, "@host/x", &long] {
                    for name in [TYPING, "gap", ""] {
                        for data in ["", "{}", "[1]", r#"{"$x":1}"#] {
                            let held = scope.map(|s| Arc::new(WriteScope::parse_value(s).expect("a valid scope")));
                            let [kept, ephemeral] = [PUBLISH, EPHEMERAL].map(|f| {
                                let input = json!({"f": f, "t": topic, "n": name, "d": data});
                                with_invoke_write_scope(held.clone(), || rig.run(route, caller, &input))
                            });
                            assert_eq!(ephemeral, kept, "{route} {caller} {scope:?} {topic:.40} {name:?} {data:?}");
                            answers.insert(kept);
                        }
                    }
                }
            }
        }
    }
    assert!(answers.contains(""), "control: some calls are accepted");
    assert!(answers.len() >= 8, "control: the calls reach different checks: {answers:?}");
}

/// Data of `edge` bytes as sent, `$publisher` included, is accepted and one byte more is refused. Returns what
/// `publish` answers to the same byte more.
async fn assert_edge(rig: &Rig, edge: usize) -> String {
    let t = rig.topic("edge").await;
    let mut rx = rig.bus().subscribe_ephemeral(&t);
    let data = |pad: usize| format!(r#"{{"p":"{}"}}"#, "x".repeat(pad));
    assert_eq!(rig.say(EPHEMERAL, &t, TYPING, &data(0)), "");
    let pad = edge - rx.try_recv().expect("the short event").data.len();
    assert_eq!(rig.say(EPHEMERAL, &t, TYPING, &data(pad)), "", "{edge} bytes pass");
    assert_eq!(rx.try_recv().expect("the event of the largest size").data.len(), edge);
    let over = rig.say(EPHEMERAL, &t, TYPING, &data(pad + 1));
    assert_eq!(over.split('|').next(), Some("payload-too-large"), "{} bytes: {over}", edge + 1);
    rig.ephemeral(&t, "AFTER");
    assert!(rx.try_recv().expect("the next event").data.contains("AFTER"), "the refused event was delivered");
    rig.say(PUBLISH, &t, "note", &data(pad + 1))
}

#[tokio::test]
async fn data_of_4096_bytes_as_sent_passes_and_4097_fails() {
    let kept = assert_edge(&Rig::new(), 4096).await;
    assert_eq!(kept, "", "the smaller cap is the ephemeral one's alone");
}

/// The body of [`the_hosts_own_data_cap_holds_where_it_is_smaller`]: the host reads its cap once in a process.
#[tokio::test]
async fn small_cap_child() {
    if std::env::var_os(SMALL_CAP_CHILD).is_none() {
        return;
    }
    let kept = assert_edge(&Rig::new(), 1000).await;
    assert_eq!(kept.split('|').next(), Some("payload-too-large"), "the host's cap is 1000 for publish too: {kept}");
    println!("SMALL-CAP-HELD");
}

#[test]
fn the_hosts_own_data_cap_holds_where_it_is_smaller() {
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "tests::ephemeral_event_tests::small_cap_child", "--nocapture", "--test-threads=1"])
        .env(SMALL_CAP_CHILD, "1")
        .env("RESTACT_EVENT_MAX_DATA_BYTES", "1000")
        .output()
        .expect("spawn the child");
    let text = String::from_utf8_lossy(&out.stdout);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success() && text.contains("SMALL-CAP-HELD"), "{:?}\n{text}\n{err}", out.status);
}

/// Ephemeral bytes count toward what one invocation may publish, as kept ones do.
#[tokio::test]
async fn one_invocation_may_publish_no_more_than_with_publish() {
    let rig = Rig::new();
    let t = rig.topic("room").await;
    let data = json!({"p": "x".repeat(3900)}).to_string();
    let max = crate::events::ring_max_bytes() / 3900 + 2;
    let [kept, ephemeral] = [PUBLISH, EPHEMERAL]
        .map(|f| rig.run("eph/1:flood", "alice", &json!({"f": f, "t": t, "n": TYPING, "d": data, "max": max})));
    assert!(kept.ends_with(" payload-too-large"), "control: publish reaches the total: {kept}");
    assert_eq!(ephemeral, kept);
}

// ---- every delivery is judged -----------------------------------------------------------------------

/// What happens to the topic while an event waits for a stream.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Step {
    Delete,
    Create,
    /// bob may no longer read it.
    Narrow,
    /// bob may read it again.
    Restore,
    /// Another reader is added; bob may read it throughout.
    AddReader,
}

impl Rig {
    pub(crate) async fn step(&self, topic: &str, step: Step) {
        let read: &[&str] = match step {
            Step::Delete => {
                let r = self.fx.call("DELETE", &format!("/act/{topic}"), &self.fx.alice, None, b"").await;
                assert!(r.status.is_success(), "DELETE: {} {}", r.status, r.text());
                return;
            }
            Step::Narrow => &["owner"],
            Step::Create | Step::Restore => &["owner", "sub:bob"],
            Step::AddReader => &["owner", "sub:bob", "sub:carol"],
        };
        self.fx.must_put(&self.fx.alice, topic, &obj(read)).await;
    }
}

/// An event that waits while its topic is deleted or its readers change is judged when the stream takes it: by the
/// read gate, by the deletion floor and by the authorization floor. The drop causes no gap.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_event_that_waited_is_judged_when_the_stream_takes_it() {
    use Step::*;
    struct Case {
        what: &'static str,
        /// Before the stream takes the event.
        before: &'static [Step],
        /// After it has judged the event.
        after: &'static [Step],
        arrives: bool,
        /// Whether the changes withhold a kept event of their own, which does cause a gap.
        kept_gap: bool,
    }
    let case = |what, before, after, arrives, kept_gap| Case { what, before, after, arrives, kept_gap };
    let cases = [
        case("control: untouched", &[][..], &[][..], true, false),
        case("deleted", &[Delete], &[Create], false, true),
        case("deleted and created again", &[Delete, Create], &[], false, true),
        case("narrowed", &[Narrow], &[Restore], false, true),
        case("narrowed and restored", &[Narrow, Restore], &[], false, true),
        case("a reader added", &[AddReader], &[], false, false),
    ];
    for c in cases {
        let rig = Rig::one_permit();
        let t = rig.topic("room").await;
        let mut bob = rig.open(&format!("{t}?ephemeral=1")).await;
        bob.judged(&rig, &t).await;
        rig.ephemeral(&t, "WAITED");
        let waiting = rig.bus().ephemeral_channel(&t).expect("the channel").waiting;
        assert_eq!(waiting, 1, "{}: the event is held before its delivery", c.what);
        for s in c.before {
            rig.step(&t, *s).await;
        }
        bob.judged(&rig, &t).await;
        for s in c.after {
            rig.step(&t, *s).await;
        }
        rig.ephemeral(&t, "AFTER");
        bob.until(&["AFTER"]).await;
        assert_eq!(bob.has("WAITED"), c.arrives, "{}: {:?}", c.what, bob.frames);
        if !c.kept_gap {
            rig.fx.publish(&t, "KEPT");
            bob.until(&["KEPT"]).await;
            bob.assert_no_gap(c.what);
        }
    }
}

/// The same while the stream already holds the event and its gate waits for a read permit.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_event_whose_gate_waits_is_judged_on_what_is_stored_then() {
    for steps in [&[][..], &[Step::Narrow, Step::Restore], &[Step::Delete, Step::Create]] {
        let rig = Rig::one_permit();
        let t = rig.topic("room").await;
        let mut bob = rig.open(&format!("{t}?ephemeral=1")).await;
        bob.judged(&rig, &t).await;
        let permit = rig.fx.st.read_limiter.acquire(false, "").await.unwrap_or_else(|_| panic!("the only permit"));
        rig.ephemeral(&t, "WAITED");
        bob.taken(&rig, &t).await;
        assert!(!bob.has("WAITED"), "{steps:?}: the gate waits for the permit");
        for s in steps {
            rig.step(&t, *s).await;
        }
        drop(permit);
        rig.ephemeral(&t, "AFTER");
        bob.until(&["AFTER"]).await;
        assert_eq!(bob.has("WAITED"), steps.is_empty(), "{steps:?}: {:?}", bob.frames);
    }
}

// ---- the switch -------------------------------------------------------------------------------------

/// With events off the token is gone, and a call is still checked, succeeds and reaches nobody.
#[tokio::test]
async fn with_events_off_the_token_is_gone_and_a_call_only_checks_its_input() {
    let token = "ephemeral-events".to_string();
    assert!(Rig::new().features().contains(&token), "control: advertised with events on");

    let rig = Rig::over(Arc::new(MemStore::new()), |e| e.set_events_enabled(false), |st| st.events_enabled = false);
    assert!(!rig.features().contains(&token), "withdrawn with the other event tokens");
    let t = rig.topic("room").await;
    let mut rx = rig.bus().subscribe_ephemeral(&t);
    let over = json!({"p": "x".repeat(4096)}).to_string();
    for (topic, name, data, code) in [
        (t.as_str(), TYPING, "{}", ""),
        (&t, "gap", "{}", "forbidden"),
        (&t, "", "{}", "invalid-input"),
        ("@host/x", TYPING, "{}", "invalid-input"),
        (&t, TYPING, "[1]", "invalid-input"),
        (&t, TYPING, &over, "payload-too-large"),
    ] {
        let got = rig.say(EPHEMERAL, topic, name, data);
        assert_eq!(got.split('|').next(), Some(code), "{topic} {name:?} {data:.20}: {got}");
    }
    assert!(rx.try_recv().is_none(), "the accepted call published");
    assert!(rig.kept(&t).is_empty(), "{:?}", rig.kept(&t));
}

// ---- a reset ----------------------------------------------------------------------------------------

#[tokio::test]
async fn a_reset_ends_a_stream_that_asked() {
    let rig = Rig::new();
    let t = rig.topic("room").await;
    let mut asked = rig.open(&format!("{t}?ephemeral=1")).await;
    rig.bus().reset();
    asked.ends().await;
}

/// The reset closes the topic's channel and no channel the stream takes after it; the response ends all the same.
#[tokio::test]
async fn a_reset_between_the_two_subscriptions_ends_the_stream() {
    for query in ["?ephemeral=1", "?scope=subtree", "?scope=subtree&ephemeral=1"] {
        let rig = Rig::new();
        let t = rig.topic("room").await;
        let bus = rig.bus();
        rig.bus().after_next_subscribe_live(move || bus.reset());
        let mut asked = rig.open(&format!("{t}{query}")).await;
        if query.contains("ephemeral") {
            assert!(rig.bus().ephemeral_channel(&t).is_some(), "{query}: the stream subscribed after the reset");
        }
        asked.ends().await;
    }
}

// ---- a restart --------------------------------------------------------------------------------------

/// A reown stamps a mark past the ephemeral numbers and publishes nothing; a restart resumes at or above it, so the
/// object's later events are not withheld.
#[tokio::test]
async fn a_reown_after_ephemeral_events_does_not_outrun_a_restart() {
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let durable = store.clone();
    let set = move |e: &mut WasmtimeExecutor| e.set_event_bus(Arc::new(EventBus::with_store(durable)));
    let rig = Rig::over(store.clone(), set, |_| {});
    let t = rig.topic("room").await;
    let kept = rig.fx.publish(&t, "KEPT");
    let _stream = rig.bus().subscribe_ephemeral(&t);
    for _ in 0..1000 {
        rig.bus().publish_ephemeral(&t, TYPING, "{}", None);
    }
    rig.fx.reown("alice", "carol", &t).await;
    let stored = rig.fx.stored(&t);
    let mark = stored.get(crate::replay_floor::ATTR).and_then(|v| v.as_str()).expect("a mark");
    let mark: u64 = mark.rsplit(':').next().and_then(|n| n.parse().ok()).expect("a number");
    assert!(mark >= kept + 1000, "control: the mark is past the ephemeral numbers: {mark}");

    let next = EventBus::with_store(store.clone());
    assert!(next.replay_mark().expect("mark").1 >= mark, "the counter resumes below the mark");
    assert!(next.floor_basis().expect("basis").1 >= mark);
    assert!(crate::events::durable_mark(&*store).expect("readable").expect("a log").1 >= mark);
    assert!(next.publish(&t, "note", "{}").seq > mark);
}
