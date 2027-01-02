//! A change event is about the object, not its properties (ADR-0236): the object's `read` decides who gets
//! `onCreate` and `onChange`, a declared property's read list is not asked, and the payload names no property.
//!
//! Ann owns `people/ann`, which anyone may read. `location` is declared for `people/{id}` as read by the owner
//! and `ops`. Sam is a signed-in stranger.

use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use futures_util::StreamExt;
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::policy::{Policy, PropAcl, PropScope, PropertyDef, Subject};
use crate::registrations::RegState;
use crate::store::{MemStore, Store};
use crate::tests::sse_event_gate_tests::{mint, open, Frames, ARRIVES, SECRET};
use crate::wasm_exec::{NativeVerbSpec, VerbKind, WasmtimeExecutor};

const PLACE: &str = "Reykjavik-marker";

/// What a hook or a subscription target was given.
type Inputs = Arc<Mutex<Vec<String>>>;

struct Fx {
    st: Arc<AppState>,
    hook: Inputs,
    target: Inputs,
}

fn recorder(exec: &WasmtimeExecutor, route: &str, owner: &str, declares: Vec<PropertyDef>) -> Inputs {
    let seen = Inputs::default();
    let policy = Policy {
        owner: owner.to_string(),
        read: vec![Subject::Public],
        execute: vec![Subject::Public],
        write: vec![Subject::Owner],
    };
    let mut spec = NativeVerbSpec::new(VerbKind::Action, policy);
    spec.data_properties = declares;
    let sink = seen.clone();
    exec.register_native_verb(
        route,
        spec,
        Arc::new(move |ctx| {
            sink.lock().unwrap().push(String::from_utf8_lossy(ctx.input()).into_owned());
            Ok(Vec::new())
        }),
    );
    seen
}

impl Fx {
    async fn new() -> Fx {
        let store: Arc<dyn Store> = Arc::new(MemStore::new());
        let exec = WasmtimeExecutor::new(store.clone()).expect("executor");
        let location = PropertyDef {
            name: "location".into(),
            scope: PropScope::Instance,
            final_: false,
            ty: None,
            default: None,
            max_bytes: None,
            inherit: false,
            acl: PropAcl { read: vec![Subject::Owner, Subject::parse("sub:ops")], write: vec![Subject::Owner] },
        };
        recorder(&exec, "people/{id}:card", "ann", vec![location]);
        // The hook's owner may read the object and is on no read list of the property.
        let hook = recorder(&exec, "people/{id}:onChange", "hk", Vec::new());
        let target = recorder(&exec, "probe/sub:got", "sam", Vec::new());
        let bus = exec.event_bus();
        let st = crate::tests::http_tests::mk_state(Arc::new(exec), Some(SECRET.to_vec()), Default::default());
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.event_bus = bus;
        st.store = store.clone();
        st.regs = Arc::new(RegState::new(store, true, 1, 1000, 1000, 0));
        let fx = Fx { st: Arc::new(st), hook, target };
        fx.put("people", json!({"k": "v", "$policy": {"read": ["public"]}})).await;
        let policy = json!({"read": ["public"], "write": ["owner", "sub:ops"]});
        fx.put("people/ann", json!({"name": "Ann", "location": "start", "$policy": policy})).await;
        fx
    }

    async fn send(&self, method: &str, uri: &str, who: &str, body: Option<Value>) -> (StatusCode, HeaderMap, Value) {
        let mut b = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, "localhost")
            .header(header::AUTHORIZATION, format!("Bearer {}", mint(who)));
        if body.is_some() {
            b = b.header(header::CONTENT_TYPE, "application/json");
        }
        let body = body.map_or_else(Body::empty, |v| Body::from(v.to_string()));
        let resp = crate::build_router(self.st.clone(), Vec::new()).oneshot(b.body(body).unwrap()).await.unwrap();
        let (status, headers) = (resp.status(), resp.headers().clone());
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        (status, headers, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    /// The status of a stream's open, without reading it.
    async fn stream_status(&self, uri: &str, who: &str) -> StatusCode {
        let req = Request::builder()
            .uri(uri)
            .header(header::HOST, "localhost")
            .header(header::ACCEPT, "text/event-stream")
            .header(header::AUTHORIZATION, format!("Bearer {}", mint(who)));
        let resp = crate::build_router(self.st.clone(), Vec::new()).oneshot(req.body(Body::empty()).unwrap());
        resp.await.unwrap().status()
    }

    /// Ann writes `body` to `path`.
    async fn put(&self, path: &str, body: Value) {
        self.put_as("ann", path, body).await;
    }

    async fn put_as(&self, who: &str, path: &str, body: Value) {
        let (status, _, answer) = self.send("PUT", &format!("/act/{path}"), who, Some(body)).await;
        assert!(status.is_success(), "PUT {path} as {who}: {status} {answer}");
    }

    async fn write_location(&self) {
        self.put("people/ann", json!({"location": PLACE})).await;
    }
}

#[derive(Debug, PartialEq)]
struct Frame {
    event: String,
    id: Option<u64>,
    data: Value,
}

fn parsed(seen: &str) -> Vec<Frame> {
    // The last piece is a frame still arriving.
    let mut blocks: Vec<&str> = seen.split("\n\n").collect();
    blocks.pop();
    let field = |b: &str, name: &str| b.lines().find_map(|l| l.strip_prefix(name)).map(|v| v.trim_start().to_string());
    blocks
        .iter()
        .filter_map(|b| {
            let event = field(b, "event:")?;
            let id = field(b, "id:").and_then(|v| v.parse().ok());
            let data = field(b, "data:").and_then(|v| serde_json::from_str(&v).ok()).unwrap_or(Value::Null);
            Some(Frame { event, id, data })
        })
        .collect()
}

/// Every frame on `f` once one satisfies `last`.
async fn frames_until(f: &mut Frames, what: &str, last: impl Fn(&Frame) -> bool) -> Vec<Frame> {
    let deadline = tokio::time::Instant::now() + ARRIVES;
    loop {
        let all = parsed(&f.seen);
        if all.iter().any(&last) {
            return all;
        }
        match tokio::time::timeout_at(deadline, f.body.next()).await {
            Ok(Some(Ok(b))) => f.seen.push_str(&String::from_utf8_lossy(&b)),
            _ => panic!("{what}: the awaited frame did not arrive; the stream held {:?}", f.seen),
        }
    }
}

fn changes(frames: &[Frame]) -> Vec<&Frame> {
    frames.iter().filter(|f| f.event == "onChange").collect()
}

fn members(v: &Value) -> Vec<&str> {
    let mut names: Vec<&str> = v.as_object().map(|o| o.keys().map(String::as_str).collect()).unwrap_or_default();
    names.sort_unstable();
    names
}

/// The frame of one write of `location` on `f`. The marker write is ops', so its frame is not one the location
/// write could have made: everything before it is the location write's.
async fn one_change_for_the_location_write(fx: &Fx, f: &mut Frames) -> Frame {
    fx.write_location().await;
    fx.put_as("ops", "people/ann", json!({"name": "Ann again"})).await;
    let mut all = frames_until(f, "the marker write", |fr| fr.data["subject"] == "ops").await;
    // A stream opens with the setup's creations.
    all.retain(|fr| fr.event != "onCreate");
    let before: Vec<&Frame> = all.iter().take_while(|fr| fr.data["subject"] != "ops").collect();
    assert_eq!(before.len(), 1, "one frame for the location write: {:?}", f.seen);
    assert_eq!(before[0].event, "onChange", "{:?}", f.seen);
    assert!(!f.seen.contains("location") && !f.seen.contains(PLACE), "a frame shows the property: {:?}", f.seen);
    all.remove(0)
}

fn assert_change_of(data: &Value, object: &str) {
    assert_eq!(members(data), ["$publisher", "event", "object", "subject"], "{data}");
    assert_eq!(data["event"], "onChange", "{data}");
    assert_eq!(data["object"], object, "{data}");
    assert_eq!(data["subject"], "ann", "{data}");
}

// ---- what a reader of the object sees ------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn a_strangers_get_is_the_same_before_and_after_a_location_write() {
    let fx = Fx::new().await;
    let (status, before_headers, before) = fx.send("GET", "/act/people/ann", "sam", None).await;
    assert_eq!(status, StatusCode::OK, "{before}");
    fx.write_location().await;
    let (status, after_headers, after) = fx.send("GET", "/act/people/ann", "sam", None).await;
    assert_eq!(status, StatusCode::OK, "{after}");
    assert_eq!(before, after);
    assert!(before.get("location").is_none(), "{before}");
    let tag = before_headers.get(header::ETAG).expect("an entity tag");
    assert_eq!(Some(tag), after_headers.get(header::ETAG));
    // The write did happen.
    let (_, _, ops) = fx.send("GET", "/act/people/ann", "ops", None).await;
    assert_eq!(ops["location"], PLACE, "{ops}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_location_write_is_one_onchange_on_a_strangers_stream() {
    let fx = Fx::new().await;
    let mut f = open(&fx.st, "/act/people/ann", Some("sam"), None).await;
    let frame = one_change_for_the_location_write(&fx, &mut f).await;
    assert_change_of(&frame.data, "people/ann");
    assert!(frame.id.is_some(), "an object stream's frame has an id");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_subtree_stream_gets_the_same_frame_without_an_id() {
    let fx = Fx::new().await;
    let mut f = open(&fx.st, "/act/people?scope=subtree", Some("sam"), None).await;
    let frame = one_change_for_the_location_write(&fx, &mut f).await;
    assert_change_of(&frame.data, "people/ann");
    assert_eq!(frame.id, None, "a subtree frame has no id");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_replay_holds_the_event_of_a_location_write() {
    let fx = Fx::new().await;
    let mut live = open(&fx.st, "/act/people/ann", Some("sam"), None).await;
    fx.put("people/ann", json!({"name": "Ann"})).await;
    let first = frames_until(&mut live, "the write before", |fr| fr.event == "onChange").await;
    let cursor = first.last().and_then(|f| f.id).expect("an id before the location write");
    fx.write_location().await;
    let live_frames = frames_until(&mut live, "the live write", |fr| fr.id > Some(cursor)).await;
    let mut again = open(&fx.st, "/act/people/ann", Some("sam"), Some(cursor)).await;
    let replayed = frames_until(&mut again, "the replay", |fr| fr.event == "onChange").await;
    assert_eq!(replayed.first(), live_frames.last(), "the replay and the live stream differ");
    assert_change_of(&replayed[0].data, "people/ann");
    assert!(!again.seen.contains("location") && !again.seen.contains(PLACE), "{:?}", again.seen);
}

#[tokio::test(flavor = "multi_thread")]
async fn provenance_names_the_writer_and_no_property() {
    let fx = Fx::new().await;
    fx.write_location().await;
    let (status, _, body) = fx.send("GET", "/act/people/ann?meta=provenance", "sam", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["updated"].to_string().contains("\"ann\""), "updated does not name the writer: {body}");
    let text = body.to_string();
    assert!(!text.contains("location") && !text.contains(PLACE), "{text}");
}

// ---- data in an object of its own ----------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn a_closed_object_of_its_own_gives_a_stranger_no_event_and_no_record() {
    let fx = Fx::new().await;
    let only = json!(["owner", "sub:ops"]);
    let mut exact = open(&fx.st, "/act/people/ann", Some("sam"), None).await;
    let mut tree = open(&fx.st, "/act/people?scope=subtree", Some("sam"), None).await;
    let mut ops_tree = open(&fx.st, "/act/people?scope=subtree", Some("ops"), None).await;
    let closed = json!({"at": "one", "$policy": {"read": only, "list": only}});
    fx.put("people/ann/position", closed).await;
    let uri = "/act/people/ann/position";
    let mut ops_own = open(&fx.st, uri, Some("ops"), None).await;
    fx.put("people/ann/position", json!({"at": "two"})).await;

    assert_eq!(fx.stream_status(uri, "sam").await, StatusCode::NOT_FOUND);
    let (status, _, _) = fx.send("GET", &format!("{uri}?meta=provenance"), "sam", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, body) = fx.send("GET", &format!("{uri}?meta=provenance"), "ops", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let own = frames_until(&mut ops_own, "ops on the object", |fr| fr.event == "onChange").await;
    assert_change_of(&own.last().unwrap().data, "people/ann/position");
    let seen = frames_until(&mut ops_tree, "ops on the subtree", |fr| fr.event == "onChange").await;
    let position = json!("people/ann/position");
    let names: Vec<(&str, &Value)> =
        seen.iter().filter(|f| f.data["object"] != "people").map(|f| (f.event.as_str(), &f.data["object"])).collect();
    assert_eq!(names, [("onCreate", &position), ("onChange", &position)]);

    // Frames reach a stream in publish order, so once this later write is there, an earlier one would be too.
    fx.put("people/ann", json!({"name": "Ann again"})).await;
    for (what, f) in [("exact", &mut exact), ("subtree", &mut tree)] {
        let got = frames_until(f, what, |fr| fr.event == "onChange").await;
        let changed: Vec<&Value> = changes(&got).iter().map(|fr| &fr.data["object"]).collect();
        assert_eq!(changed, ["people/ann"], "{what}: only the public write's change: {:?}", f.seen);
        assert!(!f.seen.contains("position"), "{what}: {:?}", f.seen);
    }
}

// ---- reactions -----------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn a_strangers_subscription_and_a_hook_fire_on_a_location_write() {
    let fx = Fx::new().await;
    let sub = json!({"topic": "people/ann", "target": "probe/sub:got", "event": "onChange"});
    let (status, _, body) = fx.send("POST", "/act/subscriptions", "sam", Some(sub)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let mut tap = fx.st.event_bus.tap_subscribe();
    fx.hook.lock().unwrap().clear();
    fx.write_location().await;
    let ev = tokio::time::timeout(ARRIVES, tap.recv()).await.expect("an event").expect("the tap is open");
    assert_eq!(crate::registrations::deliver_event(&fx.st, &ev).await, 1);
    tokio::time::timeout(ARRIVES, fx.st.regs.firings_idle()).await.expect("the firing ends");

    let inputs = |i: &Inputs| -> Vec<Value> {
        let seen = i.lock().unwrap();
        assert!(seen.iter().all(|s| !s.contains("location") && !s.contains(PLACE)), "{seen:?}");
        seen.iter().map(|s| serde_json::from_str(s).expect("a JSON input")).collect()
    };
    let (hook, deliveries) = (inputs(&fx.hook), inputs(&fx.target));
    // A subscription's input wraps the event's data.
    let target: Vec<Value> = deliveries
        .iter()
        .map(|d| serde_json::from_str(d["data"].as_str().expect("the event's data")).expect("a JSON event"))
        .collect();
    assert_eq!((hook.len(), target.len()), (1, 1), "one run each: hook {hook:?}, subscription {target:?}");
    // The hook's input is the event before the server stamps its publisher.
    assert_eq!(members(&hook[0]), ["event", "object", "subject"]);
    assert_change_of(&target[0], "people/ann");
    for name in ["event", "object", "subject"] {
        assert_eq!(hook[0][name], target[0][name], "{name}");
    }
}
