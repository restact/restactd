//! restact#311 (ADR-0120 D1, D3, D4, D5): the in-crate half of the publish-integrity
//! tests. The black-box half (script verbs, both backends, the durable log) is
//! `host/tests/adr0120_publish_integrity.rs`.
//!
//! * a NATIVE verb's publish is refused and stamped by the same rules as a script verb's;
//! * the host's own publishers (lifecycle events, checkpoint events) carry `{"kind":"host"}`;
//! * a lag `gap` frame carries `{"$publisher":{"kind":"host"}}` and no count;
//! * `event_to_sse` / `event_to_sse_no_id` pass stamped data through the real body encoder unchanged.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::store::{MemStore, Store};
use crate::wasm_exec::{NativeCtx, NativeHandler, NativeVerbSpec, VerbKind, WasmtimeExecutor};

fn exec() -> Arc<WasmtimeExecutor> {
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    Arc::new(WasmtimeExecutor::new(store).expect("executor"))
}

/// Store the object a verb publishes on, owned by the anonymous principal the verb runs as. A store write
/// announces nothing, so the rings hold the verb's events alone.
fn store_topic(exec: &WasmtimeExecutor, topic: &str) {
    let attrs: crate::store::Attrs =
        [("k".to_string(), json!("v")), ("$owner".to_string(), json!("anonymous"))].into_iter().collect();
    exec.ctx().store.put_attrs(topic, &attrs).expect("store the topic object");
}

/// Register `pubn/{id}:go`, a native action granted `event`, that publishes `{t, n, d}` from its JSON input
/// and returns the refusal code (empty on success).
fn register_publisher(exec: &WasmtimeExecutor, route: &str) {
    let handler: NativeHandler = Arc::new(|ctx: &mut NativeCtx| {
        let a: Value = serde_json::from_slice(ctx.input()).expect("json input");
        let code = ctx
            .publish(a["t"].as_str().unwrap(), a["n"].as_str().unwrap(), a["d"].as_str().unwrap())
            .err()
            .map(|e| e.code)
            .unwrap_or_default();
        Ok(code.into_bytes())
    });
    let mut spec = NativeVerbSpec::new(VerbKind::Action, crate::policy::Policy::default_for("anonymous"));
    spec.granted_event = true;
    exec.register_native_verb(route, spec, handler);
}

fn native_publish(exec: &WasmtimeExecutor, route: &str, topic: &str, name: &str, data: &str) -> String {
    let input = json!({ "t": topic, "n": name, "d": data }).to_string().into_bytes();
    let out = exec
        .invoke(route, Some(VerbKind::Action), &crate::auth::Principal::anonymous(), input)
        .expect("the native verb itself runs");
    String::from_utf8(out).unwrap()
}

#[test]
fn native_publish_refuses_reserved_names_and_non_object_data() {
    let exec = exec();
    register_publisher(&exec, "pubn/{id}:go");
    store_topic(&exec, "pubn/t");
    // Control: a valid publish succeeds, so the refusals below are the rules and not a dead harness.
    assert_eq!(native_publish(&exec, "pubn/1:go", "pubn/t", "ping", "{}"), "");
    for name in ["onCreate", "onChange", "onDelete", "gap"] {
        assert_eq!(native_publish(&exec, "pubn/1:go", "pubn/t", name, "{}"), "forbidden", "{name}");
    }
    for data in
        ["[]", "\"x\"", "1", "null", "hi", "{} x", r#"{"$publisher":1}"#, r#"{"$x":1}"#, r#"{"\u0024publisher":1}"#]
    {
        assert_eq!(native_publish(&exec, "pubn/1:go", "pubn/t", "ping", data), "invalid-input", "{data:?}");
    }
    let (replay, _rx) = exec.event_bus().subscribe("pubn/t", 0);
    let names: Vec<&str> = replay.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, vec!["ping"], "only the control published");
}

#[test]
fn native_publish_stamps_the_route_pattern() {
    let exec = exec();
    register_publisher(&exec, "pubn/{id}:go");
    store_topic(&exec, "pubn/t");
    assert_eq!(native_publish(&exec, "pubn/42:go", "pubn/t", "ping", r#"{"a":1}"#), "");
    let (replay, _rx) = exec.event_bus().subscribe("pubn/t", 0);
    assert_eq!(replay.len(), 1, "{replay:?}");
    assert_eq!(
        replay[0].data, r#"{"$publisher":{"kind":"verb","verb":"pubn/{id}:go"},"a":1}"#,
        "the pattern, never the concrete route pubn/42:go"
    );
}

/// The host's lifecycle publishers stamp `{"kind":"host"}` beside their existing members.
#[tokio::test]
async fn data_plane_writes_publish_host_stamped_lifecycle_events() {
    let exec = exec();
    let st = crate::tests::http_tests::mk_state(exec.clone(), None, Default::default());
    let req = |m: &str, body: &str| {
        Request::builder()
            .method(m)
            .uri("/act/lc311/o")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    };
    for (m, body) in [("PUT", r#"{"k":"1"}"#), ("PUT", r#"{"k":"2"}"#), ("DELETE", "")] {
        let r = crate::grants::test_router(&st).oneshot(req(m, body)).await.unwrap();
        assert!(r.status().is_success(), "{m}: {}", r.status());
    }
    let (replay, _rx) = exec.event_bus().subscribe("lc311/o", 0);
    let names: Vec<&str> = replay.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, vec!["onCreate", "onChange", "onDelete"], "the harness reaches the real publishers");
    for e in &replay {
        let v: Value = serde_json::from_str(&e.data).unwrap();
        assert_eq!(v["$publisher"], json!({"kind":"host"}), "{} data: {}", e.name, e.data);
        assert_eq!(v["event"], e.name.as_str(), "existing members stay: {}", e.data);
        assert_eq!(v["object"], "lc311/o", "existing members stay: {}", e.data);
    }
}

/// The checkpoint events live on the reserved `@host/checkpoint` topic and are the host's.
#[tokio::test]
async fn checkpoint_events_carry_the_host_stamp() {
    let snaps = tempfile::tempdir().unwrap();
    let st = crate::tests::http_tests::fresh_state();
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.checkpoint_dir = snaps.path().to_path_buf();
    let st = Arc::new(st);
    crate::checkpoint::run_checkpoint(&st, "test").await.expect("checkpoint");
    let (replay, _rx) = st.event_bus.subscribe(crate::checkpoint::HOST_CHECKPOINT_TOPIC, 0);
    let names: Vec<&str> = replay.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, vec!["checkpoint-started", "checkpoint-finished"]);
    for e in &replay {
        let v: Value = serde_json::from_str(&e.data).unwrap();
        assert_eq!(v["$publisher"], json!({"kind":"host"}), "{}: {}", e.name, e.data);
    }
    let fin: Value = serde_json::from_str(&replay[1].data).unwrap();
    assert_eq!(fin["ok"], true, "existing members stay: {fin}");
}

async fn wire(ev: Result<axum::response::sse::Event, std::convert::Infallible>) -> String {
    use axum::response::sse::{KeepAlive, Sse};
    use axum::response::IntoResponse;
    let stream = futures_util::stream::once(async move { ev });
    let resp = Sse::new(stream).keep_alive(KeepAlive::default()).into_response();
    String::from_utf8(axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap().to_vec()).unwrap()
}

/// Controls for test 10: a stamped event reaches the wire byte for byte, and an unframeable stored name is
/// skipped (no panic), through both frame builders.
#[tokio::test]
async fn sse_frames_carry_stamped_data_unchanged_and_skip_unframeable_names() {
    let data = r#"{"$publisher":{"kind":"verb","verb":"w/{id}:go"},"n":12345678901234567890,"a":1}"#;
    let ev = |name: &str| crate::events::Event {
        seq: 9,
        topic: "w/1".into(),
        name: name.into(),
        data: data.into(),
        ..Default::default()
    };
    let with_id = wire(crate::event_to_sse(ev("ping")).unwrap()).await;
    assert!(with_id.contains(&format!("data: {data}")), "{with_id:?}");
    assert!(with_id.contains("id: 9"), "{with_id:?}");
    let no_id = wire(crate::event_to_sse_no_id(ev("ping")).unwrap()).await;
    assert!(no_id.contains(&format!("data: {data}")) && !no_id.contains("id:"), "{no_id:?}");
    assert!(crate::event_to_sse(ev("a\nb")).is_none() && crate::event_to_sse_no_id(ev("")).is_none());
}

/// A subscriber that falls behind gets a `gap` frame whose data is the host-stamped object and no count
/// (D5, ADR-0169: a lag count includes events the stream would have withheld).
#[tokio::test]
async fn the_gap_frame_carries_the_host_stamp_and_no_missed_count() {
    use tokio_stream::StreamExt;
    let exec = exec();
    let st = crate::tests::http_tests::mk_state(exec, None, Default::default());
    let put = Request::builder()
        .method("PUT")
        .uri("/act/gap311/t")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"k":"v"}"#))
        .unwrap();
    assert_eq!(crate::grants::test_router(&st).oneshot(put).await.unwrap().status(), StatusCode::CREATED);
    let req = Request::builder()
        .method("GET")
        .uri("/act/gap311/t")
        .header(header::ACCEPT, "text/event-stream")
        .body(Body::empty())
        .unwrap();
    let resp = crate::grants::test_router(&st).oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let mut body = resp.into_body().into_data_stream();
    // Flood the topic before the subscriber reads once: the per-topic channel holds 256, so the
    // receiver lags and the next poll yields a gap.
    for i in 0..400 {
        st.event_bus.publish("gap311/t", "flood", &format!(r#"{{"i":{i}}}"#));
    }
    st.event_bus.publish("gap311/t", "after-gap", "{}");
    let mut text = String::new();
    let end = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
    while !text.contains("after-gap") {
        match tokio::time::timeout_at(end, body.next()).await {
            Ok(Some(Ok(c))) => text.push_str(&String::from_utf8_lossy(&c)),
            _ => break,
        }
    }
    assert!(
        text.contains("after-gap"),
        "the stream is live and drained past the flood: {}",
        &text[..text.len().min(400)]
    );
    let gap = text
        .split("\n\n")
        .find(|f| f.contains("event: gap"))
        .unwrap_or_else(|| panic!("no gap frame: {}", &text[..text.len().min(400)]));
    let data = gap.lines().find_map(|l| l.strip_prefix("data:")).map(str::trim).unwrap();
    let v: Value =
        serde_json::from_str(data).unwrap_or_else(|e| panic!("gap data is not a JSON object ({e}): {data:?}"));
    assert_eq!(v["$publisher"], json!({"kind":"host"}), "{data}");
    assert!(v.get("missed").is_none(), "a lag gap names no count: {data}");
}

#[test]
fn event_object_validation_streams_and_accepts_any_valid_json_values() {
    // A value `serde_json::Value` refuses (out-of-range float) is valid JSON and publishes.
    assert!(crate::events::stamp_publisher(r#"{"a":1e400}"#, &json!({"kind":"host"})).is_ok());
    // A multi-MB array value is skipped without building a tree; the bound is loose but a tree build would not meet it
    // under a debug build's allocator pressure only by accident, so this pins the shape, not a memory figure.
    let big = format!("{{\"a\":[{}]}}", "0,".repeat(2_000_000) + "0");
    let t = std::time::Instant::now();
    let out = crate::events::stamp_publisher(&big, &json!({"kind":"host"})).unwrap();
    assert!(out.starts_with(r#"{"$publisher":{"kind":"host"},"a":[0,"#));
    assert!(t.elapsed() < std::time::Duration::from_secs(5), "{:?}", t.elapsed());
    // Escaped `$` is caught by key decoding; trailing garbage and non-objects are refused.
    for bad in [r#"{"\u0024x":1}"#, "{} {}", "[1]", "{\"a\":}"] {
        assert!(crate::events::stamp_publisher(bad, &json!({})).is_err(), "{bad}");
    }
    assert_eq!(crate::events::stamp_publisher("{}", &json!(1)).unwrap(), r#"{"$publisher":1}"#);
}

/// restact#645: a native verb's publish is bounded in bytes like a script verb's, answering
/// payload-too-large (413, restact#1123) for an over-cap write.
#[test]
fn native_publish_refuses_event_data_over_the_byte_cap() {
    let exec = exec();
    register_publisher(&exec, "pubn/{id}:go");
    store_topic(&exec, "pubn/big");
    let under = format!(r#"{{"p":"{}"}}"#, "u".repeat(60 * 1024));
    let over = format!(r#"{{"p":"{}"}}"#, "o".repeat(70 * 1024));
    // Control: just under the cap is accepted, so the refusal below is the cap and not a dead harness.
    assert_eq!(native_publish(&exec, "pubn/1:go", "pubn/big", "under", &under), "");
    assert_eq!(native_publish(&exec, "pubn/1:go", "pubn/big", "over", &over), "payload-too-large");
    let (replay, _rx) = exec.event_bus().subscribe("pubn/big", 0);
    let names: Vec<&str> = replay.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, vec!["under"], "the refused event reached no ring");
}

/// restact#645: in a worker's capture mode a verb's publish is recorded as the verb's, which is what the
/// parent holds to the invocation total and caps; the parent cannot tell it from a lifecycle event otherwise.
#[test]
fn a_verbs_publish_is_captured_marked_as_the_verbs() {
    let exec = exec();
    register_publisher(&exec, "pubn/{id}:go");
    store_topic(&exec, "pubn/cap");
    exec.event_bus().start_capture();
    assert_eq!(native_publish(&exec, "pubn/1:go", "pubn/cap", "say", "{}"), "");
    let captured = exec.event_bus().drain_captured();
    assert_eq!(captured.len(), 1);
    assert!(captured[0].3, "the captured publish carries the by-verb mark");
}

/// restact#645: a verb-published topic is bounded, so a topic string cannot carry the ring's memory.
#[test]
fn native_publish_refuses_a_topic_over_the_length_cap() {
    let exec = exec();
    register_publisher(&exec, "pubn/{id}:go");
    let at_cap = format!("pubn/{}", "t".repeat(1024 - "pubn/".len()));
    let over = format!("{at_cap}t");
    store_topic(&exec, &at_cap);
    assert_eq!(native_publish(&exec, "pubn/1:go", &at_cap, "ok", "{}"), "", "a 1024-byte topic is accepted");
    assert_eq!(native_publish(&exec, "pubn/1:go", &over, "no", "{}"), "invalid-input");
    let (replay, _rx) = exec.event_bus().subscribe(&over, 0);
    assert!(replay.is_empty(), "the refused event reached no ring");
}

/// restact#645: what ONE invocation may publish in total is bounded; the next invocation starts afresh.
#[test]
fn native_publish_refuses_once_the_invocation_total_is_crossed() {
    let exec = exec();
    store_topic(&exec, "pubn/inv");
    let handler: NativeHandler = Arc::new(|ctx: &mut NativeCtx| {
        let a: Value = serde_json::from_slice(ctx.input()).expect("json input");
        let data = format!(r#"{{"p":"{}"}}"#, "i".repeat(60 * 1024));
        let mut sent = 0u32;
        for _ in 0..a["k"].as_u64().unwrap() {
            if let Err(e) = ctx.publish("pubn/inv", "e", &data) {
                return Ok(format!("{}:{sent}", e.code).into_bytes());
            }
            sent += 1;
        }
        Ok(format!("ok:{sent}").into_bytes())
    });
    let mut spec = NativeVerbSpec::new(VerbKind::Action, crate::policy::Policy::default_for("anonymous"));
    spec.granted_event = true;
    exec.register_native_verb("pubn/{id}:many", spec, handler);
    let run = |k: u32| -> String {
        let out = exec
            .invoke(
                "pubn/1:many",
                Some(VerbKind::Action),
                &crate::auth::Principal::anonymous(),
                json!({ "k": k }).to_string().into_bytes(),
            )
            .expect("the native verb itself runs");
        String::from_utf8(out).unwrap()
    };
    let first = run(200);
    let (code, sent) = first.split_once(':').unwrap();
    assert_eq!(code, "payload-too-large", "{first}");
    let sent: usize = sent.parse().unwrap();
    assert!(sent * 60 * 1024 <= 4 * 1024 * 1024, "{sent} events of 60 KiB went through one invocation");
    assert!(sent > 30, "the cap is the ring budget, not a handful of events ({sent})");
    assert_eq!(run(2), "ok:2", "a new invocation has its own total");
}

/// A transport whose head reads succeed while `good` is above zero and fail after, over an otherwise empty log.
/// With one good read, the plain arm's passes, so a `?scope=subtree` stream is refused only by the subtree arm's own.
struct HeadDown {
    good: std::sync::atomic::AtomicUsize,
}
impl crate::events::EventTransport for HeadDown {
    fn publish(&self, _t: &str, _n: &str, _d: &str, _p: Option<&crate::policy::PreDeleteRead>) -> u64 {
        0
    }
    fn replay(&self, _t: &str, _a: u64, _e: usize, _b: usize) -> (Vec<crate::events::Event>, bool) {
        (Vec::new(), false)
    }
    fn try_head(&self) -> Option<u64> {
        use std::sync::atomic::Ordering::SeqCst;
        // One thread reads this per request, so load-then-decrement is not racy.
        (self.good.load(SeqCst) > 0).then(|| {
            self.good.fetch_sub(1, SeqCst);
            0
        })
    }
    fn deleted_since(&self, _t: &[String], _m: u64) -> Option<Vec<String>> {
        Some(Vec::new())
    }
    fn deleted_after(&self, _t: &str, _s: u64) -> bool {
        false
    }
    fn replay_mark(&self) -> Option<(String, u64)> {
        None
    }
}

/// A stream that cannot read the log head at subscribe is refused `503`, plain and subtree-scoped alike, since
/// opening it against a head of 0 would let an older `onDelete` through out of order.
#[tokio::test]
async fn a_stream_is_refused_when_the_head_read_fails() {
    let exec = exec();
    let st = crate::tests::http_tests::mk_state(exec, None, Default::default());
    let put = Request::builder()
        .method("PUT")
        .uri("/act/head503/t")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"k":"v"}"#))
        .unwrap();
    assert_eq!(crate::grants::test_router(&st).oneshot(put).await.unwrap().status(), StatusCode::CREATED);
    let open = |st: &Arc<crate::AppState>, uri: &str| {
        let req = Request::builder()
            .method("GET")
            .uri(uri.to_string())
            .header(header::ACCEPT, "text/event-stream")
            .body(Body::empty())
            .unwrap();
        crate::grants::test_router(st).oneshot(req)
    };
    assert_eq!(
        open(&st, "/act/head503/t").await.unwrap().status(),
        StatusCode::OK,
        "control: a readable head opens the stream"
    );
    let down = Arc::new(HeadDown { good: Default::default() });
    st.event_bus.set_transport(down.clone());
    for (uri, good) in [("/act/head503/t", 0), ("/act/head503/t?scope=subtree", 1)] {
        down.good.store(good, std::sync::atomic::Ordering::SeqCst);
        let resp = open(&st, uri).await.unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE, "{uri}");
        let body = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        assert!(String::from_utf8_lossy(&body).contains("unavailable"), "{uri}");
    }
}
