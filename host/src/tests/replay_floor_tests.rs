//! ADR-0158 (restactd#1278): event replay stops at an authorization change, and a deleted marked
//! anchor leaves a tombstone.
//!
//! The executor and `AppState` share one event bus, as `server/serve.rs` wires them, so a data-plane write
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
use crate::store::{Attrs, Store};
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::grants_tests::{backends, token, uniq, SECRET};
use crate::wasm_exec::WasmtimeExecutor;

pub(crate) const FLOOR: &str = "$replay-floor";

pub(crate) fn policy(read: &[&str], inherit: bool) -> String {
    let r: Vec<String> = read.iter().map(|s| format!("\"{s}\"")).collect();
    let inh = if inherit { r#""inherit":true,"# } else { "" };
    format!(r#"{{"$policy":{{{inh}"read":[{}],"write":["owner"],"delete":["owner"]}}}}"#, r.join(","))
}

pub(crate) struct Resp {
    pub(crate) status: StatusCode,
    pub(crate) headers: HeaderMap,
    pub(crate) body: Vec<u8>,
}

impl Resp {
    pub(crate) fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).to_string()
    }
}

/// One SSE frame as it reached the wire.
#[derive(Debug, Clone)]
pub(crate) struct Frame {
    pub(crate) id: Option<u64>,
    pub(crate) event: String,
    pub(crate) data: String,
}

pub(crate) struct Stream {
    pub(crate) status: StatusCode,
    pub(crate) text: String,
    pub(crate) frames: Vec<Frame>,
}

impl Stream {
    pub(crate) fn has(&self, marker: &str) -> bool {
        self.frames.iter().any(|f| f.data.contains(marker))
    }
    pub(crate) fn gaps(&self) -> Vec<&Frame> {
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
pub(crate) enum Cur {
    Fresh,
    Header(u64),
    After(u64),
}

pub(crate) fn parse_mark(s: &str) -> (String, u64) {
    let (epoch, seq) = s.rsplit_once(':').unwrap_or_else(|| panic!("a mark is \"<epoch>:<seq>\", got {s:?}"));
    (epoch.to_string(), seq.parse().unwrap_or_else(|_| panic!("the mark's seq is a number, got {s:?}")))
}

pub(crate) struct Fx {
    pub(crate) st: Arc<AppState>,
    pub(crate) root: String,
    pub(crate) alice: String,
    pub(crate) bob: String,
    pub(crate) op: String,
}

impl Fx {
    pub(crate) fn on(store: Arc<dyn Store>, inherit: bool) -> Fx {
        Fx::on_cfg(store, inherit, false, false)
    }

    /// `atomic`: the per-invocation commit consistency; `capture`: the executor runs as a process-isolation worker does.
    pub(crate) fn on_cfg(store: Arc<dyn Store>, inherit: bool, atomic: bool, capture: bool) -> Fx {
        let mut exec = WasmtimeExecutor::new(store.clone()).expect("executor");
        exec.set_policy_inheritance(inherit);
        exec.set_atomic_invocation(atomic);
        let bus = exec.event_bus();
        if capture {
            bus.start_capture();
        }
        Fx::over(store, Arc::new(exec), bus, inherit)
    }

    /// A fixture over an already-built executor (a `ProcessExecutor` for the isolation cells) and its parent bus.
    pub(crate) fn over(
        store: Arc<dyn Store>,
        exec: Arc<dyn crate::executors::Executor>,
        bus: Arc<crate::events::EventBus>,
        inherit: bool,
    ) -> Fx {
        let st = crate::tests::http_tests::mk_state(exec, Some(SECRET.to_vec()), Default::default());
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.store = store;
        st.policy_inheritance = inherit;
        st.event_bus = bus;
        st.reown_policy = Some(crate::policy::parse_subjects(&["sub:op".to_string()]));
        let root: String = uniq("rf").chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase();
        Fx { st: Arc::new(st), root: format!("rf{root}"), alice: token("alice"), bob: token("bob"), op: token("op") }
    }

    pub(crate) fn carol(&self) -> String {
        token("carol")
    }

    pub(crate) fn p(&self, rest: &str) -> String {
        format!("{}/{rest}", self.root)
    }

    pub(crate) async fn call(&self, method: &str, uri: &str, who: &str, ctype: Option<&str>, body: &[u8]) -> Resp {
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

    pub(crate) async fn get(&self, who: &str, uri: &str) -> Resp {
        self.call("GET", uri, who, None, b"").await
    }

    pub(crate) async fn put(&self, who: &str, path: &str, body: &str) -> Resp {
        self.call("PUT", &format!("/act/{path}"), who, Some("application/json"), body.as_bytes()).await
    }

    pub(crate) async fn must_put(&self, who: &str, path: &str, body: &str) {
        let r = self.put(who, path, body).await;
        assert!(
            matches!(r.status, StatusCode::CREATED | StatusCode::NO_CONTENT),
            "setup PUT {path}: {} {}",
            r.status,
            r.text()
        );
    }

    /// Delete marked anchor `path` although it still governs a stored object, a state no write through this
    /// host leaves (ADR-0209): the walk's query sees nothing below. Otherwise the delete is refused `409`,
    /// so this is the only way a stored descendant keeps its history past its anchor.
    async fn delete_past_the_walk(&self, raced: &FaultStore, who: &str, path: &str) {
        raced.empty_queries(true);
        let r = self.call("DELETE", &format!("/act/{path}"), who, None, b"").await;
        raced.empty_queries(false);
        assert!(r.status.is_success(), "setup DELETE {path}: {} {}", r.status, r.text());
    }

    async fn delete(&self, who: &str, path: &str) {
        let r = self.call("DELETE", &format!("/act/{path}"), who, None, b"").await;
        assert!(r.status.is_success(), "setup DELETE {path}: {} {}", r.status, r.text());
    }

    /// The operator's online reown (`POST /admin/reown`), asserted to have moved something.
    pub(crate) async fn reown(&self, from: &str, to: &str, path: &str) {
        let body = json!({"from": from, "to": to, "path": path, "subtree": false, "dryRun": false}).to_string();
        let r = self.call("POST", "/admin/reown", &self.op, Some("application/json"), body.as_bytes()).await;
        assert_eq!(r.status, StatusCode::OK, "reown {path}: {}", r.text());
        let v: Value = serde_json::from_slice(&r.body).expect("reown body");
        assert_eq!(v["objects"], 1, "the reown moved {path}: {v}");
    }

    /// Publish `{"m": marker}` on `topic` as a verb would; returns the event's seq.
    pub(crate) fn publish(&self, topic: &str, marker: &str) -> u64 {
        self.st.event_bus.publish(topic, "note", &format!(r#"{{"m":"{marker}"}}"#)).seq
    }

    pub(crate) fn stored(&self, path: &str) -> Attrs {
        self.st.store.get_attrs(path).expect("store read")
    }

    /// The tombstone a deleted marked anchor leaves (ADR-0158 D4): the store key `@replay-floor/<path>`
    /// holding the same `$replay-floor` string an object carries. `None` when no key is stored.
    fn tomb(&self, path: &str) -> Option<(String, u64)> {
        self.st
            .store
            .get_attrs(&format!("@replay-floor/{path}"))
            .expect("store read")
            .get(FLOOR)
            .map(|v| parse_mark(v.as_str().unwrap_or_else(|| panic!("a tombstone holds a mark string, got {v}"))))
    }

    async fn try_delete(&self, who: &str, path: &str) -> Resp {
        self.call("DELETE", &format!("/act/{path}"), who, None, b"").await
    }

    pub(crate) fn mark(&self, path: &str) -> Option<(String, u64)> {
        self.stored(path)
            .get(FLOOR)
            .map(|v| parse_mark(v.as_str().unwrap_or_else(|| panic!("{FLOOR} is a string, got {v}"))))
    }

    /// Subscribe to `topic` as `who` and read until a frame whose data holds `until` (empty: do not wait),
    /// then drain what is already queued. Non-200 answers return the status and body.
    pub(crate) async fn sse(&self, who: &str, topic: &str, cur: Cur, until: &str) -> Stream {
        use tokio_stream::StreamExt;
        let uri = match cur {
            Cur::After(n) => format!("/act/{topic}?after={n}"),
            _ => format!("/act/{topic}"),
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
            let text =
                String::from_utf8_lossy(&axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body"))
                    .to_string();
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
        while let Ok(Some(Ok(chunk))) = tokio::time::timeout(std::time::Duration::from_millis(200), stream.next()).await
        {
            text.push_str(&String::from_utf8_lossy(&chunk));
        }
        Stream { status, frames: parse_frames(&text), text }
    }
}

/// Bob, who may read `topic` throughout, resumes after `cur` and must receive `sentinel` but none of
/// `secrets`, and exactly one `gap` without `missed` ahead of everything else (a cursor resume that lost events).
pub(crate) fn assert_resume_withholds(n: &str, s: &Stream, secrets: &[&str], sentinel: &str, floor_seq: u64) {
    assert_eq!(s.status, StatusCode::OK, "[{n}] bob subscribes: {}", s.text);
    assert!(s.has(sentinel), "[{n}] the event after the change is delivered (the stream is live): {}", s.text);
    for m in secrets {
        assert!(
            !s.has(m),
            "[{n}] ADR-0158 D1: an event published before the authorization change ({m}) must not be replayed: {}",
            s.text
        );
    }
    if let Some(min) = s.frames.iter().filter(|f| f.event != "gap").filter_map(|f| f.id).min() {
        assert!(
            min > floor_seq,
            "[{n}] no replayed frame may be at or below the floor ({min} <= {floor_seq}): {}",
            s.text
        );
    }
    let gaps = s.gaps();
    assert_eq!(gaps.len(), 1, "[{n}] ADR-0158 D6: one gap frame for a cursor resume the floor cut: {}", s.text);
    assert_eq!(s.frames[0].event, "gap", "[{n}] the gap comes ahead of the replay: {}", s.text);
    let v: Value = serde_json::from_str(&gaps[0].data).expect("gap data is JSON");
    assert!(
        v.get("missed").is_none(),
        "[{n}] the gap names no count (withheld events must not be counted): {}",
        gaps[0].data
    );
}

// ---- the mark ---------------------------------------------------------------------------------

/// Set, change, remove or create-with a `$policy` stamps `$replay-floor` = `<epoch>:<seq>`, `seq` the bus
/// high-water at the write; an unchanged `$policy` and a member-only write leave it alone; an object with
/// no policy has none.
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
        let (epoch, seq) = fx
            .mark(&o)
            .unwrap_or_else(|| panic!("[{n}] ADR-0158 D3: creating an object with a `$policy` stamps `$replay-floor`"));
        assert_eq!(seq, head, "[{n}] the mark is the bus high-water at the write, read before the write's own events");
        assert!(!epoch.is_empty(), "[{n}] the mark names an epoch");

        let head = fx.publish(&fx.p("noise"), "probe1");
        fx.must_put(&fx.alice, &o, &policy(&["owner"], false)).await;
        assert_eq!(
            fx.mark(&o),
            Some((epoch.clone(), head)),
            "[{n}] a changed `$policy` moves the mark to the new high-water, same epoch"
        );

        let before = fx.mark(&o);
        fx.publish(&fx.p("noise"), "probe2");
        fx.must_put(&fx.alice, &o, &policy(&["owner"], false)).await;
        assert_eq!(fx.mark(&o), before, "[{n}] restating the same `$policy` does not move the mark");
        fx.must_put(&fx.alice, &o, r#"{"k":"w"}"#).await;
        assert_eq!(fx.mark(&o), before, "[{n}] a member-only write does not move the mark");

        let head = fx.publish(&fx.p("noise"), "probe3");
        fx.must_put(&fx.alice, &o, r#"{"$policy":null}"#).await;
        assert_eq!(
            fx.mark(&o),
            Some((epoch.clone(), head)),
            "[{n}] removing the `$policy` (null) is a change: the mark moves and stays"
        );
    }
}

/// Two hosts' buses are two epochs: a mark names the sequence space it was taken in.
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
/// invisibility checks cannot pass vacuously.
async fn the_mark_is_invisible_unwritable_and_outside_the_etag() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), false);
        let o = fx.p("inv");
        fx.must_put(&fx.alice, &o, &format!(r#"{{"k":"v",{}"#, &policy(&["owner", "sub:bob"], false)[1..])).await;
        let (_, seq) = fx.mark(&o).unwrap_or_else(|| panic!("[{n}] precondition: the policy write stamped a mark"));
        let value = fx.stored(&o)[FLOOR].as_str().unwrap().to_string();

        let uris = [
            format!("/act/{o}"),
            format!("/act/{o}?meta=policy"),
            format!("/act/{o}?meta=provenance"),
            format!("/act?prefix={}/", fx.root),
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
        let t0 = tag(&fx.get(&fx.alice, &format!("/act/{o}")).await);
        let mut attrs = fx.stored(&o);
        attrs.insert(FLOOR.to_string(), json!(format!("planted:{}", seq + 1000)));
        fx.st.store.put_attrs(&o, &attrs).expect("plant");
        assert_eq!(
            tag(&fx.get(&fx.alice, &format!("/act/{o}")).await),
            t0,
            "[{n}] ADR-0158 D3: the mark is outside the ETag basis"
        );
    }
}

// ---- SSE replay -------------------------------------------------------------------------------

/// The #78 scenario. alice narrows the read list to owner-only and restores it; bob resumes with a cursor
/// from before; the narrowed window's events are withheld and a gap is sent.
async fn a_resume_never_replays_what_was_published_while_the_reader_was_out_header() {
    narrow_and_restore(Cur::Header(0)).await;
}

#[test]
fn a_policy_write_mints_invisible_replays_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        a_policy_write_stamps_the_bus_high_water,
        each_bus_mints_its_own_epoch,
        the_mark_is_invisible_unwritable_and_outside_the_etag,
        a_resume_never_replays_what_was_published_while_the_reader_was_out_header,
    );
}

/// Same through `?after=`.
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
/// The whole retained history, the secret window included, is not replayed.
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

/// A floor at or below the cursor changes nothing: events the ring evicted still give one `gap`, with no count (ADR-0169).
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
        assert!(v.get("missed").is_none(), "[{n}] the eviction gap names no count: {}", gaps[0].data);
    }
}

/// bob reads `t`; alice narrows it, publishes events he cannot read, and restores his read; the ring then
/// evicts far past them. He resumes at the restore. The gap names no count: the eviction tally that reaches
/// the resume includes the events published while he was shut out, and a number would tell him how many
/// (ADR-0169). More events follow the restore than the ring tracks one by one, so the tally's untracked
/// term is in play.
async fn a_resume_gap_after_a_narrow_and_restore_names_no_count() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), false);
        let o = fx.p("r12");
        let readable = format!(r#"{{"k":"v",{}"#, &policy(&["owner", "sub:bob"], false)[1..]);
        fx.must_put(&fx.alice, &o, &readable).await;
        fx.must_put(&fx.alice, &o, &policy(&["owner"], false)).await;
        for i in 0..300 {
            fx.publish(&o, &format!("HIDDEN{i}"));
        }
        fx.must_put(&fx.alice, &o, &readable).await;
        let restore = fx.mark(&o).expect("the restore's mark").1;
        for i in 0..4500 {
            fx.publish(&o, &format!("later{i}"));
        }
        fx.publish(&o, "TAIL");
        let s = fx.sse(&fx.bob, &o, Cur::Header(restore), "TAIL").await;
        assert!(s.has("TAIL"), "[{n}] the stream is live: {:.300}", s.text);
        assert!(!s.has("HIDDEN"), "[{n}] an event published while bob was shut out reached him: {:.300}", s.text);
        let gaps = s.gaps();
        assert_eq!(gaps.len(), 1, "[{n}] control: the resume past evicted events gets one gap: {:.300}", s.text);
        let v: Value = serde_json::from_str(&gaps[0].data).expect("gap data is JSON");
        assert!(
            v.get("missed").is_none(),
            "[{n}] the gap counts events evicted while bob could not read t: {}",
            gaps[0].data
        );
    }
}

#[test]
fn a_resume_replays_subscribe_below_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        a_resume_never_replays_what_was_published_while_the_reader_was_out_after,
        a_fresh_subscribe_starts_after_the_floor_without_a_gap,
        a_floor_below_the_cursor_leaves_the_eviction_gap_alone,
        a_resume_gap_after_a_narrow_and_restore_names_no_count,
    );
}

/// A replay that holds an `onCreate` boundary above the floor sends no gap whatever the ring evicted
/// (ADR-0143 D1).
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
        assert!(
            s.frames.iter().any(|f| f.event == "onCreate"),
            "[{n}] the replay holds the new incarnation's onCreate: {}",
            s.text
        );
        assert!(s.gaps().is_empty(), "[{n}] no gap when a boundary is held: {}", s.text);
        assert!(!s.has("bulk"), "[{n}] nothing of the earlier incarnation: {}", s.text);
    }
}

// ---- the walk: inherited policy ---------------------------------------------------------------

/// The governing anchor's policy change withholds its descendant's earlier events.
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

/// Creating a `$policy` on an intermediate ancestor withholds the descendant's earlier events.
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
/// the descendant's earlier events.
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

#[test]
fn a_held_boundary_policy_intermediate_withholds_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        a_held_boundary_above_the_floor_sends_no_gap,
        an_anchor_policy_change_withholds_a_descendants_earlier_events,
        creating_an_intermediate_policy_withholds_a_descendants_earlier_events,
        removing_an_intermediate_policy_withholds_a_descendants_earlier_events,
    );
}

/// Reowning the governing anchor (the operator's online door) withholds the descendant's earlier events and
/// stamps the anchor.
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
        assert!(
            fx.mark(&a) > before && fx.mark(&a).is_some_and(|m| m.1 >= e1),
            "[{n}] ADR-0158 D3: reown stamps the anchor with the high-water"
        );
        fx.publish(&x, "R3-after");
        let s = fx.sse(&fx.bob, &x, Cur::Header(e0), "R3-after").await;
        assert_resume_withholds(n, &s, &["R1-secret"], "R3-after", e1);
    }
}

/// Reowning an object stamps it and withholds its earlier events, for a cursor resume (gap) and a fresh
/// subscribe (none).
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
/// events are replayed and no gap is sent. It breaks if the floor reads too much.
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
        assert!(
            s.has("W1-kept") && s.has("W2"),
            "[{n}] an object with its own policy keeps its history across an ancestor's change: {}",
            s.text
        );
        assert!(s.gaps().is_empty(), "[{n}] and gets no gap: {}", s.text);
        let _ = cx;

        // Inheritance off: the ancestor does not govern a policy-less object, so its change is not one for it.
        let off = Fx::on(b.store.clone(), false);
        let (oa, ox) = (off.p("a"), off.p("a/x"));
        off.must_put(&off.alice, &oa, &policy(&["owner", "sub:bob"], false)).await;
        off.must_put(&off.alice, &ox, r#"{"k":"v"}"#).await;
        let c = off.publish(&ox, "Y0");
        off.publish(&ox, "Y1-kept");
        off.must_put(&off.alice, &oa, &policy(&["owner", "sub:bob", "sub:carol"], false)).await;
        off.publish(&ox, "Y2");
        // `ox` states no `$policy`, so its owner is the reader.
        let s = off.sse(&off.alice, &ox, Cur::Header(c), "Y2").await;
        assert!(
            s.has("Y1-kept") && s.has("Y2"),
            "[{n}] inheritance off: only the object's own mark counts: {}",
            s.text
        );
        assert!(s.gaps().is_empty(), "[{n}] {}", s.text);
    }
}

/// A mark counts only in the epoch that took it. A planted mark of another epoch is ignored; the same
/// object's real epoch, with a seq above the earlier events, withholds them.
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
        assert!(
            s.has("P1-old") && s.has("P3-after") && s.gaps().is_empty(),
            "[{n}] ADR-0158 D2: a mark from another epoch is ignored: {}",
            s.text
        );

        plant(format!("{epoch}:{high}"));
        let s = fx.sse(&fx.bob, &o, Cur::Header(e0), "P3-after").await;
        assert_resume_withholds(n, &s, &["P1-old", "P2-old"], "P3-after", high);
    }
}

#[test]
fn reowning_the_governing_object_depend_counts_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        reowning_the_governing_anchor_withholds_a_descendants_earlier_events,
        reowning_an_object_withholds_its_earlier_events,
        a_change_the_object_does_not_depend_on_withholds_nothing,
        a_mark_counts_only_in_its_own_epoch,
    );
}

// ---- store faults -----------------------------------------------------------------------------

/// A store fault on a read of the governing walk at subscribe never yields a stream that replays without
/// the floor: a permanent fault on the anchor is `503` (restact#205: fail closed), and a one-shot fault on
/// the `n`th read, for each `n`, is a refusal (`503`, or the gate's `404` when only the gate's read failed)
/// and never `200`. The sweep covers a floor read the walk adds whatever the read order. Asserts the fault
/// fired. It breaks if the floor swallows a fault and replays.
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
        assert_eq!(
            fx.sse(&fx.bob, &x, Cur::Header(e0), "F1").await.status,
            StatusCode::OK,
            "[{n}] control: no fault, the subscribe opens"
        );
        let mut fired = 0;
        for nth in 1..=12 {
            let before = faulty.injected();
            faulty.fail_get_attrs_nth(&a, nth);
            let s = fx.sse(&fx.bob, &x, Cur::Header(e0), "").await;
            if faulty.injected() > before {
                fired += 1;
                assert_ne!(
                    s.status,
                    StatusCode::OK,
                    "[{n}] a fault on read #{nth} of the anchor opened a stream: {}",
                    s.text
                );
            }
        }
        assert!(fired >= 1, "[{n}] the fault must have fired, or this proves nothing");
        faulty.fail_get_attrs(&a);
        let s = fx.sse(&fx.bob, &x, Cur::Header(e0), "").await;
        assert_eq!(
            s.status,
            StatusCode::SERVICE_UNAVAILABLE,
            "[{n}] a dead anchor read answers 503, not 404: {}",
            s.text
        );
        assert!(s.text.contains("unavailable"), "[{n}] {}", s.text);
    }
}

/// A fault in the floor's own read, with the object readable, answers `503` and never opens a stream that
/// replays without it. The sweep fails the `n`th read of the object, so some `n` lands on the floor's read
/// after the gate's reads passed.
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
async fn an_unreadable_event_sequence_refuses_the_subscribe_and_the_policy_write() {
    struct Broken;
    impl crate::events::EventTransport for Broken {
        fn deleted_since(&self, _topics: &[String], _mark: u64) -> Option<Vec<String>> {
            Some(Vec::new())
        }
        fn deleted_after(&self, _topic: &str, _seq: u64) -> bool {
            false
        }
        fn publish(&self, _t: &str, _n: &str, _d: &str, _p: Option<&crate::policy::PreDeleteRead>) -> u64 {
            0
        }
        fn replay(&self, _t: &str, _a: u64, _e: usize, _b: usize) -> (Vec<crate::events::Event>, bool) {
            (Vec::new(), false)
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

#[test]
fn a_store_fault_floor_event_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        a_store_fault_while_reading_the_floor_never_opens_a_stream,
        a_fault_in_the_floor_itself_answers_503,
        an_unreadable_event_sequence_refuses_the_subscribe_and_the_policy_write,
    );
}

// ---- tombstones: a deleted marked anchor (ADR-0158 D4) ----------------------------------------

/// Deleting a marked anchor hands its descendants to the default `read=[public]`, so anyone could replay
/// their history. The anchor leaves a tombstone, and the descendant's replay stops at it: a cursorless
/// subscriber (carol, who could not read before) gets none of the earlier events and no gap, a cursor
/// resume (bob) gets one gap without `missed`.
async fn deleting_a_marked_anchor_withholds_the_descendants_earlier_events() {
    for b in backends() {
        let n = b.name;
        let raced = FaultStore::new(b.store.clone());
        let fx = Fx::on(raced.clone(), true);
        let (a, x) = (fx.p("a"), fx.p("a/x"));
        fx.must_put(&fx.alice, &a, &policy(&["owner", "sub:bob"], true)).await;
        // `x` states public read, which counts once no anchor governs it.
        fx.must_put(&fx.alice, &x, &format!(r#"{{"k":"v",{}"#, &policy(&["public"], false)[1..])).await;
        let e0 = fx.publish(&x, "T0");
        let e1 = fx.publish(&x, "T1-secret");
        assert_ne!(
            fx.sse(&fx.carol(), &x, Cur::Fresh, "").await.status,
            StatusCode::OK,
            "[{n}] control: carol cannot read under the anchor"
        );
        fx.delete_past_the_walk(&raced, &fx.alice, &a).await;
        let t = fx
            .tomb(&a)
            .unwrap_or_else(|| panic!("[{n}] ADR-0158 D4: deleting a marked anchor stores @replay-floor/{a}"));
        assert!(t.1 >= e1, "[{n}] the tombstone holds the high-water at the deletion ({t:?} vs {e1})");
        fx.publish(&x, "T3-after");
        let c = fx.sse(&fx.carol(), &x, Cur::Fresh, "T3-after").await;
        assert_eq!(
            c.status,
            StatusCode::OK,
            "[{n}] with the anchor gone the default policy lets carol read: {}",
            c.text
        );
        assert!(c.has("T3-after"), "[{n}] the event after the deletion is delivered: {}", c.text);
        assert!(
            !c.has("T1-secret") && !c.has("T0"),
            "[{n}] ADR-0158 D4: carol replays nothing from before the deletion: {}",
            c.text
        );
        assert!(c.gaps().is_empty(), "[{n}] a cursorless subscribe gets no gap: {}", c.text);
        let s = fx.sse(&fx.bob, &x, Cur::Header(e0), "T3-after").await;
        assert_resume_withholds(n, &s, &["T1-secret"], "T3-after", e1);
        let s = fx.sse(&fx.bob, &x, Cur::After(e0), "T3-after").await;
        assert_resume_withholds(n, &s, &["T1-secret"], "T3-after", e1);
    }
}

/// Re-creating the anchor's path does not lift the tombstone, whatever the new object carries: no policy
/// (a re-created object without one governs nothing, so only the tombstone remembers), a different marked
/// policy and an unmarked one. Events published between the deletion and the re-creation are above the
/// tombstone and replay. The re-created policy stamps its own mark, so the two policy variants pin that a
/// tombstone never replaces it.
async fn re_creating_the_anchor_does_not_lift_the_tombstone() {
    let variants: [(&str, Option<String>); 3] = [
        ("no policy", None),
        ("a different marked policy", Some(policy(&["owner", "sub:carol"], true))),
        ("an unmarked policy", Some(policy(&["owner"], false))),
    ];
    for b in backends() {
        for (label, new_a) in &variants {
            let n = format!("{}/{label}", b.name);
            let raced = FaultStore::new(b.store.clone());
            let fx = Fx::on(raced.clone(), true);
            let (a, x) = (fx.p("a"), fx.p("a/x"));
            fx.must_put(&fx.alice, &a, &policy(&["owner", "sub:bob"], true)).await;
            fx.must_put(&fx.alice, &x, r#"{"k":"v"}"#).await;
            let e0 = fx.publish(&x, "T0");
            let e1 = fx.publish(&x, "T1-secret");
            fx.delete_past_the_walk(&raced, &fx.alice, &a).await;
            let mid = fx.publish(&x, "T2-between");
            fx.must_put(&fx.alice, &a, new_a.as_deref().unwrap_or(r#"{"k":"v"}"#)).await;
            if new_a.is_none() {
                assert!(fx.tomb(&a).is_some(), "[{n}] ADR-0158 D4: re-creating the path does not remove the tombstone");
            }
            fx.publish(&x, "T3-after");
            let s = fx.sse(&fx.alice, &x, Cur::Header(e0), "T3-after").await;
            assert_resume_withholds(&n, &s, &["T1-secret"], "T3-after", e1);
            if new_a.is_none() {
                assert!(
                    s.has("T2-between"),
                    "[{n}] an event above the tombstone (seq {mid}) still replays: {}",
                    s.text
                );
            }
        }
    }
}

/// Deleting an object whose `$policy` is NOT marked inherits to no one, so it leaves no tombstone and cuts
/// nothing; neither does deleting a plain object. A descendant's history replays whole with no gap.
/// The key assertion breaks if a tombstone is written for an unmarked policy.
async fn deleting_an_unmarked_policy_or_a_plain_object_leaves_no_tombstone() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), true);
        let (u, ux, plain) = (fx.p("u"), fx.p("u/x"), fx.p("plain"));
        fx.must_put(&fx.alice, &u, &policy(&["owner", "sub:bob"], false)).await;
        fx.must_put(&fx.alice, &ux, r#"{"k":"v"}"#).await;
        fx.must_put(&fx.alice, &plain, r#"{"k":"v"}"#).await;
        let e0 = fx.publish(&ux, "U0");
        fx.publish(&ux, "U1-kept");
        fx.delete(&fx.alice, &u).await;
        fx.delete(&fx.alice, &plain).await;
        assert!(
            fx.tomb(&u).is_none(),
            "[{n}] ADR-0158 D4: an unmarked policy governs no descendant, so its deletion leaves nothing"
        );
        assert!(fx.tomb(&plain).is_none(), "[{n}] a plain object leaves nothing");
        fx.publish(&ux, "U2");
        let s = fx.sse(&fx.alice, &ux, Cur::Header(e0), "U2").await;
        assert!(s.has("U1-kept") && s.has("U2") && s.gaps().is_empty(), "[{n}] nothing is withheld: {}", s.text);
    }
}

#[test]
fn deleting_a_marked_anchor_unmarked_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        deleting_a_marked_anchor_withholds_the_descendants_earlier_events,
        re_creating_the_anchor_does_not_lift_the_tombstone,
        deleting_an_unmarked_policy_or_a_plain_object_leaves_no_tombstone,
    );
}

/// The tombstone is written whatever `RESTACT_POLICY_INHERITANCE` says, so turning inheritance on later
/// finds it (D4); while it is off the walk is not consulted, so the tombstone cuts nothing.
async fn the_tombstone_is_written_with_inheritance_off_and_cuts_nothing_while_it_is_off() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), false);
        let (a, x) = (fx.p("a"), fx.p("a/x"));
        // A marked write is refused with folder rules off, so the stored record is planted.
        let marked = r#"{"inherit":true,"read":["owner","sub:bob"],"write":["owner"],"delete":["owner"]}"#;
        let record =
            crate::store::Attrs::from([("$owner".to_string(), json!("alice")), ("$policy".to_string(), json!(marked))]);
        fx.st.store.put_attrs(&a, &record).expect("plant");
        fx.must_put(&fx.alice, &x, r#"{"k":"v"}"#).await;
        let e0 = fx.publish(&x, "H0");
        fx.publish(&x, "H1-kept");
        fx.delete(&fx.alice, &a).await;
        assert!(fx.tomb(&a).is_some(), "[{n}] ADR-0158 D4: the tombstone is written with inheritance off");
        fx.publish(&x, "H2");
        let s = fx.sse(&fx.alice, &x, Cur::Header(e0), "H2").await;
        assert!(
            s.has("H1-kept") && s.has("H2") && s.gaps().is_empty(),
            "[{n}] inheritance off: the anchor never governed x, so nothing is cut: {}",
            s.text
        );
    }
}

/// The tombstone reaches the descendant through every walked ancestor path: a deep descendant under an
/// unmarked-or-absent middle is cut by the deleted anchor, and a deleted marked INTERMEDIATE anchor cuts
/// what it governed. An unrelated anchor's deletion, and a deletion above a nearer surviving anchor, cut
/// nothing.
async fn a_tombstone_reaches_exactly_the_descendants_whose_walk_crosses_it() {
    for b in backends() {
        let n = b.name;
        let raced = FaultStore::new(b.store.clone());
        let fx = Fx::on(raced.clone(), true);
        let (a, m, mx, other, ox) = (fx.p("a"), fx.p("a/m"), fx.p("a/m/x"), fx.p("other"), fx.p("a/y"));
        fx.must_put(&fx.alice, &a, &policy(&["owner", "sub:bob"], true)).await;
        fx.must_put(&fx.alice, &m, &policy(&["owner", "sub:bob"], true)).await;
        fx.must_put(&fx.alice, &mx, r#"{"k":"v"}"#).await;
        fx.must_put(&fx.alice, &other, &policy(&["owner"], true)).await;
        fx.must_put(&fx.alice, &ox, r#"{"k":"v"}"#).await;
        let m0 = fx.publish(&mx, "M0");
        fx.publish(&mx, "M1-secret");
        let y0 = fx.publish(&ox, "Y0");
        fx.publish(&ox, "Y1-secret");
        // Control: deleting the anchor ABOVE a nearer marked anchor does not touch what `m` governs.
        // The deletion is `a`'s, so only `a/y` (governed by `a`) is cut.
        fx.delete_past_the_walk(&raced, &fx.alice, &a).await;
        fx.publish(&mx, "M2");
        let s = fx.sse(&fx.alice, &mx, Cur::Header(m0), "M2").await;
        assert!(
            s.has("M1-secret") && s.has("M2") && s.gaps().is_empty(),
            "[{n}] `m` still governs a/m/x, so a's tombstone is not on its walk: {}",
            s.text
        );
        // An unrelated anchor's deletion cuts nobody.
        fx.delete(&fx.alice, &other).await;
        let m3 = fx.publish(&mx, "M3");
        let s = fx.sse(&fx.alice, &mx, Cur::Header(m0), "M3").await;
        assert!(
            s.has("M1-secret") && s.has("M3") && s.gaps().is_empty(),
            "[{n}] an unrelated deletion cuts nothing: {}",
            s.text
        );
        // The deleted anchor cuts what it governed.
        fx.publish(&ox, "Y2-after");
        let s = fx.sse(&fx.alice, &ox, Cur::Header(y0), "Y2-after").await;
        assert!(
            !s.has("Y1-secret") && s.has("Y2-after"),
            "[{n}] ADR-0158 D5: a/y was governed by the deleted anchor: {}",
            s.text
        );
        assert_eq!(s.gaps().len(), 1, "[{n}] one gap: {}", s.text);
        // Deleting the marked intermediate cuts what it governed.
        fx.delete_past_the_walk(&raced, &fx.alice, &m).await;
        fx.publish(&mx, "M4-after");
        let s = fx.sse(&fx.alice, &mx, Cur::Header(m0), "M4-after").await;
        assert_resume_withholds(n, &s, &["M1-secret", "M2", "M3"], "M4-after", m3);
    }
}

/// A descendant with its own `$policy` governs itself, so a deleted ancestor anchor leaves its history alone.
/// It breaks if the floor reads tombstones for an object with its own policy.
async fn a_descendant_with_its_own_policy_is_not_cut_by_a_deleted_anchor() {
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), true);
        let (a, own) = (fx.p("a"), fx.p("a/own"));
        fx.must_put(&fx.alice, &a, &policy(&["owner", "sub:bob"], true)).await;
        fx.must_put(&fx.alice, &own, &policy(&["owner", "sub:bob"], false)).await;
        let e0 = fx.publish(&own, "W0");
        fx.publish(&own, "W1-kept");
        fx.delete(&fx.alice, &a).await;
        fx.publish(&own, "W2");
        let s = fx.sse(&fx.bob, &own, Cur::Header(e0), "W2").await;
        assert!(s.has("W1-kept") && s.has("W2") && s.gaps().is_empty(), "[{n}] {}", s.text);
    }
}

#[test]
fn the_tombstone_written_reaches_policy_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        the_tombstone_is_written_with_inheritance_off_and_cuts_nothing_while_it_is_off,
        a_tombstone_reaches_exactly_the_descendants_whose_walk_crosses_it,
        a_descendant_with_its_own_policy_is_not_cut_by_a_deleted_anchor,
    );
}

/// A tombstone write that fails refuses the DELETE `503`, deletes nothing and leaves no tombstone; once the
/// store heals the same DELETE succeeds and records one (ADR-0143 D3's rule). Asserts the fault fired.
/// The `onDelete` boundary is not asserted:
/// ADR-0143 D2 lets a refusal after it leave the event behind.
async fn a_tombstone_that_cannot_be_written_refuses_the_delete_with_503() {
    for b in backends() {
        let n = b.name;
        let faulty = FaultStore::new(b.store.clone());
        let fx = Fx::on(faulty.clone(), true);
        let a = fx.p("a");
        fx.must_put(&fx.alice, &a, &policy(&["owner", "sub:bob"], true)).await;
        let before = fx.stored(&a);
        let injected = faulty.injected();
        faulty.fail_put_attrs(&format!("@replay-floor/{a}"));
        let r = fx.try_delete(&fx.alice, &a).await;
        assert!(
            faulty.injected() > injected,
            "[{n}] the tombstone write was never attempted, so nothing was proven (DELETE answered {})",
            r.status
        );
        assert_eq!(
            r.status,
            StatusCode::SERVICE_UNAVAILABLE,
            "[{n}] ADR-0158 D4: an unwritable tombstone refuses the delete: {}",
            r.text()
        );
        assert!(r.text().contains("unavailable"), "[{n}] {}", r.text());
        assert_eq!(fx.stored(&a), before, "[{n}] nothing was deleted");
        assert_eq!(
            fx.get(&fx.alice, &format!("/act/{a}")).await.status,
            StatusCode::OK,
            "[{n}] the anchor is still readable"
        );
        assert!(fx.tomb(&a).is_none(), "[{n}] no tombstone from the refused delete");
        faulty.heal();
        let r = fx.try_delete(&fx.alice, &a).await;
        assert!(r.status.is_success(), "[{n}] the retry succeeds: {} {}", r.status, r.text());
        assert!(fx.tomb(&a).is_some(), "[{n}] and records the tombstone");
    }
}

/// An event sequence that cannot be read refuses the delete of a marked anchor `503` and deletes nothing:
/// the host never removes an anchor it cannot mark.
async fn an_unreadable_event_sequence_refuses_the_delete_of_a_marked_anchor() {
    struct Broken;
    impl crate::events::EventTransport for Broken {
        fn deleted_since(&self, _topics: &[String], _mark: u64) -> Option<Vec<String>> {
            Some(Vec::new())
        }
        fn deleted_after(&self, _topic: &str, _seq: u64) -> bool {
            false
        }
        fn publish(&self, _t: &str, _n: &str, _d: &str, _p: Option<&crate::policy::PreDeleteRead>) -> u64 {
            0
        }
        fn replay(&self, _t: &str, _a: u64, _e: usize, _b: usize) -> (Vec<crate::events::Event>, bool) {
            (Vec::new(), false)
        }
        fn replay_mark(&self) -> Option<(String, u64)> {
            None
        }
    }
    for b in backends() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), true);
        let a = fx.p("a");
        fx.must_put(&fx.alice, &a, &policy(&["owner", "sub:bob"], true)).await;
        let before = fx.stored(&a);
        fx.st.event_bus.set_transport(Arc::new(Broken));
        let r = fx.try_delete(&fx.alice, &a).await;
        assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "[{n}] {}", r.text());
        assert_eq!(fx.stored(&a), before, "[{n}] the refused delete changed nothing");
    }
}

/// A tombstone that cannot be read on the walk answers the subscribe `503` and never opens a stream that
/// replays without it. It is read at every walked ancestor path, present or not: the anchor's (stored
/// here) and an intermediate path with nothing stored. A path ABOVE the anchor is not on the walk and is
/// not read (the fault must not fire, and the stream opens). Asserts each fault fired or, for the control,
/// did not.
async fn an_unreadable_tombstone_on_the_walk_answers_503() {
    for b in backends() {
        let n = b.name;
        let faulty = FaultStore::new(b.store.clone());
        let fx = Fx::on(faulty.clone(), true);
        let (a, mx) = (fx.p("a"), fx.p("a/m/x"));
        fx.must_put(&fx.alice, &a, &policy(&["owner", "sub:bob"], true)).await;
        fx.must_put(&fx.alice, &mx, r#"{"k":"v"}"#).await;
        let e0 = fx.publish(&mx, "Z0");
        fx.publish(&mx, "Z1");
        assert_eq!(
            fx.sse(&fx.bob, &mx, Cur::Header(e0), "Z1").await.status,
            StatusCode::OK,
            "[{n}] control: no fault, the subscribe opens"
        );
        for tomb_of in [a.clone(), fx.p("a/m")] {
            let before = faulty.injected();
            faulty.fail_get_attrs(&format!("@replay-floor/{tomb_of}"));
            let s = fx.sse(&fx.bob, &mx, Cur::Header(e0), "").await;
            assert!(
                faulty.injected() > before,
                "[{n}] the tombstone read of {tomb_of} never happened, so the floor ignores it (status {})",
                s.status
            );
            assert_eq!(
                s.status,
                StatusCode::SERVICE_UNAVAILABLE,
                "[{n}] ADR-0158 D5: an unreadable tombstone at {tomb_of} refuses: {}",
                s.text
            );
            assert!(s.text.contains("unavailable"), "[{n}] {}", s.text);
            faulty.heal();
        }
        let before = faulty.injected();
        faulty.fail_get_attrs(&format!("@replay-floor/{}", fx.root));
        let s = fx.sse(&fx.bob, &mx, Cur::Header(e0), "Z1").await;
        assert_eq!(
            faulty.injected(),
            before,
            "[{n}] the walk stops at the marked anchor: a tombstone above it is never read"
        );
        assert_eq!(s.status, StatusCode::OK, "[{n}] {}", s.text);
    }
}

#[test]
fn a_tombstone_cannot_event_walk_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        a_tombstone_that_cannot_be_written_refuses_the_delete_with_503,
        an_unreadable_event_sequence_refuses_the_delete_of_a_marked_anchor,
        an_unreadable_tombstone_on_the_walk_answers_503,
    );
}

/// A tombstone is invisible and unwritable: `GET`, `PUT`, `PATCH`, `DELETE` and an event subscription on
/// `@replay-floor/<path>` are refused (the reserved `@` namespace) and the body never shows the mark; the
/// listing and a prefix query never name it; it does not count toward the owner's objects; a checkpoint
/// carries it. Each assertion needs a stored tombstone first.
async fn a_tombstone_is_invisible_unwritable_uncounted_and_checkpointed() {
    for b in backends() {
        let n = b.name;
        let mut fx = Fx::on(b.store.clone(), true);
        // A subject of its own: a shared database holds other tests' objects owned by "alice".
        let owner = format!("alice-{}", fx.root);
        fx.alice = token(&owner);
        let (a, x) = (fx.p("a"), fx.p("a/x"));
        fx.must_put(&fx.alice, &a, &policy(&["owner", "sub:bob"], true)).await;
        fx.publish(&x, "V0");
        fx.delete(&fx.alice, &a).await;
        // restactd#2241: an anchor that governs a stored object cannot be deleted, so the descendant is stored only
        // after it; the events below were published on its path while the anchor governed it.
        fx.must_put(&fx.alice, &x, r#"{"k":"v"}"#).await;
        let mark =
            fx.tomb(&a).unwrap_or_else(|| panic!("[{n}] precondition: deleting the marked anchor stored a tombstone"));
        let key = format!("@replay-floor/{a}");
        for method in ["GET", "PUT", "PATCH", "DELETE"] {
            let ct = (method != "GET" && method != "DELETE").then_some("application/json");
            let r = fx.call(method, &format!("/act/{key}"), &fx.alice, ct, br#"{"k":"v"}"#).await;
            assert_eq!(r.status, StatusCode::BAD_REQUEST, "[{n}] {method} on the reserved key: {}", r.text());
            assert!(
                !r.text().contains("$replay-floor") && !r.text().contains(&mark.0),
                "[{n}] {method} body shows the mark: {}",
                r.text()
            );
        }
        assert_eq!(fx.tomb(&a), Some(mark.clone()), "[{n}] the refused requests changed nothing");
        let s = fx.sse(&fx.alice, &key, Cur::Fresh, "").await;
        assert_ne!(s.status, StatusCode::OK, "[{n}] an event subscription on the reserved key: {}", s.text);
        for uri in [
            "/act".to_string(),
            "/act?prefix=@replay-floor/".to_string(),
            format!("/act?prefix={}/", fx.root),
            "/act?prefix=%40replay".to_string(),
        ] {
            let r = fx.get(&fx.alice, &uri).await;
            assert!(
                !r.text().contains("replay-floor") && !r.text().contains(&mark.0),
                "[{n}] GET {uri} names the tombstone: {}",
                r.text()
            );
        }
        let listed = fx.get(&fx.alice, &format!("/act?prefix={}/", fx.root)).await;
        assert!(
            listed.text().contains(&x),
            "[{n}] control: the listing shows the surviving descendant: {}",
            listed.text()
        );
        assert_eq!(
            fx.st.store.owner_object_count(&owner).expect("count"),
            1,
            "[{n}] a tombstone is not one of the owner's objects (only {x} is)"
        );
        let dir = tempfile::tempdir().expect("tempdir");
        match fx.st.store.supports_checkpoint() {
            false => assert_eq!(n, "postgres", "[{n}] only PostgreSQL has no file checkpoint"),
            true => {
                fx.st.store.checkpoint(dir.path()).expect("checkpoint");
                let carried = match n {
                    "fs" => crate::store::FsStore::open(dir.path().join(crate::store::STORE_SUBDIR))
                        .expect("open the snapshot")
                        .get_attrs(&key)
                        .expect("read")
                        .contains_key(FLOOR),
                    _ => std::fs::read_to_string(dir.path().join("memstore.json")).expect("dump").contains(&key),
                };
                assert!(carried, "[{n}] a checkpoint carries the tombstone");
            }
        }
    }
}

/// Seed a tombstone-shaped record: `mark` is the `$replay-floor` it holds (none: an object's key shape).
fn seed(s: &dyn Store, key: &str, mark: Option<&str>) {
    let mut a = Attrs::new();
    a.insert("k".to_string(), json!("v"));
    if let Some(m) = mark {
        a.insert(FLOOR.to_string(), json!(m));
    }
    s.put_attrs(key, &a).expect("seed");
}

fn kept(s: &dyn Store, key: &str) -> bool {
    s.get_attrs(key).expect("read").contains_key("k")
}

fn no_lock(_: &str, body: &mut dyn FnMut() -> std::io::Result<()>) -> std::io::Result<()> {
    body()
}

/// Removes the tombstones other tests left on a database they share, so a sweep's count is the test's own.
fn clear_tombstones(s: &dyn Store) {
    let none = fixed(crate::events::Retained::new(vec![]));
    crate::replay_floor::sweep_tombstones_locked(s, &none, &no_lock).expect("clear tombstones");
}

/// A gather that always yields `r`.
fn fixed(r: crate::events::Retained) -> impl Fn() -> std::io::Result<crate::events::Retained> {
    move || Ok(r.clone())
}

/// The retained events of one epoch: `(topic, seq)` pairs.
fn src(epoch: Option<&str>, events: &[(&str, u64)]) -> crate::events::RetainedSource {
    let mut s = crate::events::RetainedSource::new(epoch.map(str::to_string));
    for (t, q) in events {
        s.add(t, *q);
    }
    s
}

/// The durable log record as a store holds it: the epoch and the events as JSON.
fn put_log(s: &dyn Store, epoch: Option<&str>, events: &[(&str, u64)]) {
    let log: Vec<Value> =
        events.iter().map(|(t, q)| json!({"seq": q, "topic": t, "name": "n", "data": "{}"})).collect();
    let mut a = Attrs::new();
    a.insert("log".to_string(), json!(serde_json::to_string(&log).expect("log")));
    if let Some(e) = epoch {
        a.insert("epoch".to_string(), json!(e));
    }
    s.put_attrs("@events/log", &a).expect("log record");
}

/// The sweep removes a tombstone only when no retained event at or under its path is one it withholds
/// (ADR-0158 D4): its own epoch's events at or below its seq, any event of another epoch. An event above the
/// mark, one on a sibling path that shares the prefix, and one elsewhere withhold nothing. It touches no
/// object or other `@` key, and a second run removes nothing. Exclusive on PostgreSQL: the sweep takes every
/// tombstone in the store, other tests' included.
async fn the_sweep_removes_only_tombstones_that_withhold_no_retained_event() {
    use crate::replay_floor::sweep_tombstones_locked;
    for b in crate::tests::grants_tests::backends_exclusive() {
        let n = b.name;
        let s = &b.store;
        clear_tombstones(&**s);
        seed(&**s, "@replay-floor/sw/gone", Some("cur:10"));
        seed(&**s, "@replay-floor/sw/live", Some("cur:11"));
        seed(&**s, "@replay-floor/sw/above", Some("cur:3"));
        seed(&**s, "@replay-floor/sw/sib", Some("cur:50"));
        seed(&**s, "@replay-floor/sw/foreign", Some("some-other-epoch:500"));
        seed(&**s, "@replay-floor/sw/foreign-none", Some("some-other-epoch:500"));
        seed(&**s, "@replay-floor/sw/corrupt", Some("nocolon"));
        seed(&**s, "@shared/sw-def", None);
        seed(&**s, "sw/object", Some("cur:1"));
        let r = crate::events::Retained::new(vec![src(
            Some("cur"),
            &[("sw/live/x", 5), ("sw/above/x", 9), ("sw/sibling-of-sib", 2), ("sw/sib2/x", 1), ("sw/foreign", 1)],
        )]);
        let removed = sweep_tombstones_locked(&**s, &fixed(r.clone()), &no_lock).expect("sweep");
        assert!(!kept(&**s, "@replay-floor/sw/gone"), "[{n}] nothing retained under it: removed");
        assert!(kept(&**s, "@replay-floor/sw/live"), "[{n}] an event below its mark is retained under it: kept");
        assert!(!kept(&**s, "@replay-floor/sw/above"), "[{n}] the only event under it is above its mark: removed");
        assert!(
            !kept(&**s, "@replay-floor/sw/sib"),
            "[{n}] events only under a sibling path that shares its prefix: removed"
        );
        assert!(
            kept(&**s, "@replay-floor/sw/foreign"),
            "[{n}] another epoch's tombstone is kept while any event is retained under it"
        );
        assert!(!kept(&**s, "@replay-floor/sw/foreign-none"), "[{n}] ...and removed when none is");
        assert!(kept(&**s, "@replay-floor/sw/corrupt"), "[{n}] a mark that cannot be read withholds everything");
        assert!(
            kept(&**s, "@shared/sw-def") && kept(&**s, "sw/object"),
            "[{n}] nothing but tombstones is touched (an object's own mark included)"
        );
        assert_eq!(removed, 4, "[{n}] the sweep reports what it removed");
        assert_eq!(
            sweep_tombstones_locked(&**s, &fixed(r.clone()), &no_lock).expect("second sweep"),
            0,
            "[{n}] idempotent"
        );
        for k in [
            "@replay-floor/sw/live",
            "@replay-floor/sw/foreign",
            "@replay-floor/sw/corrupt",
            "@shared/sw-def",
            "sw/object",
        ] {
            s.delete_attrs(k).expect("cleanup");
        }
    }
}

/// Every place a current or later boot serves events from holds an event the tombstone withholds, or none:
/// a source of an unrecorded epoch has no comparable seqs, so it withholds whatever it holds.
async fn a_tombstone_is_kept_while_any_source_holds_an_event_it_withholds() {
    use crate::replay_floor::sweep_tombstones_locked;
    for b in crate::tests::grants_tests::backends_exclusive() {
        let n = b.name;
        let s = &b.store;
        let cells: [(&str, Vec<crate::events::RetainedSource>, bool); 5] = [
            (
                "a log of another epoch holds an event under the path",
                vec![src(Some("cur"), &[]), src(Some("elsewhere"), &[("fe/t/x", 40)])],
                true,
            ),
            (
                "a log of the tombstone's epoch holds one below its seq",
                vec![src(Some("logged"), &[("fe/t/x", 7)])],
                true,
            ),
            ("...and one above its seq", vec![src(Some("logged"), &[("fe/t/x", 8)])], false),
            ("a log of an unrecorded epoch holds one", vec![src(None, &[("fe/t", 99)])], true),
            (
                "every source holds events elsewhere only",
                vec![src(Some("cur"), &[("fe/u", 1)]), src(Some("logged"), &[("fe/tt/x", 1)])],
                false,
            ),
        ];
        for (what, sources, keeps) in cells {
            seed(&**s, "@replay-floor/fe/t", Some("logged:7"));
            sweep_tombstones_locked(&**s, &fixed(crate::events::Retained::new(sources)), &no_lock).expect("sweep");
            assert_eq!(kept(&**s, "@replay-floor/fe/t"), keeps, "[{n}] {what}");
            s.delete_attrs("@replay-floor/fe/t").expect("cleanup");
        }
    }
}

#[test]
fn a_tombstone_invisible_removes_kept_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        a_tombstone_is_invisible_unwritable_uncounted_and_checkpointed,
        the_sweep_removes_only_tombstones_that_withhold_no_retained_event,
        a_tombstone_is_kept_while_any_source_holds_an_event_it_withholds,
    );
}

/// A delete of the path between the gathering and the removal rewrites the tombstone with a fresher mark and
/// an event the gathered set predates; the sweep re-reads under the path's lock and keeps it.
async fn the_sweep_rereads_a_tombstone_under_the_lock() {
    use crate::replay_floor::sweep_tombstones_locked;
    for b in crate::tests::grants_tests::backends_exclusive() {
        let n = b.name;
        let s = b.store.clone();
        clear_tombstones(&*s);
        seed(&*s, "@replay-floor/rr/a", Some("cur:3"));
        let r = crate::events::Retained::new(vec![src(Some("cur"), &[])]);
        let s2 = s.clone();
        let rewrite = move |_: &str, body: &mut dyn FnMut() -> std::io::Result<()>| {
            seed(&*s2, "@replay-floor/rr/a", Some("cur:50"));
            body()
        };
        let removed = sweep_tombstones_locked(&*s, &fixed(r), &rewrite).expect("sweep");
        assert_eq!(removed, 0, "[{n}] a tombstone rewritten under the lock is kept");
        assert!(kept(&*s, "@replay-floor/rr/a"), "[{n}]");
        s.delete_attrs("@replay-floor/rr/a").expect("cleanup");
    }
}

/// The sweep reads tombstones through a paginated prefix query, never a listing of every object, and pages
/// past one page of them. Kills: `list_objects` (the fault would fail it) and a sweep that stops at page one.
async fn the_sweep_pages_through_a_prefix_query() {
    use crate::replay_floor::sweep_tombstones_locked;
    for b in crate::tests::grants_tests::backends_exclusive() {
        let n = b.name;
        let faulty = FaultStore::new(b.store.clone());
        for i in 0..450 {
            seed(&*faulty, &format!("@replay-floor/pg/{i:04}"), Some("gone:1"));
        }
        seed(&*faulty, "pg-object", Some("gone:1"));
        faulty.fail_list_objects();
        let r = crate::events::Retained::new(vec![]);
        let removed =
            sweep_tombstones_locked(&*faulty, &fixed(r), &no_lock).expect("the sweep does not list every object");
        assert!(removed >= 450, "[{n}] removed {removed}");
        faulty.heal();
        assert!(
            (0..450).all(|i| !kept(&*faulty, &format!("@replay-floor/pg/{i:04}"))),
            "[{n}] every tombstone, past the first page, is gone"
        );
        assert!(kept(&*faulty, "pg-object"), "[{n}] an object outside the prefix is untouched");
        faulty.delete_attrs("pg-object").expect("cleanup");
    }
}

/// `sweep_once` end to end on a bus that keeps no log (a boot without `RESTACT_DURABLE_EVENTS`) over a store
/// whose durable record holds events of another epoch, which a later durable boot resumes and serves: a
/// tombstone that withholds one of them stays, whatever its epoch. One with nothing under its path, or whose
/// path only shares a prefix with an event's topic, goes. A record that cannot be read or parsed keeps every
/// tombstone. Kills: a rule that judges only this bus's rings.
async fn a_boot_without_a_log_keeps_what_the_stored_log_still_serves() {
    for b in crate::tests::grants_tests::backends_exclusive() {
        let n = b.name;
        let faulty = FaultStore::new(b.store.clone());
        let store: Arc<dyn Store> = faulty.clone();
        let bus = crate::events::EventBus::new();
        let coord = crate::coordinator::InProcessCoordinator::new(store.clone()).expect("coordinator");
        let epoch = bus.floor_basis().expect("basis").0;
        let seed_all = || {
            put_log(&*store, Some("logged-epoch"), &[("so/a/x", 2), ("so/z/y", 3), ("so/s/x", 4)]);
            seed(&*store, "@replay-floor/so/own", Some(&format!("{epoch}:0")));
            seed(&*store, "@replay-floor/so/a", Some("other-epoch:9"));
            seed(&*store, "@replay-floor/so/z", Some("logged-epoch:1"));
            seed(&*store, "@replay-floor/so/zz", Some("logged-epoch:9"));
            seed(&*store, "@replay-floor/so/q", Some("other-epoch:9"));
            seed(&*store, "@replay-floor/so/s", Some("logged-epoch:4"));
        };
        seed_all();
        crate::replay_floor::sweep_once(&*store, &bus, &coord);
        assert!(!kept(&*store, "@replay-floor/so/own"), "[{n}] nothing retained under this boot's own tombstone");
        assert!(
            kept(&*store, "@replay-floor/so/a"),
            "[{n}] a tombstone of another epoch stays while the log holds an event under it"
        );
        assert!(!kept(&*store, "@replay-floor/so/z"), "[{n}] the log's only event under so/z is above the mark");
        assert!(!kept(&*store, "@replay-floor/so/zz"), "[{n}] so/z is a sibling of so/zz, not under it");
        assert!(!kept(&*store, "@replay-floor/so/q"), "[{n}] nothing under so/q anywhere");
        assert!(kept(&*store, "@replay-floor/so/s"), "[{n}] the log's event at the mark's seq is withheld");
        assert_eq!(
            store.get_attrs("@events/log").expect("read").get("epoch"),
            Some(&json!("logged-epoch")),
            "[{n}] the sweep never writes the log"
        );
        seed_all();
        faulty.fail_get_attrs("@events/log");
        crate::replay_floor::sweep_once(&*store, &bus, &coord);
        faulty.heal();
        assert!(
            kept(&*store, "@replay-floor/so/q") && kept(&*store, "@replay-floor/so/own"),
            "[{n}] a log that cannot be read keeps every tombstone"
        );
        seed_all();
        let mut bad = Attrs::new();
        bad.insert("log".to_string(), json!("not json"));
        store.put_attrs("@events/log", &bad).expect("corrupt record");
        crate::replay_floor::sweep_once(&*store, &bus, &coord);
        assert!(
            kept(&*store, "@replay-floor/so/q") && kept(&*store, "@replay-floor/so/own"),
            "[{n}] a log that cannot be parsed keeps every tombstone"
        );
        for k in ["own", "a", "z", "zz", "q", "s"] {
            store.delete_attrs(&format!("@replay-floor/so/{k}")).expect("cleanup");
        }
        store.delete_attrs("@events/log").expect("cleanup");
    }
}

#[test]
fn the_sweep_rereads_pages_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        the_sweep_rereads_a_tombstone_under_the_lock,
        the_sweep_pages_through_a_prefix_query,
        a_boot_without_a_log_keeps_what_the_stored_log_still_serves,
    );
}

/// With events off nothing publishes, so nothing is retained under any path and a create, delete cycle's
/// tombstone goes at the next sweep; the store does not grow with the cycles. The bus here is one that has
/// published nothing, as a host serving with `RESTACT_DISABLE_EVENTS` has.
async fn with_events_off_a_delete_cycle_leaves_no_tombstone_after_a_sweep() {
    for b in crate::tests::grants_tests::backends_exclusive() {
        let n = b.name;
        let store = b.store.clone();
        let bus = crate::events::EventBus::new();
        let coord = crate::coordinator::InProcessCoordinator::new(store.clone()).expect("coordinator");
        let epoch = bus.floor_basis().expect("basis").0;
        for i in 0..60 {
            seed(&*store, &format!("@replay-floor/off/{i}"), Some(&format!("{epoch}:0")));
        }
        crate::replay_floor::sweep_once(&*store, &bus, &coord);
        assert!(
            (0..60).all(|i| !kept(&*store, &format!("@replay-floor/off/{i}"))),
            "[{n}] no tombstone survives a sweep with no event retained"
        );
    }
}

/// Through the data plane, then a sweep on the bus the writes used: the deleted anchor's tombstone stays
/// while the ring holds its subtree's events, and a childless anchor's stays while its own `onDelete` is
/// retained. Kills: a sweep that removes by age alone.
async fn a_deleted_anchor_keeps_its_tombstone_while_its_events_are_retained() {
    for b in crate::tests::grants_tests::backends_exclusive() {
        let n = b.name;
        let fx = Fx::on(b.store.clone(), true);
        let coord = crate::coordinator::InProcessCoordinator::new(fx.st.store.clone()).expect("coordinator");
        let (a, x, q) = (fx.p("a"), fx.p("a/x"), fx.p("q"));
        fx.must_put(&fx.alice, &a, &policy(&["owner", "sub:bob"], true)).await;
        fx.publish(&x, "T0");
        fx.delete(&fx.alice, &a).await;
        // restactd#2241: an anchor that governs a stored object cannot be deleted, so the descendant is stored only
        // after it; the events below were published on its path while the anchor governed it.
        fx.must_put(&fx.alice, &x, r#"{"k":"v"}"#).await;
        fx.must_put(&fx.alice, &q, &policy(&["owner", "sub:bob"], true)).await;
        fx.delete(&fx.alice, &q).await;
        assert!(fx.tomb(&a).is_some() && fx.tomb(&q).is_some(), "[{n}] both deletes left a tombstone");
        crate::replay_floor::sweep_once(&*fx.st.store, &fx.st.event_bus, &coord);
        assert!(fx.tomb(&a).is_some(), "[{n}] the ring still holds the subtree's events");
        assert!(fx.tomb(&q).is_some(), "[{n}] and the anchor's own onDelete, which its mark covers");
        fx.st.store.delete_attrs(&format!("@replay-floor/{a}")).expect("cleanup");
        fx.st.store.delete_attrs(&format!("@replay-floor/{q}")).expect("cleanup");
    }
}

/// A tombstone written just before the sweep reads a page withholds events published before it, and the page is
/// judged against a set gathered after that read. The deletion lands inside the second page's query (the first
/// query is the sweep's probe). Kills: a sweep that gathers once, and one that gathers before the page's query.
async fn a_tombstone_written_while_the_sweep_pages_is_kept() {
    for b in crate::tests::grants_tests::backends_exclusive() {
        let n = b.name;
        let faulty = FaultStore::new(b.store.clone());
        let store: Arc<dyn Store> = faulty.clone();
        let bus = Arc::new(crate::events::EventBus::new());
        let epoch = bus.floor_basis().expect("basis").0;
        for i in 0..250 {
            seed(&*store, &format!("@replay-floor/aa/{i:04}"), Some(&format!("{epoch}:0")));
        }
        let (bus2, store2) = (bus.clone(), store.clone());
        faulty.before_query_after(
            2,
            Box::new(move || {
                bus2.publish("zz/a/x", "note", r#"{"m":"RACE"}"#);
                let mark = bus2.replay_mark().expect("mark");
                seed(&*store2, "@replay-floor/zz/a", Some(&format!("{}:{}", mark.0, mark.1)));
            }),
        );
        let coord = crate::coordinator::InProcessCoordinator::new(store.clone()).expect("coordinator");
        crate::replay_floor::sweep_once(&*store, &bus, &coord);
        assert!(
            kept(&*store, "@replay-floor/zz/a"),
            "[{n}] the event under zz/a is still retained and its mark covers it"
        );
        assert!(
            (0..250).all(|i| !kept(&*store, &format!("@replay-floor/aa/{i:04}"))),
            "[{n}] the removable tombstones went"
        );
        store.delete_attrs("@replay-floor/zz/a").expect("cleanup");
    }
}

#[test]
fn with_events_delete_anchor_written_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        with_events_off_a_delete_cycle_leaves_no_tombstone_after_a_sweep,
        a_deleted_anchor_keeps_its_tombstone_while_its_events_are_retained,
        a_tombstone_written_while_the_sweep_pages_is_kept,
    );
}
