//! A data-plane object read (`GET`/`HEAD` of `/act/<obj>`) and the `/mcp` facet's
//! `get_object` hold a wasm permit, so ADR-0144's per-principal cap and anonymous share must
//! bound them like an invocation. Without that, a flood of slow anonymous reads holds every
//! `RESTACT_MAX_WASM_INFLIGHT` permit and verb invocations time out waiting for one.
//!
//! A read is held by parking the store's `get_attrs` of the object (`FaultStore`), so the slot
//! stays taken for as long as the test wants. Every hold asserts the park was reached, so a
//! renamed read path fails loudly instead of degrading into a vacuous pass. The gate sits above
//! the `Executor` seam; the process-isolation backend is covered by `scripts/quota-test.sh`.
use crate::app_state::AppState;
use crate::principal_inflight::PrincipalInflight;
use crate::store::{MemStore, Store};
use crate::tests::fault_store_tests::{FaultStore, Park};
use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tower::ServiceExt;

const SECRET: &[u8] = b"rs-read-shares-secret";
const CLOCK: &str = "examples/clock-probe-sdk/target/wasm32-wasip2/release/clock_probe_sdk.wasm";
const OBJ: &str = "rs/obj";

fn mint(sub: &str) -> String {
    crate::auth::mint_hs256(&json!({"sub": sub, "exp": 9_999_999_999u64}), SECRET)
}

fn clock() -> Option<Vec<u8>> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join(CLOCK);
    match std::fs::read(p) {
        Ok(v) => Some(v),
        Err(_) if std::env::var("RESTACT_REQUIRE_SDK").as_deref() == Ok("1") => {
            panic!("RESTACT_REQUIRE_SDK=1 but {CLOCK} is not built")
        }
        Err(_) => {
            crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Demo, CLOCK);
            None
        }
    }
}

/// Releases a parked read when dropped, so a failed assertion never strands a blocking task.
struct Hold(Arc<Park>);
impl Drop for Hold {
    fn drop(&mut self) {
        self.0.release();
    }
}

struct Resp {
    status: StatusCode,
    retry_after: Option<String>,
    body: String,
}

struct Fx {
    st: Arc<AppState>,
    fault: Arc<FaultStore>,
}

async fn send(st: &Arc<AppState>, method: &str, uri: &str, who: Option<&str>, ct: Option<&str>, body: Vec<u8>) -> Resp {
    let mut b = Request::builder().method(method).uri(uri).header(header::HOST, "localhost");
    if let Some(w) = who {
        b = b.header(header::AUTHORIZATION, format!("Bearer {}", mint(w)));
    }
    if let Some(c) = ct {
        b = b.header(header::CONTENT_TYPE, c);
    }
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(b.body(Body::from(body)).unwrap()).await.unwrap();
    let status = resp.status();
    let retry_after = resp.headers().get(header::RETRY_AFTER).and_then(|v| v.to_str().ok()).map(String::from);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    Resp { status, retry_after, body: String::from_utf8_lossy(&bytes).to_string() }
}

fn assert_quota_429(r: &Resp, what: &str) {
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{what}: expected 429 quota, got {} {}", r.status, r.body);
    assert!(r.body.contains("\"restact_code\":\"quota\""), "{what}: {}", r.body);
    assert_eq!(r.retry_after.as_deref(), Some("1"), "{what}: Retry-After");
}

impl Fx {
    /// `authed`: HS256 configured (M3 posture); otherwise an open host. `global`: the wasm permits.
    async fn new(authed: bool, global: usize, cap: Option<u32>, anon: Option<u32>) -> Fx {
        let fault = FaultStore::new(Arc::new(MemStore::new()));
        let dynstore: Arc<dyn Store> = fault.clone();
        let exec = crate::wasm_exec::WasmtimeExecutor::new(dynstore.clone()).expect("executor");
        let st =
            crate::tests::http_tests::mk_state(Arc::new(exec), authed.then(|| SECRET.to_vec()), Default::default());
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.store = dynstore;
        st.principal_inflight = Arc::new(PrincipalInflight::new(cap, anon));
        st.wasm_limiter = Arc::new(tokio::sync::Semaphore::new(global));
        st.mcp_enabled = true;
        let fx = Fx { st: Arc::new(st), fault };
        let put = send(
            &fx.st,
            "PUT",
            &format!("/act/{OBJ}"),
            authed.then_some("alice"),
            Some("application/json"),
            br#"{"a":1,"$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}"#.to_vec(),
        )
        .await;
        assert!(put.status.is_success(), "seed write: {} {}", put.status, put.body);
        fx
    }

    /// Start `method` on the object as `who` with its store read parked; returns once the read
    /// is parked, holding whatever slot and permit the host gave it.
    async fn hold(&self, method: &str, who: Option<&str>) -> (tokio::task::JoinHandle<Resp>, Hold) {
        let park = self.fault.park_next_get_attrs(OBJ);
        let (st, uri, who, method) =
            (self.st.clone(), format!("/act/{OBJ}"), who.map(str::to_string), method.to_string());
        let h = tokio::spawn(async move { send(&st, &method, &uri, who.as_deref(), None, Vec::new()).await });
        let p = park.clone();
        let reached = tokio::task::spawn_blocking(move || p.wait_reached(Duration::from_secs(10))).await.unwrap();
        let hold = Hold(park);
        assert!(reached, "the read never reached its parked store read: the hold did not fire, so the cell is vacuous");
        (h, hold)
    }

    async fn get(&self, who: Option<&str>) -> Resp {
        send(&self.st, "GET", &format!("/act/{OBJ}"), who, None, Vec::new()).await
    }

    /// A `get_object` tool call on the `/mcp` facet.
    async fn facet_get(&self, who: Option<&str>) -> Value {
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "get_object", "arguments": {"path": OBJ}}});
        let mut b = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header(header::HOST, "localhost")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json, text/event-stream")
            .header("mcp-protocol-version", "2025-11-25");
        if let Some(w) = who {
            b = b.header(header::AUTHORIZATION, format!("Bearer {}", mint(w)));
        }
        let resp = crate::build_router(self.st.clone(), Vec::new())
            .oneshot(b.body(Body::from(serde_json::to_vec(&body).unwrap())).unwrap())
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        serde_json::from_slice(&bytes).unwrap_or_else(|_| panic!("mcp body: {}", String::from_utf8_lossy(&bytes)))
    }
}

async fn finish_ok(h: tokio::task::JoinHandle<Resp>, hold: Hold, what: &str) {
    drop(hold);
    let r = h.await.unwrap();
    assert_eq!(r.status, StatusCode::OK, "{what}: a held read completes once released: {}", r.body);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn anonymous_get_past_the_share_is_refused_at_once() {
    let fx = Fx::new(true, 4, Some(2), Some(1)).await;
    let (h, hold) = fx.hold("GET", None).await;

    let t = Instant::now();
    let second = fx.get(None).await;
    assert_quota_429(&second, "the second concurrent anonymous GET (anonymous share 1)");
    assert!(t.elapsed() < Duration::from_secs(1), "the refusal is immediate, not queued: {:?}", t.elapsed());

    let alice = fx.get(Some("alice")).await;
    assert_eq!(
        alice.status,
        StatusCode::OK,
        "an authenticated GET is not charged to the anonymous share: {}",
        alice.body
    );
    finish_ok(h, hold, "the first anonymous GET").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn anonymous_head_past_the_share_is_refused_at_once() {
    let fx = Fx::new(true, 4, Some(2), Some(1)).await;
    let (h, hold) = fx.hold("HEAD", None).await;

    let t = Instant::now();
    let second = send(&fx.st, "HEAD", &format!("/act/{OBJ}"), None, None, Vec::new()).await;
    assert_eq!(
        second.status,
        StatusCode::TOO_MANY_REQUESTS,
        "the second anonymous HEAD: expected 429, got {}",
        second.status
    );
    assert_eq!(second.retry_after.as_deref(), Some("1"), "Retry-After");
    assert!(t.elapsed() < Duration::from_secs(1), "the refusal is immediate: {:?}", t.elapsed());

    // The anonymous share is shared between methods: a GET is refused while the HEAD is held.
    let get = fx.get(None).await;
    assert_quota_429(&get, "an anonymous GET while an anonymous HEAD holds the share");
    finish_ok(h, hold, "the first anonymous HEAD").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn authenticated_get_is_held_to_the_per_principal_cap() {
    let fx = Fx::new(true, 4, Some(2), Some(1)).await;
    let (h1, hold1) = fx.hold("GET", Some("alice")).await;
    let (h2, hold2) = fx.hold("GET", Some("alice")).await;

    let t = Instant::now();
    let third = fx.get(Some("alice")).await;
    assert_quota_429(&third, "alice's third concurrent GET (per-principal cap 2)");
    assert!(t.elapsed() < Duration::from_secs(1), "the refusal is immediate: {:?}", t.elapsed());

    let bob = fx.get(Some("bob")).await;
    assert_eq!(bob.status, StatusCode::OK, "bob is not charged for alice's slots: {}", bob.body);
    finish_ok(h1, hold1, "alice's first GET").await;
    finish_ok(h2, hold2, "alice's second GET").await;
}

/// The issue's done-when: with the anonymous share full of parked reads and every further
/// anonymous read refused, an authenticated invocation still gets a wasm permit.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_anonymous_read_flood_cannot_starve_an_invocation() {
    let Some(wasm) = clock() else { return };
    // Two permits: if anonymous reads were admitted past their share they would hold both.
    let fx = Fx::new(true, 2, Some(2), Some(1)).await;
    let up = send(
        &fx.st,
        "POST",
        "/act/modules?verb=rs:sleep&kind=action&exec=public&wall_ms=30000",
        Some("alice"),
        Some("application/wasm"),
        wasm,
    )
    .await;
    assert_eq!(up.status, StatusCode::CREATED, "deploy: {}", up.body);

    let (h1, hold1) = fx.hold("GET", None).await;
    // The second anonymous read parks too if the host admits it; the flood it belongs to is
    // what must not reach the permits.
    let park2 = fx.fault.park_next_get_attrs(OBJ);
    let _hold2 = Hold(park2);
    let second = tokio::spawn({
        let st = fx.st.clone();
        async move { send(&st, "GET", &format!("/act/{OBJ}"), None, None, Vec::new()).await }
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    let t = Instant::now();
    let inv = tokio::time::timeout(
        Duration::from_secs(4),
        send(&fx.st, "POST", "/act/rs:sleep", Some("alice"), None, b"sleep:10".to_vec()),
    )
    .await;
    let inv = inv
        .unwrap_or_else(|_| panic!("the authenticated invocation starved: the anonymous reads hold every wasm permit"));
    assert_eq!((inv.status, inv.body.as_str()), (StatusCode::OK, "slept:10"), "invocation: {}", inv.body);
    assert!(t.elapsed() < Duration::from_secs(2), "the invocation answers promptly: {:?}", t.elapsed());

    for i in 0..3 {
        let r = fx.get(None).await;
        assert_quota_429(&r, &format!("flood read {i}"));
    }

    let second = tokio::time::timeout(Duration::from_secs(1), second)
        .await
        .unwrap_or_else(|_| panic!("the second anonymous read was admitted (parked), expected an immediate 429"))
        .unwrap();
    assert_quota_429(&second, "the second anonymous read");
    finish_ok(h1, hold1, "the first anonymous GET").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn facet_get_object_is_held_to_the_anonymous_share() {
    let fx = Fx::new(true, 4, Some(2), Some(1)).await;
    let (h, hold) = fx.hold("GET", None).await;

    let resp = fx.facet_get(None).await;
    assert_eq!(
        resp["result"]["isError"],
        json!(true),
        "an anonymous get_object past the share is a tool error: {resp}"
    );
    assert_eq!(resp["result"]["structuredContent"]["status"], json!(429), "{resp}");
    assert_eq!(resp["result"]["structuredContent"]["restact_code"], json!("quota"), "{resp}");

    let alice = fx.facet_get(Some("alice")).await;
    assert_eq!(
        alice["result"]["isError"],
        json!(false),
        "an authenticated get_object is not charged to the share: {alice}"
    );
    finish_ok(h, hold, "the held anonymous GET").await;
}

/// The facet's slot lives with its read: while a `get_object` is parked, the anonymous share it
/// holds refuses a concurrent anonymous HTTP GET, and the GET is served once the read is released.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_parked_facet_read_holds_the_anonymous_share_until_it_ends() {
    let fx = Fx::new(true, 4, Some(2), Some(1)).await;
    let park = fx.fault.park_next_get_attrs(OBJ);
    let facet = Fx { st: fx.st.clone(), fault: fx.fault.clone() };
    let h = tokio::spawn(async move { facet.facet_get(None).await });
    let p = park.clone();
    let reached = tokio::task::spawn_blocking(move || p.wait_reached(Duration::from_secs(10))).await.unwrap();
    let hold = Hold(park);
    assert!(
        reached,
        "the facet read never reached its parked store read: the hold did not fire, so the cell is vacuous"
    );

    let blocked = fx.get(None).await;
    assert_quota_429(&blocked, "an anonymous GET while an anonymous facet get_object holds the share");

    drop(hold);
    let resp = h.await.unwrap();
    assert_eq!(resp["result"]["isError"], json!(false), "the held facet read completes once released: {resp}");
    let again = fx.get(None).await;
    assert_eq!(again.status, StatusCode::OK, "the share is free once the facet read ended: {}", again.body);
    assert_eq!(fx.st.principal_inflight.live_keys(), 0, "no slot leaked");
}

/// Guard: a finished read returns its slot.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_finished_read_returns_its_slot() {
    let fx = Fx::new(true, 4, Some(2), Some(1)).await;
    let (h, hold) = fx.hold("GET", None).await;
    finish_ok(h, hold, "the held anonymous GET").await;
    let again = fx.get(None).await;
    assert_eq!(again.status, StatusCode::OK, "the slot is free once the read finished: {}", again.body);
    assert_eq!(fx.st.principal_inflight.live_keys(), 0, "no slot leaked");
}

/// The slot follows the blocking read, not the request: a client that disconnects while its
/// read is parked still holds it until the read finishes, then returns it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dropped_read_holds_its_slot_until_the_read_finishes() {
    let fx = Fx::new(true, 4, Some(2), Some(1)).await;
    let (h, hold) = fx.hold("GET", None).await;
    h.abort();
    let _ = h.await;

    let blocked = fx.get(None).await;
    assert_quota_429(&blocked, "the abandoned read still holds the anonymous share");

    drop(hold);
    let deadline = Instant::now() + Duration::from_secs(10);
    let r = loop {
        let r = fx.get(None).await;
        if r.status == StatusCode::OK || Instant::now() > deadline {
            break r;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(r.status, StatusCode::OK, "the slot is returned once the read finished: {}", r.body);
}

/// Guard: with no authentication configured there is no anonymous share, as for invocations.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_open_host_has_no_anonymous_read_share() {
    let fx = Fx::new(false, 4, Some(1), Some(1)).await;
    let (h, hold) = fx.hold("GET", None).await;
    let second = fx.get(None).await;
    assert_eq!(second.status, StatusCode::OK, "an open host does not cap anonymous reads: {}", second.body);
    finish_ok(h, hold, "the first anonymous GET").await;
}
