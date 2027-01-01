//! Site checks on the events an open stream sends (ADR-0221).
//!
//! A stream judges its events one at a time and in order, so a later frame's arrival shows that every earlier
//! event was decided, and an absent one needs no sleep.
//!
//! cargo test -p restactd --lib site_checks_event
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::ThreadId;
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use futures_util::StreamExt;
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::events::Event;
use crate::policy::{PreDeleteRead, ReadAtom};
use crate::site_checks::{Hook, Scope, SiteKind, SiteResult};
use crate::store::Store;
use crate::tests::grants_tests::token;
use crate::tests::site_checks_support::*;
use crate::wasm_exec::{NativeCtx, NativeHandler, VerbKind};
use crate::HostBuilder;

pub(super) const TOPIC: &str = "club/room";
const MARKER: &str = "kumquat";
pub(super) const MARKED: &str = r#"{"say":"kumquat"}"#;
pub(super) const PLAIN: &str = r#"{"say":"hello"}"#;
const ARRIVES: Duration = Duration::from_secs(15);

fn accept(_: &Seen) -> bool {
    true
}

fn refuse(_: &Seen) -> bool {
    false
}

fn refuse_marker(s: &Seen) -> bool {
    !s.holds(MARKER)
}

/// Stores an object of `owner`'s at `path`, read by whom `read` names. It goes straight to the store: a write
/// through the engine stamps a replay floor from the engine's own bus, which this state does not share.
fn put(store: &dyn Store, path: &str, owner: &str, read: &str) {
    let policy = json!({"read": [read], "write": ["owner"]}).to_string();
    let attrs: crate::store::Attrs =
        [("$owner".to_string(), Value::from(owner)), ("$policy".to_string(), Value::from(policy))]
            .into_iter()
            .collect();
    store.put_attrs(path, &attrs).expect("put");
}

pub(super) fn seed(site: &Site, path: &str, read: &str) {
    put(&*site.st.store, path, "alice", read);
}

/// Marks an authorization change on [`TOPIC`] that withholds its events up to `seq`.
fn floor_marker(site: &Site) -> impl Fn(u64) + Send + Sync + 'static {
    let store = site.st.store.clone();
    let (epoch, _) = site.exec.event_bus().floor_basis().expect("an in-process bus");
    move |seq| {
        let mut attrs = store.get_attrs(TOPIC).expect("get");
        crate::replay_floor::stamp(&mut attrs, &(epoch.clone(), seq));
        store.put_attrs(TOPIC, &attrs).expect("put");
    }
}

/// What a test does to the host while a hook judges an event, set once the host exists.
type Meanwhile = Arc<OnceLock<Box<dyn Fn(&Seen) + Send + Sync>>>;

fn meanwhile(log: &Log, accept: fn(&Seen) -> bool) -> (Site, Meanwhile) {
    let change = Meanwhile::default();
    let then = change.clone();
    let hook = move |s: &Seen| {
        if let Some(change) = then.get() {
            change(s);
        }
        accept(s)
    };
    (world(check_events(HostBuilder::new(), Scope::under("club"), log, hook)), change)
}

fn names(log: &Log) -> Vec<String> {
    log.all().into_iter().filter_map(|s| s.name).collect()
}

fn world(b: HostBuilder) -> Site {
    let site = host(b);
    seed(&site, TOPIC, "public");
    site
}

/// A host whose check under `club` judges events.
fn checked(log: &Log, accept: fn(&Seen) -> bool) -> Site {
    world(check_events(HostBuilder::new(), Scope::under("club"), log, accept))
}

pub(super) fn publish(site: &Site, topic: &str, name: &str, data: &str) -> Event {
    site.st.event_bus.publish(topic, name, data)
}

/// The `gap` the bus signals itself: no part of the topic's history.
pub(super) fn publish_gap(site: &Site, topic: &str) {
    let gap = Event { topic: topic.into(), name: "gap".into(), data: "{}".into(), ..Default::default() };
    site.st.event_bus.publish_local(gap);
}

/// An open event stream.
pub(super) struct Frames {
    body: std::pin::Pin<Box<dyn futures_util::Stream<Item = Result<axum::body::Bytes, axum::Error>> + Send>>,
    unread: String,
}

impl Frames {
    /// The next frame that names an event; keep-alive comments are passed over.
    pub(super) async fn frame(&mut self) -> String {
        let deadline = tokio::time::Instant::now() + ARRIVES;
        loop {
            if let Some(end) = self.unread.find("\n\n") {
                let frame: String = self.unread.drain(..end + 2).collect();
                if frame.contains("event: ") {
                    return frame;
                }
                continue;
            }
            match tokio::time::timeout_at(deadline, self.body.next()).await {
                Ok(Some(Ok(b))) => self.unread.push_str(&String::from_utf8_lossy(&b)),
                _ => panic!("no further frame arrived"),
            }
        }
    }

    /// Every frame up to and including the first of the event `name`.
    pub(super) async fn through(&mut self, name: &str) -> Vec<String> {
        let line = format!("event: {name}\n");
        let mut frames = Vec::new();
        loop {
            frames.push(self.frame().await);
            if frames.last().is_some_and(|f| f.contains(&line)) {
                return frames;
            }
        }
    }
}

pub(super) async fn open(site: &Site, uri: &str, who: &str, last_event_id: Option<u64>) -> Frames {
    open_as(site, uri, Some(who), last_event_id).await
}

/// [`open`] that may carry no credential.
pub(super) async fn open_as(site: &Site, uri: &str, who: Option<&str>, last_event_id: Option<u64>) -> Frames {
    let mut b = Request::builder()
        .method("GET")
        .uri(uri)
        .header(header::HOST, "localhost")
        .header(header::ACCEPT, "text/event-stream");
    if let Some(who) = who {
        b = b.header(header::AUTHORIZATION, format!("Bearer {}", token(who)));
    }
    if let Some(id) = last_event_id {
        b = b.header("last-event-id", id.to_string());
    }
    let router = crate::build_router(site.st.clone(), Vec::new());
    let resp = router.oneshot(b.body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "{uri}: the stream opens");
    Frames { body: Box::pin(resp.into_body().into_data_stream()), unread: String::new() }
}

/// The frames are those of `events`, in order, each with its id.
#[track_caller]
fn assert_sent(frames: &[String], events: &[&Event]) {
    assert_eq!(frames.len(), events.len(), "{frames:?}");
    for (frame, ev) in frames.iter().zip(events) {
        assert!(frame.contains(&format!("id: {}\n", ev.seq)), "{frames:?}");
        assert!(frame.contains(&format!("event: {}\n", ev.name)), "{frames:?}");
        assert!(frame.contains(&format!("data: {}\n", ev.data)), "{frames:?}");
    }
}

#[tokio::test]
async fn a_refused_live_event_is_left_out() {
    let log = Log::default();
    let site = checked(&log, refuse_marker);
    let mut f = open(&site, "/act/club/room", "alice", None).await;
    publish(&site, TOPIC, "ping", MARKED);
    let pong = publish(&site, TOPIC, "pong", PLAIN);
    assert_sent(&f.through("pong").await, &[&pong]);
    let seen = log.all();
    assert_eq!(seen.len(), 2, "one call per event: {seen:?}");
    let first = &seen[0];
    assert_eq!((first.kind, first.route.as_str(), first.name.as_deref()), (SiteKind::Event, TOPIC, Some("ping")));
    assert_eq!(first.bytes, MARKED.as_bytes());
    assert!(first.time_left <= Duration::from_secs(2), "an event has 2 s: {:?}", first.time_left);
}

#[tokio::test]
async fn a_refused_replayed_event_is_left_out_and_the_cursor_moves_on() {
    let log = Log::default();
    let site = checked(&log, refuse_marker);
    let a = publish(&site, TOPIC, "a", PLAIN);
    publish(&site, TOPIC, "b", MARKED);
    let c = publish(&site, TOPIC, "c", PLAIN);
    let mut f = open(&site, "/act/club/room", "alice", None).await;
    assert_sent(&f.through("c").await, &[&a, &c]);
    assert_eq!(log.count(), 3, "each replayed event was judged");
    drop(f);

    let mut f = open(&site, "/act/club/room", "alice", Some(c.seq)).await;
    let d = publish(&site, TOPIC, "d", PLAIN);
    assert_sent(&f.through("d").await, &[&d]);
    assert_eq!(log.count(), 4, "nothing before the cursor was judged again");
}

#[tokio::test]
async fn a_reconnect_after_a_dropped_event_repeats_nothing_and_brings_nothing_back() {
    let log = Log::default();
    let site = checked(&log, refuse_marker);
    let mut f = open(&site, "/act/club/room", "alice", None).await;
    let a = publish(&site, TOPIC, "a", PLAIN);
    assert_sent(&f.through("a").await, &[&a]);
    drop(f);
    publish(&site, TOPIC, "b", MARKED);

    // The last id seen precedes the dropped event, so it is replayed to the check and dropped again.
    let before = log.count();
    let mut f = open(&site, "/act/club/room", "alice", Some(a.seq)).await;
    let c = publish(&site, TOPIC, "c", PLAIN);
    assert_sent(&f.through("c").await, &[&c]);
    assert_eq!(log.count(), before + 2, "the dropped event and the new one were judged");
}

#[tokio::test]
async fn a_replayed_event_is_judged_when_it_is_polled() {
    let log = Log::default();
    let site = checked(&log, accept);
    let events: Vec<Event> = ["a", "b", "c"].into_iter().map(|n| publish(&site, TOPIC, n, PLAIN)).collect();
    let mut f = open(&site, "/act/club/room", "alice", None).await;
    assert_eq!(log.count(), 0, "opening judges nothing");
    assert_sent(&[f.frame().await], &[&events[0]]);
    assert_eq!(log.count(), 1, "one event was judged for one frame");
    assert_sent(&f.through("c").await, &[&events[1], &events[2]]);
    assert_eq!(log.count(), 3);
}

#[tokio::test]
async fn a_refused_subtree_event_is_left_out() {
    let log = Log::default();
    // The rules are those of the event's topic, not of the subscribed one.
    let site = world(check_events(HostBuilder::new(), Scope::under("club/room/a"), &log, refuse_marker));
    seed(&site, "club/room/a", "public");
    seed(&site, "club/room/b", "public");
    let mut f = open(&site, "/act/club/room?scope=subtree", "alice", None).await;
    publish(&site, "club/room/a", "ping", MARKED);
    publish(&site, "club/room/b", "other", MARKED);
    publish(&site, "club/room/a", "pong", PLAIN);
    let frames = f.through("pong").await;
    assert_eq!(frames.len(), 2, "the uncovered sibling and the accepted event: {frames:?}");
    assert!(frames[0].contains("event: other\n"), "{frames:?}");
    let routes: Vec<String> = log.all().iter().map(|s| s.route.clone()).collect();
    assert_eq!(routes, ["club/room/a", "club/room/a"]);
}

#[tokio::test]
async fn an_on_delete_event_is_judged_off_the_runtime() {
    let log = Log::default();
    let threads: Arc<Mutex<Vec<ThreadId>>> = Arc::default();
    let hook = {
        let (log, threads) = (log.clone(), threads.clone());
        Hook::new(move |r: &SiteResult<'_>| {
            threads.lock().unwrap().push(std::thread::current().id());
            refuse_marker(&log.record(r))
        })
        .skip(JUDGES_EVENTS)
    };
    let site = world(HostBuilder::new().register_site_check(Scope::under("club"), REV, hook));
    // A current-thread runtime: this thread is its only worker.
    let runtime = std::thread::current().id();
    let delete = |data: &str| {
        let readers = Arc::new(PreDeleteRead::from_atoms(vec![ReadAtom::Everyone]));
        site.st.event_bus.publish_delete(TOPIC, "onDelete", data, readers)
    };
    let mut f = open(&site, "/act/club/room", "alice", None).await;

    let kept = delete(PLAIN);
    assert_sent(&f.through("onDelete").await, &[&kept]);
    delete(MARKED);
    let after = publish(&site, TOPIC, "ping", PLAIN);
    assert_sent(&f.through("ping").await, &[&after]);

    let names: Vec<Option<String>> = log.all().into_iter().map(|s| s.name).collect();
    assert_eq!(names, ["onDelete", "onDelete", "ping"].map(|n| Some(n.to_string())));
    let threads = threads.lock().unwrap();
    assert_eq!(threads.len(), 3);
    assert!(threads.iter().all(|t| *t != runtime), "a check ran on the runtime thread");
}

#[tokio::test]
async fn the_name_is_in_strings() {
    let log = Log::default();
    let site = checked(&log, accept);
    let mut f = open(&site, "/act/club/room", "alice", None).await;
    publish(&site, TOPIC, "say", r#"{"b":"y","a":"x"}"#);
    f.through("say").await;
    let s = log.only();
    assert_eq!((s.kind, s.route.as_str(), s.name.as_deref()), (SiteKind::Event, TOPIC, Some("say")));
    assert_eq!(s.strings, Some(["say", "a", "x", "b", "y"].map(str::to_string).to_vec()));
    assert_eq!(s.media_type, "application/json");
    assert_eq!(s.value, Some(json!({"a": "x", "b": "y"})));
    assert_eq!((s.code, s.message, s.status, s.headers), (None, None, None, None));
}

#[tokio::test]
async fn an_empty_payload_is_judged_as_it_is_sent() {
    let log = Log::default();
    let site = checked(&log, accept);
    let mut f = open(&site, "/act/club/room", "alice", None).await;
    publish(&site, TOPIC, "ping", "");
    let frames = f.through("ping").await;
    assert!(frames[0].contains("data: {}\n"), "{frames:?}");
    let s = log.only();
    assert_eq!((s.bytes.as_slice(), s.value), (b"{}".as_slice(), Some(json!({}))));
    assert_eq!(s.strings, Some(vec!["ping".to_string()]));
}

#[tokio::test]
async fn each_subscriber_is_the_caller() {
    let log = Log::default();
    let site = checked(&log, |s| !(s.holds(MARKER) && s.caller.subject.as_deref() == Some("bob")));
    let mut alice = open(&site, "/act/club/room", "alice", None).await;
    let mut bob = open(&site, "/act/club/room", "bob", None).await;
    let ping = publish(&site, TOPIC, "ping", MARKED);
    let pong = publish(&site, TOPIC, "pong", PLAIN);
    assert_sent(&alice.through("pong").await, &[&ping, &pong]);
    assert_sent(&bob.through("pong").await, &[&pong]);
    let mut callers: Vec<Option<String>> = log.all().into_iter().map(|s| s.caller.subject).collect();
    callers.sort();
    assert_eq!(callers, ["alice", "alice", "bob", "bob"].map(|c| Some(c.to_string())));
}

#[tokio::test]
async fn a_failed_or_late_hook_drops_one_event() {
    let log = Log::default();
    let hook = {
        let log = log.clone();
        Hook::new(move |r: &SiteResult<'_>| -> Result<bool, String> {
            let s = log.record(r);
            match s.name.as_deref() {
                Some("panics") => panic!("the check panics"),
                Some("errs") => Err("the check errs".into()),
                Some("late") => {
                    outwait(s.deadline);
                    Ok(true)
                }
                _ => Ok(true),
            }
        })
        .skip(JUDGES_EVENTS)
    };
    let site = world(HostBuilder::new().register_site_check(Scope::under("club"), REV, hook));
    let mut f = open(&site, "/act/club/room", "alice", None).await;
    publish(&site, TOPIC, "panics", PLAIN);
    publish(&site, TOPIC, "errs", PLAIN);
    publish(&site, TOPIC, "late", PLAIN);
    let fine = publish(&site, TOPIC, "fine", PLAIN);
    // No `gap`: a client that resumed would only have the event dropped again.
    assert_sent(&f.through("fine").await, &[&fine]);
    let seen = log.all();
    assert_eq!(seen.len(), 4, "{seen:?}");
    // Each event has its own deadline, set when it is judged: the next one's is a whole 2 s after the late one's,
    // however slowly this runs.
    assert!(seen[3].deadline >= seen[2].deadline + Duration::from_secs(2), "{seen:?}");
    assert!(seen.iter().all(|s| s.time_left <= Duration::from_secs(2)), "{seen:?}");
}

#[tokio::test]
async fn gap_and_host_topics_call_no_hook() {
    let log = Log::default();
    let site = world(check_events(HostBuilder::new(), Scope::under("/"), &log, refuse));
    let mut host_topic = open(&site, "/act/@host/probe", "alice", None).await;
    publish(&site, "@host/probe", "ping", "{}");
    host_topic.through("ping").await;

    let mut f = open(&site, "/act/club/room", "alice", None).await;
    publish_gap(&site, TOPIC);
    f.through("gap").await;
    assert_eq!(log.count(), 0, "{:?}", log.all());

    // The check does judge this topic.
    publish(&site, TOPIC, "ping", PLAIN);
    publish_gap(&site, TOPIC);
    let frames = f.through("gap").await;
    assert_eq!(frames.len(), 1, "the refused event is left out: {frames:?}");
    assert_eq!(log.count(), 1);
}

#[tokio::test]
async fn a_subscription_target_gets_an_event_the_stream_leaves_out() {
    let log = Log::default();
    let ran = Arc::new(AtomicUsize::new(0));
    let handler: NativeHandler = {
        let ran = ran.clone();
        Arc::new(move |_: &mut NativeCtx| {
            ran.fetch_add(1, Ordering::SeqCst);
            Ok(b"{}".to_vec())
        })
    };
    let b = HostBuilder::new().register_native_verb("zz:tick", spec(VerbKind::Action), handler);
    let site = world(check_events(b, Scope::under("club"), &log, refuse));
    let body = json!({"topic": TOPIC, "target": "zz:tick"});
    let made = req(&site, "POST", "/act/subscriptions", &[], Some(body)).await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.text);

    let mut f = open(&site, "/act/club/room", "alice", None).await;
    let ping = publish(&site, TOPIC, "ping", PLAIN);
    assert_eq!(crate::registrations::deliver_event(&site.st, &ping).await, 1);
    site.st.regs.firings_idle().await;
    assert_eq!(ran.load(Ordering::SeqCst), 1, "the target ran");

    publish_gap(&site, TOPIC);
    let frames = f.through("gap").await;
    assert_eq!(frames.len(), 1, "the stream left the event out: {frames:?}");
    assert_eq!(log.only().name.as_deref(), Some("ping"), "the one call is the stream's");
}

/// An ephemeral event passes the same check as a kept one, and a refused one is left out.
#[tokio::test]
async fn a_refused_ephemeral_event_is_left_out() {
    let log = Log::default();
    let say: NativeHandler = Arc::new(|ctx: &mut NativeCtx| {
        let a: Value = serde_json::from_slice(ctx.input()).expect("json input");
        ctx.publish_ephemeral(TOPIC, a["n"].as_str().unwrap(), a["d"].as_str().unwrap())?;
        Ok(Vec::new())
    });
    let mut granted = spec(VerbKind::Action);
    granted.granted_event = true;
    let b = HostBuilder::new().register_native_verb("zz:say", granted, say);
    let mut site = world(check_events(b, Scope::under("club"), &log, refuse_marker));
    // The verb publishes on the engine's bus, so the streams must read that one.
    Arc::get_mut(&mut site.st).expect("unshared state").event_bus = site.exec.event_bus();
    let mut f = open(&site, "/act/club/room?ephemeral=1", "alice", None).await;
    for (name, data) in [("ping", MARKED), ("pong", PLAIN)] {
        invoke(&site, "zz:say", &json!({"n": name, "d": data}).to_string()).expect("published");
    }
    let frames = f.through("pong").await;
    assert_eq!(frames.len(), 1, "{frames:?}");
    assert_eq!(names(&log), ["ping", "pong"], "each was judged once");
    assert!(log.all().iter().all(|s| s.kind == SiteKind::Event && s.route == TOPIC), "{:?}", log.all());
}

#[tokio::test]
async fn skip_events_calls_no_hook() {
    let log = Log::default();
    let site = world(check(HostBuilder::new(), Scope::under("club"), &log, refuse));
    let mut f = open(&site, "/act/club/room", "alice", None).await;
    let ping = publish(&site, TOPIC, "ping", MARKED);
    assert_sent(&f.through("ping").await, &[&ping]);
    assert_eq!(log.count(), 0, "{:?}", log.all());
}

#[tokio::test]
async fn an_event_the_subscriber_may_not_read_calls_no_hook() {
    let log = Log::default();
    let site = checked(&log, accept);
    seed(&site, "club/room/secret", "owner");
    seed(&site, "club/room/open", "public");
    let mut f = open(&site, "/act/club/room?scope=subtree", "bob", None).await;
    publish(&site, "club/room/secret", "ping", MARKED);
    publish(&site, "club/room/open", "pong", PLAIN);
    let frames = f.through("pong").await;
    assert_eq!(frames.len(), 1, "{frames:?}");
    assert_eq!(log.only().route, "club/room/open");
}

#[tokio::test]
async fn a_route_scope_reaches_no_topic() {
    let log = Log::default();
    let mut b = HostBuilder::new();
    for route in ["club/room:get", "club/room:ping"] {
        let log = log.clone();
        let hook = Hook::new(move |r: &SiteResult<'_>| refuse(&log.record(r))).skip(JUDGES_EVENTS);
        b = b.register_site_check(Scope::route(route), REV, hook);
    }
    let site = world(b);
    let mut f = open(&site, "/act/club/room", "alice", None).await;
    let ping = publish(&site, TOPIC, "ping", MARKED);
    assert_sent(&f.through("ping").await, &[&ping]);
    assert_eq!(log.count(), 0, "{:?}", log.all());
}

#[tokio::test]
async fn an_accepted_event_is_sent_as_on_an_unchecked_host() {
    // Spacing, an escape and a number that another serialisation would change.
    let data = r#"{ "b": "x\/y é", "a": 1.50 }"#;
    let log = Log::default();
    let mut live = Vec::new();
    let mut replayed = Vec::new();
    for site in [world(HostBuilder::new()), checked(&log, accept)] {
        let mut f = open(&site, "/act/club/room", "alice", None).await;
        // A fixed seq, so the two hosts' frames can be compared whole.
        let ev = Event { seq: 41, topic: TOPIC.into(), name: "ping".into(), data: data.into(), ..Default::default() };
        site.st.event_bus.publish_local(ev);
        live.push(f.frame().await);
        replayed.push(open(&site, "/act/club/room", "alice", None).await.frame().await);
    }
    assert_eq!(live[0], live[1]);
    assert_eq!(replayed[0], replayed[1]);
    let seen = log.all();
    assert_eq!(seen.len(), 2, "the live frame and the replayed one were judged: {seen:?}");
    assert!(seen.iter().all(|s| s.bytes == data.as_bytes()), "{seen:?}");
}

#[tokio::test]
async fn a_replayed_event_is_gated_again_when_it_is_polled() {
    let log = Log::default();
    let (site, change) = meanwhile(&log, accept);
    let events: Vec<Event> = ["a", "b", "c"].into_iter().map(|n| publish(&site, TOPIC, n, PLAIN)).collect();
    let store = site.st.store.clone();
    // bob may read when the stream opens and no longer once the first event is being judged.
    change.set(Box::new(move |_| put(&*store, TOPIC, "alice", "owner"))).ok();
    let mut f = open(&site, "/act/club/room", "bob", None).await;
    assert_sent(&[f.frame().await], &[&events[0]]);
    publish_gap(&site, TOPIC);
    let frames = f.through("gap").await;
    assert_eq!(frames.len(), 1, "no later event reaches a reader who lost access: {frames:?}");
    assert_eq!(names(&log), ["a"]);
}

#[tokio::test]
async fn a_replayed_run_below_the_floor_is_one_gap() {
    let log = Log::default();
    let (site, change) = meanwhile(&log, accept);
    let events: Vec<Event> = ["a", "b", "c"].into_iter().map(|n| publish(&site, TOPIC, n, PLAIN)).collect();
    let (mark, last) = (floor_marker(&site), events[2].seq);
    change
        .set(Box::new(move |s| {
            if s.name.as_deref() == Some("a") {
                mark(last)
            }
        }))
        .ok();
    let mut f = open(&site, "/act/club/room", "alice", None).await;
    assert_sent(&[f.frame().await], &[&events[0]]);
    let d = publish(&site, TOPIC, "d", PLAIN);
    let frames = f.through("d").await;
    assert_eq!(frames.len(), 2, "{frames:?}");
    assert!(frames[0].contains("event: gap\n"), "{frames:?}");
    assert_sent(&frames[1..], &[&d]);
    assert_eq!(names(&log), ["a", "d"]);
}

#[tokio::test]
async fn a_replay_stops_at_a_deletion_made_while_it_is_judged() {
    let log = Log::default();
    let (site, change) = meanwhile(&log, accept);
    let _old: Vec<Event> = ["a", "b", "c"].into_iter().map(|n| publish(&site, TOPIC, n, PLAIN)).collect();
    let (store, bus) = (site.st.store.clone(), site.st.event_bus.clone());
    // The object is deleted and another owner creates it again, readable by all.
    change
        .set(Box::new(move |s| {
            if s.name.as_deref() == Some("a") {
                let readers = Arc::new(PreDeleteRead::from_atoms(vec![ReadAtom::Everyone]));
                bus.publish_delete(TOPIC, "onDelete", PLAIN, readers);
                put(&*store, TOPIC, "bob", "public");
            }
        }))
        .ok();
    let mut f = open(&site, "/act/club/room", "alice", None).await;
    let deleted = f.through("onDelete").await;
    assert_eq!(deleted.len(), 1, "nothing of the deleted object is sent: {deleted:?}");
    let after = publish(&site, TOPIC, "ping", PLAIN);
    assert_sent(&f.through("ping").await, &[&after]);
    assert_eq!(names(&log), ["a", "onDelete", "ping"]);
}

#[tokio::test]
async fn a_refused_event_ends_a_below_floor_run() {
    for refused in [true, false] {
        let log = Log::default();
        let (site, change) = meanwhile(&log, refuse_marker);
        let mut f = open(&site, "/act/club/room", "alice", None).await;
        let a = publish(&site, TOPIC, "a", PLAIN);
        if refused {
            publish(&site, TOPIC, "b", MARKED);
        }
        let c = publish(&site, TOPIC, "c", PLAIN);
        if refused {
            // `a` is below the floor, and `c` only once `b` has been judged.
            floor_marker(&site)(a.seq);
            let (mark, last) = (floor_marker(&site), c.seq);
            change
                .set(Box::new(move |s| {
                    if s.name.as_deref() == Some("b") {
                        mark(last)
                    }
                }))
                .ok();
        } else {
            floor_marker(&site)(c.seq);
        }
        let d = publish(&site, TOPIC, "d", PLAIN);
        let frames = f.through("d").await;
        let gaps = if refused { 2 } else { 1 };
        assert_eq!(frames.len(), gaps + 1, "refused={refused}: {frames:?}");
        assert!(frames[..gaps].iter().all(|f| f.contains("event: gap\n")), "refused={refused}: {frames:?}");
        assert_sent(&frames[gaps..], &[&d]);
    }
}

#[tokio::test]
async fn a_below_floor_event_calls_no_hook() {
    let log = Log::default();
    let site = checked(&log, accept);
    let mut f = open(&site, "/act/club/room", "alice", None).await;
    let a = publish(&site, TOPIC, "a", PLAIN);
    floor_marker(&site)(a.seq);
    publish(&site, TOPIC, "b", PLAIN);
    let frames = f.through("b").await;
    assert_eq!(frames.len(), 2, "the gap and the event above the floor: {frames:?}");
    assert_eq!(names(&log), ["b"]);
}

#[tokio::test]
async fn an_event_an_exact_subscriber_may_no_longer_read_calls_no_hook() {
    let log = Log::default();
    let site = checked(&log, accept);
    let mut f = open(&site, "/act/club/room", "bob", None).await;
    seed(&site, TOPIC, "owner");
    publish(&site, TOPIC, "ping", PLAIN);
    publish_gap(&site, TOPIC);
    let frames = f.through("gap").await;
    assert_eq!(frames.len(), 1, "{frames:?}");
    assert_eq!(log.count(), 0, "{:?}", log.all());
}
