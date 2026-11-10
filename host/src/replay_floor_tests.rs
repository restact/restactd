//! ADR-0158 (restactd#1278): event replay stops at an authorization change. Written first: every
//! test that names a behaviour the host lacks fails on it for the reason stated on the test; the
//! ones marked "guard" pin what must keep holding and pass before the change.
//!
//! The executor and `AppState` share one event bus, as `lib.rs` wires them, so a data-plane write
//! publishes its lifecycle event on the bus the SSE route replays and the write's mark is read from
//! that same bus. alice owns every object, bob is a named reader, carol a reown target, `op` the
//! `RESTACT_ADMIN_REOWN` operator. The loops run Mem, Fs and (with `RESTACT_DATABASE_URL`) PostgreSQL
//! stores; the bus counter is the in-process one on all three, and the PostgreSQL sequence read is
//! pinned in `pg/events.rs`.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::fault_store_tests::FaultStore;
use crate::grants_tests::{backends, token, uniq, SECRET};
use crate::store::{Attrs, Store};
use crate::wasm_exec::WasmtimeExecutor;

const FLOOR: &str = "$replay-floor";

fn policy(read: &[&str], inherit: bool) -> String {
    let r: Vec<String> = read.iter().map(|s| format!("\"{s}\"")).collect();
    let inh = if inherit { r#""inherit":true,"# } else { "" };
    format!(r#"{{"$policy":{{{inh}"read":[{}],"write":["owner"],"delete":["owner"]}}}}"#, r.join(","))
}

struct Resp {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl Resp {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).to_string()
    }
}

/// One SSE frame as it reached the wire.
#[derive(Debug, Clone)]
struct Frame {
    id: Option<u64>,
    event: String,
    data: String,
}

struct Stream {
    status: StatusCode,
    text: String,
    frames: Vec<Frame>,
}

impl Stream {
    fn has(&self, marker: &str) -> bool {
        self.frames.iter().any(|f| f.data.contains(marker))
    }
    fn gaps(&self) -> Vec<&Frame> {
        self.frames.iter().filter(|f| f.event == "gap").collect()
    }
    /// The smallest numeric id among the frames, `None` when no frame carries one.
    fn min_id(&self) -> Option<u64> {
        self.frames.iter().filter_map(|f| f.id).min()
    }
}

fn parse_frames(text: &str) -> Vec<Frame> {
    text.split("\n\n")
        .filter_map(|block| {
            let (mut id, mut event, mut data) = (None, String::new(), Vec::new());
            for line in block.lines() {
                if let Some(v) = line.strip_prefix("id:") {
                    id = v.trim().parse().ok();
                } else if let Some(v) = line.strip_prefix("event:") {
                    event = v.trim().to_string();
                } else if let Some(v) = line.strip_prefix("data:") {
                    data.push(v.trim_start().to_string());
                }
            }
            (!event.is_empty()).then(|| Frame { id, event, data: data.join("\n") })
        })
        .collect()
}

/// How the subscriber names where it left off.
#[derive(Clone, Copy)]
enum Cur {
    Fresh,
    Header(u64),
    After(u64),
}

fn parse_mark(s: &str) -> (String, u64) {
    let (epoch, seq) = s.rsplit_once(':').unwrap_or_else(|| panic!("a mark is \"<epoch>:<seq>\", got {s:?}"));
    (epoch.to_string(), seq.parse().unwrap_or_else(|_| panic!("the mark's seq is a number, got {s:?}")))
}

struct Fx {
    st: Arc<AppState>,
    root: String,
    alice: String,
    bob: String,
    op: String,
}

impl Fx {
    fn on(store: Arc<dyn Store>, inherit: bool) -> Fx {
        let mut exec = WasmtimeExecutor::new(store.clone()).expect("executor");
        exec.set_policy_inheritance(inherit);
        let bus = exec.event_bus();
        let st = crate::http_tests::mk_state(Arc::new(exec), Some(SECRET.to_vec()), Default::default());
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.store = store;
        st.policy_inheritance = inherit;
        st.event_bus = bus;
        st.reown_policy = Some(crate::policy::parse_subjects(&["sub:op".to_string()]));
        let root: String = uniq("rf").chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase();
        Fx { st: Arc::new(st), root: format!("rf{root}"), alice: token("alice"), bob: token("bob"), op: token("op") }
    }

    fn p(&self, rest: &str) -> String {
        format!("{}/{rest}", self.root)
    }

    async fn call(&self, method: &str, uri: &str, who: &str, ctype: Option<&str>, body: &[u8]) -> Resp {
        let mut b = Request::builder().method(method).uri(uri).header(header::AUTHORIZATION, format!("Bearer {who}"));
        if let Some(c) = ctype {
            b = b.header(header::CONTENT_TYPE, c);
        }
        let resp = crate::grants::test_router(&self.st)
            .oneshot(b.body(Body::from(body.to_vec())).expect("request"))
            .await
            .expect("response");
        let (status, headers) = (resp.status(), resp.headers().clone());
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body").to_vec();
        Resp { status, headers, body }
    }

    async fn get(&self, who: &str, uri: &str) -> Resp {
        self.call("GET", uri, who, None, b"").await
    }

    async fn put(&self, who: &str, path: &str, body: &str) -> Resp {
        self.call("PUT", &format!("/v1/{path}"), who, Some("application/json"), body.as_bytes()).await
    }

    async fn must_put(&self, who: &str, path: &str, body: &str) {
        let r = self.put(who, path, body).await;
        assert!(matches!(r.status, StatusCode::CREATED | StatusCode::NO_CONTENT), "setup PUT {path}: {} {}", r.status, r.text());
    }

    async fn delete(&self, who: &str, path: &str) {
        let r = self.call("DELETE", &format!("/v1/{path}"), who, None, b"").await;
        assert!(r.status.is_success(), "setup DELETE {path}: {} {}", r.status, r.text());
    }

    /// The operator's online reown (`POST /admin/reown`), asserted to have moved something.
    async fn reown(&self, from: &str, to: &str, path: &str) {
        let body = json!({"from": from, "to": to, "path": path, "subtree": false, "dryRun": false}).to_string();
        let r = self.call("POST", "/admin/reown", &self.op, Some("application/json"), body.as_bytes()).await;
        assert_eq!(r.status, StatusCode::OK, "reown {path}: {}", r.text());
        let v: Value = serde_json::from_slice(&r.body).expect("reown body");
        assert_eq!(v["objects"], 1, "the reown moved {path}: {v}");
    }

    /// Publish `{"m": marker}` on `topic` as a verb would; returns the event's seq.
    fn publish(&self, topic: &str, marker: &str) -> u64 {
        self.st.event_bus.publish(topic, "note", &format!(r#"{{"m":"{marker}"}}"#)).seq
    }

    fn stored(&self, path: &str) -> Attrs {
        self.st.store.get_attrs(path).expect("store read")
    }

    fn mark(&self, path: &str) -> Option<(String, u64)> {
        self.stored(path).get(FLOOR).map(|v| parse_mark(v.as_str().unwrap_or_else(|| panic!("{FLOOR} is a string, got {v}"))))
    }

    /// Subscribe to `topic` as `who` and read until a frame whose data holds `until` (empty: do not wait),
    /// then drain what is already queued. Non-200 answers return the status and body.
    async fn sse(&self, who: &str, topic: &str, cur: Cur, until: &str) -> Stream {
        use tokio_stream::StreamExt;
        let uri = match cur {
            Cur::After(n) => format!("/v1/{topic}?after={n}"),
            _ => format!("/v1/{topic}"),
        };
        let mut b = Request::builder()
            .method("GET")
            .uri(uri)
            .header(header::ACCEPT, "text/event-stream")
            .header(header::AUTHORIZATION, format!("Bearer {who}"));
        if let Cur::Header(n) = cur {
            b = b.header("last-event-id", n.to_string());
        }
        let resp = crate::grants::test_router(&self.st).oneshot(b.body(Body::empty()).unwrap()).await.unwrap();
        let status = resp.status();
        if status != StatusCode::OK {
            let text = String::from_utf8_lossy(&axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body")).to_string();
            return Stream { status, frames: parse_frames(&text), text };
        }
        let mut stream = resp.into_body().into_data_stream();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
        let mut text = String::new();
        while !text.contains(until) {
            match tokio::time::timeout_at(deadline, stream.next()).await {
                Ok(Some(Ok(chunk))) => text.push_str(&String::from_utf8_lossy(&chunk)),
                _ => break,
            }
        }
        while let Ok(Some(Ok(chunk))) = tokio::time::timeout(std::time::Duration::from_millis(200), stream.next()).await {
            text.push_str(&String::from_utf8_lossy(&chunk));
        }
        Stream { status, frames: parse_frames(&text), text }
    }
}

/// Bob, who may read `topic` throughout, resumes after `cur` and must receive `sentinel` but none of
/// `secrets`, and exactly one `gap` without `missed` ahead of everything else (a cursor resume that lost events).
fn assert_resume_withholds(n: &str, s: &Stream, secrets: &[&str], sentinel: &str, floor_seq: u64) {
    assert_eq!(s.status, StatusCode::OK, "[{n}] bob subscribes: {}", s.text);
    assert!(s.has(sentinel), "[{n}] the event after the change is delivered (the stream is live): {}", s.text);
    for m in secrets {
        assert!(!s.has(m), "[{n}] ADR-0158 D1: an event published before the authorization change ({m}) must not be replayed: {}", s.text);
    }
    if let Some(min) = s.frames.iter().filter(|f| f.event != "gap").filter_map(|f| f.id).min() {
        assert!(min > floor_seq, "[{n}] no replayed frame may be at or below the floor ({min} <= {floor_seq}): {}", s.text);
    }
    let gaps = s.gaps();
    assert_eq!(gaps.len(), 1, "[{n}] ADR-0158 D6: one gap frame for a cursor resume the floor cut: {}", s.text);
    assert_eq!(s.frames[0].event, "gap", "[{n}] the gap comes ahead of the replay: {}", s.text);
    let v: Value = serde_json::from_str(&gaps[0].data).expect("gap data is JSON");
    assert!(v.get("missed").is_none(), "[{n}] the gap names no count (withheld events must not be counted): {}", gaps[0].data);
}

// ---- the mark ---------------------------------------------------------------------------------

/// Set, change, remove or create-with a `$policy` stamps `$replay-floor` = `<epoch>:<seq>`, `seq` the bus
/// high-water at the write; an unchanged `$policy` and a member-only write leave it alone; an object with
/// no policy has none. Fails today: no mark is stored.
#[tokio::test]
async fn a_policy_write_stamps_the_bus_high_water() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), false);
        let o = fx.p("m1");
        let plain = fx.p("m1-plain");
        fx.must_put(&fx.alice, &plain, r#"{"k":"v"}"#).await;
        assert!(fx.mark(&plain).is_none(), "[{n}] an object created without a policy carries no mark");

        for i in 0..3 {
            fx.publish(&fx.p("noise"), &format!("n{i}"));
        }
        let head = fx.publish(&fx.p("noise"), "probe0");
        fx.must_put(&fx.alice, &o, &format!(r#"{{"k":"v",{}"#, &policy(&["owner", "sub:bob"], false)[1..])).await;
        let (epoch, seq) = fx.mark(&o).unwrap_or_else(|| panic!("[{n}] ADR-0158 D3: creating an object with a `$policy` stamps `$replay-floor`"));
        assert_eq!(seq, head, "[{n}] the mark is the bus high-water at the write, read before the write's own events");
        assert!(!epoch.is_empty(), "[{n}] the mark names an epoch");

        let head = fx.publish(&fx.p("noise"), "probe1");
        fx.must_put(&fx.alice, &o, &policy(&["owner"], false)).await;
        assert_eq!(fx.mark(&o), Some((epoch.clone(), head)), "[{n}] a changed `$policy` moves the mark to the new high-water, same epoch");

        let before = fx.mark(&o);
        fx.publish(&fx.p("noise"), "probe2");
        fx.must_put(&fx.alice, &o, &policy(&["owner"], false)).await;
        assert_eq!(fx.mark(&o), before, "[{n}] restating the same `$policy` does not move the mark");
        fx.must_put(&fx.alice, &o, r#"{"k":"w"}"#).await;
        assert_eq!(fx.mark(&o), before, "[{n}] a member-only write does not move the mark");

        let head = fx.publish(&fx.p("noise"), "probe3");
        fx.must_put(&fx.alice, &o, r#"{"$policy":null}"#).await;
        assert_eq!(fx.mark(&o), Some((epoch.clone(), head)), "[{n}] removing the `$policy` (null) is a change: the mark moves and stays");
    }
}

/// Two hosts' buses are two epochs: a mark names the sequence space it was taken in. Fails today.
#[tokio::test]
async fn each_bus_mints_its_own_epoch() {
    let a = Fx::on(Arc::new(crate::store::MemStore::new()), false);
    let b = Fx::on(Arc::new(crate::store::MemStore::new()), false);
    let (oa, ob) = (a.p("e"), b.p("e"));
    a.must_put(&a.alice, &oa, &policy(&["owner"], false)).await;
    b.must_put(&b.alice, &ob, &policy(&["owner"], false)).await;
    let (ea, _) = a.mark(&oa).expect("ADR-0158 D3: the policy write stamps a mark");
    let (eb, _) = b.mark(&ob).expect("ADR-0158 D3: the policy write stamps a mark");
    assert_ne!(ea, eb, "ADR-0158 D2: a non-durable bus mints a random epoch at boot");
}

/// The mark never shows: not in a GET body, a listing row, `?meta=policy` or `?meta=provenance`; a client
/// write naming it is `400`; the ETag ignores it. The first assertion proves the mark exists, so the
/// invisibility checks cannot pass vacuously. Fails today on that precondition.
#[tokio::test]
async fn the_mark_is_invisible_unwritable_and_outside_the_etag() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), false);
        let o = fx.p("inv");
        fx.must_put(&fx.alice, &o, &format!(r#"{{"k":"v",{}"#, &policy(&["owner", "sub:bob"], false)[1..])).await;
        let (_, seq) = fx.mark(&o).unwrap_or_else(|| panic!("[{n}] precondition: the policy write stamped a mark"));
        let value = fx.stored(&o)[FLOOR].as_str().unwrap().to_string();

        let uris = [
            format!("/v1/{o}"),
            format!("/v1/{o}?meta=policy"),
            format!("/v1/{o}?meta=provenance"),
            format!("/v1?prefix={}/", fx.root),
        ];
        for u in &uris {
            let r = fx.get(&fx.alice, u).await;
            assert!(r.status.is_success(), "[{n}] GET {u}: {} {}", r.status, r.text());
            let t = r.text();
            assert!(!t.contains("replay-floor") && !t.contains(&value), "[{n}] GET {u} leaks the mark: {t}");
        }

        let r = fx.put(&fx.alice, &o, &format!(r#"{{"{FLOOR}":"x:0"}}"#)).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "[{n}] a client write naming the mark is refused: {}", r.text());
        assert_eq!(fx.mark(&o).map(|m| m.1), Some(seq), "[{n}] and writes nothing");

        let tag = |r: &Resp| r.headers.get(header::ETAG).expect("etag").to_str().unwrap().to_string();
        let t0 = tag(&fx.get(&fx.alice, &format!("/v1/{o}")).await);
        let mut attrs = fx.stored(&o);
        attrs.insert(FLOOR.to_string(), json!(format!("planted:{}", seq + 1000)));
        fx.st.store.put_attrs(&o, &attrs).expect("plant");
        assert_eq!(tag(&fx.get(&fx.alice, &format!("/v1/{o}")).await), t0, "[{n}] ADR-0158 D3: the mark is outside the ETag basis");
    }
}

// ---- SSE replay -------------------------------------------------------------------------------

/// The #78 scenario. alice narrows the read list to owner-only and restores it; bob resumes with a cursor
/// from before. Fails today: the narrowed window's events are replayed and no gap is sent.
#[tokio::test]
async fn a_resume_never_replays_what_was_published_while_the_reader_was_out_header() {
    narrow_and_restore(Cur::Header(0)).await;
}

/// Same through `?after=`. Fails today.
#[tokio::test]
async fn a_resume_never_replays_what_was_published_while_the_reader_was_out_after() {
    narrow_and_restore(Cur::After(0)).await;
}

async fn narrow_and_restore(kind: Cur) {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), false);
        let o = fx.p("r1");
        fx.must_put(&fx.alice, &o, &format!(r#"{{"k":"v",{}"#, &policy(&["owner", "sub:bob"], false)[1..])).await;
        fx.publish(&o, "E0");
        let e1 = fx.publish(&o, "E1-before-narrowing");
        fx.must_put(&fx.alice, &o, &policy(&["owner"], false)).await;
        fx.publish(&o, "E2-hidden-while-out");
        let last_out = fx.publish(&o, "E2b-hidden-while-out");
        fx.must_put(&fx.alice, &o, &policy(&["owner", "sub:bob"], false)).await;
        fx.publish(&o, "E3-after-restore");
        let cur = match kind {
            Cur::After(_) => Cur::After(e1),
            _ => Cur::Header(e1),
        };
        let s = fx.sse(&fx.bob, &o, cur, "E3-after-restore").await;
        assert_resume_withholds(n, &s, &["E2-hidden-while-out", "E2b-hidden-while-out"], "E3-after-restore", last_out);
    }
}

/// A subscribe with no cursor starts after the floor and sends no gap (ADR-0096: nothing to repair).
/// Fails today: it replays the whole retained history, the secret window included.
#[tokio::test]
async fn a_fresh_subscribe_starts_after_the_floor_without_a_gap() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), false);
        let o = fx.p("r2");
        fx.must_put(&fx.alice, &o, &format!(r#"{{"k":"v",{}"#, &policy(&["owner", "sub:bob"], false)[1..])).await;
        fx.publish(&o, "E1");
        fx.must_put(&fx.alice, &o, &policy(&["owner"], false)).await;
        let last_out = fx.publish(&o, "E2-hidden-while-out");
        fx.must_put(&fx.alice, &o, &policy(&["owner", "sub:bob"], false)).await;
        fx.publish(&o, "E3-after-restore");
        let s = fx.sse(&fx.bob, &o, Cur::Fresh, "E3-after-restore").await;
        assert_eq!(s.status, StatusCode::OK, "[{n}] {}", s.text);
        assert!(s.has("E3-after-restore"), "[{n}] live: {}", s.text);
        assert!(!s.has("E2-hidden-while-out") && !s.has("E1"), "[{n}] nothing from before the change: {}", s.text);
        assert!(s.min_id().is_none_or(|m| m > last_out), "[{n}] replay starts after the floor: {}", s.text);
        assert!(s.gaps().is_empty(), "[{n}] a cursorless subscribe gets no gap: {}", s.text);
    }
}

/// A floor at or below the cursor changes nothing: events the ring evicted still give a `gap` with `missed`.
/// Guard (passes today).
#[tokio::test]
async fn a_floor_below_the_cursor_leaves_the_eviction_gap_alone() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), false);
        let o = fx.p("r3");
        fx.must_put(&fx.alice, &o, &format!(r#"{{"k":"v",{}"#, &policy(&["owner", "sub:bob"], false)[1..])).await;
        let first = fx.publish(&o, "first");
        for i in 0..300 {
            fx.publish(&o, &format!("bulk{i}"));
        }
        fx.publish(&o, "tail");
        let s = fx.sse(&fx.bob, &o, Cur::Header(first), "tail").await;
        assert!(s.has("tail"), "[{n}] {}", s.text);
        let gaps = s.gaps();
        assert_eq!(gaps.len(), 1, "[{n}] the eviction gap: {}", s.text);
        let v: Value = serde_json::from_str(&gaps[0].data).unwrap();
        assert!(v["missed"].as_u64().is_some_and(|m| m > 0), "[{n}] the eviction gap keeps its count: {}", gaps[0].data);
    }
}

/// A replay that holds an `onCreate` boundary above the floor sends no gap whatever the ring evicted
/// (ADR-0143 D1). Guard (passes today).
#[tokio::test]
async fn a_held_boundary_above_the_floor_sends_no_gap() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), false);
        let o = fx.p("r4");
        let pol = policy(&["owner", "sub:bob"], false);
        fx.must_put(&fx.alice, &o, &format!(r#"{{"k":"v",{}"#, &pol[1..])).await;
        let cursor = fx.publish(&o, "early");
        fx.must_put(&fx.alice, &o, &policy(&["owner", "sub:bob", "sub:carol"], false)).await;
        for i in 0..300 {
            fx.publish(&o, &format!("bulk{i}"));
        }
        fx.delete(&fx.alice, &o).await;
        fx.must_put(&fx.alice, &o, &format!(r#"{{"k":"v2",{}"#, &pol[1..])).await;
        fx.publish(&o, "reborn");
        let s = fx.sse(&fx.bob, &o, Cur::Header(cursor), "reborn").await;
        assert!(s.has("reborn"), "[{n}] {}", s.text);
        assert!(s.frames.iter().any(|f| f.event == "onCreate"), "[{n}] the replay holds the new incarnation's onCreate: {}", s.text);
        assert!(s.gaps().is_empty(), "[{n}] no gap when a boundary is held: {}", s.text);
        assert!(!s.has("bulk"), "[{n}] nothing of the earlier incarnation: {}", s.text);
    }
}

// ---- the walk: inherited policy ---------------------------------------------------------------

/// The governing anchor's policy change withholds its descendant's earlier events. Fails today.
#[tokio::test]
async fn an_anchor_policy_change_withholds_a_descendants_earlier_events() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), true);
        let (a, x) = (fx.p("a"), fx.p("a/x"));
        fx.must_put(&fx.alice, &a, &policy(&["owner", "sub:bob"], true)).await;
        fx.must_put(&fx.alice, &x, r#"{"k":"v"}"#).await;
        let e0 = fx.publish(&x, "I0");
        let e1 = fx.publish(&x, "I1-secret");
        fx.must_put(&fx.alice, &a, &policy(&["owner", "sub:bob", "sub:carol"], true)).await;
        fx.publish(&x, "I3-after");
        let s = fx.sse(&fx.bob, &x, Cur::Header(e0), "I3-after").await;
        assert_resume_withholds(n, &s, &["I1-secret"], "I3-after", e1);
    }
}

/// Creating a `$policy` on an intermediate ancestor withholds the descendant's earlier events. Fails today.
#[tokio::test]
async fn creating_an_intermediate_policy_withholds_a_descendants_earlier_events() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), true);
        let (a, m, mx) = (fx.p("a"), fx.p("a/m"), fx.p("a/m/x"));
        fx.must_put(&fx.alice, &a, &policy(&["owner", "sub:bob"], true)).await;
        fx.must_put(&fx.alice, &mx, r#"{"k":"v"}"#).await;
        let e0 = fx.publish(&mx, "M0");
        let e1 = fx.publish(&mx, "M1-secret");
        fx.must_put(&fx.alice, &m, &policy(&["owner", "sub:bob"], true)).await;
        fx.publish(&mx, "M2-after");
        let s = fx.sse(&fx.bob, &mx, Cur::Header(e0), "M2-after").await;
        assert_resume_withholds(n, &s, &["M1-secret"], "M2-after", e1);
    }
}

/// Removing an intermediate `$policy` (it unmarks the ancestor, so the governing anchor changes) withholds
/// the descendant's earlier events. Fails today.
#[tokio::test]
async fn removing_an_intermediate_policy_withholds_a_descendants_earlier_events() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), true);
        let (a, m, mx) = (fx.p("a"), fx.p("a/m"), fx.p("a/m/x"));
        fx.must_put(&fx.alice, &a, &policy(&["owner", "sub:bob"], true)).await;
        fx.must_put(&fx.alice, &m, &policy(&["owner", "sub:bob"], true)).await;
        fx.must_put(&fx.alice, &mx, r#"{"k":"v"}"#).await;
        let e0 = fx.publish(&mx, "M0");
        let e1 = fx.publish(&mx, "M1-secret");
        fx.must_put(&fx.alice, &m, r#"{"$policy":null}"#).await;
        fx.publish(&mx, "M2-after");
        let s = fx.sse(&fx.bob, &mx, Cur::Header(e0), "M2-after").await;
        assert_resume_withholds(n, &s, &["M1-secret"], "M2-after", e1);
    }
}

/// Reowning the governing anchor (the operator's online door) withholds the descendant's earlier events and
/// stamps the anchor. Fails today.
#[tokio::test]
async fn reowning_the_governing_anchor_withholds_a_descendants_earlier_events() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), true);
        let (a, x) = (fx.p("a"), fx.p("a/x"));
        fx.must_put(&fx.alice, &a, &policy(&["owner", "sub:bob"], true)).await;
        fx.must_put(&fx.alice, &x, r#"{"k":"v"}"#).await;
        let before = fx.mark(&a);
        let e0 = fx.publish(&x, "R0");
        let e1 = fx.publish(&x, "R1-secret");
        fx.reown("alice", "carol", &a).await;
        assert!(fx.mark(&a) > before && fx.mark(&a).is_some_and(|m| m.1 >= e1), "[{n}] ADR-0158 D3: reown stamps the anchor with the high-water");
        fx.publish(&x, "R3-after");
        let s = fx.sse(&fx.bob, &x, Cur::Header(e0), "R3-after").await;
        assert_resume_withholds(n, &s, &["R1-secret"], "R3-after", e1);
    }
}

/// Reowning an object stamps it and withholds its earlier events, for a cursor resume (gap) and a fresh
/// subscribe (none). Fails today.
#[tokio::test]
async fn reowning_an_object_withholds_its_earlier_events() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), false);
        let o = fx.p("ro");
        fx.must_put(&fx.alice, &o, &format!(r#"{{"k":"v",{}"#, &policy(&["owner", "sub:bob"], false)[1..])).await;
        let before = fx.mark(&o).expect("creation with a policy stamps");
        let e0 = fx.publish(&o, "O0");
        let e1 = fx.publish(&o, "O1-secret");
        fx.reown("alice", "carol", &o).await;
        let after = fx.mark(&o).expect("still marked");
        assert_eq!(after.0, before.0, "[{n}] same epoch");
        assert!(after.1 >= e1, "[{n}] ADR-0158 D1(b): reown stamps the high-water ({after:?} vs {e1})");
        fx.publish(&o, "O3-after");
        let s = fx.sse(&fx.bob, &o, Cur::Header(e0), "O3-after").await;
        assert_resume_withholds(n, &s, &["O1-secret"], "O3-after", e1);
        let f = fx.sse(&fx.bob, &o, Cur::Fresh, "O3-after").await;
        assert!(f.has("O3-after") && !f.has("O1-secret") && f.gaps().is_empty(), "[{n}] a fresh subscribe: {}", f.text);
    }
}

// ---- what must not be withheld ----------------------------------------------------------------

/// A policy change on an unrelated anchor, an ancestor of an object with its own policy, and (inheritance
/// off) the ancestor of a policy-less object are not authorization changes for the object: its earlier
/// events are replayed and no gap is sent. Guard (passes today; breaks if the floor reads too much).
#[tokio::test]
async fn a_change_the_object_does_not_depend_on_withholds_nothing() {
    for b in backends() {
        let n = b.name;
        // Inheritance on: an unrelated anchor, and an ancestor above an object that has its own policy.
        let fx = Fx::on(b.store.clone(), true);
        let (a, other, own) = (fx.p("a"), fx.p("other"), fx.p("a/own"));
        fx.must_put(&fx.alice, &a, &policy(&["owner", "sub:bob"], true)).await;
        fx.must_put(&fx.alice, &other, &policy(&["owner", "sub:bob"], true)).await;
        fx.must_put(&fx.alice, &own, &policy(&["owner", "sub:bob"], false)).await;
        let x = fx.p("a/x");
        fx.must_put(&fx.alice, &x, r#"{"k":"v"}"#).await;
        let cx = fx.publish(&x, "X0");
        let co = fx.publish(&own, "W0");
        fx.publish(&x, "X1-kept");
        fx.publish(&own, "W1-kept");
        fx.must_put(&fx.alice, &other, &policy(&["owner", "sub:bob", "sub:carol"], true)).await;
        fx.must_put(&fx.alice, &fx.p("a"), &policy(&["owner", "sub:bob", "sub:carol"], true)).await;
        fx.publish(&x, "X2");
        fx.publish(&own, "W2");
        // `x` lost its governing anchor's old state, so it IS cut by the change to `a`; `own` and the unrelated `other` are not.
        let s = fx.sse(&fx.bob, &own, Cur::Header(co), "W2").await;
        assert!(s.has("W1-kept") && s.has("W2"), "[{n}] an object with its own policy keeps its history across an ancestor's change: {}", s.text);
        assert!(s.gaps().is_empty(), "[{n}] and gets no gap: {}", s.text);
        let _ = cx;

        // Inheritance off: the ancestor does not govern a policy-less object, so its change is not one for it.
        let off = Fx::on(b.store.clone(), false);
        let (oa, ox) = (off.p("a"), off.p("a/x"));
        off.must_put(&off.alice, &oa, &policy(&["owner", "sub:bob"], true)).await;
        off.must_put(&off.alice, &ox, r#"{"k":"v"}"#).await;
        let c = off.publish(&ox, "Y0");
        off.publish(&ox, "Y1-kept");
        off.must_put(&off.alice, &oa, &policy(&["owner", "sub:bob", "sub:carol"], true)).await;
        off.publish(&ox, "Y2");
        let s = off.sse(&off.bob, &ox, Cur::Header(c), "Y2").await;
        assert!(s.has("Y1-kept") && s.has("Y2"), "[{n}] inheritance off: only the object's own mark counts: {}", s.text);
        assert!(s.gaps().is_empty(), "[{n}] {}", s.text);
    }
}

/// A mark counts only in the epoch that took it. A planted mark of another epoch is ignored; the same
/// object's real epoch, with a seq above the earlier events, withholds them. Fails today on the second half.
#[tokio::test]
async fn a_mark_counts_only_in_its_own_epoch() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), false);
        let o = fx.p("ep");
        fx.must_put(&fx.alice, &o, &format!(r#"{{"k":"v",{}"#, &policy(&["owner", "sub:bob"], false)[1..])).await;
        let (epoch, _) = fx.mark(&o).unwrap_or_else(|| panic!("[{n}] precondition: the policy write stamped a mark"));
        let e0 = fx.publish(&o, "P0");
        fx.publish(&o, "P1-old");
        let high = fx.publish(&o, "P2-old");
        let plant = |mark: String| {
            let mut attrs = fx.stored(&o);
            attrs.insert(FLOOR.to_string(), json!(mark));
            fx.st.store.put_attrs(&o, &attrs).expect("plant");
        };

        plant(format!("{epoch}-from-another-boot:{}", high + 1_000_000));
        fx.publish(&o, "P3-after");
        let s = fx.sse(&fx.bob, &o, Cur::Header(e0), "P3-after").await;
        assert!(s.has("P1-old") && s.has("P3-after") && s.gaps().is_empty(), "[{n}] ADR-0158 D2: a mark from another epoch is ignored: {}", s.text);

        plant(format!("{epoch}:{high}"));
        let s = fx.sse(&fx.bob, &o, Cur::Header(e0), "P3-after").await;
        assert_resume_withholds(n, &s, &["P1-old", "P2-old"], "P3-after", high);
    }
}

// ---- store faults -----------------------------------------------------------------------------

/// A store fault on a read of the governing walk at subscribe never yields a stream that replays without
/// the floor: a permanent fault on the anchor is `503` (restact#205: fail closed), and a one-shot fault on
/// the `n`th read, for each `n`, is a refusal (`503`, or the gate's `404` when only the gate's read failed)
/// and never `200`. The sweep covers a floor read the walk adds whatever the read order. Asserts the fault
/// fired. Guard (passes today: only the gate reads); it breaks if the floor swallows a fault and replays.
#[tokio::test]
async fn a_store_fault_while_reading_the_floor_never_opens_a_stream() {
    for b in backends() {
        let n = b.name;
        let faulty = FaultStore::new(b.store.clone());
        let fx = Fx::on(faulty.clone(), true);
        let (a, x) = (fx.p("a"), fx.p("a/x"));
        fx.must_put(&fx.alice, &a, &policy(&["owner", "sub:bob"], true)).await;
        fx.must_put(&fx.alice, &x, r#"{"k":"v"}"#).await;
        let e0 = fx.publish(&x, "F0");
        fx.publish(&x, "F1");
        assert_eq!(fx.sse(&fx.bob, &x, Cur::Header(e0), "F1").await.status, StatusCode::OK, "[{n}] control: no fault, the subscribe opens");
        let mut fired = 0;
        for nth in 1..=12 {
            let before = faulty.injected();
            faulty.fail_get_attrs_nth(&a, nth);
            let s = fx.sse(&fx.bob, &x, Cur::Header(e0), "").await;
            if faulty.injected() > before {
                fired += 1;
                assert_ne!(s.status, StatusCode::OK, "[{n}] a fault on read #{nth} of the anchor opened a stream: {}", s.text);
            }
        }
        assert!(fired >= 1, "[{n}] the fault must have fired, or this proves nothing");
        faulty.fail_get_attrs(&a);
        let s = fx.sse(&fx.bob, &x, Cur::Header(e0), "").await;
        assert_eq!(s.status, StatusCode::SERVICE_UNAVAILABLE, "[{n}] a dead anchor read answers 503, not 404: {}", s.text);
        assert!(s.text.contains("unavailable"), "[{n}] {}", s.text);
    }
}

/// A fault in the floor's own read, with the object readable, answers `503` and never opens a stream that
/// replays without it. The sweep fails the `n`th read of the object, so some `n` lands on the floor's read
/// after the gate's reads passed.
#[tokio::test]
async fn a_fault_in_the_floor_itself_answers_503() {
    for b in backends() {
        let n = b.name;
        let faulty = FaultStore::new(b.store.clone());
        let fx = Fx::on(faulty.clone(), false);
        let o = fx.p("fl");
        fx.must_put(&fx.alice, &o, &format!(r#"{{"k":"v",{}"#, &policy(&["owner", "sub:bob"], false)[1..])).await;
        let e0 = fx.publish(&o, "L0");
        fx.publish(&o, "L1");
        let mut statuses = Vec::new();
        for nth in 1..=8 {
            let before = faulty.injected();
            faulty.fail_get_attrs_nth(&o, nth);
            let s = fx.sse(&fx.bob, &o, Cur::Header(e0), "").await;
            if faulty.injected() > before {
                statuses.push(s.status);
            }
            faulty.heal();
        }
        assert!(statuses.iter().all(|s| *s != StatusCode::OK), "[{n}] a faulted read opened a stream: {statuses:?}");
        assert!(statuses.contains(&StatusCode::SERVICE_UNAVAILABLE), "[{n}] no read answered 503: {statuses:?}");
    }
}

/// An event sequence that cannot be read refuses a subscribe and a `$policy` write with `503`, and the
/// write changes nothing: the host never commits an authorization change it cannot mark.
#[tokio::test]
async fn an_unreadable_event_sequence_refuses_the_subscribe_and_the_policy_write() {
    struct Broken;
    impl crate::events::EventTransport for Broken {
        fn publish(&self, _t: &str, _n: &str, _d: &str) -> u64 {
            0
        }
        fn replay(&self, _t: &str, _a: u64, _e: usize, _b: usize) -> (Vec<crate::events::Event>, u64) {
            (Vec::new(), 0)
        }
        fn replay_mark(&self) -> Option<(String, u64)> {
            None
        }
    }
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), false);
        let o = fx.p("bk");
        let wide = format!(r#"{{"k":"v",{}"#, &policy(&["owner", "sub:bob"], false)[1..]);
        fx.must_put(&fx.alice, &o, &wide).await;
        let before = fx.stored(&o);
        fx.st.event_bus.set_transport(Arc::new(Broken));
        let s = fx.sse(&fx.bob, &o, Cur::Header(1), "").await;
        assert_eq!(s.status, StatusCode::SERVICE_UNAVAILABLE, "[{n}] subscribe: {}", s.text);
        let r = fx.put(&fx.alice, &o, &policy(&["owner"], false)).await;
        assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "[{n}] policy write: {}", r.text());
        assert_eq!(fx.stored(&o), before, "[{n}] the refused write changed nothing");
    }
}
