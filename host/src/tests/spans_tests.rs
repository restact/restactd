//! ADR-0100 B.5 — tests for the `tracing` span tree and the attribute
//! facade.
//!
//! Router-level: drives the REAL axum router (`crate::build_router`) over a
//! real in-process `WasmtimeExecutor` + `MemStore`, exactly like
//! `http_tests.rs`, but with a [`crate::telemetry::test_capture::CaptureLayer`]
//! installed as a LOCAL (not global) subscriber via
//! `tracing::subscriber::set_default` — B.4's `telemetry::init` installs the
//! process's ONE global subscriber, so a router-level test must never touch
//! that (see the brief). `#[tokio::test]`'s default `current_thread` flavor
//! keeps a test's whole async body on ONE OS thread (so the thread-local
//! `set_default` guard stays valid across every `.await`) with exactly one
//! deliberate exception: `run_wasm_blocking`'s `spawn_blocking` hop, which is
//! item 3's own dedicated pin below.
//!
//! Every helper here is a trimmed COPY of the like-named helper in
//! `http_tests.rs` (never an `mod http_tests { pub … }` reuse of the request
//! plumbing) — `pub(crate)` STATE builders (`fresh_state`, `mk_state`,
//! `with_egress`, `with_secrets`, `fresh_state_egress_configured`) ARE
//! reused directly (`crate::tests::http_tests::…`), matching `mcp_facet`'s own
//! sibling-module tests; only the request-sending idioms are copied, the
//! same convention `adr0100_telemetry_boot.rs`'s header comment states for
//! its own harness relative to `adr0100_guestlog_accesslog.rs`'s.
//!
//! Fixture note: only `examples/js-runner/target/wasm32-wasip2/release/
//! js_runner.wasm` is required — the wasm DEMO/WC/SUM fixtures `http_tests.rs`
//! uses are NOT built in this worktree (confirmed before writing this file),
//! so every scenario below is authored as a `text/javascript` source verb
//! through the shared js-runner, deployed via `POST /v1/modules?...&lang=
//! text/javascript`. Every test SKIPS with an `eprintln!` (never a silent
//! pass) if that one artifact is absent, matching `http_tests.rs`'s own
//! `require!` idiom.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use tower::ServiceExt;
use tracing_subscriber::layer::{Layer, SubscriberExt};

use crate::store::MemStore;
use crate::wasm_exec::WasmtimeExecutor;
use crate::AppState;

use crate::telemetry::test_capture::CaptureLayer;

// ── fixture location ──────────────────────────────────────────────────────

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn js_runner_path() -> PathBuf {
    repo_root().join("examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm")
}

macro_rules! require_js_runner {
    () => {
        if !js_runner_path().exists() {
            // Mirror the sibling harnesses'
            // `RESTACT_REQUIRE_JS=1` escape hatch (`adr0100_guestlog_accesslog.rs`,
            // `adr0100_telemetry_boot.rs`) — without it, every span pin in this
            // file passes VACUOUSLY on any lane missing the js-runner artifact.
            if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
                panic!("RESTACT_REQUIRE_JS=1 but js-runner.wasm unavailable");
            }
            eprintln!("  (skip) js-runner.wasm unavailable");
            return;
        }
    };
}

// ── state construction ────────────────────────────────────────────────────

/// A fresh JS-capable state: no auth configured (anonymous may mutate).
fn js_state() -> Arc<AppState> {
    js_state_with_hosts(&["example.test"])
}

/// ADR-0117: the Host guard is on by default, so the tests that send `host: example.test` list
/// it; the two I1 tests that need a malformed Host to reach the verb pass `&["*"]`.
fn js_state_with_hosts(hosts: &[&str]) -> Arc<AppState> {
    let store = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store).expect("build executor");
    let st = crate::tests::http_tests::mk_state(Arc::new(exec), None, Default::default());
    let st = crate::tests::http_tests::with_allowed_hosts(st, hosts);
    crate::bootstrap::bootstrap_js_runner(&st, js_runner_path().to_str().unwrap());
    st
}

const TEST_SECRET: &[u8] = b"spans-tests-secret";

/// A fresh JS-capable state with HS256 bearer auth configured.
fn js_auth_state() -> Arc<AppState> {
    let store = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store).expect("build executor");
    let st = crate::tests::http_tests::mk_state(
        Arc::new(exec),
        Some(TEST_SECRET.to_vec()),
        Default::default(),
    );
    let st = crate::tests::http_tests::with_allowed_hosts(st, &["example.test"]);
    crate::bootstrap::bootstrap_js_runner(&st, js_runner_path().to_str().unwrap());
    st
}

/// A fresh JS-capable state with a trusted forwarded-identity header
/// (`X-Spans-Subject`) configured, no bearer secret — so the auth chain's
/// FIRST source (`principal_from_trusted_headers`, `edge_auth.rs` ADR-0026) wins.
fn js_trusted_header_state() -> Arc<AppState> {
    let store = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store).expect("build executor");
    let trusted = crate::auth::TrustedHeaders {
        subject_header: Some("x-spans-subject".to_string()),
        ..Default::default()
    };
    let st = crate::tests::http_tests::mk_state(Arc::new(exec), None, trusted);
    let st = crate::tests::http_tests::with_allowed_hosts(st, &["example.test"]);
    crate::bootstrap::bootstrap_js_runner(&st, js_runner_path().to_str().unwrap());
    st
}

/// Mint an HS256 token over `payload_json` with [`TEST_SECRET`] — a trimmed
/// copy of `http_tests.rs`'s `mint`.
fn mint(payload_json: &str) -> String {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine;
    use hmac::{Hmac, KeyInit, Mac};
    use sha2::Sha256;
    let h = URL_SAFE_NO_PAD.encode(r#"{"alg":"HS256","typ":"JWT"}"#);
    let p = URL_SAFE_NO_PAD.encode(payload_json);
    let mut mac = <Hmac<Sha256>>::new_from_slice(TEST_SECRET).unwrap();
    mac.update(format!("{h}.{p}").as_bytes());
    let sig = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
    format!("{h}.{p}.{sig}")
}

// ── request plumbing (trimmed copy of http_tests.rs's) ────────────────────

fn router(state: &Arc<AppState>) -> axum::Router {
    crate::build_router(state.clone(), Vec::new())
}

async fn send(state: &Arc<AppState>, req: Request<Body>) -> (StatusCode, String) {
    let resp = router(state).oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8_lossy(&bytes).to_string())
}

async fn get(state: &Arc<AppState>, uri: &str) -> (StatusCode, String) {
    send(state, Request::builder().method("GET").uri(uri).body(Body::empty()).unwrap()).await
}

async fn get_hdr(state: &Arc<AppState>, uri: &str, hdr: (&str, &str)) -> (StatusCode, String) {
    let req = Request::builder()
        .method("GET")
        .uri(uri)
        .header(hdr.0, hdr.1)
        .body(Body::empty())
        .unwrap();
    send(state, req).await
}

async fn get_as(state: &Arc<AppState>, uri: &str, token: &str) -> (StatusCode, String) {
    let req = Request::builder()
        .method("GET")
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    send(state, req).await
}

async fn post(state: &Arc<AppState>, uri: &str, body: &str) -> (StatusCode, String) {
    let req = Request::builder()
        .method("POST")
        .uri(uri)
        .body(Body::from(body.to_string()))
        .unwrap();
    send(state, req).await
}

async fn post_as(state: &Arc<AppState>, uri: &str, token: &str, body: &str) -> (StatusCode, String) {
    let req = Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::from(body.to_string()))
        .unwrap();
    send(state, req).await
}

/// Deploy a `text/javascript` source verb (asserts 201). `wall_ms=30000`:
/// no test here asserts timing, and the 2 s default 504s on a loaded runner (restact#342).
async fn deploy_js(state: &Arc<AppState>, query: &str, src: &str) {
    let req = Request::builder()
        .method("POST")
        .uri(format!("/v1/modules?{query}&lang=text/javascript&wall_ms=30000"))
        .header(header::CONTENT_TYPE, "text/javascript")
        .body(Body::from(src.to_string()))
        .unwrap();
    let (s, b) = send(state, req).await;
    assert_eq!(s, StatusCode::CREATED, "deploy {query} failed: {b}");
}

/// Deploy a `text/javascript` source verb as a bearer principal (asserts 201).
async fn deploy_js_as(state: &Arc<AppState>, query: &str, token: &str, src: &str) {
    let req = Request::builder()
        .method("POST")
        .uri(format!("/v1/modules?{query}&lang=text/javascript&wall_ms=30000"))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "text/javascript")
        .body(Body::from(src.to_string()))
        .unwrap();
    let (s, b) = send(state, req).await;
    assert_eq!(s, StatusCode::CREATED, "deploy {query} failed: {b}");
}

/// Deploy a `text/javascript` source verb with a trusted forwarded-identity
/// header on the deploy request itself — a trusted-headers-configured state
/// counts as "auth configured" (`AppState::auth_configured`), so an
/// anonymous (headerless) deploy is refused exactly like an HS256-auth
/// state's anonymous deploy is (asserts 201).
async fn deploy_js_hdr(state: &Arc<AppState>, query: &str, hdr: (&str, &str), src: &str) {
    let req = Request::builder()
        .method("POST")
        .uri(format!("/v1/modules?{query}&lang=text/javascript&wall_ms=30000"))
        .header(hdr.0, hdr.1)
        .header(header::CONTENT_TYPE, "text/javascript")
        .body(Body::from(src.to_string()))
        .unwrap();
    let (s, b) = send(state, req).await;
    assert_eq!(s, StatusCode::CREATED, "deploy {query} failed: {b}");
}

// ── capture harness ────────────────────────────────────────────────────────

/// Install a fresh [`CaptureLayer`] as the THREAD-LOCAL default subscriber
/// for the calling test (never the process-global one `telemetry::init`
/// owns), and hand back the layer to read afterward. The returned guard must
/// be held (not dropped) for as long as spans/events should be captured —
/// every test below binds it to a `_guard` local that lives to the end of
/// the function.
///
/// Filtered by `telemetry::export_filter()` (ADR-0100 D4
/// ruling), NOT a bare `LevelFilter::INFO` floor. An INFO floor would hide a
/// REAL finding rather than pin it: `rmcp` (3.1.4, `service.rs:1535`) emits
/// `tracing::debug!(%id, ?request, …)` carrying a tool call's raw
/// arguments, which a level floor keeps out of every capture below at the
/// default posture but would let straight through to stage C's future
/// exporter the moment an operator raises `RESTACT_LOG` to `debug` — a level
/// knob was never the guarantee this crate wants. `export_filter()` is the
/// PRODUCTION target allowlist (also what stage C's OTel layer will wrap),
/// so this harness exercises the real mechanism instead of a test-only
/// stand-in. Every span this facade mints is `tracing::info_span!` (INFO)
/// and targeted at the facade module, so this filter still changes nothing
/// any currently-pinned span/event assertion reads.
pub(crate) fn install_capture() -> (CaptureLayer, tracing::subscriber::DefaultGuard) {
    let layer = CaptureLayer::new();
    let filtered = layer.clone().with_filter(crate::telemetry::export_filter());
    let subscriber = tracing_subscriber::registry().with(filtered);
    let guard = tracing::subscriber::set_default(subscriber);
    // Recompute the interest of every callsite registered so far against the live dispatchers.
    tracing::callsite::rebuild_interest_cache();
    (layer, guard)
}

// ═════════════════════════════════════════════════════════════════════════
// 1. `http.server` — D4's semconv row: `http.request.method`, `http.route`,
//    `http.response.status_code`, `url.scheme`, `server.address`, and
//    NOTHING else on a matched route; no `http.route` on an unmatched one.
// ═════════════════════════════════════════════════════════════════════════

async fn http_server_span_has_exactly_the_five_semconv_keys_on_a_matched_route() {
    // A request with no Host header would leave `server.address` ABSENT
    // (grammar-checked: an empty Host is not a *valid* host[:port]), which
    // would break this test's "exactly five keys, all present" assertion
    // for a reason unrelated to what's under test — so this drives a valid
    // Host header via `get_hdr` below instead of a bare request.
    require_js_runner!();
    let st = js_state();
    // `install_capture()` must start AFTER the deploy —
    // once `http.server` becomes router-wide (this file's new
    // `http_server_and_auth_spans_are_router_wide_for_a_management_deploy_
    // request` pin below), a management deploy (`POST /v1/modules`) under
    // the SAME capture window would add a second `http.server` span here,
    // making `servers.len() == 1` brittle for the wrong reason (the deploy,
    // not the GET under test). Capturing only the driven request selects it
    // by construction instead of by counting every span in the window.
    deploy_js(&st, "verb=spans:echo&kind=function", "function invoke(i){ return i; }").await;
    let (layer, _guard) = install_capture();

    // `server.address` is grammar-checked, so an absent Host header would
    // leave the field simply ABSENT rather than present-and-empty — a valid
    // Host header keeps the field present, as the comment above explains.
    let (s, b) = get_hdr(&st, "/v1/spans:echo?input=hi", ("host", "example.test")).await;
    assert_eq!(s, StatusCode::OK, "{b}");

    let servers = layer.spans_named("http.server");
    assert_eq!(
        servers.len(),
        1,
        "exactly one http.server span per request expected; captured: {:?}",
        layer.spans()
    );
    let keys: Vec<&str> = servers[0].fields.keys().map(String::as_str).collect();
    let expected = [
        "http.request.method",
        "http.route",
        "http.response.status_code",
        "url.scheme",
        "server.address",
    ];
    for k in expected {
        assert!(
            servers[0].fields.contains_key(k),
            "http.server is missing {k:?}; got keys {keys:?}"
        );
    }
    assert_eq!(
        servers[0].fields.len(),
        expected.len(),
        "http.server must carry EXACTLY the five semconv keys, nothing else; got {keys:?}"
    );
    assert_eq!(servers[0].fields["http.request.method"], "GET");
    assert_eq!(servers[0].fields["http.response.status_code"], "200");
}

async fn http_server_span_omits_http_route_on_an_unmatched_path() {
    let (layer, _guard) = install_capture();
    let st = js_state();

    // A valid Host header, so the "paired presence" loop
    // below (the other four semconv keys, incl. server.address) stays
    // meaningful once an absent/empty Host leaves server.address ABSENT
    // rather than present-and-empty — same fix as the sibling "exactly five
    // keys" test above.
    let (s, _) =
        get_hdr(&st, "/totally-bogus-unregistered-path-xyz", ("host", "example.test")).await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    let servers = layer.spans_named("http.server");
    assert_eq!(servers.len(), 1, "captured: {:?}", layer.spans());
    assert!(
        !servers[0].fields.contains_key("http.route"),
        "an unmatched route must record NO http.route field (D4); got {:?}",
        servers[0].fields
    );
    // Paired presence: the other four semconv keys are still there — this is
    // an omission of ONE field, not a broken span.
    for k in ["http.request.method", "http.response.status_code", "url.scheme", "server.address"] {
        assert!(servers[0].fields.contains_key(k), "missing {k:?} on the unmatched-route span");
    }
}

// ═════════════════════════════════════════════════════════════════════════
// An embedder route's `http.route` (ADR-0194).
// ═════════════════════════════════════════════════════════════════════════

async fn send_on(app: axum::Router, req: Request<Body>) -> (StatusCode, String) {
    let resp = app.oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8_lossy(&bytes).to_string())
}

/// An embedder's `GET /` records `http.route="/"`.
async fn adr0194_embedder_get_slash_records_http_route() {
    let (layer, _guard) = install_capture();
    let st = js_state();
    let mut builder = crate::HostBuilder::new().register_route(
        "GET",
        "/",
        std::sync::Arc::new(|_rc: crate::RouteContext| Ok(crate::RouteResponse::json(b"{}".to_vec()))),
    );
    let routes = builder.take_routes();
    let app = crate::build_router_with(st.clone(), routes);
    let req = Request::builder()
        .method("GET")
        .uri("/")
        .header("host", "example.test")
        .body(Body::empty())
        .unwrap();
    let (s, _) = send_on(app, req).await;
    assert_eq!(s, StatusCode::OK);

    let servers = layer.spans_named("http.server");
    assert_eq!(servers.len(), 1, "captured: {:?}", layer.spans());
    assert_eq!(
        servers[0].fields.get("http.route").map(String::as_str),
        Some("/"),
        "an embedder's GET / must record http.route=\"/\""
    );
}

// ═════════════════════════════════════════════════════════════════════════
// 1b. ADR-0100 D4 "one trace per inbound HTTP request":
//     `http.server` is ROUTER-WIDE, not scoped to `/v1/{*path}`:
//     `server/router.rs`'s router applies
//     `http_server_span_middleware` at the outermost router layer, so
//     `GET /v1`, `GET /operations/{id}`, and every static management route
//     (`/v1/modules`, `/v1/schedules`, …) get exactly one http.server span.
// ═════════════════════════════════════════════════════════════════════════

async fn http_server_span_is_router_wide_for_the_object_collection_route() {
    let (layer, _guard) = install_capture();
    let st = js_state();

    let (s, b) = get(&st, "/v1").await;
    assert_eq!(s, StatusCode::OK, "{b}");

    let servers = layer.spans_named("http.server");
    assert_eq!(
        servers.len(),
        1,
        "GET /v1 (list_objects_handler, a static route today unwrapped by \
         http_server_span_middleware) must produce exactly one http.server \
         span; captured: {:?}",
        layer.spans()
    );
    assert_eq!(
        servers[0].fields.get("http.route").map(String::as_str),
        Some("/v1"),
        "got {:?}",
        servers[0].fields
    );
}

async fn http_server_span_is_router_wide_for_an_operation_item_route() {
    require_js_runner!();
    let st = js_state();
    deploy_js(&st, "verb=spans:opitem&kind=action", "function invoke(i){ return i; }").await;
    let req = Request::builder()
        .method("POST")
        .uri("/v1/spans:opitem")
        .header("prefer", "respond-async")
        .body(Body::from("hi"))
        .unwrap();
    let (s, b) = send(&st, req).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{b}");
    let v: serde_json::Value =
        serde_json::from_str(&b).unwrap_or_else(|e| panic!("bad 202 body {b:?}: {e}"));
    let id = v["name"].as_str().expect("name").strip_prefix("operations/").expect("operations/ prefix").to_string();

    // Capture only the poll — the setup above (deploy + the async kickoff
    // itself) is deliberately uncaptured noise, same rationale as the
    // rewritten `http_server_span_has_exactly_the_five_semconv_keys_on_a_
    // matched_route` above.
    let (layer, _guard) = install_capture();
    let (s, b) = get(&st, &format!("/operations/{id}")).await;
    assert_eq!(s, StatusCode::OK, "{b}");

    let servers = layer.spans_named("http.server");
    assert_eq!(
        servers.len(),
        1,
        "GET /operations/{{id}} (a static route today unwrapped by \
         http_server_span_middleware) must produce exactly one http.server \
         span; captured: {:?}",
        layer.spans()
    );
    assert_eq!(
        servers[0].fields.get("http.route").map(String::as_str),
        Some("/operations/{id}"),
        "got {:?}",
        servers[0].fields
    );
}

#[test]
fn http_server_span_omits_slash_router_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        http_server_span_has_exactly_the_five_semconv_keys_on_a_matched_route,
        http_server_span_omits_http_route_on_an_unmatched_path,
        adr0194_embedder_get_slash_records_http_route,
        http_server_span_is_router_wide_for_the_object_collection_route,
        http_server_span_is_router_wide_for_an_operation_item_route,
    );
}

/// ADR-0100 C.8 pin 10 superseding edit (orchestrator-ruled design, plan
/// §1 C.8 "Async: LINK, recommended"): the async invocation's spawned
/// continuation (`invoke.rs::start_async`) used to carry the KICKOFF
/// request's span forward via `.instrument(kickoff_span)` — this test
/// originally asserted that. C.8 changes the mechanism: `tracing`'s
/// registry only closes a parent once every child has closed, so
/// instrumenting the continuation under the kickoff's own span held the
/// kickoff's `http.server` open for the continuation's whole background
/// duration (C.8a spike finding c1) — a `202` must end at the response
/// instead. The continuation is now instrumented under a FRESH ROOT
/// (`restact.async.continuation`, `telemetry::new_async_root_linked_to_kickoff`)
/// that is never a child of the kickoff — under the `otel` feature it
/// carries a LINK (never a parent) back to the kickoff's context instead;
/// this plain-`tracing`-capture test (compiled with or without `otel`)
/// checks only what plain `tracing` parent/child edges can see: the
/// continuation's spans roll up to that new root, NOT to the kickoff, and
/// NOT to a poll's root either.
///
/// A prior form of this test counted every root span in the whole capture
/// window and demanded exactly one, `http.server` — but each poll `GET
/// /operations/{id}` is its OWN inbound request, so it mints its OWN
/// `http.server` root BY DESIGN (D4: "one trace per inbound HTTP request" —
/// a poll is a request). That made the old assertion fail on green code
/// too, the moment more than one poll was needed. The invariant now under
/// test: the async CONTINUATION's spans (`restact.invoke`, and whatever it
/// parents) roll up to their OWN dedicated root — never the kickoff's
/// `http.server` span, and never a poll's root.
// Fix round 1: renamed from
// `async_operation_continuation_stays_in_the_kickoff_requests_trace` — that
// name said the OPPOSITE of what this test (and the ruled C.8 design) now
// asserts: the continuation gets its OWN new root and never rolls up to the
// kickoff's trace.
async fn async_operation_continuation_gets_its_own_root_never_the_kickoffs_trace() {
    require_js_runner!();
    let st = js_state();
    deploy_js(&st, "verb=spans:asynccarry&kind=action", "function invoke(i){ return i; }").await;

    let (layer, _guard) = install_capture();
    let req = Request::builder()
        .method("POST")
        .uri("/v1/spans:asynccarry")
        .header("prefer", "respond-async")
        .body(Body::from("hi"))
        .unwrap();
    let (s, b) = send(&st, req).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{b}");
    let v: serde_json::Value =
        serde_json::from_str(&b).unwrap_or_else(|e| panic!("bad 202 body {b:?}: {e}"));
    let id = v["name"].as_str().expect("name").strip_prefix("operations/").expect("operations/ prefix").to_string();

    // Poll until the background continuation has actually run (bounded).
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let (_, b) = get(&st, &format!("/operations/{id}")).await;
        let done: serde_json::Value = serde_json::from_str(&b).unwrap_or_else(|e| panic!("bad poll body {b:?}: {e}"));
        if done["done"] == serde_json::Value::Bool(true) {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "operation never completed: {b}");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    let all_spans = layer.spans();
    let servers = layer.spans_named("http.server");
    assert!(!servers.is_empty(), "captured: {all_spans:?}");

    // The KICKOFF span: the one http.server span that IS the POST to the
    // verb dispatch route (never a poll — every poll is a GET to
    // `/operations/{id}`, asserted separately below).
    let kickoffs: Vec<_> = servers
        .iter()
        .filter(|s| {
            s.fields.get("http.request.method").map(String::as_str) == Some("POST")
                && s.fields.get("http.route").map(String::as_str) == Some("/v1/{*path}")
        })
        .collect();
    assert_eq!(
        kickoffs.len(),
        1,
        "expected exactly one kickoff http.server span (POST to the verb dispatch route); \
         captured: {all_spans:?}"
    );
    let kickoff_id = kickoffs[0].id;

    // Paired presence: the poll(s) got their OWN, separate http.server
    // roots — this pin is not satisfied by a change that merely stops
    // giving polls a span of their own.
    let polls: Vec<_> = servers
        .iter()
        .filter(|s| {
            s.fields.get("http.request.method").map(String::as_str) == Some("GET")
                && s.fields.get("http.route").map(String::as_str) == Some("/operations/{id}")
        })
        .collect();
    assert!(
        !polls.is_empty(),
        "expected at least one poll http.server span with http.route \"/operations/{{id}}\"; \
         captured: {all_spans:?}"
    );
    for poll in &polls {
        assert!(
            poll.parent.is_none(),
            "a poll GET is its own inbound request and must be its OWN root, per D4's \"one \
             trace per inbound HTTP request\" — got parent {:?}; captured: {all_spans:?}",
            poll.parent
        );
    }

    // ADR-0100 C.8: the continuation's own dedicated root — never the
    // kickoff's `http.server` span, never a poll's.
    let continuation_roots = layer.spans_named("restact.async.continuation");
    assert_eq!(
        continuation_roots.len(),
        1,
        "expected exactly one restact.async.continuation root span; captured: {all_spans:?}"
    );
    let continuation_id = continuation_roots[0].id;
    assert!(
        continuation_roots[0].parent.is_none(),
        "the continuation's own root must have no `tracing` parent (a fresh root, C.8 pin 10); \
         captured: {all_spans:?}"
    );
    assert_ne!(
        continuation_id, kickoff_id,
        "the continuation's root must NEVER be the kickoff's own http.server span (C.8 pin 10 \
         supersedes the pre-C.8 \"carry the kickoff span forward\" shape); captured: {all_spans:?}"
    );

    // The invariant under test: every captured restact.invoke span's parent
    // chain rolls up to the CONTINUATION's own root — never the kickoff,
    // never a fresh disconnected root, never a poll's root.
    let invokes = layer.spans_named("restact.invoke");
    assert!(
        !invokes.is_empty(),
        "expected the async continuation to record restact.invoke; captured: {all_spans:?}"
    );
    let by_id: std::collections::HashMap<u64, &crate::telemetry::test_capture::CapturedSpan> =
        all_spans.iter().map(|s| (s.id, s)).collect();
    for invoke in &invokes {
        let mut current = invoke;
        let mut chain = vec![current.id];
        while let Some(parent_id) = current.parent {
            current = by_id.get(&parent_id).unwrap_or_else(|| {
                panic!(
                    "restact.invoke {:?}'s parent chain references an uncaptured span id \
                     {parent_id}; chain so far: {chain:?}, captured: {all_spans:?}",
                    invoke.id
                )
            });
            chain.push(current.id);
        }
        assert_eq!(
            current.id, continuation_id,
            "restact.invoke (id {}) must carry the CONTINUATION's OWN root span — its root \
             (chain {chain:?}) must be restact.async.continuation (id {continuation_id}), never \
             the kickoff's http.server span (id {kickoff_id}), a fresh disconnected root, or a \
             poll's root; captured: {all_spans:?}",
            invoke.id
        );
    }
}

async fn http_server_and_auth_spans_are_router_wide_for_a_management_deploy_request() {
    require_js_runner!();
    let (layer, _guard) = install_capture();
    let st = js_auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);

    deploy_js_as(&st, "verb=spans:mgmtdeploy", &alice, "function invoke(i){ return i; }").await;

    let servers = layer.spans_named("http.server");
    assert_eq!(
        servers.len(),
        1,
        "a management deploy (POST /v1/modules, a static route today \
         unwrapped by http_server_span_middleware) must produce exactly one \
         http.server span, per D4's \"one trace per inbound HTTP request\"; \
         captured: {:?}",
        layer.spans()
    );
    assert_eq!(
        servers[0].fields.get("http.route").map(String::as_str),
        Some("/v1/modules"),
        "got {:?}",
        servers[0].fields
    );

    // B3's second half: a management request must ALSO get its own
    // restact.auth span (today only the /v1/{*path} wildcard's
    // `handle_v1_inner` creates one), parented under THIS request's
    // http.server span.
    let auths = layer.spans_named("restact.auth");
    assert_eq!(
        auths.len(),
        1,
        "a management deploy must produce exactly one restact.auth span; \
         captured: {:?}",
        layer.spans()
    );
    assert_eq!(
        layer.parent_name(&auths[0]).as_deref(),
        Some("http.server"),
        "restact.auth's parent must be this request's http.server span"
    );
}

/// The same http.server → restact.auth parent-chain
/// pin as the management-deploy test above, for the ORDINARY (`/v1/{*path}`)
/// dispatch path — a `CapturedSpan.parent` id comparison, not just a name
/// match (two spans can share a name; only the id proves parentage). This
/// leg of the chain was already wired by B.5a, so it is a REGRESSION guard
/// (may already be green), not a new-behavior pin — the review's I4 finding
/// was precisely that no assertion existed to catch a future break here.
async fn auth_span_is_a_child_of_http_server_for_an_ordinary_verb_dispatch() {
    require_js_runner!();
    let st = js_state();
    deploy_js(&st, "verb=spans:authparent&kind=function", "function invoke(i){ return i; }").await;
    let (layer, _guard) = install_capture();

    let (s, b) = get(&st, "/v1/spans:authparent?input=hi").await;
    assert_eq!(s, StatusCode::OK, "{b}");

    let servers = layer.spans_named("http.server");
    assert_eq!(servers.len(), 1, "captured: {:?}", layer.spans());
    let auths = layer.spans_named("restact.auth");
    assert_eq!(auths.len(), 1, "captured: {:?}", layer.spans());
    assert_eq!(
        auths[0].parent,
        Some(servers[0].id),
        "restact.auth must be a child of THIS request's http.server span; http.server.id={}, \
         restact.auth.parent={:?}",
        servers[0].id,
        auths[0].parent
    );
}

// ═════════════════════════════════════════════════════════════════════════
// 1b'. `http.request.method`/`url.scheme` (`http_server_span_middleware`,
//     `server/middleware.rs`) are derived onto their closed sets via the facade
//     (`http_method`/`url_scheme`) before ever reaching a span field —
//     semconv requires an unknown method to fall back to `_OTHER`, and D4
//     marks both attributes "span, metric" (an unbounded, attacker-chosen
//     metric label otherwise — the same class of hole closed for
//     `server.address`).
// ═════════════════════════════════════════════════════════════════════════

async fn http_request_method_falls_back_to_other_for_a_non_standard_method() {
    require_js_runner!();
    let st = js_state();
    deploy_js(&st, "verb=spans:i1method&kind=function", "function invoke(i){ return i; }").await;
    let (layer, _guard) = install_capture();

    // A JWT-shaped method — a plausible attempt to smuggle a credential
    // through the ONE facade field the review found unvalidated.
    let sentinel = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJQUk9CRS1TRU5USU5FTCJ9.c2lnbmF0dXJlLXNlbnRpbmVs";
    let req = Request::builder()
        .method(sentinel)
        .uri("/v1/spans:i1method?input=hi")
        .header("host", "example.test")
        .body(Body::empty())
        .unwrap();
    let (_s, _b) = send(&st, req).await;

    let servers = layer.spans_named("http.server");
    assert_eq!(servers.len(), 1, "captured: {:?}", layer.spans());
    assert_eq!(
        servers[0].fields.get("http.request.method").map(String::as_str),
        Some("_OTHER"),
        "a non-standard HTTP method must record semconv's `_OTHER`, never the caller's raw bytes \
         verbatim; got {:?}",
        servers[0].fields.get("http.request.method")
    );
    assert!(
        !servers[0].fields.values().any(|v| v.contains("eyJhbGciOiJIUzI1NiJ9")),
        "the sentinel method (JWT-shaped) must never appear anywhere in the captured span; got \
         {:?}",
        servers[0].fields
    );
}

async fn url_scheme_is_absent_for_a_non_http_https_scheme() {
    require_js_runner!();
    let st = js_state();
    deploy_js(&st, "verb=spans:i1scheme&kind=function", "function invoke(i){ return i; }").await;
    let (layer, _guard) = install_capture();

    let uri: axum::http::Uri =
        "secret-scheme-sentinel://example.test/v1/spans:i1scheme?input=hi".parse().unwrap();
    let req = Request::builder()
        .method("GET")
        .uri(uri)
        .header("host", "example.test")
        .body(Body::empty())
        .unwrap();
    let (_s, _b) = send(&st, req).await;

    let servers = layer.spans_named("http.server");
    assert_eq!(servers.len(), 1, "captured: {:?}", layer.spans());
    assert!(
        !servers[0].fields.contains_key("url.scheme"),
        "a bogus scheme must leave url.scheme ABSENT, never recorded verbatim; got {:?}",
        servers[0].fields
    );
}

#[test]
fn async_operation_continuation_auth_child_method_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        async_operation_continuation_gets_its_own_root_never_the_kickoffs_trace,
        http_server_and_auth_spans_are_router_wide_for_a_management_deploy_request,
        auth_span_is_a_child_of_http_server_for_an_ordinary_verb_dispatch,
        http_request_method_falls_back_to_other_for_a_non_standard_method,
        url_scheme_is_absent_for_a_non_http_https_scheme,
    );
}

// ═════════════════════════════════════════════════════════════════════════
// 1b''. `authenticate_request` used to run,
//     uninstrumented, at eight call sites that never entered a `restact.auth`
//     span — seven of them undocumented (sub-token mint, schedule/
//     subscription create/list/item, /admin/reset, checkpoint). These three
//     drive named examples: a sub-token mint, a schedule
//     create, and a subscription create must each produce EXACTLY ONE
//     restact.auth span, a child of that request's http.server.
// ═════════════════════════════════════════════════════════════════════════

fn assert_auth_span_is_a_child_of_http_server(layer: &CaptureLayer, what: &str) {
    let servers = layer.spans_named("http.server");
    assert_eq!(servers.len(), 1, "{what}: captured {:?}", layer.spans());
    let auths = layer.spans_named("restact.auth");
    assert_eq!(
        auths.len(),
        1,
        "{what} must produce exactly one restact.auth span (the brief's B3 rule: created at \
         handler entry for every request that authenticates); captured: {:?}",
        layer.spans()
    );
    assert_eq!(
        auths[0].parent,
        Some(servers[0].id),
        "{what}: restact.auth must be a child of THIS request's http.server span"
    );
}

async fn sub_token_mint_gets_exactly_one_auth_span_child_of_http_server() {
    let (layer, _guard) = install_capture();
    let st = js_auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let _ = post_as(&st, "/v1/tokens/sub", &alice, "{}").await;

    assert_auth_span_is_a_child_of_http_server(&layer, "POST /v1/tokens/sub (sub-token mint)");
}

async fn schedule_create_gets_exactly_one_auth_span_child_of_http_server() {
    let (layer, _guard) = install_capture();
    let st = js_auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let _ = post_as(&st, "/v1/schedules", &alice, "{}").await;

    assert_auth_span_is_a_child_of_http_server(&layer, "POST /v1/schedules (schedule create)");
}

async fn subscription_create_gets_exactly_one_auth_span_child_of_http_server() {
    let (layer, _guard) = install_capture();
    let st = js_auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let _ = post_as(&st, "/v1/subscriptions", &alice, "{}").await;

    assert_auth_span_is_a_child_of_http_server(&layer, "POST /v1/subscriptions (subscription create)");
}

// ═════════════════════════════════════════════════════════════════════════
// 1c. `server.address` is recorded ONLY when the
//     Host header parses as `host[:port]`, ≤ 253 bytes total; otherwise the
//     FIELD IS ABSENT (never a truncated or malformed value), validated by
//     `http_server_span_middleware` (`server/middleware.rs`) via the facade's
//     `server_address` before it ever reaches a span field; the "present"
//     pin below is a paired control for the two "absent" pins.
// ═════════════════════════════════════════════════════════════════════════

async fn server_address_is_absent_for_an_oversized_host_header() {
    require_js_runner!();
    let st = js_state_with_hosts(&["*"]);
    deploy_js(&st, "verb=spans:hostoversized&kind=function", "function invoke(i){ return i; }")
        .await;
    let (layer, _guard) = install_capture();

    let huge_host = "a".repeat(300);
    let (s, b) =
        get_hdr(&st, "/v1/spans:hostoversized?input=hi", ("host", &huge_host)).await;
    assert_eq!(s, StatusCode::OK, "{b}");

    let servers = layer.spans_named("http.server");
    assert_eq!(servers.len(), 1, "captured: {:?}", layer.spans());
    assert!(
        !servers[0].fields.contains_key("server.address"),
        "a Host header over 253 bytes must leave server.address ABSENT (I1), never truncated; \
         got {:?}",
        servers[0].fields
    );
}

async fn server_address_is_absent_for_a_host_header_carrying_userinfo() {
    require_js_runner!();
    let st = js_state_with_hosts(&["*"]);
    deploy_js(&st, "verb=spans:hostuserinfo&kind=function", "function invoke(i){ return i; }")
        .await;
    let (layer, _guard) = install_capture();

    let (s, b) =
        get_hdr(&st, "/v1/spans:hostuserinfo?input=hi", ("host", "user:pw@x")).await;
    assert_eq!(s, StatusCode::OK, "{b}");

    let servers = layer.spans_named("http.server");
    assert_eq!(servers.len(), 1, "captured: {:?}", layer.spans());
    assert!(
        !servers[0].fields.contains_key("server.address"),
        "a Host header that doesn't parse as host[:port] (here carrying userinfo) must leave \
         server.address ABSENT (I1); got {:?}",
        servers[0].fields
    );
}

#[test]
fn sub_token_mint_gets_exactly_absent_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        sub_token_mint_gets_exactly_one_auth_span_child_of_http_server,
        schedule_create_gets_exactly_one_auth_span_child_of_http_server,
        subscription_create_gets_exactly_one_auth_span_child_of_http_server,
        server_address_is_absent_for_an_oversized_host_header,
        server_address_is_absent_for_a_host_header_carrying_userinfo,
    );
}

async fn server_address_is_recorded_verbatim_for_a_valid_host_header() {
    require_js_runner!();
    let st = js_state();
    deploy_js(&st, "verb=spans:hostok&kind=function", "function invoke(i){ return i; }").await;
    let (layer, _guard) = install_capture();

    let (s, b) =
        get_hdr(&st, "/v1/spans:hostok?input=hi", ("host", "example.test:8080")).await;
    assert_eq!(s, StatusCode::OK, "{b}");

    let servers = layer.spans_named("http.server");
    assert_eq!(servers.len(), 1, "captured: {:?}", layer.spans());
    assert_eq!(
        servers[0].fields.get("server.address").map(String::as_str),
        Some("example.test:8080"),
        "got {:?}",
        servers[0].fields
    );
}

// ═════════════════════════════════════════════════════════════════════════
// 2. `restact.auth` — mechanism recorded ONLY when a credential was
//    presented; `restact.caller.kind` always present.
// ═════════════════════════════════════════════════════════════════════════

async fn auth_span_records_hs256_mechanism_when_a_bearer_is_presented() {
    require_js_runner!();
    let st = js_auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    // Capture starts AFTER the deploy for the same
    // reason as the http.server rewrite above — once management requests
    // get their own restact.auth span too (this file's
    // `http_server_and_auth_spans_are_router_wide_for_a_management_deploy_
    // request` pin), an in-window `deploy_js_as` would add a second
    // restact.auth span here.
    deploy_js_as(&st, "verb=spans:auth1", &alice, "function invoke(i){ return i; }").await;
    let (layer, _guard) = install_capture();

    let (s, b) = post_as(&st, "/v1/spans:auth1", &alice, "hi").await;
    assert_eq!(s, StatusCode::OK, "{b}");

    let auths = layer.spans_named("restact.auth");
    assert_eq!(auths.len(), 1, "captured: {:?}", layer.spans());
    assert_eq!(
        auths[0].fields.get("restact.auth.mechanism").map(String::as_str),
        Some("hs256"),
        "a presented HS256 bearer must record restact.auth.mechanism=hs256; got {:?}",
        auths[0].fields
    );
    assert_eq!(
        auths[0].fields.get("restact.caller.kind").map(String::as_str),
        Some("user"),
        "got {:?}",
        auths[0].fields
    );
    assert_eq!(
        auths[0].fields.get("enduser.id").map(String::as_str),
        Some("alice"),
        "enduser.id must be the raw authenticated subject on success (D4); got {:?}",
        auths[0].fields
    );
}

async fn auth_span_records_trusted_header_mechanism_when_presented() {
    require_js_runner!();
    let st = js_trusted_header_state();
    // Capture starts AFTER the deploy — same rationale as
    // `auth_span_records_hs256_mechanism_when_a_bearer_is_presented` above;
    // now that a management deploy mints its own `restact.auth` span too, an
    // in-window `deploy_js_hdr` would add a second one here.
    deploy_js_hdr(
        &st,
        "verb=spans:auth2&kind=function",
        ("x-spans-subject", "carol"),
        "function invoke(i){ return i; }",
    )
    .await;
    let (layer, _guard) = install_capture();

    let (s, b) = get_hdr(&st, "/v1/spans:auth2?input=hi", ("x-spans-subject", "carol")).await;
    assert_eq!(s, StatusCode::OK, "{b}");

    let auths = layer.spans_named("restact.auth");
    assert_eq!(auths.len(), 1, "captured: {:?}", layer.spans());
    assert_eq!(
        auths[0].fields.get("restact.auth.mechanism").map(String::as_str),
        Some("trusted-header"),
        "got {:?}",
        auths[0].fields
    );
}

async fn auth_span_has_no_mechanism_field_for_an_anonymous_caller() {
    require_js_runner!();
    let st = js_state();
    // Capture starts AFTER the deploy, same rationale as
    // the sibling fixes above.
    deploy_js(&st, "verb=spans:auth3&kind=function", "function invoke(i){ return i; }").await;
    let (layer, _guard) = install_capture();

    let (s, b) = get(&st, "/v1/spans:auth3?input=hi").await;
    assert_eq!(s, StatusCode::OK, "{b}");

    let auths = layer.spans_named("restact.auth");
    assert_eq!(auths.len(), 1, "captured: {:?}", layer.spans());
    assert!(
        !auths[0].fields.contains_key("restact.auth.mechanism"),
        "there is no `anonymous` mechanism value (D4) — the field must be ABSENT, not \
         present-and-empty; got {:?}",
        auths[0].fields
    );
    // Paired presence: caller.kind IS there, and says anonymous.
    assert_eq!(
        auths[0].fields.get("restact.caller.kind").map(String::as_str),
        Some("anonymous"),
        "got {:?}",
        auths[0].fields
    );
}

// ═════════════════════════════════════════════════════════════════════════
// 3. `restact.invoke` — route PATTERN (never the concrete path), the closed
//    outcome enum driven for ok / verb-error / policy-denied /
//    fuel-exhausted, and depth 0/1 for a composed call.
// ═════════════════════════════════════════════════════════════════════════

async fn invoke_span_records_the_deployed_route_pattern_never_the_concrete_path() {
    require_js_runner!();
    let (layer, _guard) = install_capture();
    let st = js_state();
    deploy_js(
        &st,
        "verb=spans/{id}:x&kind=function",
        "function invoke(i){ return i; }",
    )
    .await;

    let (s, b) = get(&st, "/v1/spans/SENTINEL-CONCRETE-OBJECT-ID-4471:x?input=hi").await;
    assert_eq!(s, StatusCode::OK, "{b}");

    let invokes = layer.spans_named("restact.invoke");
    assert_eq!(invokes.len(), 1, "captured: {:?}", layer.spans());
    assert_eq!(
        invokes[0].fields.get("restact.verb.route").map(String::as_str),
        Some("spans/{id}:x"),
        "must record the DEFINING pattern, never the concrete instance path; got {:?}",
        invokes[0].fields
    );
    assert!(
        !layer.all_text().contains("SENTINEL-CONCRETE-OBJECT-ID-4471"),
        "the concrete object id must never appear anywhere in captured telemetry: {}",
        layer.all_text()
    );
}

#[test]
fn server_address_recorded_records_trusted_mechanism_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        server_address_is_recorded_verbatim_for_a_valid_host_header,
        auth_span_records_hs256_mechanism_when_a_bearer_is_presented,
        auth_span_records_trusted_header_mechanism_when_presented,
        auth_span_has_no_mechanism_field_for_an_anonymous_caller,
        invoke_span_records_the_deployed_route_pattern_never_the_concrete_path,
    );
}

async fn invoke_outcome_is_ok_on_success() {
    require_js_runner!();
    let (layer, _guard) = install_capture();
    let st = js_state();
    deploy_js(&st, "verb=spans:ok&kind=function", "function invoke(i){ return i; }").await;

    let (s, b) = get(&st, "/v1/spans:ok?input=hi").await;
    assert_eq!(s, StatusCode::OK, "{b}");

    let invokes = layer.spans_named("restact.invoke");
    assert_eq!(invokes.len(), 1, "captured: {:?}", layer.spans());
    assert_eq!(invokes[0].fields.get("restact.invoke.outcome").map(String::as_str), Some("ok"));
}

async fn invoke_outcome_is_verb_error_on_a_thrown_guest_exception() {
    require_js_runner!();
    let (layer, _guard) = install_capture();
    let st = js_state();
    deploy_js(
        &st,
        "verb=spans:boom",
        r#"function invoke(i){ throw new Error("boom"); }"#,
    )
    .await;

    let (s, b) = post(&st, "/v1/spans:boom", "x").await;
    assert!(s.is_client_error() || s.is_server_error(), "{s} {b}");

    let invokes = layer.spans_named("restact.invoke");
    assert_eq!(invokes.len(), 1, "captured: {:?}", layer.spans());
    assert_eq!(
        invokes[0].fields.get("restact.invoke.outcome").map(String::as_str),
        Some("verb-error"),
        "a guest-thrown exception must map to the closed enum's verb-error, never the raw \
         message; got {:?}",
        invokes[0].fields
    );
}

async fn invoke_outcome_is_policy_denied_for_an_owner_only_verb_invoked_by_a_non_owner() {
    require_js_runner!();
    let (layer, _guard) = install_capture();
    let st = js_auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    deploy_js_as(
        &st,
        "verb=spans:ownerOnly&exec=owner",
        &alice,
        "function invoke(i){ return i; }",
    )
    .await;

    let (s, b) = post_as(&st, "/v1/spans:ownerOnly", &bob, "x").await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{b}");

    let invokes = layer.spans_named("restact.invoke");
    assert_eq!(invokes.len(), 1, "captured: {:?}", layer.spans());
    assert_eq!(
        invokes[0].fields.get("restact.invoke.outcome").map(String::as_str),
        Some("policy-denied"),
        "got {:?}",
        invokes[0].fields
    );
}

async fn invoke_outcome_is_fuel_exhausted_on_a_busy_loop() {
    require_js_runner!();
    let (layer, _guard) = install_capture();
    let st = js_state();
    deploy_js(&st, "verb=spans:loop", "function invoke(i){ while(true){} }").await;

    let (s, b) = post(&st, "/v1/spans:loop", "x").await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS, "{b}");

    let invokes = layer.spans_named("restact.invoke");
    assert_eq!(invokes.len(), 1, "captured: {:?}", layer.spans());
    assert_eq!(
        invokes[0].fields.get("restact.invoke.outcome").map(String::as_str),
        Some("fuel-exhausted"),
        "got {:?}",
        invokes[0].fields
    );
}

async fn invoke_depth_is_0_at_the_root_and_1_for_a_composed_sub_invocation() {
    require_js_runner!();
    let (layer, _guard) = install_capture();
    let st = js_state();
    deploy_js(
        &st,
        "verb=spans:inner",
        r#"function invoke(i){ return "inner:" + i; }"#,
    )
    .await;
    deploy_js(
        &st,
        "verb=spans:outer&calls=spans:inner",
        r#"function invoke(i){ return "outer:" + compose("spans:inner", i); }"#,
    )
    .await;

    let (s, b) = post(&st, "/v1/spans:outer", "x").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert!(b.contains("inner:x"), "{b}");

    let invokes = layer.spans_named("restact.invoke");
    assert_eq!(invokes.len(), 2, "root + composed sub-invocation; captured: {:?}", layer.spans());
    let depths: Vec<Option<&String>> =
        invokes.iter().map(|s| s.fields.get("restact.invoke.depth")).collect();
    assert!(
        depths.contains(&Some(&"0".to_string())),
        "no restact.invoke span recorded depth=0; got {depths:?}"
    );
    assert!(
        depths.contains(&Some(&"1".to_string())),
        "no restact.invoke span recorded depth=1 for the composed call; got {depths:?}"
    );

    // The TREE, not just the field set — the depth=1
    // composed invoke must be a child of the depth=0 root invoke (D4's span
    // tree diagram), not merely a sibling span that happens to carry
    // depth=1. `parent_name` alone can't distinguish (both spans share the
    // name "restact.invoke"), so this compares span ids directly.
    let depth0 = invokes
        .iter()
        .find(|s| s.fields.get("restact.invoke.depth").map(String::as_str) == Some("0"))
        .expect("a depth=0 restact.invoke span");
    let depth1 = invokes
        .iter()
        .find(|s| s.fields.get("restact.invoke.depth").map(String::as_str) == Some("1"))
        .expect("a depth=1 restact.invoke span");
    assert_eq!(
        depth1.parent,
        Some(depth0.id),
        "the composed depth=1 restact.invoke must be a child of the depth=0 one; depth0.id={}, \
         depth1.parent={:?}",
        depth0.id,
        depth1.parent
    );
}

#[test]
fn invoke_outcome_success_verb_policy_fuel_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        invoke_outcome_is_ok_on_success,
        invoke_outcome_is_verb_error_on_a_thrown_guest_exception,
        invoke_outcome_is_policy_denied_for_an_owner_only_verb_invoked_by_a_non_owner,
        invoke_outcome_is_fuel_exhausted_on_a_busy_loop,
        invoke_depth_is_0_at_the_root_and_1_for_a_composed_sub_invocation,
    );
}

// ═════════════════════════════════════════════════════════════════════════
// 4. `restact.egress.call` — the `validate` refusal arm records
//    `__unvalidated__`, never the caller-supplied connector bytes.
// ═════════════════════════════════════════════════════════════════════════

fn egress_probe_app(st: Arc<AppState>, connector: &'static str) -> axum::Router {
    let mut builder = crate::HostBuilder::new().register_route(
        "POST",
        "/probe/egress",
        std::sync::Arc::new(move |rc: crate::RouteContext| {
            let req = crate::MediatedRequest::new(connector, "GET", "/v1/things")
                .with_body(rc.body.clone());
            match rc.mediated_call(req) {
                None => Ok(crate::RouteResponse::status(404, "not-found")),
                Some(Err(e)) => Ok(crate::RouteResponse::status(e.status(), e.code)),
                Some(Ok(_)) => Ok(crate::RouteResponse::status(200, "sent")),
            }
        }),
    );
    let routes = builder.take_routes();
    crate::build_router(st, routes)
}

async fn egress_probe(app: axum::Router, bearer: Option<&str>) -> (StatusCode, String) {
    let mut req = Request::builder().method("POST").uri("/probe/egress");
    if let Some(b) = bearer {
        req = req.header(header::AUTHORIZATION, format!("Bearer {b}"));
    }
    let resp = app.oneshot(req.body(Body::from(Vec::new())).unwrap()).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024).await.unwrap();
    (status, String::from_utf8_lossy(&bytes).to_string())
}

async fn egress_call_records_unvalidated_connector_on_the_validate_refusal_arm() {
    let (layer, _guard) = install_capture();
    let st = crate::tests::http_tests::fresh_state_egress_configured();
    const POISON_CONNECTOR: &str = "SENTINEL-NOT-A-REAL-CONNECTOR-9911";
    let app = egress_probe_app(st, POISON_CONNECTOR);

    // Anonymous: refused inside `validate()` (the FIRST gate it checks,
    // `egress.rs`'s `principal.is_anonymous()` branch) — before `req.connector`
    // is ever resolved to a real object, exactly the "no Prepared exists yet"
    // arm the brief cites.
    let (s, b) = egress_probe(app, None).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{b}");

    let calls = layer.spans_named("restact.egress.call");
    assert_eq!(calls.len(), 1, "captured: {:?}", layer.spans());
    assert_eq!(
        calls[0].fields.get("restact.connector").map(String::as_str),
        Some("__unvalidated__"),
        "the validate refusal arm must record the fixed sentinel, never the caller's bytes; \
         got {:?}",
        calls[0].fields
    );
    assert!(
        !layer.all_text().contains(POISON_CONNECTOR),
        "the caller-supplied connector string must never reach captured telemetry: {}",
        layer.all_text()
    );
}

// ═════════════════════════════════════════════════════════════════════════
// 5. `spawn_blocking` carry-over (`invoke.rs`'s `run_wasm_blocking`): the
//    closure must enter `tracing::Span::current()` on the blocking-pool
//    thread, so an event emitted inside it is a CHILD of the span that was
//    current when `run_wasm_blocking` was called — not a root, not a child
//    of whatever span (if any) happens to be ambient on that pooled thread.
// ═════════════════════════════════════════════════════════════════════════

async fn spawn_blocking_carries_the_calling_span_into_the_blocking_closure() {
    let (layer, _guard) = install_capture();
    let limiter = Arc::new(tokio::sync::Semaphore::new(4));

    // Explicit `restact.` target (never the module-path default): this
    // probe span/event is synthetic test scaffolding, not a facade span, so
    // without an explicit target its default (`restactd::tests::spans_tests`)
    // would be REJECTED by `export_filter()` — the same production filter
    // `install_capture()` now runs under (see its own doc comment) — and
    // `outer.id()` below would be `None` (a fully-disabled span has no id),
    // panicking at the `.expect(...)`. This crate's own test harness is not
    // third-party instrumentation, so admitting it under the same prefix
    // `restact.access` uses is honest, not a filter weakening.
    let outer = tracing::info_span!(target: "restact.test_probe", "spans_tests.carry_over_probe");
    let outer_id = outer.id().expect("span id");
    {
        // Held across the `.await` below on purpose — `#[tokio::test]`'s
        // default `current_thread` flavor keeps this whole task on the ONE
        // OS thread `install_capture`'s guard was set on, right up until
        // `run_wasm_blocking` hops to the blocking pool; nothing else on
        // this thread interleaves a span of its own in between.
        let _entered = outer.enter();
        crate::invoke::run_wasm_blocking(&limiter, || {
            // No explicit re-entry here: this pin exists to prove the
            // PRODUCTION closure in `run_wasm_blocking` itself does the
            // entering — if it does not, this event lands with NO parent
            // (spawn_blocking's pooled thread starts with an empty span
            // stack), which is exactly the RED this test wants.
            tracing::info!(
                target: "restact.test_probe",
                marker = "carry_over_probe_event",
                "inside the blocking closure"
            );
        })
        .await
        .expect("blocking task");
    }

    let events = layer.events();
    let probe = events
        .iter()
        .find(|e| e.fields.get("marker").map(String::as_str) == Some("carry_over_probe_event"))
        .unwrap_or_else(|| panic!("probe event was not captured; captured events: {events:?}"));
    assert_eq!(
        probe.parent_span,
        Some(outer_id.into_u64()),
        "the event inside run_wasm_blocking's closure must be parented by the span that was \
         current when run_wasm_blocking was CALLED (the carry-over, `invoke.rs`) — got parent \
         {:?}, expected {:?}",
        probe.parent_span,
        Some(outer_id.into_u64())
    );
}

// ═════════════════════════════════════════════════════════════════════════
// 5b. `export_filter()` (ADR-0100 D4): the
//     export-time target allowlist rejects third-party instrumentation
//     regardless of level, and admits this crate's own facade spans. Paired:
//     a facade span IS captured in the same request a third-party-targeted
//     event is NOT.
// ═════════════════════════════════════════════════════════════════════════

fn export_filter_admits_a_facade_span_and_rejects_a_third_party_target_at_any_level() {
    let (layer, _guard) = install_capture();

    let span = crate::telemetry::facade::auth_span();
    {
        let _entered = span.enter();
        // Stands in for `rmcp` (3.1.4, `service.rs:1535`)'s own
        // `tracing::debug!(%id, ?request, …)` on target `rmcp::service` —
        // exercised at BOTH DEBUG and INFO to prove the rejection is by
        // TARGET, never by level (an operator raising `RESTACT_LOG` to
        // `debug` must never surface a third-party crate's raw arguments to
        // a future exporter).
        tracing::debug!(target: "rmcp::service", probe = "rmcp_probe_debug", "received request");
        tracing::info!(target: "rmcp::service", probe = "rmcp_probe_info", "received request");
    }

    let events = layer.events();
    assert!(
        !events
            .iter()
            .any(|e| e.fields.get("probe").map(String::as_str) == Some("rmcp_probe_debug")),
        "a target=\"rmcp::service\" event at DEBUG must never be captured (export_filter is a \
         target allowlist, not a level floor): {events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|e| e.fields.get("probe").map(String::as_str) == Some("rmcp_probe_info")),
        "a target=\"rmcp::service\" event at INFO must ALSO never be captured — raising level \
         alone must never admit third-party instrumentation: {events:?}"
    );

    let auth_spans = layer.spans_named("restact.auth");
    assert_eq!(
        auth_spans.len(),
        1,
        "a facade span (restact.auth) must be captured in the SAME request a third-party- \
         targeted event is rejected from — captured: {:?}",
        layer.spans()
    );
}

/// ADR-0100 B.6 cluster 1: `registrations.rs`/`events.rs`'s converted
/// diagnostics are targeted `restact.registrations`/`restact.events` —
/// confirms `export_filter()` admits both by the generic `"restact."`-prefix
/// rule (D4), the same rule that already admits `restact.access`/
/// `restact.sse`, with no filter code change needed for this cluster.
fn export_filter_admits_the_cluster_1_registrations_and_events_targets() {
    let (layer, _guard) = install_capture();

    tracing::warn!(
        target: crate::telemetry::facade::TARGET_REGISTRATIONS,
        probe = "registrations_probe",
        "probe"
    );
    tracing::warn!(
        target: crate::telemetry::facade::TARGET_EVENTS,
        probe = "events_probe",
        "probe"
    );

    let events = layer.events();
    assert!(
        events
            .iter()
            .any(|e| e.fields.get("probe").map(String::as_str) == Some("registrations_probe")),
        "an event targeted restact.registrations must be admitted by export_filter's \
         \"restact.\"-prefix rule: {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|e| e.fields.get("probe").map(String::as_str) == Some("events_probe")),
        "an event targeted restact.events must be admitted by export_filter's \
         \"restact.\"-prefix rule: {events:?}"
    );
}

/// Rule 8: the plain "firing failed" line's guest-authored-text target,
/// [`TARGET_GUEST_REGISTRATIONS`](crate::telemetry::facade::TARGET_GUEST_REGISTRATIONS),
/// must be REJECTED by `export_filter()` (it rides the `restact.guest.`
/// prefix, which the D6/D4 never-list excludes wholesale — see
/// `TARGET_GUEST_DOT_PREFIX`), while its host-text sibling,
/// `TARGET_REGISTRATIONS`, is still admitted by the generic `"restact."`
/// prefix rule the same as every other cluster-1/2 target on this page.
fn export_filter_rejects_the_guest_registrations_target_but_admits_its_host_sibling() {
    let (layer, _guard) = install_capture();

    tracing::error!(
        target: crate::telemetry::facade::TARGET_GUEST_REGISTRATIONS,
        probe = "guest_reg_probe",
        "probe"
    );
    tracing::error!(
        target: crate::telemetry::facade::TARGET_REGISTRATIONS,
        probe = "host_reg_probe",
        "probe"
    );

    let events = layer.events();
    let seen = |p: &str| events.iter().any(|e| e.fields.get("probe").map(String::as_str) == Some(p));
    assert!(
        !seen("guest_reg_probe"),
        "restact.guest.registrations carries guest-authored text and must never pass \
         export_filter: {events:?}"
    );
    assert!(
        seen("host_reg_probe"),
        "paired control: restact.registrations must still pass export_filter: {events:?}"
    );
}

/// ADR-0100 B.6 cluster 2: `store.rs`'s converted diagnostics are targeted
/// `restact.store` — confirms `export_filter()` admits it by the generic
/// `"restact."`-prefix rule (D4), same as cluster 1's targets above. (The
/// `pg/`-only sibling target, `restact.store.pg`, is `#[cfg(feature =
/// "postgres")]` — see the test right below this one — and this cluster's
/// FOUR target-coherence exceptions — `pg/coordinator.rs`'s registration-
/// NOTIFY failure (send side) and `pg/events.rs`'s
/// `spawn_registration_listener`'s three lines (receive side), all
/// targeting `restact.registrations` instead of `restact.store.pg` — are
/// already covered by `export_filter_admits_the_cluster_1_registrations_and_events_targets`
/// above, since they share that same target.)
fn export_filter_admits_the_cluster_2_store_target() {
    let (layer, _guard) = install_capture();

    tracing::warn!(
        target: crate::telemetry::facade::TARGET_STORE,
        probe = "store_probe",
        "probe"
    );

    let events = layer.events();
    assert!(
        events.iter().any(|e| e.fields.get("probe").map(String::as_str) == Some("store_probe")),
        "an event targeted restact.store must be admitted by export_filter's \
         \"restact.\"-prefix rule: {events:?}"
    );
}

#[test]
fn export_filter_admits_cluster_rejects_store_cases() {
    crate::tests::test_support::run_cases!(
        export_filter_admits_a_facade_span_and_rejects_a_third_party_target_at_any_level,
        export_filter_admits_the_cluster_1_registrations_and_events_targets,
        export_filter_rejects_the_guest_registrations_target_but_admits_its_host_sibling,
        export_filter_admits_the_cluster_2_store_target,
    );
}

/// ADR-0100 B.6 cluster 2: the `pg/` backend's converted diagnostics are
/// targeted `restact.store.pg` — same reasoning as
/// `export_filter_admits_the_cluster_2_store_target` immediately above.
/// `#[cfg(feature = "postgres")]`: `TARGET_STORE_PG` is only defined (and
/// this cluster's `pg/` call sites only compiled) under that feature, same
/// as the `LOG_PG_*` group it sits beside in the facade.
#[cfg(feature = "postgres")]
#[test]
fn export_filter_admits_the_cluster_2_store_pg_target() {
    let (layer, _guard) = install_capture();

    tracing::warn!(
        target: crate::telemetry::facade::TARGET_STORE_PG,
        probe = "store_pg_probe",
        "probe"
    );

    let events = layer.events();
    assert!(
        events.iter().any(|e| e.fields.get("probe").map(String::as_str) == Some("store_pg_probe")),
        "an event targeted restact.store.pg must be admitted by export_filter's \
         \"restact.\"-prefix rule: {events:?}"
    );
}

/// D6 requires the (not-yet-shipped) guest-log
/// target to be excluded from `export_filter` STRUCTURALLY, by name — never
/// merely by the `"restact."`-prefix rule, which admits any future
/// `restact.`-targeted event by default, including one a not-yet-written
/// guest-log integration might mint. The guest log is still a plain
/// `eprintln!` today (no such event exists to drive this for real), so this
/// synthesizes the future shape (the reserved target name D6 reserves for
/// it) to pin the exclusion ahead of stage C ever minting it.
fn export_filter_rejects_the_reserved_guest_log_target_even_though_it_is_restact_prefixed() {
    let (layer, _guard) = install_capture();

    let span = crate::telemetry::facade::auth_span();
    {
        let _entered = span.enter();
        tracing::info!(
            target: "restact.guest",
            probe = "guest_log_probe",
            "guest wrote to its own log"
        );
    }

    let events = layer.events();
    assert!(
        !events.iter().any(|e| e.fields.get("probe").map(String::as_str) == Some("guest_log_probe")),
        "an event targeted \"restact.guest\" (D6's reserved guest-log target) must be \
         excluded from export_filter by NAME, never admitted merely because it is \
         \"restact.\"-prefixed; captured: {events:?}"
    );
}

/// The by-name exclusion above matches the EXACT
/// target only, so a future SUB-target under the guest-log namespace (e.g.
/// D5's own metric is named `restact.guest.log.dropped` — a stage-C target
/// called `restact.guest.log` is a plausible next choice) would fall
/// through to the generic `"restact."`-prefix rule and be exported. Fixed:
/// `export_filter` also excludes anything under a `restact.guest.`/
/// `restact.guest_` prefix.
fn export_filter_rejects_a_guest_log_sub_target_under_either_prefix_form() {
    // `tracing`'s `target:` must be a string literal (it feeds a static
    // callsite), so the two forms get their own literal blocks rather than
    // a loop over a runtime `&str`.
    {
        let (layer, _guard) = install_capture();
        let span = crate::telemetry::facade::auth_span();
        {
            let _entered = span.enter();
            tracing::info!(
                target: "restact.guest.log",
                probe = "guest_log_sub_target_probe",
                "sub-target (dot form)"
            );
            // Positive control: a SIBLING `restact.`-targeted event, not
            // under the guest-log sub-target, must still be captured — so
            // the negative assertion below is proof the sub-target was
            // specifically excluded, never an artifact of nothing at all
            // getting through `export_filter` in this test.
            tracing::info!(
                target: "restact.spans_tests_positive_control",
                probe = "sibling_control_probe",
                "an ordinary restact.-prefixed sibling event"
            );
        }
        let events = layer.events();
        assert!(
            events
                .iter()
                .any(|e| e.fields.get("probe").map(String::as_str) == Some("sibling_control_probe")),
            "positive control: a sibling restact.-targeted event must be captured, or this \
             test's negative assertion below would be vacuous; captured: {events:?}"
        );
        assert!(
            !events
                .iter()
                .any(|e| e.fields.get("probe").map(String::as_str) == Some("guest_log_sub_target_probe")),
            "an event targeted \"restact.guest.log\" (a guest-log SUB-target) must be \
             excluded from export_filter, never admitted merely because it is \
             \"restact.\"-prefixed and not an EXACT match for the reserved guest-log target; \
             captured: {events:?}"
        );
    }
    {
        let (layer, _guard) = install_capture();
        let span = crate::telemetry::facade::auth_span();
        {
            let _entered = span.enter();
            tracing::info!(
                target: "restact.guest_log",
                probe = "guest_log_sub_target_probe",
                "sub-target (underscore form)"
            );
            // Positive control — see the dot-form block above.
            tracing::info!(
                target: "restact.spans_tests_positive_control",
                probe = "sibling_control_probe",
                "an ordinary restact.-prefixed sibling event"
            );
        }
        let events = layer.events();
        assert!(
            events
                .iter()
                .any(|e| e.fields.get("probe").map(String::as_str) == Some("sibling_control_probe")),
            "positive control: a sibling restact.-targeted event must be captured, or this \
             test's negative assertion below would be vacuous; captured: {events:?}"
        );
        assert!(
            !events
                .iter()
                .any(|e| e.fields.get("probe").map(String::as_str) == Some("guest_log_sub_target_probe")),
            "an event targeted \"restact.guest_log\" (a guest-log SUB-target) must be \
             excluded from export_filter, never admitted merely because it is \
             \"restact.\"-prefixed and not an EXACT match for the reserved guest-log target; \
             captured: {events:?}"
        );
    }
}

// ═════════════════════════════════════════════════════════════════════════
// 6. Structural pin: no `"restact."` string literal exists anywhere under
//    `host/src/` OUTSIDE the facade file.
// ═════════════════════════════════════════════════════════════════════════

/// The facade's path, per the brief's first-named option
/// (`host/src/telemetry/facade.rs`). If the implementer instead chooses the
/// brief's OTHER option — a `facade` section inside `telemetry.rs` itself,
/// with no separate file — this constant (and this test) must move in the
/// SAME change; see this task's report for the flag on this ambiguity.
const FACADE_PATH: &str = "src/telemetry/facade.rs";

fn no_restact_dotted_literal_exists_outside_the_facade_file() {
    let host_src = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
    let facade_abs = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(FACADE_PATH);

    assert!(
        facade_abs.exists(),
        "the facade file must exist at {FACADE_PATH} — it is the ONE place a \
         \"restact.\"-prefixed attribute key is ever minted (ADR-0100 D4/D1); it does not exist \
         yet, which is why this pin is RED"
    );

    let mut offenders = Vec::new();
    for entry in walk_rs_files(&host_src) {
        if entry == facade_abs {
            continue;
        }
        // The test_capture harness and this file itself legitimately name
        // span/field strings in DOC COMMENTS and assertion messages while
        // exercising the facade's output — exclude the test-only files from
        // this structural pin (it polices PRODUCTION code, not the tests
        // that assert against it).
        if entry.ends_with("spans_tests.rs") || entry.to_string_lossy().contains("test_capture") {
            continue;
        }
        let text = std::fs::read_to_string(&entry).unwrap_or_default();
        let lines: Vec<&str> = text.lines().collect();
        // `true` while inside a column-0 `#[cfg(test)]` + `mod … {` block;
        // production code is never skipped.
        let mut in_test_mod = false;
        for (lineno, line) in lines.iter().enumerate() {
            // Inline `#[cfg(test)] mod … {` blocks, like the excluded test
            // files, assert against the facade's OUTPUT (e.g.
            // `process_exec.rs`'s worker-exit tests) and are skipped —
            // production code before AND after such a block (`server/dispatch.rs` has
            // `handle_v1` above one) stays policed. The block is recognised
            // ONLY at column 0 (attribute, `mod` line, and the closing `}`
            // alone on its line), the shape rustfmt gives a top-level item;
            // braces are deliberately NOT counted, because a `"{"` string
            // literal inside the module would otherwise extend the skip to
            // end-of-file (review B.5a B2, mutation-verified). A file
            // declaration (`mod x;`) names a sibling this walk visits on its
            // own, and an indented `#[cfg(test)]` on a helper is not a block.
            if in_test_mod {
                if line.starts_with('}') {
                    in_test_mod = false;
                }
                continue;
            }
            let next_is_inline_mod = lines
                .get(lineno + 1)
                .is_some_and(|n| n.starts_with("mod ") && n.trim_end().ends_with('{'));
            if *line == "#[cfg(test)]" && next_is_inline_mod {
                in_test_mod = true;
                continue;
            }
            // A crude but sufficient literal-string scan: a `"restact.`
            // substring inside a `.rs` file that is not the facade.
            if line.contains("\"restact.") {
                offenders.push(format!("{}:{}: {}", entry.display(), lineno + 1, line.trim()));
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "a \"restact.\"-prefixed literal was minted OUTSIDE the facade ({FACADE_PATH}):\n{}",
        offenders.join("\n")
    );
}

/// A source-shape pin, alongside the literal scan
/// above, for the "by construction" claim — `authenticate_in_span`'s own
/// doc comment used to say a new call site gets a `restact.auth` span "by
/// construction", which was false (`crate::authenticate_request` is still
/// callable directly, and MCP does exactly that). This is what actually
/// makes that claim true going forward: the allowlist below is the CLOSED
/// set of enclosing functions a direct `authenticate_request(` call may
/// appear in TODAY — the helper's own body, the six named ad-hoc wrappers
/// that predate the helper and mint their own `restact.auth` span by hand
/// (`list_objects_handler_inner`, `handle_v1_inner`, `upload_module`,
/// `list_operations_inner`, `get_operation_inner`, `cancel_operation_inner`).
/// The MCP facet authenticates through the helper like every other surface
/// (ADR-0188 D8), so it has no entry. A FUTURE authenticating call site belongs in `authenticate_in_span`;
/// widening this allowlist instead of using it is the signal that it did
/// not.
fn no_authenticate_request_call_outside_the_helper_and_the_ad_hoc_wrappers() {
    let host_src = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
    const ALLOWED_FNS: &[&str] = &[
        "authenticate_in_span", // the helper's own body
        "list_objects_handler_inner",
        "handle_v1_inner",
        "upload_module",
        "list_operations_inner",
        "get_operation_inner",
        "cancel_operation_inner",
    ];

    let mut offenders = Vec::new();
    for entry in walk_rs_files(&host_src) {
        if entry.ends_with("spans_tests.rs") || entry.to_string_lossy().contains("test_capture") {
            continue;
        }
        let text = std::fs::read_to_string(&entry).unwrap_or_default();
        let mut current_fn: Option<String> = None;
        for (lineno, line) in text.lines().enumerate() {
            if let Some(name) = fn_name_from_signature(line) {
                current_fn = Some(name);
            }
            let is_definition = line.contains("fn authenticate_request(");
            if line.contains("authenticate_request(") && !is_definition {
                let allowed = current_fn.as_deref().is_some_and(|f| ALLOWED_FNS.contains(&f));
                if !allowed {
                    offenders.push(format!(
                        "{}:{}: {} (enclosing fn: {:?})",
                        entry.display(),
                        lineno + 1,
                        line.trim(),
                        current_fn
                    ));
                }
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "a call to authenticate_request() was found outside authenticate_in_span, the \
         named ad-hoc wrappers — a new authenticating call site \
         belongs in authenticate_in_span instead:\n{}",
        offenders.join("\n")
    );
}

#[test]
fn export_filter_rejects_guest_dotted_request_cases() {
    crate::tests::test_support::run_cases!(
        export_filter_rejects_the_reserved_guest_log_target_even_though_it_is_restact_prefixed,
        export_filter_rejects_a_guest_log_sub_target_under_either_prefix_form,
        no_restact_dotted_literal_exists_outside_the_facade_file,
        no_authenticate_request_call_outside_the_helper_and_the_ad_hoc_wrappers,
    );
}

/// Parses a Rust function signature LINE down to its bare name, tolerating
/// any combination of a visibility clause (`pub`, `pub(crate)`,
/// `pub(super)`, `pub(in some::path)`) and the qualifier keywords `const`,
/// `async`, `unsafe` (in any order/subset) before `fn`. Shared by the
/// structural pin above and its own selftest below, so the two can never
/// silently drift.
fn fn_name_from_signature(line: &str) -> Option<String> {
    let mut s = line.trim_start();
    // `strip_prefix("pub")` alone would also match an identifier merely
    // STARTING with those letters (e.g. a hypothetical `pubsub_fn`) — check
    // for the `pub(` / `pub ` word-boundary forms explicitly instead.
    if let Some(after_paren) = s.strip_prefix("pub(") {
        let close = after_paren.find(')')?;
        s = after_paren[close + 1..].trim_start();
    } else if let Some(rest) = s.strip_prefix("pub ") {
        s = rest.trim_start();
    }
    loop {
        if let Some(rest) = s.strip_prefix("const ") {
            s = rest.trim_start();
            continue;
        }
        if let Some(rest) = s.strip_prefix("async ") {
            s = rest.trim_start();
            continue;
        }
        if let Some(rest) = s.strip_prefix("unsafe ") {
            s = rest.trim_start();
            continue;
        }
        break;
    }
    let after_fn = s.strip_prefix("fn ")?;
    let name_end = after_fn.find(|c: char| c == '(' || c.is_whitespace())?;
    Some(after_fn[..name_end].to_string())
}

/// A selftest for [`fn_name_from_signature`] over every visibility/qualifier
/// shape a real function signature in this crate uses — an allowed
/// predecessor hiding behind an unrecognized shape would silently attribute
/// a direct `authenticate_request(` call to the WRONG enclosing function in
/// the structural pin above (or to none at all), defeating it.
fn fn_name_from_signature_recognizes_every_visibility_and_qualifier_shape() {
    let cases: &[(&str, &str)] = &[
        ("fn plain_fn(a: u32) {", "plain_fn"),
        ("pub fn pub_fn() {", "pub_fn"),
        ("pub(crate) fn crate_fn() {", "crate_fn"),
        ("pub(super) fn super_fn() {", "super_fn"),
        ("pub(in crate::foo) fn in_path_fn() {", "in_path_fn"),
        ("const fn const_fn() -> u32 {", "const_fn"),
        ("async fn async_fn() {", "async_fn"),
        ("unsafe fn unsafe_fn() {", "unsafe_fn"),
        ("pub(crate) async fn crate_async_fn() {", "crate_async_fn"),
        ("pub(crate) const unsafe fn combo_fn() {", "combo_fn"),
    ];
    for (line, expected) in cases {
        assert_eq!(
            fn_name_from_signature(line).as_deref(),
            Some(*expected),
            "line {line:?} must parse to function name {expected:?}"
        );
    }
}

/// The structural pin's skip-detection above must reset `in_test_mod` on
/// ANY column-0 line starting with `}` (`"} // mod …"` included, a common,
/// unformatted shape; `.github/workflows/ci.yml:16` says this codebase is
/// intentionally NOT rustfmt'd), not only a line EQUAL to `"}"` — resetting
/// on an exact match only would leave every line after such a commented
/// close silently skipped through EOF, so a `"restact."` literal minted in
/// PRODUCTION code right after one would go undetected. This drives the
/// walker's OWN algorithm (byte-for-byte copied from the test above — it
/// has no standalone callable form today) over an in-memory fixture
/// reproducing exactly that shape, and asserts the offender IS found.
fn structural_pin_detects_a_restact_literal_after_a_commented_mod_close() {
    let fixture = concat!(
        "#[cfg(test)]\n",
        "mod inner_probe {\n",
        "    fn noop() {}\n",
        "} // mod inner_probe\n",
        "\n",
        "fn sse_subscribe() {\n",
        "    tracing::info!(target: \"restact.sse\", \"sse subscribe\");\n",
        "}\n",
    );

    // Byte-for-byte copy of the closing-line check under test
    // (`no_restact_dotted_literal_exists_outside_the_facade_file` above).
    let lines: Vec<&str> = fixture.lines().collect();
    let mut in_test_mod = false;
    let mut offenders = Vec::new();
    for (lineno, line) in lines.iter().enumerate() {
        if in_test_mod {
            if line.starts_with('}') {
                in_test_mod = false;
            }
            continue;
        }
        let next_is_inline_mod = lines
            .get(lineno + 1)
            .is_some_and(|n| n.starts_with("mod ") && n.trim_end().ends_with('{'));
        if *line == "#[cfg(test)]" && next_is_inline_mod {
            in_test_mod = true;
            continue;
        }
        if line.contains("\"restact.") {
            offenders.push(format!("{}: {}", lineno + 1, line.trim()));
        }
    }

    assert!(
        !offenders.is_empty(),
        "the structural pin's skip must end at ANY column-0 line starting with '}}' \
         (\"}} // mod …\" included), not only an EXACT \"}}\" match — a \"restact.\" literal minted \
         in PRODUCTION code immediately after such a commented module close must be caught; the \
         walker's current exact-match skip silently swallowed it instead. offenders={offenders:?}"
    );
}

fn walk_rs_files(dir: &std::path::Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return out,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(walk_rs_files(&path));
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
    out
}

// ═════════════════════════════════════════════════════════════════════════
// 7. The exfiltration battery (D4 "What a test pins" / the program-wide
//    "Testing" acceptance criterion 1): sentinel bearer / body / verb result
//    / guest-log line / concrete object path, each searched for in plain,
//    base64, percent-encoded, per-JWT-segment and prefix forms across EVERY
//    captured span field and event — each absence PAIRED with a presence
//    assertion over the SAME capture.
// ═════════════════════════════════════════════════════════════════════════

fn percent_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Assert `sentinel` appears in NONE of plain / base64 (standard + URL-safe)
/// / percent-encoded / an 8-byte prefix form, anywhere in `haystack`.
fn assert_sentinel_absent_every_form(haystack: &str, sentinel: &str, what: &str) {
    use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
    use base64::Engine;
    let forms: [(&str, String); 4] = [
        ("plain", sentinel.to_string()),
        ("base64-standard", STANDARD.encode(sentinel)),
        ("base64-urlsafe", URL_SAFE_NO_PAD.encode(sentinel)),
        ("percent-encoded", percent_encode(sentinel)),
    ];
    for (form, needle) in &forms {
        assert!(
            !haystack.contains(needle.as_str()),
            "exfiltration battery: sentinel {what:?} leaked in {form} form ({needle:?}) into \
             captured telemetry: {haystack}"
        );
    }
    if sentinel.len() >= 8 {
        let prefix = &sentinel[..8];
        assert!(
            !haystack.contains(prefix),
            "exfiltration battery: sentinel {what:?}'s 8-byte PREFIX ({prefix:?}) leaked into \
             captured telemetry: {haystack}"
        );
    }
}

/// Per-JWT-segment form: none of a bearer token's three dot-separated
/// base64url segments (header / payload / signature) may appear intact.
fn assert_jwt_segments_absent(haystack: &str, jwt: &str, what: &str) {
    for (i, seg) in jwt.split('.').enumerate() {
        if seg.len() < 8 {
            continue;
        }
        assert!(
            !haystack.contains(seg),
            "exfiltration battery: sentinel {what:?}'s JWT segment {i} leaked into captured \
             telemetry: {haystack}"
        );
    }
}

async fn battery_bearer_token_never_leaks_into_any_captured_field() {
    require_js_runner!();
    let (layer, _guard) = install_capture();
    let st = js_auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    deploy_js_as(&st, "verb=spans:battery1", &alice, "function invoke(i){ return i; }").await;
    let (s, _) = post_as(&st, "/v1/spans:battery1", &alice, "x").await;
    assert_eq!(s, StatusCode::OK);

    let haystack = layer.all_text();
    assert_sentinel_absent_every_form(&haystack, &alice, "bearer token");
    assert_jwt_segments_absent(&haystack, &alice, "bearer token");
    // Paired presence: the subject the bearer authenticated AS is legitimately
    // there (D4's `enduser.id` exception) — the token ITSELF is what must
    // never appear, not the identity it proved.
    assert!(haystack.contains("alice"), "expected enduser.id=alice present: {haystack}");
}

async fn battery_request_body_and_verb_result_never_leak() {
    require_js_runner!();
    let (layer, _guard) = install_capture();
    let st = js_state();
    deploy_js(
        &st,
        "verb=spans:battery2",
        r#"function invoke(i){ return "RESULT-SENTINEL-UNRELATED-TO-INPUT-7788"; }"#,
    )
    .await;
    let (s, b) = post(&st, "/v1/spans:battery2", "BODY-SENTINEL-REQUEST-INPUT-3344").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert!(b.contains("RESULT-SENTINEL"), "the caller's own response still carries it: {b}");

    let haystack = layer.all_text();
    assert_sentinel_absent_every_form(&haystack, "BODY-SENTINEL-REQUEST-INPUT-3344", "request body");
    assert_sentinel_absent_every_form(&haystack, "RESULT-SENTINEL-UNRELATED-TO-INPUT-7788", "verb result");
    // Paired presence: the outcome IS recorded.
    let invokes = layer.spans_named("restact.invoke");
    assert_eq!(invokes.len(), 1, "paired presence: expected one restact.invoke span; captured: {:?}", layer.spans());
    assert_eq!(invokes[0].fields.get("restact.invoke.outcome").map(String::as_str), Some("ok"));
}

async fn battery_guest_error_message_never_leaks() {
    require_js_runner!();
    let (layer, _guard) = install_capture();
    let st = js_state();
    deploy_js(
        &st,
        "verb=spans:battery3",
        r#"function invoke(i){ throw new Error("GUEST-ERROR-MESSAGE-SENTINEL-5566"); }"#,
    )
    .await;
    let (_, _) = post(&st, "/v1/spans:battery3", "x").await;

    let haystack = layer.all_text();
    assert_sentinel_absent_every_form(&haystack, "GUEST-ERROR-MESSAGE-SENTINEL-5566", "guest error message");
    let invokes = layer.spans_named("restact.invoke");
    assert_eq!(invokes.len(), 1, "paired presence: expected one restact.invoke span; captured: {:?}", layer.spans());
    assert_eq!(
        invokes[0].fields.get("restact.invoke.outcome").map(String::as_str),
        Some("verb-error"),
        "paired presence: the closed enum value IS there"
    );
}

#[test]
fn egress_call_records_carries_token_body_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        egress_call_records_unvalidated_connector_on_the_validate_refusal_arm,
        spawn_blocking_carries_the_calling_span_into_the_blocking_closure,
        battery_bearer_token_never_leaks_into_any_captured_field,
        battery_request_body_and_verb_result_never_leak,
        battery_guest_error_message_never_leaks,
    );
}

async fn battery_guest_log_line_never_leaks() {
    require_js_runner!();
    let (layer, _guard) = install_capture();
    let st = js_state();
    deploy_js(
        &st,
        "verb=spans:battery4",
        r#"function invoke(i){ log("GUEST-LOG-LINE-SENTINEL-2233"); return "ok"; }"#,
    )
    .await;
    let (s, b) = post(&st, "/v1/spans:battery4", "x").await;
    assert_eq!(s, StatusCode::OK, "{b}");

    let haystack = layer.all_text();
    assert_sentinel_absent_every_form(&haystack, "GUEST-LOG-LINE-SENTINEL-2233", "guest log line");
    let invokes = layer.spans_named("restact.invoke");
    assert_eq!(invokes.len(), 1, "paired presence: expected one restact.invoke span; captured: {:?}", layer.spans());
    assert_eq!(invokes[0].fields.get("restact.invoke.outcome").map(String::as_str), Some("ok"));
}

async fn battery_concrete_object_path_never_leaks() {
    require_js_runner!();
    let (layer, _guard) = install_capture();
    let st = js_state();
    deploy_js(
        &st,
        "verb=battery/{id}:x&kind=function",
        "function invoke(i){ return i; }",
    )
    .await;
    let (s, _) = get(&st, "/v1/battery/OBJECT-PATH-SENTINEL-8899:x?input=hi").await;
    assert_eq!(s, StatusCode::OK);

    let haystack = layer.all_text();
    assert_sentinel_absent_every_form(&haystack, "OBJECT-PATH-SENTINEL-8899", "concrete object path");
    let invokes = layer.spans_named("restact.invoke");
    assert_eq!(invokes.len(), 1, "paired presence: expected one restact.invoke span; captured: {:?}", layer.spans());
    assert_eq!(
        invokes[0].fields.get("restact.verb.route").map(String::as_str),
        Some("battery/{id}:x"),
        "paired presence: the PATTERN is there"
    );
}

async fn battery_secret_value_never_leaks_through_a_real_backend_splice() {
    const PLANTED: &str = "SECRET-VALUE-SENTINEL-sk-1122334455";
    let (layer, _guard) = install_capture();

    // Removed on drop.
    let tmp = crate::secrets::test_dirs::private_tempdir();
    let file = tmp.path().join("secrets.json");
    let backend = crate::secrets::FileSecretsBackend::open(&file).expect("open backend");
    crate::secrets::SecretsBackend::put(&backend, "ws/1/secrets/key", PLANTED.as_bytes())
        .expect("plant the secret");

    let store = Arc::new(MemStore::new());
    let owner_only = r#"{"read":["owner"],"write":["owner"],"delete":["owner"]}"#;
    let connector: crate::store::Attrs = [
        ("$owner", "alice"),
        ("$policy", owner_only),
        ("destination", r#"{"host":"localhost","port":"9","tls":"required"}"#),
        ("secretRefs", r#"["ws/1/secrets/key"]"#),
        ("splice", r#"{"headers":{"authorization":"Bearer ${secret:ws/1/secrets/key}"}}"#),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .map(|(k, v)| (k, serde_json::Value::from(v))).collect();
    let reference: crate::store::Attrs = [
        ("$owner", "alice"),
        ("$policy", owner_only),
        ("version", "1"),
        ("connectors", r#"["ws/1/connectors/api"]"#),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .map(|(k, v)| (k, serde_json::Value::from(v))).collect();
    crate::store::Store::put_attrs(store.as_ref(), "ws/1/connectors/api", &connector).unwrap();
    crate::store::Store::put_attrs(store.as_ref(), "ws/1/secrets/key", &reference).unwrap();
    let exec = WasmtimeExecutor::new(store).expect("exec");
    let st = crate::tests::http_tests::mk_state(
        Arc::new(exec),
        Some(TEST_SECRET.to_vec()),
        Default::default(),
    );
    let cfg = match crate::egress::decide_egress_boot(
        Some("localhost:9"),
        Some("ws/{ws}/connectors"),
        true,
        true,
        Default::default(),
    ) {
        crate::egress::EgressBoot::On { config, .. } => config,
        other => panic!("expected the feature to configure, got {other:?}"),
    };
    let st = crate::tests::http_tests::with_egress(st, cfg);
    let st = crate::tests::http_tests::with_secrets(st, "ws/{ws}/secrets/{name}", Arc::new(backend));

    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let app = egress_probe_app(st, "ws/1/connectors/api");
    let (s, b) = egress_probe(app, Some(&alice)).await;
    // The splice ran and the call then hit loopback:9 with nothing listening
    // (D5.5's acknowledged fixture) — a BAD_GATEWAY, never the planted value.
    assert_eq!(s, StatusCode::BAD_GATEWAY, "{b}");
    assert!(!b.contains(PLANTED), "the caller-visible response must never carry it: {b}");

    let haystack = layer.all_text();
    assert_sentinel_absent_every_form(&haystack, PLANTED, "$secret value");
    let calls = layer.spans_named("restact.egress.call");
    assert_eq!(calls.len(), 1, "captured: {:?}", layer.spans());
    assert!(
        calls[0].fields.contains_key("restact.egress.outcome"),
        "paired presence: the outcome IS there; got {:?}",
        calls[0].fields
    );
}

// ═════════════════════════════════════════════════════════════════════════
// Tests for policy / store / management / schedule / mcp spans, the
// turn_id header, and SSE-subscribe-is-an-event.
// ═════════════════════════════════════════════════════════════════════════

// ── extra request plumbing (PUT-as-bearer, plain PUT, DELETE, rollback) ────

async fn put_as(state: &Arc<AppState>, uri: &str, token: &str, body: &str) -> (StatusCode, String) {
    let req = Request::builder()
        .method("PUT")
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    send(state, req).await
}

/// A binary (non-JSON `Content-Type`) PUT — the data
/// plane routes this to `object_put_blob`, never the JSON attrs path.
async fn put_blob_as(
    state: &Arc<AppState>,
    uri: &str,
    token: &str,
    content_type: &str,
    bytes: Vec<u8>,
) -> (StatusCode, String) {
    let req = Request::builder()
        .method("PUT")
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, content_type)
        .body(Body::from(bytes))
        .unwrap();
    send(state, req).await
}

async fn put_plain(state: &Arc<AppState>, uri: &str, body: &str) -> (StatusCode, String) {
    let req = Request::builder()
        .method("PUT")
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    send(state, req).await
}

async fn put_if_match(state: &Arc<AppState>, uri: &str, if_match: &str, body: &str) -> (StatusCode, String) {
    let req = Request::builder()
        .method("PUT")
        .uri(uri)
        .header(header::IF_MATCH, if_match)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    send(state, req).await
}

async fn delete(state: &Arc<AppState>, uri: &str) -> StatusCode {
    let req = Request::builder().method("DELETE").uri(uri).body(Body::empty()).unwrap();
    send(state, req).await.0
}

/// An AUTHENTICATED DELETE — `delete` above is
/// always anonymous, which can't drive a non-owner-denied delete.
async fn delete_as(state: &Arc<AppState>, uri: &str, token: &str) -> StatusCode {
    let req = Request::builder()
        .method("DELETE")
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    send(state, req).await.0
}

/// `PUT :verb/rollback`-equivalent helper (trimmed copy of `http_tests.rs`'s
/// `rollback_as`): POST a JSON echo body as a bearer principal.
async fn rollback_as(
    state: &Arc<AppState>,
    uri: &str,
    token: &str,
    sha256: &str,
    source_sha256: Option<&str>,
    source_media_type: Option<&str>,
) -> (StatusCode, String) {
    let mut body = serde_json::json!({ "sha256": sha256 });
    if let Some(s) = source_sha256 {
        body["sourceSha256"] = serde_json::Value::String(s.to_string());
    }
    if let Some(m) = source_media_type {
        body["sourceMediaType"] = serde_json::Value::String(m.to_string());
    }
    post_as(state, uri, token, &body.to_string()).await
}

/// A fresh JS-capable state backed by a REAL `FsStore` — D4's
/// `restact.store.backend` allowlist names `fs`/`pg` only (no `mem` token),
/// so the store-op pins specifically need a filesystem-backed state, unlike
/// every other test in this file (which uses `MemStore` and never asserts on
/// `restact.store.backend`'s value). ADR silence flagged in this task's report.
fn js_fs_state() -> (Arc<AppState>, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Arc::new(crate::store::FsStore::open(dir.path()).expect("open fs store"));
    let exec = WasmtimeExecutor::new(store).expect("build executor");
    let st = crate::tests::http_tests::mk_state(Arc::new(exec), None, Default::default());
    crate::bootstrap::bootstrap_js_runner(&st, js_runner_path().to_str().unwrap());
    (st, dir)
}

// ═════════════════════════════════════════════════════════════════════════
// 8. `restact.policy` — one span per authorizing decision at the data-plane
//    AND verb arms: `restact.policy.decision` = allow|deny; on deny only,
//    `restact.policy.reason` ∈ {object-binding, policy, sub-token-scope}.
// ═════════════════════════════════════════════════════════════════════════

async fn policy_span_records_allow_when_the_owner_reads_its_own_governed_object() {
    let (layer, _guard) = install_capture();
    let st = js_auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    assert_eq!(
        put_as(
            &st,
            "/v1/spans/policyOwn",
            &alice,
            r#"{"k":"v","$policy":{"read":["owner"],"write":["owner"],"delete":["owner"]}}"#
        )
        .await
        .0,
        StatusCode::CREATED
    );

    let (s, b) = get_as(&st, "/v1/spans/policyOwn", &alice).await;
    assert_eq!(s, StatusCode::OK, "{b}");

    let policies = layer.spans_named("restact.policy");
    assert!(!policies.is_empty(), "expected at least one restact.policy span; captured: {:?}", layer.spans());
    let last = policies.last().unwrap();
    assert_eq!(
        last.fields.get("restact.policy.decision").map(String::as_str),
        Some("allow"),
        "got {:?}",
        last.fields
    );
    assert!(
        !last.fields.contains_key("restact.policy.reason"),
        "allow carries no reason (brief ruling); got {:?}",
        last.fields
    );
    assert_eq!(
        layer.parent_name(last).as_deref(),
        Some("restact.auth"),
        "restact.policy must be a child of restact.auth (D4 tree); parent was {:?}",
        layer.parent_name(last)
    );
}

async fn policy_span_records_deny_reason_policy_for_a_non_owner_read_of_an_owner_only_object() {
    let (layer, _guard) = install_capture();
    let st = js_auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    assert_eq!(
        put_as(
            &st,
            "/v1/spans/policyDeny",
            &alice,
            r#"{"k":"v","$policy":{"read":["owner"],"write":["owner"],"delete":["owner"]}}"#
        )
        .await
        .0,
        StatusCode::CREATED
    );

    // No-oracle read refusal (this codebase's standing convention for an
    // unreadable object): 404, not 403 — the deny REASON is what this pin
    // cares about, independent of the caller-visible status.
    let (s, b) = get_as(&st, "/v1/spans/policyDeny", &bob).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{b}");

    let policies = layer.spans_named("restact.policy");
    assert!(!policies.is_empty(), "captured: {:?}", layer.spans());
    let last = policies.last().unwrap();
    assert_eq!(
        last.fields.get("restact.policy.decision").map(String::as_str),
        Some("deny"),
        "got {:?}",
        last.fields
    );
    assert_eq!(
        last.fields.get("restact.policy.reason").map(String::as_str),
        Some("policy"),
        "got {:?}",
        last.fields
    );
}

#[test]
fn battery_guest_line_object_value_records_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        battery_guest_log_line_never_leaks,
        battery_concrete_object_path_never_leaks,
        battery_secret_value_never_leaks_through_a_real_backend_splice,
        policy_span_records_allow_when_the_owner_reads_its_own_governed_object,
        policy_span_records_deny_reason_policy_for_a_non_owner_read_of_an_owner_only_object,
    );
}

async fn policy_span_records_deny_reason_sub_token_scope_for_an_out_of_scope_read() {
    let (layer, _guard) = install_capture();
    let st = js_auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    assert_eq!(put_as(&st, "/v1/spans/subIn", &alice, r#"{"k":"v"}"#).await.0, StatusCode::CREATED);
    assert_eq!(put_as(&st, "/v1/spans/subOut", &alice, r#"{"k":"v"}"#).await.0, StatusCode::CREATED);

    let (s, b) = post_as(
        &st,
        "/v1/tokens/sub",
        &alice,
        &serde_json::json!({ "prefix": "spans/subIn" }).to_string(),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let minted: serde_json::Value = serde_json::from_str(&b).unwrap();
    let sub_token = minted["token"].as_str().unwrap();

    let (s, b) = get_as(&st, "/v1/spans/subOut", sub_token).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{b}");

    let policies = layer.spans_named("restact.policy");
    assert!(!policies.is_empty(), "captured: {:?}", layer.spans());
    let last = policies.last().unwrap();
    assert_eq!(
        last.fields.get("restact.policy.decision").map(String::as_str),
        Some("deny"),
        "got {:?}",
        last.fields
    );
    assert_eq!(
        last.fields.get("restact.policy.reason").map(String::as_str),
        Some("sub-token-scope"),
        "got {:?}",
        last.fields
    );
}

/// The mint's own attenuation check (`sub_tokens.rs`, "can the CALLER itself
/// read `prefix`, against LIVE policy") runs `Executor::object_directly_readable_checked` off the
/// reactor via a bare `spawn_blocking` — if that hop carries neither the
/// span nor the dispatch, the `restact.policy` span `object_read_allowed_checked`
/// mints for that read never reaches this request's tree at all: it
/// resolves the AMBIENT dispatcher on the blocking pool's own OS thread,
/// which a thread-local-only subscriber (this test's `install_capture()`)
/// never sees — and under a global (production) subscriber it becomes a
/// second, orphaned ROOT (`parent: None`) instead of nesting anywhere under
/// this request's `http.server`.
///
/// The mint authenticates through `authenticate_in_span`, which instruments
/// only the authentication call itself (unlike `handle_v1`/
/// `list_objects_handler`, which hold their own `restact.auth` span open
/// around their WHOLE dispatch) — so by the time this attenuation check
/// runs, the span that is actually ambient again is this request's
/// `http.server`, not `restact.auth`. The pin below asserts against that
/// real ambient parent rather than asserting `restact.auth`, which this
/// call site's existing (pre-B.5, ADR-0092) span scope does not produce;
/// widening that scope to make `restact.auth` the parent here too is a
/// separate, larger change than carrying a `spawn_blocking` hop.
async fn sub_token_mint_attenuation_read_gate_is_not_an_orphan_root() {
    let (layer, _guard) = install_capture();
    let st = js_auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    assert_eq!(put_as(&st, "/v1/spans/subReadGate", &alice, r#"{"k":"v"}"#).await.0, StatusCode::CREATED);

    let (s, b) = post_as(
        &st,
        "/v1/tokens/sub",
        &alice,
        &serde_json::json!({ "prefix": "spans/subReadGate" }).to_string(),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{b}");

    // Two http.server spans are captured: one from the setup PUT above, one
    // from the mint itself — the mint's is the LAST one, and it is the one
    // the mint's own restact.policy span must nest under.
    let servers = layer.spans_named("http.server");
    let mint_server = servers.last().expect("no http.server span captured at all");
    let policies = layer.spans_named("restact.policy");
    assert!(
        !policies.is_empty(),
        "the mint's attenuation read gate must record a restact.policy span, carried across the \
         spawn_blocking hop; captured: {:?}",
        layer.spans()
    );
    assert_eq!(
        policies.last().unwrap().parent,
        Some(mint_server.id),
        "an uncarried spawn_blocking either drops the span from the tree entirely or, under a \
         global subscriber, records it as an orphaned second root (parent=None) instead of \
         nesting it under this request's http.server; captured: {:?}",
        layer.spans()
    );
}

async fn policy_span_records_deny_reason_object_binding_for_a_strict_deploy_onto_an_absent_object() {
    require_js_runner!();
    let st = crate::tests::http_tests::fresh_state_bound(crate::policy::ObjectBinding::Strict);
    crate::bootstrap::bootstrap_js_runner(&st, js_runner_path().to_str().unwrap());

    let (layer, _guard) = install_capture();
    let req = Request::builder()
        .method("POST")
        .uri("/v1/modules?verb=spansStrict:absent&kind=function&lang=text/javascript")
        .header(header::CONTENT_TYPE, "text/javascript")
        .body(Body::from("function invoke(i){ return i; }"))
        .unwrap();
    let (s, b) = send(&st, req).await;
    assert_eq!(s, StatusCode::CONFLICT, "{b}");

    let policies = layer.spans_named("restact.policy");
    assert!(
        !policies.is_empty(),
        "expected at least one restact.policy span for the strict object-binding gate; captured: {:?}",
        layer.spans()
    );
    let last = policies.last().unwrap();
    assert_eq!(
        last.fields.get("restact.policy.decision").map(String::as_str),
        Some("deny"),
        "got {:?}",
        last.fields
    );
    assert_eq!(
        last.fields.get("restact.policy.reason").map(String::as_str),
        Some("object-binding"),
        "got {:?}",
        last.fields
    );
}

/// The binding gate's refusal of a caller who may not read the object records the TRUE reason:
/// a policy denial, not an object-binding one (the response is the absent-object answer, but the
/// telemetry names why the request was refused). Green today (the answer is a 403 policy denial);
/// it turns red if the refusal is re-labelled `object-binding` along with its new response.
async fn hidden_object_deploy_span_reason(binding: crate::policy::ObjectBinding) {
    require_js_runner!();
    let store = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store).expect("build executor");
    let st = crate::tests::http_tests::mk_state_bound(Arc::new(exec), Some(TEST_SECRET.to_vec()), Default::default(), binding);
    crate::bootstrap::bootstrap_js_runner(&st, js_runner_path().to_str().unwrap());
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    assert_eq!(
        put_as(
            &st,
            "/v1/spansHidden",
            &alice,
            r#"{"k":"v","$policy":{"read":["owner"],"write":["owner"],"delete":["owner"]}}"#
        )
        .await
        .0,
        StatusCode::CREATED
    );
    assert_eq!(get_as(&st, "/v1/spansHidden", &bob).await.0, StatusCode::NOT_FOUND, "bob cannot read it");

    let (layer, _guard) = install_capture();
    let req = Request::builder()
        .method("POST")
        .uri("/v1/modules?verb=spansHidden:x&kind=function&lang=text/javascript")
        .header(header::AUTHORIZATION, format!("Bearer {bob}"))
        .header(header::CONTENT_TYPE, "text/javascript")
        .body(Body::from("function invoke(i){ return i; }"))
        .unwrap();
    let (s, b) = send(&st, req).await;
    assert!(s.is_client_error(), "the deploy must be refused: {s} {b}");

    let policies = layer.spans_named("restact.policy");
    assert!(!policies.is_empty(), "the binding gate must record a restact.policy span; captured: {:?}", layer.spans());
    let last = policies.last().unwrap();
    assert_eq!(last.fields.get("restact.policy.decision").map(String::as_str), Some("deny"), "got {:?}", last.fields);
    assert_eq!(
        last.fields.get("restact.policy.reason").map(String::as_str),
        Some("policy"),
        "the true reason is a policy denial, not object-binding; got {:?}",
        last.fields
    );
}

async fn policy_span_records_deny_reason_policy_for_a_strict_deploy_onto_a_hidden_object() {
    hidden_object_deploy_span_reason(crate::policy::ObjectBinding::Strict).await;
}

/// The object-level WRITE gate (`data.rs:1241`,
/// "may not write '{path}'") mints a restact.policy span too —
/// every deny-reason pin above only ever drove a READ gate (or the
/// object-binding deploy gate).
async fn policy_span_is_recorded_for_a_denied_write_not_just_a_denied_read() {
    let (layer, _guard) = install_capture();
    let st = js_auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    assert_eq!(
        put_as(
            &st,
            "/v1/spans/policyWriteDeny",
            &alice,
            r#"{"k":"v","$policy":{"read":["owner"],"write":["owner"],"delete":["owner"]}}"#
        )
        .await
        .0,
        StatusCode::CREATED
    );

    let (s, b) = put_as(&st, "/v1/spans/policyWriteDeny", &bob, r#"{"k":"v2"}"#).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{b}");

    let policies = layer.spans_named("restact.policy");
    assert!(
        !policies.is_empty(),
        "a denied WRITE must record a restact.policy span too, not just a denied read; \
         captured: {:?}",
        layer.spans()
    );
    let last = policies.last().unwrap();
    assert_eq!(
        last.fields.get("restact.policy.decision").map(String::as_str),
        Some("deny"),
        "got {:?}",
        last.fields
    );
}

#[test]
fn policy_span_records_mint_deny_reason_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        policy_span_records_deny_reason_sub_token_scope_for_an_out_of_scope_read,
        sub_token_mint_attenuation_read_gate_is_not_an_orphan_root,
        policy_span_records_deny_reason_object_binding_for_a_strict_deploy_onto_an_absent_object,
        policy_span_records_deny_reason_policy_for_a_strict_deploy_onto_a_hidden_object,
        policy_span_is_recorded_for_a_denied_write_not_just_a_denied_read,
    );
}

/// The object-level DELETE gate (`data.rs:379`,
/// "may not delete object") mints a restact.policy span too.
async fn policy_span_is_recorded_for_a_denied_delete() {
    let (layer, _guard) = install_capture();
    let st = js_auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    assert_eq!(
        put_as(
            &st,
            "/v1/spans/policyDeleteDeny",
            &alice,
            r#"{"k":"v","$policy":{"read":["owner"],"write":["owner"],"delete":["owner"]}}"#
        )
        .await
        .0,
        StatusCode::CREATED
    );

    let status = delete_as(&st, "/v1/spans/policyDeleteDeny", &bob).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let policies = layer.spans_named("restact.policy");
    assert!(
        !policies.is_empty(),
        "a denied DELETE must record a restact.policy span too; captured: {:?}",
        layer.spans()
    );
    let last = policies.last().unwrap();
    assert_eq!(
        last.fields.get("restact.policy.decision").map(String::as_str),
        Some("deny"),
        "got {:?}",
        last.fields
    );
}

/// The earlier data-plane write-gate fix only reached the JSON write gate
/// (`check_object_write`) and the delete gate — a denied BLOB PUT
/// (`data.rs:1253`, `object_put_blob`'s object-level write check) still
/// minted no `restact.policy` span at all.
async fn policy_span_is_recorded_for_a_denied_blob_put() {
    let (layer, _guard) = install_capture();
    let st = js_auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    assert_eq!(
        put_as(
            &st,
            "/v1/spans/policyBlobDeny",
            &alice,
            r#"{"k":"v","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}"#
        )
        .await
        .0,
        StatusCode::CREATED
    );

    let (s, b) = put_blob_as(
        &st,
        "/v1/spans/policyBlobDeny",
        &bob,
        "image/png",
        vec![0x89, b'P', b'N', b'G'],
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{b}");

    let policies = layer.spans_named("restact.policy");
    assert!(
        !policies.is_empty(),
        "I-B: a denied BLOB PUT must record a restact.policy span too, not just the JSON write \
         gate; captured: {:?}",
        layer.spans()
    );
    let last = policies.last().unwrap();
    assert_eq!(
        last.fields.get("restact.policy.decision").map(String::as_str),
        Some("deny"),
        "got {:?}",
        last.fields
    );
}

/// The raw `$policy` READ (`data.rs:278`,
/// `object_policy`, gated on the SAME write/manage authority a `$policy`
/// WRITE needs — "if you can change it, you can read it") minted no
/// `restact.policy` span either. Bob may READ the object itself
/// (`read:["public"]`) but may not MANAGE its `$policy` (`write:["owner"]`)
/// — the manage-authority gate denies him even though the object is
/// publicly readable.
async fn policy_span_is_recorded_for_a_denied_policy_meta_read() {
    let (layer, _guard) = install_capture();
    let st = js_auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let bob = mint(r#"{"sub":"bob","exp":9999999999}"#);
    assert_eq!(
        put_as(
            &st,
            "/v1/spans/policyMetaReadDeny",
            &alice,
            r#"{"k":"v","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}"#
        )
        .await
        .0,
        StatusCode::CREATED
    );

    let (s, b) = get_as(&st, "/v1/spans/policyMetaReadDeny?meta=policy", &bob).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{b}"); // absent-indistinguishable, per data.rs's own doc comment

    let policies = layer.spans_named("restact.policy");
    assert!(
        !policies.is_empty(),
        "I-B: a denied `?meta=policy` manage-read must record a restact.policy span too; \
         captured: {:?}",
        layer.spans()
    );
    let last = policies.last().unwrap();
    assert_eq!(
        last.fields.get("restact.policy.decision").map(String::as_str),
        Some("deny"),
        "got {:?}",
        last.fields
    );
}

/// `check_object_write`'s object-level write
/// check sat INSIDE `for name in incoming.keys()`, so an ADMITTED write
/// with N undeclared properties minted N identical `restact.policy` spans
/// — the decision (`effective.allows_write(principal)`) does not depend on
/// `name` at all. Fixed: exactly one span for the whole PUT, regardless of
/// how many undeclared properties it carries.
async fn one_policy_span_per_put_regardless_of_property_count() {
    let (layer, _guard) = install_capture();
    let st = js_auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    assert_eq!(
        put_as(
            &st,
            "/v1/spans/policyWriteAllowMulti",
            &alice,
            r#"{"k":"v","$policy":{"read":["owner"],"write":["owner"],"delete":["owner"]}}"#
        )
        .await
        .0,
        StatusCode::CREATED
    );

    // Three UNDECLARED properties in one PUT, all admitted (alice is owner).
    let (s, b) = put_as(
        &st,
        "/v1/spans/policyWriteAllowMulti",
        &alice,
        r#"{"a":"1","b":"2","c":"3"}"#,
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{b}");

    let policies = layer.spans_named("restact.policy");
    assert_eq!(
        policies.len(),
        1,
        "Minor 9: a PUT with 3 undeclared properties must mint exactly ONE restact.policy span \
         (the object-level write decision doesn't depend on `name`), not one per property; \
         captured: {:?}",
        layer.spans()
    );
}

/// D4's chain continues http.server → restact.auth →
/// restact.policy → restact.invoke — the tests above only exercise the
/// DATA-PLANE arm ($policy reads); a plain (public) verb execute check is
/// the "verb arm" D4's own ruling names ("ONE span per authorizing
/// decision … at the data-plane arm AND the verb arm"), and this drives
/// that arm, then checks `restact.invoke`'s parent BY ID against it (not
/// just by name — `parent_name` alone can't tell a policy span for this
/// request apart from one for another).
async fn invoke_span_is_a_child_of_the_verb_arm_policy_span() {
    require_js_runner!();
    let st = js_state();
    deploy_js(&st, "verb=spans:invokeParent&kind=function", "function invoke(i){ return i; }").await;
    let (layer, _guard) = install_capture();

    let (s, b) = get(&st, "/v1/spans:invokeParent?input=hi").await;
    assert_eq!(s, StatusCode::OK, "{b}");

    let policies = layer.spans_named("restact.policy");
    assert!(
        !policies.is_empty(),
        "expected a restact.policy span for the verb-execute check (the \"verb arm\"); \
         captured: {:?}",
        layer.spans()
    );
    let invokes = layer.spans_named("restact.invoke");
    assert_eq!(invokes.len(), 1, "captured: {:?}", layer.spans());
    let verb_policy = policies.iter().find(|p| Some(p.id) == invokes[0].parent).unwrap_or_else(|| {
        panic!(
            "restact.invoke's parent must be a restact.policy span (the verb-execute arm); \
             invoke.parent={:?}, policy ids={:?}",
            invokes[0].parent,
            policies.iter().map(|p| p.id).collect::<Vec<_>>()
        )
    });
    assert_eq!(
        verb_policy.fields.get("restact.policy.decision").map(String::as_str),
        Some("allow"),
        "got {:?}",
        verb_policy.fields
    );
}

#[test]
fn policy_span_recorded_denied_meta_regardless_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        policy_span_is_recorded_for_a_denied_delete,
        policy_span_is_recorded_for_a_denied_blob_put,
        policy_span_is_recorded_for_a_denied_policy_meta_read,
        one_policy_span_per_put_regardless_of_property_count,
        invoke_span_is_a_child_of_the_verb_arm_policy_span,
    );
}

// ═════════════════════════════════════════════════════════════════════════
// 9. `restact.store.op` — `restact.store.backend` (`fs`/`pg`),
//    `restact.store.op` (`get`/`put`/`cas`/`delete`/`list`); the concrete
//    object id never appears in any captured field or event.
// ═════════════════════════════════════════════════════════════════════════

async fn store_op_records_get_with_fs_backend_and_never_the_concrete_object_id() {
    const SENTINEL: &str = "storeop-get-SENTINEL-4471";
    let path = format!("/v1/spans/{SENTINEL}");
    let (st, _dir) = js_fs_state();
    assert_eq!(put_plain(&st, &path, r#"{"k":"v"}"#).await.0, StatusCode::CREATED);

    let (layer, _guard) = install_capture();
    let (s, b) = get(&st, &path).await;
    assert_eq!(s, StatusCode::OK, "{b}");

    let ops = layer.spans_named("restact.store.op");
    assert_eq!(ops.len(), 1, "one store.op span per GET; captured: {:?}", layer.spans());
    assert_eq!(ops[0].fields.get("restact.store.backend").map(String::as_str), Some("fs"), "got {:?}", ops[0].fields);
    assert_eq!(ops[0].fields.get("restact.store.op").map(String::as_str), Some("get"), "got {:?}", ops[0].fields);
    assert_sentinel_absent_every_form(&layer.all_text(), SENTINEL, "concrete object id (GET)");
}

async fn store_op_records_put_with_fs_backend_and_never_the_concrete_object_id() {
    const SENTINEL: &str = "storeop-put-SENTINEL-5582";
    let path = format!("/v1/spans/{SENTINEL}");
    let (st, _dir) = js_fs_state();

    let (layer, _guard) = install_capture();
    let (s, b) = put_plain(&st, &path, r#"{"k":"v"}"#).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");

    let ops = layer.spans_named("restact.store.op");
    assert_eq!(ops.len(), 1, "captured: {:?}", layer.spans());
    assert_eq!(ops[0].fields.get("restact.store.backend").map(String::as_str), Some("fs"), "got {:?}", ops[0].fields);
    assert_eq!(ops[0].fields.get("restact.store.op").map(String::as_str), Some("put"), "got {:?}", ops[0].fields);
    assert_sentinel_absent_every_form(&layer.all_text(), SENTINEL, "concrete object id (PUT)");
}

async fn store_op_records_cas_for_an_if_match_gated_write() {
    const SENTINEL: &str = "storeop-cas-SENTINEL-6693";
    let path = format!("/v1/spans/{SENTINEL}");
    let (st, _dir) = js_fs_state();
    assert_eq!(put_plain(&st, &path, r#"{"k":"v"}"#).await.0, StatusCode::CREATED);

    let (layer, _guard) = install_capture();
    let (s, b) = put_if_match(&st, &path, "*", r#"{"k":"v2"}"#).await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{b}");

    let ops = layer.spans_named("restact.store.op");
    assert_eq!(ops.len(), 1, "captured: {:?}", layer.spans());
    assert_eq!(ops[0].fields.get("restact.store.backend").map(String::as_str), Some("fs"), "got {:?}", ops[0].fields);
    assert_eq!(
        ops[0].fields.get("restact.store.op").map(String::as_str),
        Some("cas"),
        "an If-Match-gated write must record the cas op, not put (D4's closed enum); got {:?}",
        ops[0].fields
    );
    assert_sentinel_absent_every_form(&layer.all_text(), SENTINEL, "concrete object id (CAS)");
}

async fn store_op_records_delete_with_fs_backend_and_never_the_concrete_object_id() {
    const SENTINEL: &str = "storeop-delete-SENTINEL-7714";
    let path = format!("/v1/spans/{SENTINEL}");
    let (st, _dir) = js_fs_state();
    assert_eq!(put_plain(&st, &path, r#"{"k":"v"}"#).await.0, StatusCode::CREATED);

    let (layer, _guard) = install_capture();
    assert_eq!(delete(&st, &path).await, StatusCode::NO_CONTENT);

    let ops = layer.spans_named("restact.store.op");
    assert_eq!(ops.len(), 1, "captured: {:?}", layer.spans());
    assert_eq!(ops[0].fields.get("restact.store.backend").map(String::as_str), Some("fs"), "got {:?}", ops[0].fields);
    assert_eq!(ops[0].fields.get("restact.store.op").map(String::as_str), Some("delete"), "got {:?}", ops[0].fields);
    assert_sentinel_absent_every_form(&layer.all_text(), SENTINEL, "concrete object id (DELETE)");
}

async fn store_op_records_list_for_the_object_collection_endpoint() {
    const SENTINEL: &str = "storeop-list-SENTINEL-8825";
    let path = format!("/v1/spans/{SENTINEL}");
    let (st, _dir) = js_fs_state();
    assert_eq!(put_plain(&st, &path, r#"{"k":"v"}"#).await.0, StatusCode::CREATED);

    let (layer, _guard) = install_capture();
    let (s, b) = get(&st, "/v1").await;
    assert_eq!(s, StatusCode::OK, "{b}");

    let ops = layer.spans_named("restact.store.op");
    assert!(
        ops.iter().any(|o| o.fields.get("restact.store.op").map(String::as_str) == Some("list")),
        "expected a restact.store.op span with op=list for GET /v1; captured: {:?}",
        layer.spans()
    );
    assert!(
        ops.iter().all(|o| o.fields.get("restact.store.backend").map(String::as_str) == Some("fs")),
        "got {ops:?}"
    );
    assert_sentinel_absent_every_form(
        &layer.all_text(),
        SENTINEL,
        "concrete object id (LIST — the response body listing it is a legitimate index, not telemetry)",
    );
}

#[test]
fn store_op_records_backend_concrete_match_delete_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        store_op_records_get_with_fs_backend_and_never_the_concrete_object_id,
        store_op_records_put_with_fs_backend_and_never_the_concrete_object_id,
        store_op_records_cas_for_an_if_match_gated_write,
        store_op_records_delete_with_fs_backend_and_never_the_concrete_object_id,
        store_op_records_list_for_the_object_collection_endpoint,
    );
}

async fn store_op_is_a_child_of_restact_invoke_when_driven_from_a_verb() {
    require_js_runner!();
    let (layer, _guard) = install_capture();
    let st = js_state();
    deploy_js(
        &st,
        "verb=spans:storeOpViaVerb&kind=action",
        r#"function invoke(i){ obj.set("k", "v"); return "ok"; }"#,
    )
    .await;

    let (s, b) = post(&st, "/v1/spans:storeOpViaVerb", "x").await;
    assert_eq!(s, StatusCode::OK, "{b}");

    let invokes = layer.spans_named("restact.invoke");
    assert_eq!(invokes.len(), 1, "captured: {:?}", layer.spans());
    let ops = layer.spans_named("restact.store.op");
    assert!(
        !ops.is_empty(),
        "expected at least one restact.store.op span from the verb's obj.set; captured: {:?}",
        layer.spans()
    );
    assert_eq!(
        layer.parent_name(&ops[0]).as_deref(),
        Some("restact.invoke"),
        "restact.store.op must be a child of restact.invoke when driven from a verb (D4 tree); \
         parent was {:?}",
        layer.parent_name(&ops[0])
    );
}

/// The GET/PUT/CAS/DELETE/LIST store.op pins
/// above also use the every-form battery
/// (`assert_sentinel_absent_every_form`), but
/// this dedicated test is kept as its own standalone regression guard for
/// the encoded forms specifically (base64/percent-encoded/prefix), separate
/// from each op's own paired-presence assertions.
async fn store_op_concrete_object_id_never_leaks_in_any_encoded_form() {
    const SENTINEL: &str = "storeop-battery-SENTINEL-9931";
    let path = format!("/v1/spans/{SENTINEL}");
    let (st, _dir) = js_fs_state();
    assert_eq!(put_plain(&st, &path, r#"{"k":"v"}"#).await.0, StatusCode::CREATED);

    let (layer, _guard) = install_capture();
    assert_eq!(get(&st, &path).await.0, StatusCode::OK);

    let ops = layer.spans_named("restact.store.op");
    assert_eq!(ops.len(), 1, "captured: {:?}", layer.spans());
    assert_sentinel_absent_every_form(&layer.all_text(), SENTINEL, "concrete object id (store.op)");
}

// ═════════════════════════════════════════════════════════════════════════
// 10. Management-plane spans: `restact.verb.deploy` (`upload_module`),
//    `restact.verb.property` (`property_op`), `restact.verb.rollback` (the
//    `("rollback", POST)` arm), `restact.object.delete` ONLY when the deleted
//    object binds a verb (paired negative control).
// ═════════════════════════════════════════════════════════════════════════

async fn verb_deploy_span_wraps_upload_module() {
    require_js_runner!();
    let (layer, _guard) = install_capture();
    let st = js_state();
    deploy_js(&st, "verb=spans:deploySpan&kind=function", "function invoke(i){ return i; }").await;

    let deploys = layer.spans_named("restact.verb.deploy");
    assert_eq!(
        deploys.len(),
        1,
        "one restact.verb.deploy span per POST /v1/modules; captured: {:?}",
        layer.spans()
    );
}

async fn verb_property_span_wraps_a_props_write() {
    require_js_runner!();
    let (layer, _guard) = install_capture();
    let st = js_state();
    deploy_js(&st, "verb=spans:propSpan&kind=function", "function invoke(i){ return i; }").await;
    let req = Request::builder()
        .method("PUT")
        .uri("/v1/spans:propSpan/props")
        .body(Body::from(r#"{"dataProperties":[{"name":"tag"}]}"#))
        .unwrap();
    let (s, b) = send(&st, req).await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{b}");

    let props = layer.spans_named("restact.verb.property");
    assert_eq!(props.len(), 1, "captured: {:?}", layer.spans());
}

async fn verb_rollback_span_wraps_the_rollback_post_arm() {
    require_js_runner!();
    let st = js_auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    let v1_src = r#"function invoke(i){ return "v1"; }"#;
    deploy_js_as(&st, "verb=spans:rbSpan&kind=action", &alice, v1_src).await;
    let v1_sha = crate::store::sha256_hex(v1_src.as_bytes());
    deploy_js_as(&st, "verb=spans:rbSpan&kind=action", &alice, r#"function invoke(i){ return "v2"; }"#).await;

    let (_, hist) = get_as(&st, "/v1/spans:rbSpan/history", &alice).await;
    let hist: serde_json::Value = serde_json::from_str(&hist).unwrap();
    let entries = hist["history"].as_array().unwrap();
    assert_eq!(entries.len(), 1, "{hist}");
    assert_eq!(entries[0]["sourceSha256"], v1_sha);

    let (layer, _guard) = install_capture();
    let (s, b) = rollback_as(
        &st,
        "/v1/spans:rbSpan/rollback",
        &alice,
        entries[0]["sha256"].as_str().unwrap(),
        Some(&v1_sha),
        Some("text/javascript"),
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{b}");

    let rollbacks = layer.spans_named("restact.verb.rollback");
    assert_eq!(rollbacks.len(), 1, "captured: {:?}", layer.spans());
}

#[test]
fn store_op_child_concrete_span_wraps_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        store_op_is_a_child_of_restact_invoke_when_driven_from_a_verb,
        store_op_concrete_object_id_never_leaks_in_any_encoded_form,
        verb_deploy_span_wraps_upload_module,
        verb_property_span_wraps_a_props_write,
        verb_rollback_span_wraps_the_rollback_post_arm,
    );
}

async fn object_delete_span_recorded_when_the_deleted_object_binds_a_verb() {
    require_js_runner!();
    let st = crate::tests::http_tests::fresh_state_bound(crate::policy::ObjectBinding::Strict);
    crate::bootstrap::bootstrap_js_runner(&st, js_runner_path().to_str().unwrap());
    assert_eq!(put_plain(&st, "/v1/spansObjDel", r#"{"k":"v"}"#).await.0, StatusCode::CREATED);
    deploy_js(&st, "verb=spansObjDel:act&kind=action", "function invoke(i){ return i; }").await;
    assert_eq!(get(&st, "/v1/spansObjDel:act/code").await.0, StatusCode::OK);

    let (layer, _guard) = install_capture();
    assert_eq!(delete(&st, "/v1/spansObjDel").await, StatusCode::NO_CONTENT);

    let dels = layer.spans_named("restact.object.delete");
    assert_eq!(
        dels.len(),
        1,
        "a coupled-mode delete of a verb-bound object must record restact.object.delete; captured: {:?}",
        layer.spans()
    );
}

async fn object_delete_span_not_recorded_when_the_deleted_object_is_plain() {
    let st = crate::tests::http_tests::fresh_state_bound(crate::policy::ObjectBinding::Strict);
    assert_eq!(put_plain(&st, "/v1/spansObjDelPlain", r#"{"k":"v"}"#).await.0, StatusCode::CREATED);

    let (layer, _guard) = install_capture();
    assert_eq!(delete(&st, "/v1/spansObjDelPlain").await, StatusCode::NO_CONTENT);

    let dels = layer.spans_named("restact.object.delete");
    assert!(
        dels.is_empty(),
        "negative control: deleting a PLAIN object (no bound verb) must create NO \
         restact.object.delete span; captured: {:?}",
        layer.spans()
    );
    // The negative control above had no
    // PAIRED PRESENCE assertion — nothing proved the capture mechanism
    // itself was even working for this request (a silently-broken
    // `install_capture()` would also show `dels.is_empty()`). http.server is
    // router-wide (B3), so it must be present regardless.
    let servers = layer.spans_named("http.server");
    assert_eq!(
        servers.len(),
        1,
        "paired presence: the capture mechanism must still see OTHER spans for this same \
         request; captured: {:?}",
        layer.spans()
    );
}

// ═════════════════════════════════════════════════════════════════════════
// 11. `restact.schedule.fire` (a ROOT span per tick) and
//    `restact.mcp.call_tool` (wraps the MCP facet's tool call; arguments and
//    result never leak).
// ═════════════════════════════════════════════════════════════════════════

async fn schedule_fire_span_is_a_root_span_per_tick() {
    require_js_runner!();
    let st = js_state();
    deploy_js(&st, "verb=spans:scheduleTick&kind=action", r#"function invoke(i){ return "ticked"; }"#).await;
    let (s, b) =
        post(&st, "/v1/schedules", r#"{"target":"spans:scheduleTick","intervalSeconds":10}"#).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");

    let (layer, _guard) = install_capture();
    let t0 = crate::store::now_unix();
    // The pool runs the firing in its own task, so it inherits no ambient span whatever the
    // facade does; the facade itself is pinned by
    // `firing_spans_have_no_parent_inside_an_entered_ambient_span` below. This keeps the
    // end-to-end shape: one root span per tick, with an ambient span entered around the sweep.
    let ambient = tracing::info_span!(target: "restact.test_probe", "schedule_fire_ambient_probe");
    let ambient_id = ambient.id().expect("span id");
    let fired = {
        let _entered = ambient.enter();
        crate::registrations::fire_due_schedules(&st, t0 + 10).await
    };
    assert_eq!(fired, 1, "expected exactly one due schedule to fire");
    st.regs.firings_idle().await;

    let fires = layer.spans_named("restact.schedule.fire");
    assert_eq!(fires.len(), 1, "one root restact.schedule.fire span per tick; captured: {:?}", layer.spans());
    assert_eq!(
        fires[0].parent, None,
        "restact.schedule.fire is a ROOT span per tick (D4), EVEN WITH an ambient span current \
         (id={}); got parent {:?}",
        ambient_id.into_u64(),
        fires[0].parent
    );
}

/// The facade mints both firing spans as ROOTS: inside an entered ambient span neither has a
/// parent (a recording layer sees the parent at `on_new_span`).
fn firing_spans_have_no_parent_inside_an_entered_ambient_span() {
    let (layer, _guard) = install_capture();
    let ambient = tracing::info_span!(target: "restact.test_probe", "firing_ambient_probe");
    let _entered = ambient.enter();
    let _sched = crate::telemetry::facade::schedule_fire_span();
    let _sub = crate::telemetry::facade::subscription_deliver_span();
    for name in ["restact.schedule.fire", "restact.subscription.deliver"] {
        let spans = layer.spans_named(name);
        assert_eq!(spans.len(), 1, "{name} was not recorded; captured: {:?}", layer.spans());
        assert_eq!(spans[0].parent, None, "{name} inherited the ambient span");
    }
}

/// Subscription delivery (`deliver_event` ->
/// `fire`, `registrations.rs`) mints its own root span too, alongside
/// its schedule sibling directly above — the ADR's D4 lists both under
/// "Other roots".
async fn subscription_deliver_span_is_a_root_span_per_delivery() {
    require_js_runner!();
    let st = js_state();
    deploy_js(
        &st,
        "verb=spans:subDeliverTick&kind=action",
        r#"function invoke(i){ return "delivered"; }"#,
    )
    .await;
    let (s, b) = post(
        &st,
        "/v1/subscriptions",
        r#"{"target":"spans:subDeliverTick","topic":"@host/checkpoint","event":"checkpoint-finished"}"#,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");

    let (layer, _guard) = install_capture();
    let ev = crate::events::Event {
        seq: 1,
        topic: "@host/checkpoint".to_string(),
        name: "checkpoint-finished".to_string(),
        data: "{}".to_string(),
        ..Default::default()
    };
    // As above: the pool task inherits no ambient span, and the facade is pinned by
    // `firing_spans_have_no_parent_inside_an_entered_ambient_span`.
    let ambient =
        tracing::info_span!(target: "restact.test_probe", "subscription_deliver_ambient_probe");
    let ambient_id = ambient.id().expect("span id");
    let fired = {
        let _entered = ambient.enter();
        crate::registrations::deliver_event(&st, &ev).await
    };
    assert_eq!(fired, 1, "expected exactly one matching subscription to fire");
    st.regs.firings_idle().await;

    let delivers = layer.spans_named("restact.subscription.deliver");
    assert_eq!(
        delivers.len(),
        1,
        "a fired subscription must record a restact.subscription.deliver span (a ROOT span, \
         like restact.schedule.fire — D4's \"Other roots\" list); captured: {:?}",
        layer.spans()
    );
    assert_eq!(
        delivers[0].parent, None,
        "restact.subscription.deliver must be a ROOT span, EVEN WITH an ambient span current \
         (id={}); got parent {:?}",
        ambient_id.into_u64(),
        delivers[0].parent
    );
}

#[test]
fn object_delete_span_recorded_root_delivery_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        object_delete_span_recorded_when_the_deleted_object_binds_a_verb,
        object_delete_span_not_recorded_when_the_deleted_object_is_plain,
        schedule_fire_span_is_a_root_span_per_tick,
        subscription_deliver_span_is_a_root_span_per_delivery,
    );
}

async fn mcp_call_tool_span_wraps_a_tool_call_and_never_leaks_arguments_or_result() {
    require_js_runner!();
    const ARG_SENTINEL: &str = "MCP-ARG-SENTINEL-3344";
    const RESULT_SENTINEL: &str = "MCP-RESULT-SENTINEL-5566";
    let st = crate::tests::http_tests::with_mcp_enabled(js_state());
    deploy_js(
        &st,
        "verb=spans:mcpEcho&kind=action",
        &format!(r#"function invoke(i){{ return "{RESULT_SENTINEL}"; }}"#),
    )
    .await;

    let (layer, _guard) = install_capture();
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "invoke_verb",
            "arguments": {"route": "spans:mcpEcho", "input": ARG_SENTINEL}
        }
    });
    let req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header("mcp-protocol-version", "2025-11-25")
        .body(Body::from(body.to_string()))
        .unwrap();
    let (s, b) = send(&st, req).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert!(b.contains(RESULT_SENTINEL), "the caller's own response still carries it: {b}");

    let calls = layer.spans_named("restact.mcp.call_tool");
    assert_eq!(calls.len(), 1, "one restact.mcp.call_tool span per tools/call; captured: {:?}", layer.spans());

    let haystack = layer.all_text();
    assert_sentinel_absent_every_form(&haystack, ARG_SENTINEL, "mcp tool argument");
    assert_sentinel_absent_every_form(&haystack, RESULT_SENTINEL, "mcp tool result");
}

/// `restact.mcp.call_tool` is a child of `http.server`, and the facet's one
/// `restact.auth` span (ADR-0188 D8) is a child of `restact.mcp.call_tool`.
async fn mcp_call_tool_span_is_a_child_of_http_server_only() {
    require_js_runner!();
    let st = crate::tests::http_tests::with_mcp_enabled(js_state());
    deploy_js(&st, "verb=spans:mcpParent&kind=action", "function invoke(i){ return i; }").await;

    let (layer, _guard) = install_capture();
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "invoke_verb",
            "arguments": {"route": "spans:mcpParent", "input": "hi"}
        }
    });
    let req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header("mcp-protocol-version", "2025-11-25")
        .body(Body::from(body.to_string()))
        .unwrap();
    let (s, b) = send(&st, req).await;
    assert_eq!(s, StatusCode::OK, "{b}");

    let servers = layer.spans_named("http.server");
    assert_eq!(servers.len(), 1, "captured: {:?}", layer.spans());
    let calls = layer.spans_named("restact.mcp.call_tool");
    assert_eq!(calls.len(), 1, "captured: {:?}", layer.spans());
    assert_eq!(
        calls[0].parent,
        Some(servers[0].id),
        "restact.mcp.call_tool must be a child of http.server; http.server.id={}, call_tool.parent={:?}",
        servers[0].id,
        calls[0].parent
    );
    let auths = layer.spans_named("restact.auth");
    assert_eq!(auths.len(), 1, "one restact.auth span on the MCP path; captured: {:?}", layer.spans());
    assert_eq!(
        auths[0].parent,
        Some(calls[0].id),
        "restact.auth must be a child of restact.mcp.call_tool; captured: {:?}",
        layer.spans()
    );
}

// ═════════════════════════════════════════════════════════════════════════
// 12. SSE subscribe: an EVENT, never a span.
// ═════════════════════════════════════════════════════════════════════════

async fn sse_subscribe_never_creates_a_span_and_emits_an_event_naming_the_subscribe_without_the_topic() {
    const TOPIC_SENTINEL: &str = "sse-topic-SENTINEL-9911";
    let path = format!("/v1/spans/{TOPIC_SENTINEL}");
    let st = js_state();
    assert_eq!(put_plain(&st, &path, r#"{"k":"v"}"#).await.0, StatusCode::CREATED);

    let (layer, _guard) = install_capture();
    let req = Request::builder()
        .method("GET")
        .uri(&path)
        .header(header::ACCEPT, "text/event-stream")
        .body(Body::empty())
        .unwrap();
    let resp = router(&st).oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let ct = resp.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("");
    assert!(ct.contains("text/event-stream"), "ct={ct}");

    let bad_span =
        layer.spans().into_iter().find(|s| {
            let n = s.name.to_ascii_lowercase();
            n.contains("sse") || n.contains("subscribe")
        });
    assert!(bad_span.is_none(), "SSE subscribe must never create a span (D4); got {bad_span:?}");

    let events = layer.events();
    let subscribe_event =
        events.iter().find(|e| e.fields.values().any(|v| v.to_ascii_lowercase().contains("subscribe")));
    assert!(
        subscribe_event.is_some(),
        "expected exactly one EVENT naming the subscribe (D4: 'SSE subscriptions get an event ... \
         never a long-lived span'); captured events: {events:?}"
    );
    assert_sentinel_absent_every_form(&layer.all_text(), TOPIC_SENTINEL, "SSE topic/object path");
}

/// Kept as its own standalone regression
/// guard for the encoded forms specifically (base64/percent-encoded/
/// prefix), separate from the pin above — the pin above also uses the
/// every-form battery (`assert_sentinel_absent_every_form`).
async fn sse_subscribe_topic_never_leaks_in_any_encoded_form() {
    const TOPIC_SENTINEL: &str = "sse-topic-battery-SENTINEL-2244";
    let path = format!("/v1/spans/{TOPIC_SENTINEL}");
    let st = js_state();
    assert_eq!(put_plain(&st, &path, r#"{"k":"v"}"#).await.0, StatusCode::CREATED);

    let (layer, _guard) = install_capture();
    let req = Request::builder()
        .method("GET")
        .uri(&path)
        .header(header::ACCEPT, "text/event-stream")
        .body(Body::empty())
        .unwrap();
    let resp = router(&st).oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    assert_sentinel_absent_every_form(&layer.all_text(), TOPIC_SENTINEL, "SSE topic/object path");
}

#[test]
fn mcp_call_tool_span_creates_topic_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        mcp_call_tool_span_wraps_a_tool_call_and_never_leaks_arguments_or_result,
        mcp_call_tool_span_is_a_child_of_http_server_only,
        sse_subscribe_never_creates_a_span_and_emits_an_event_naming_the_subscribe_without_the_topic,
        sse_subscribe_topic_never_leaks_in_any_encoded_form,
    );
}

// ═════════════════════════════════════════════════════════════════════════
// 13. `restact.agent.turn_id` on the `restact.auth` span: accepted from
//    `X-Restact-Turn-Id` (orchestrator ruling — the ADR names no header)
//    ONLY for a non-anonymous principal; grammar `^[A-Za-z0-9_-]{1,64}$`; a
//    non-matching or over-long value → field ABSENT (never truncated);
//    anonymous caller with the header → ABSENT.
// ═════════════════════════════════════════════════════════════════════════

const TURN_ID_HEADER: &str = "x-restact-turn-id";

async fn turn_id_is_recorded_with_the_exact_value_for_a_non_anonymous_caller() {
    require_js_runner!();
    let st = js_auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    // Capture starts AFTER the deploy, same rationale as
    // the http.server/auth_span sibling fixes above — a management deploy
    // now mints its own restact.auth span too.
    deploy_js_as(&st, "verb=spans:turnId1&kind=function", &alice, "function invoke(i){ return i; }").await;
    let (layer, _guard) = install_capture();

    let req = Request::builder()
        .method("GET")
        .uri("/v1/spans:turnId1?input=hi")
        .header(header::AUTHORIZATION, format!("Bearer {alice}"))
        .header(TURN_ID_HEADER, "turn-ABC_123")
        .body(Body::empty())
        .unwrap();
    let (s, b) = send(&st, req).await;
    assert_eq!(s, StatusCode::OK, "{b}");

    let auths = layer.spans_named("restact.auth");
    assert_eq!(auths.len(), 1, "captured: {:?}", layer.spans());
    assert_eq!(
        auths[0].fields.get("restact.agent.turn_id").map(String::as_str),
        Some("turn-ABC_123"),
        "a valid X-Restact-Turn-Id from a non-anonymous caller must be recorded VERBATIM (D4/D8, \
         orchestrator ruling on the header name); got {:?}",
        auths[0].fields
    );
}

async fn turn_id_is_absent_for_a_value_that_fails_the_grammar() {
    require_js_runner!();
    let st = js_auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    // Capture starts AFTER the deploy, same rationale as above.
    deploy_js_as(&st, "verb=spans:turnId2&kind=function", &alice, "function invoke(i){ return i; }").await;
    let (layer, _guard) = install_capture();

    let req = Request::builder()
        .method("GET")
        .uri("/v1/spans:turnId2?input=hi")
        .header(header::AUTHORIZATION, format!("Bearer {alice}"))
        .header(TURN_ID_HEADER, "not a valid turn id!!")
        .body(Body::empty())
        .unwrap();
    let (s, b) = send(&st, req).await;
    assert_eq!(s, StatusCode::OK, "{b}");

    let auths = layer.spans_named("restact.auth");
    assert_eq!(auths.len(), 1, "captured: {:?}", layer.spans());
    assert!(
        !auths[0].fields.contains_key("restact.agent.turn_id"),
        "a grammar-failing turn id must be ABSENT, never truncated or substituted (D4); got {:?}",
        auths[0].fields
    );
    // Paired presence: auth is otherwise recorded normally.
    assert_eq!(auths[0].fields.get("restact.caller.kind").map(String::as_str), Some("user"));
}

async fn turn_id_is_absent_for_a_value_over_64_characters() {
    require_js_runner!();
    let st = js_auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    // Capture starts AFTER the deploy, same rationale as above.
    deploy_js_as(&st, "verb=spans:turnId3&kind=function", &alice, "function invoke(i){ return i; }").await;
    let (layer, _guard) = install_capture();
    let too_long = "a".repeat(65);

    let req = Request::builder()
        .method("GET")
        .uri("/v1/spans:turnId3?input=hi")
        .header(header::AUTHORIZATION, format!("Bearer {alice}"))
        .header(TURN_ID_HEADER, too_long.clone())
        .body(Body::empty())
        .unwrap();
    let (s, b) = send(&st, req).await;
    assert_eq!(s, StatusCode::OK, "{b}");

    let auths = layer.spans_named("restact.auth");
    assert_eq!(auths.len(), 1, "captured: {:?}", layer.spans());
    assert!(
        !auths[0].fields.contains_key("restact.agent.turn_id"),
        "a 65-character value is over the ^{{1,64}}$ bound and must be ABSENT (D4); got {:?}",
        auths[0].fields
    );
    assert!(
        !layer.all_text().contains(&too_long),
        "an over-length value must never leak either: {}",
        layer.all_text()
    );
}

async fn turn_id_is_absent_for_an_anonymous_caller_even_with_the_header_present() {
    require_js_runner!();
    let st = js_state();
    // Capture starts AFTER the deploy, same rationale as above.
    deploy_js(&st, "verb=spans:turnId4&kind=function", "function invoke(i){ return i; }").await;
    let (layer, _guard) = install_capture();

    let req = Request::builder()
        .method("GET")
        .uri("/v1/spans:turnId4?input=hi")
        .header(TURN_ID_HEADER, "turn-should-be-ignored")
        .body(Body::empty())
        .unwrap();
    let (s, b) = send(&st, req).await;
    assert_eq!(s, StatusCode::OK, "{b}");

    let auths = layer.spans_named("restact.auth");
    assert_eq!(auths.len(), 1, "captured: {:?}", layer.spans());
    assert!(
        !auths[0].fields.contains_key("restact.agent.turn_id"),
        "an anonymous caller's turn id header must be ignored ENTIRELY (D4: 'only when the request \
         resolved to a non-anonymous principal'); got {:?}",
        auths[0].fields
    );
    assert_eq!(auths[0].fields.get("restact.caller.kind").map(String::as_str), Some("anonymous"));
}

#[test]
fn turn_id_is_recorded_absent_value_anonymous_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        turn_id_is_recorded_with_the_exact_value_for_a_non_anonymous_caller,
        turn_id_is_absent_for_a_value_that_fails_the_grammar,
        turn_id_is_absent_for_a_value_over_64_characters,
        turn_id_is_absent_for_an_anonymous_caller_even_with_the_header_present,
    );
}

// ═════════════════════════════════════════════════════════════════════════
// B.6 step 0 — span-VOLUME measurement the reviews asked for (B.5 review
// Minor 12): `object_list.rs`'s `GET /v1` mints one `restact.policy` span per
// scanned row (`data.rs`'s `query_objects_capped`, `read_object_from_attrs`),
// up to `max_scan` — so a listing of 50 objects should record roughly 50 such
// spans. Printed with `--nocapture`; asserted only as a sanity floor (never
// an exact-count regression pin — that is a per-cluster test-engineer job,
// not step 0's), feeding the
// pre-conversion baseline row.
// ═════════════════════════════════════════════════════════════════════════

async fn b6_step0_span_volume_get_v1_listing_of_fifty_objects() {
    // `install_capture()` must start AFTER the 50 seed PUTs (this file's own
    // convention, `:275` above) — installing it first is only honest today
    // because a first write to an unowned object mints no `restact.policy`
    // span (`data.rs`'s `object_owner.is_some()` gate); a future change to
    // that gate would silently inflate this count with seed-write spans that
    // have nothing to do with the GET this test measures.
    let st = js_state();
    for i in 0..50u32 {
        let req = Request::builder()
            .method("PUT")
            .uri(format!("/v1/spanvol/{i:02}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"v":"1"}"#.to_string()))
            .unwrap();
        let (status, body) = send(&st, req).await;
        assert_eq!(
            status,
            StatusCode::CREATED,
            "seed PUT spanvol/{i:02} failed: {body}"
        );
    }
    let (layer, _guard) = install_capture();
    let (status, body) = get(&st, "/v1").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let policies = layer.spans_named("restact.policy");
    println!(
        "B.6 step 0 span-volume: {} restact.policy spans for a GET /v1 listing of 50 objects",
        policies.len()
    );
    // Sanity floor only — never an exact-count regression pin (that is a
    // per-cluster test-engineer job, not step 0's): a `>= 50` floor would pin
    // today's one-span-per-row design and go red the moment a future change
    // (the natural remedy for B.5 review Minor 12) collapses per-row spans
    // into fewer, coarser ones.
    assert!(
        !policies.is_empty(),
        "sanity floor: a 50-object listing must scan (and gate) at least one row — got {}; \
         captured: {:?}",
        policies.len(),
        layer.spans()
    );
}

// ═════════════════════════════════════════════════════════════════════════
// ADR-0100 B.6 clusters 3-4 (`management.rs`/`invoke.rs`/`egress.rs`/
// `llm.rs`): `export_filter()`'s admission rule is a generic
// `"restact."`-prefix check (with the `"restact.guest."` sub-prefix
// excluded) — there is no per-target code for this cluster to add, so both
// pins below were GREEN BEFORE any conversion too, exactly like cluster
// 1's own `export_filter_admits_the_cluster_1_registrations_and_events_targets`
// ("with NO filter code change needed for this cluster").
//
// HISTORY (m-3, review B6-c34.md — the two tests below now use the named
// constants; this paragraph records why they did not start that way).
// Cluster 1/2's own export-filter tests reference
// `crate::telemetry::facade::TARGET_*` constants directly, which compiled
// fine because those constants already existed by the time that test was
// written (cluster 1 was fully converted first). Clusters 3-4's five target
// constants (`TARGET_MGMT`/`TARGET_INVOKE`/`TARGET_EGRESS`/
// `TARGET_GUEST_AUDIT_EGRESS`/`TARGET_GUEST_AUDIT_LLM`) did NOT exist when
// this test-engineer dispatch wrote the two tests below, BEFORE the
// implementer ran. `mod spans_tests` compiles under EVERY `cargo test`
// invocation (`#[cfg(test)]` on the declaration in `tests.rs`, not gated per
// test file), so a compile-time reference to a missing `pub(crate) const`
// here would have failed to build the WHOLE crate's test target — blocking
// every other test in the tree, not only this cluster's pins. Bare string
// literals (the exact values the brief's ruling names) kept this file
// compiling regardless, at the cost of not being a RED-until-implemented
// gate on their OWN — that gate was
// `adr0100_b6_c34_mgmt_invoke_egress_llm.rs`'s
// `b6c34_facade_mints_the_five_new_target_constants` (source-text check, no
// compile dependency). 3e7de5d (the implementation commit) added the five
// constants and swapped these two tests' string literals for the named
// constants below, matching cluster 1/2's convention and closing the
// compile-time coupling for real.
fn export_filter_admits_the_cluster_34_mgmt_invoke_egress_targets() {
    let (layer, _guard) = install_capture();

    tracing::warn!(target: crate::telemetry::facade::TARGET_MGMT, probe = "mgmt_probe", "probe");
    tracing::warn!(target: crate::telemetry::facade::TARGET_INVOKE, probe = "invoke_probe", "probe");
    tracing::error!(target: crate::telemetry::facade::TARGET_EGRESS, probe = "egress_probe", "probe");

    let events = layer.events();
    let seen = |p: &str| events.iter().any(|e| e.fields.get("probe").map(String::as_str) == Some(p));
    assert!(
        seen("mgmt_probe"),
        "an event targeted restact.mgmt must be admitted by export_filter's \"restact.\"-prefix \
         rule: {events:?}"
    );
    assert!(
        seen("invoke_probe"),
        "an event targeted restact.invoke must be admitted by export_filter's \"restact.\"-\
         prefix rule: {events:?}"
    );
    assert!(
        seen("egress_probe"),
        "an event targeted restact.egress must be admitted by export_filter's \"restact.\"-\
         prefix rule: {events:?}"
    );
}

#[test]
fn fn_name_signature_detects_have_admits_cases() {
    crate::tests::test_support::run_cases!(
        fn_name_from_signature_recognizes_every_visibility_and_qualifier_shape,
        structural_pin_detects_a_restact_literal_after_a_commented_mod_close,
        firing_spans_have_no_parent_inside_an_entered_ambient_span,
        export_filter_admits_the_cluster_34_mgmt_invoke_egress_targets,
    );
}

/// ADR-0100 D4's never-list: the two audit lines' guest-authored-text
/// targets, `restact.guest.audit.egress`/`restact.guest.audit.llm`, must be
/// REJECTED by `export_filter()` (both ride the `restact.guest.` prefix,
/// which the D6/D4 never-list excludes wholesale — see `TARGET_GUEST_DOT_PREFIX`
/// above), while their plain cluster-4 sibling target, `restact.egress`, is
/// still admitted by the generic `"restact."`-prefix rule.
fn export_filter_rejects_the_guest_audit_targets_but_admits_their_host_sibling() {
    let (layer, _guard) = install_capture();

    tracing::info!(target: crate::telemetry::facade::TARGET_GUEST_AUDIT_EGRESS, probe = "guest_audit_egress_probe", "probe");
    tracing::info!(target: crate::telemetry::facade::TARGET_GUEST_AUDIT_LLM, probe = "guest_audit_llm_probe", "probe");
    tracing::error!(target: crate::telemetry::facade::TARGET_EGRESS, probe = "host_egress_probe", "probe");

    let events = layer.events();
    let seen = |p: &str| events.iter().any(|e| e.fields.get("probe").map(String::as_str) == Some(p));
    assert!(
        !seen("guest_audit_egress_probe"),
        "restact.guest.audit.egress carries caller-authored text and must never pass \
         export_filter: {events:?}"
    );
    assert!(
        !seen("guest_audit_llm_probe"),
        "restact.guest.audit.llm carries guest-authored text and must never pass export_filter: \
         {events:?}"
    );
    assert!(
        seen("host_egress_probe"),
        "paired control: restact.egress must still pass export_filter: {events:?}"
    );
}

// ═════════════════════════════════════════════════════════════════════════
// ADR-0100 B.6 cluster 5 (`wasm_exec.rs`/`guest_log.rs`): same shape as
// cluster 3-4's history note immediately above — `export_filter()`'s
// admission rule needs no per-target code for this cluster either, so both
// pins below were GREEN BEFORE any conversion too. `TARGET_WASM`/
// `TARGET_GUEST_WASM`/`TARGET_TELEMETRY` now exist in `facade.rs` (the
// implementer minted them alongside converting every site in this
// cluster), so — unlike cluster 3-4's own bare-literal history note, whose
// constants did not exist yet when ITS tests were written — every probe
// below references the real facade constant, not a bare literal. The
// genuinely RED gate for their names/values is
// `adr0100_b6_c5_wasm_guest.rs`'s `b6c5_facade_mints_the_new_target_constants`
// (a source-text check, no compile dependency).
//
// `TARGET_GUEST` itself already exists (D6, pre-dates this cluster) and is
// referenced by its real constant below, not a bare literal — this is a
// DIFFERENT pin than the pre-existing `export_filter_rejects_the_reserved_
// guest_log_target_even_though_it_is_restact_prefixed` test above (which
// used a bare `"restact.guest"` literal), not a strictly stronger one (fix
// round 1, m-3, review B6-c5.md's G8 — the PRIOR form of this comment
// inverted which test catches which drift). The two catch DIFFERENT
// mistakes: the OLDER bare-literal test catches a VALUE drift — if
// `TARGET_GUEST`'s value in `facade.rs` ever changed, that test keeps
// asserting the literal `"restact.guest"` and goes RED, because the real
// production call site no longer emits under that literal. The constant-
// based test below catches a WIRING drift instead — it re-derives whatever
// the constant currently holds and re-verifies `export_filter()` against
// THAT value, so it stays GREEN through a value change (it is, by
// construction, always testing the constant's CURRENT value) but goes RED
// if `export_filter()` stops excluding the constant it is given. Deleting
// either one narrows what a future change can be caught by; deleting the
// bare-literal test in particular removes the ONLY test that would notice
// `TARGET_GUEST`'s value drifting out from under every caller.
fn export_filter_admits_the_cluster_5_wasm_and_telemetry_targets() {
    let (layer, _guard) = install_capture();

    tracing::warn!(
        target: crate::telemetry::facade::TARGET_WASM,
        probe = "wasm_probe",
        "probe"
    );
    tracing::warn!(
        target: crate::telemetry::facade::TARGET_TELEMETRY,
        probe = "telemetry_probe",
        "probe"
    );

    let events = layer.events();
    let seen = |p: &str| events.iter().any(|e| e.fields.get("probe").map(String::as_str) == Some(p));
    assert!(
        seen("wasm_probe"),
        "an event targeted restact.wasm must be admitted by export_filter's \"restact.\"-prefix \
         rule: {events:?}"
    );
    assert!(
        seen("telemetry_probe"),
        "an event targeted restact.telemetry must be admitted by export_filter's \
         \"restact.\"-prefix rule: {events:?}"
    );
}

/// Rule 8 (corrected by fix round 1 — review
/// B6-c5.md): `wasm_exec.rs:485`'s `[hook …] not fired: {e}`, whose `e` may
/// be an `InvokeError` carrying a guest message, is ONE of eleven
/// `TARGET_GUEST_WASM` sites in this cluster (fix round 1 moved ten more:
/// every site whose interpolated value can carry a caller- or guest-chosen
/// concrete object path or an undeclared property name) — this probe pins
/// `:485` specifically, not the whole set (the structural `SITE_TABLE` pin
/// in `adr0100_b6_c5_wasm_guest.rs` covers all eleven by target). Its
/// message targets `restact.guest.wasm`, which must be REJECTED (it rides
/// the `restact.guest.` prefix D6/D4 exclude wholesale), while its plain
/// cluster-5 sibling target, `restact.wasm`, is still admitted. Also
/// re-proves the ALREADY-reserved `restact.guest` target (the guest line's
/// own target) is rejected — this time via the real `facade::TARGET_GUEST`
/// constant, not a bare literal (see this section's header comment for why
/// that is a DIFFERENT pin — a wiring check, not a value-drift check — than
/// the pre-existing bare-literal test above, not a strictly stronger one).
fn export_filter_rejects_the_guest_wasm_and_guest_targets_but_admits_their_host_sibling() {
    let (layer, _guard) = install_capture();

    tracing::info!(
        target: crate::telemetry::facade::TARGET_GUEST,
        probe = "guest_probe_via_const",
        "probe"
    );
    tracing::warn!(
        target: crate::telemetry::facade::TARGET_GUEST_WASM,
        probe = "guest_wasm_probe",
        "probe"
    );
    tracing::warn!(
        target: crate::telemetry::facade::TARGET_WASM,
        probe = "host_wasm_probe",
        "probe"
    );

    let events = layer.events();
    let seen = |p: &str| events.iter().any(|e| e.fields.get("probe").map(String::as_str) == Some(p));
    assert!(
        !seen("guest_probe_via_const"),
        "restact.guest (via the real facade::TARGET_GUEST constant) must never pass \
         export_filter: {events:?}"
    );
    assert!(
        !seen("guest_wasm_probe"),
        "restact.guest.wasm carries guest-authored text and must never pass export_filter: \
         {events:?}"
    );
    assert!(
        seen("host_wasm_probe"),
        "paired control: restact.wasm must still pass export_filter: {events:?}"
    );
}

// ═════════════════════════════════════════════════════════════════════════
// ADR-0100 B.6 cluster 6 (`boot.rs`'s, `edge_auth.rs`'s and `server/serve.rs`'s boot/auth/lifecycle diagnostics):
// three NEW
// host targets — `TARGET_BOOT` ("restact.boot", startup configuration
// lines), `TARGET_LIFECYCLE` ("restact.lifecycle", shutdown/drain), and
// `TARGET_AUTH` ("restact.auth", the per-request OIDC-token-rejection
// diagnostic; DISTINCT from the pre-existing `restact.auth` SPAN name —
// `TARGET_INVOKE`/the `restact.invoke` span already share a name the same
// way, review B6-c34.md's n-2) — none of which carry guest-authored bytes
// (traced in the pin file's header table: every interpolated value at
// every cluster-6 site is operator env, host/library error text, or a
// fixed literal), so none of them is a `restact.guest.*` target and rule 8
// never applies to this cluster. `LOG_READYZ` ("restact.readyz") is REUSED,
// not new — pre-dates B.6 (B.5-era), already admitted by the generic
// `"restact."`-prefix rule, so it needs no new probe here.
//
// `facade.rs` mints `TARGET_BOOT`/`TARGET_LIFECYCLE`/`TARGET_AUTH`; without
// them `crate::telemetry::facade::TARGET_BOOT` etc. fail to compile. Pin
// brief item 5: "Keep both styles: bare literal plus constant" — the
// admission probe below uses bare `"restact.boot"`/`"restact.lifecycle"`/
// `"restact.auth"` literals — a WIRING catch: it verifies
// `export_filter()`'s own `"restact."`-prefix admission rule against the
// literal strings these targets are SUPPOSED to be, independent of
// whatever `facade.rs`'s constants currently hold
// (`b6c6_facade_mints_the_new_target_constants`, in the pin file, already
// pins those separately). Its constant-based sibling just below is the
// VALUE-drift catch instead — see that test's own doc comment
// (corrects this section's earlier, inverted
// labeling of which probe catches which). The rejection probe further
// below uses the real guest-prefixed constant styles to
// re-confirm the general `restact.guest.` exclusion still holds for a
// target this cluster's own auth site COULD have needed had rule 8 applied
// (it does not — see the header table) — matching cluster 5's own
// `export_filter_rejects_the_guest_wasm_and_guest_targets_but_admits_their_
// host_sibling` precedent for "one representative guest target, not
// something this cluster actually mints".
fn export_filter_admits_the_cluster_6_boot_lifecycle_and_auth_targets_via_bare_literals() {
    let (layer, _guard) = install_capture();

    tracing::warn!(target: "restact.boot", probe = "boot_probe_literal", "probe");
    tracing::info!(target: "restact.lifecycle", probe = "lifecycle_probe_literal", "probe");
    tracing::warn!(target: "restact.auth", probe = "auth_probe_literal", "probe");

    let events = layer.events();
    let seen = |p: &str| events.iter().any(|e| e.fields.get("probe").map(String::as_str) == Some(p));
    assert!(
        seen("boot_probe_literal"),
        "an event targeted restact.boot must be admitted by export_filter's \"restact.\"-prefix \
         rule: {events:?}"
    );
    assert!(
        seen("lifecycle_probe_literal"),
        "an event targeted restact.lifecycle must be admitted by export_filter's \"restact.\"-\
         prefix rule: {events:?}"
    );
    assert!(
        seen("auth_probe_literal"),
        "an event targeted restact.auth must be admitted by export_filter's \"restact.\"-prefix \
         rule: {events:?}"
    );
}

#[test]
fn export_filter_rejects_admits_guest_cluster_cases() {
    crate::tests::test_support::run_cases!(
        export_filter_rejects_the_guest_audit_targets_but_admits_their_host_sibling,
        export_filter_admits_the_cluster_5_wasm_and_telemetry_targets,
        export_filter_rejects_the_guest_wasm_and_guest_targets_but_admits_their_host_sibling,
        export_filter_admits_the_cluster_6_boot_lifecycle_and_auth_targets_via_bare_literals,
    );
}

/// The constant-based sibling of the probe above — the VALUE-drift catch
/// (the distinction: a value-drift catch vs. a wiring catch;
/// This corrects this section's earlier, inverted labeling
/// of which probe is which — see the header comment above). Needs
/// `facade.rs` to mint the three constants to compile at all; once minted,
/// this re-verifies `export_filter()` against WHATEVER value each constant
/// currently holds, so a future drift of one of these constants INTO the
/// `restact.guest.` exclusion (e.g. `TARGET_BOOT` becoming
/// `"restact.guest.boot"`) turns THIS probe RED, while the bare-literal
/// probe above — which never reads the constant at all — stays green and
/// misses it (measured live by the M6 mutation).
fn export_filter_admits_the_cluster_6_boot_lifecycle_and_auth_targets_via_constants() {
    let (layer, _guard) = install_capture();

    tracing::warn!(
        target: crate::telemetry::facade::TARGET_BOOT,
        probe = "boot_probe_const",
        "probe"
    );
    tracing::info!(
        target: crate::telemetry::facade::TARGET_LIFECYCLE,
        probe = "lifecycle_probe_const",
        "probe"
    );
    tracing::warn!(
        target: crate::telemetry::facade::TARGET_AUTH,
        probe = "auth_probe_const",
        "probe"
    );

    let events = layer.events();
    let seen = |p: &str| events.iter().any(|e| e.fields.get("probe").map(String::as_str) == Some(p));
    assert!(
        seen("boot_probe_const"),
        "restact.boot (via the real facade::TARGET_BOOT constant) must be admitted: {events:?}"
    );
    assert!(
        seen("lifecycle_probe_const"),
        "restact.lifecycle (via the real facade::TARGET_LIFECYCLE constant) must be admitted: \
         {events:?}"
    );
    assert!(
        seen("auth_probe_const"),
        "restact.auth (via the real facade::TARGET_AUTH constant) must be admitted: {events:?}"
    );
}

/// Pin brief item 5's "any restact.guest.* rejected": re-confirms the
/// general D6/D4 prefix exclusion for a `restact.guest.auth` target this
/// cluster's own `auth: OIDC rejected token: {e}` site could have needed
/// had rule 8 applied to it (the pin file's header table traces why it does
/// not — `OidcError`'s `Display` never echoes claims/iss/aud/kid, and of
/// the token at most one base64url signature character), paired with the real `TARGET_AUTH` host sibling as a live
/// control (same shape as cluster 5's own
/// `export_filter_rejects_the_guest_wasm_and_guest_targets_but_admits_their_
/// host_sibling`).
fn export_filter_rejects_a_restact_guest_auth_target_but_admits_its_cluster_6_host_sibling() {
    let (layer, _guard) = install_capture();

    tracing::warn!(target: "restact.guest.auth", probe = "guest_auth_probe", "probe");
    tracing::warn!(
        target: crate::telemetry::facade::TARGET_AUTH,
        probe = "host_auth_probe",
        "probe"
    );

    let events = layer.events();
    let seen = |p: &str| events.iter().any(|e| e.fields.get("probe").map(String::as_str) == Some(p));
    assert!(
        !seen("guest_auth_probe"),
        "restact.guest.auth rides the restact.guest. prefix D6/D4 exclude wholesale and must \
         never pass export_filter: {events:?}"
    );
    assert!(
        seen("host_auth_probe"),
        "paired control: restact.auth (this cluster's real host target) must still pass \
         export_filter: {events:?}"
    );
}

// ═════════════════════════════════════════════════════════════════════════
// ADR-0100 B.6 cluster 7a (`secrets.rs` + `bootstrap.rs`,
// ruling
// 2026-09-23): three NEW targets -- `TARGET_SECRETS`
// ("restact.secrets", the secrets-backend boot interlocks -- and the D8
// audit line's host-target SIBLING, used below as the paired admitted
// control), `TARGET_GUEST_AUDIT_SECRETS` ("restact.guest.audit.secrets",
// rule 8: the D8 audit line's `path` argument is the concrete object path
// the caller asked to mount -- D4's never-list names concrete decoded
// paths, and cluster 4's `TARGET_GUEST_AUDIT_EGRESS`/`TARGET_GUEST_AUDIT_LLM`
// precedent puts exactly this shape of caller-bytes-carrying audit line on
// a `restact.guest.audit.*` target; this SUPERSEDES the pin file's own
// original `TARGET_SECRETS_AUDIT` host-target judgment call), and
// `TARGET_GUEST_BOOT` ("restact.guest.boot", rule 8: the seed apply's
// prepare-phase failures, whose `{e}` can carry
// `InvokeError::Guest`'s own interpreter-produced text). `TARGET_BOOT` is
// REUSED (cluster 6 already probes it above; this cluster adds no new
// admit-only probe for it beyond the paired-control uses below).
fn export_filter_admits_the_cluster_7a_secrets_target_via_bare_literal() {
    let (layer, _guard) = install_capture();

    tracing::error!(target: "restact.secrets", probe = "secrets_probe_literal", "probe");

    let events = layer.events();
    let seen = |p: &str| events.iter().any(|e| e.fields.get("probe").map(String::as_str) == Some(p));
    assert!(
        seen("secrets_probe_literal"),
        "an event targeted restact.secrets must be admitted by export_filter's \"restact.\"- \
         prefix rule (a WIRING catch, independent of whatever facade.rs's constant currently \
         holds): {events:?}"
    );
}

/// The constant-based sibling -- the VALUE-drift catch (review B6-c6.md's
/// m-3a-corrected distinction: the bare-literal probe above is a WIRING
/// catch against `export_filter()`'s own admission rule, independent of
/// whatever `facade.rs`'s constant currently holds; THIS probe re-verifies
/// `export_filter()` against WHATEVER value the constant currently holds,
/// so a future drift of it INTO the `restact.guest.` exclusion turns THIS
/// probe RED while the bare-literal probe stays green and misses it --
/// cluster 6's own M6 mutation demonstrated this live). Needs `facade.rs`
/// to mint the constant to compile at all.
fn export_filter_admits_the_cluster_7a_secrets_target_via_constant() {
    let (layer, _guard) = install_capture();

    tracing::error!(
        target: crate::telemetry::facade::TARGET_SECRETS,
        probe = "secrets_probe_const",
        "probe"
    );

    let events = layer.events();
    let seen = |p: &str| events.iter().any(|e| e.fields.get("probe").map(String::as_str) == Some(p));
    assert!(
        seen("secrets_probe_const"),
        "restact.secrets (via the real facade::TARGET_SECRETS constant) must be admitted: \
         {events:?}"
    );
}

#[test]
fn export_filter_admits_rejects_cluster_secrets_cases() {
    crate::tests::test_support::run_cases!(
        export_filter_admits_the_cluster_6_boot_lifecycle_and_auth_targets_via_constants,
        export_filter_rejects_a_restact_guest_auth_target_but_admits_its_cluster_6_host_sibling,
        export_filter_admits_the_cluster_7a_secrets_target_via_bare_literal,
        export_filter_admits_the_cluster_7a_secrets_target_via_constant,
    );
}

/// Ruling 2026-09-23: the D8 audit line's `path`
/// argument is the concrete object path the caller asked to mount, so per
/// rule 8/D4 it rides `restact.guest.audit.secrets`, REJECTED by
/// `export_filter`'s wholesale `restact.guest.` exclusion, paired with the
/// real `TARGET_SECRETS` host sibling as a live admitted control (same
/// shape as cluster 4's own guest-audit-vs-host-sibling pair above).
/// Bare-literal probe: a WIRING catch against `export_filter()`'s own
/// admission rule, independent of whatever `facade.rs`'s constant holds.
fn export_filter_rejects_the_cluster_7a_guest_audit_secrets_target_via_bare_literal_but_admits_its_host_sibling(
) {
    let (layer, _guard) = install_capture();

    tracing::info!(target: "restact.guest.audit.secrets", probe = "guest_audit_secrets_probe_literal", "probe");
    tracing::error!(
        target: crate::telemetry::facade::TARGET_SECRETS,
        probe = "host_secrets_probe_literal_pair",
        "probe"
    );

    let events = layer.events();
    let seen = |p: &str| events.iter().any(|e| e.fields.get("probe").map(String::as_str) == Some(p));
    assert!(
        !seen("guest_audit_secrets_probe_literal"),
        "restact.guest.audit.secrets rides the restact.guest. prefix D6/D4 exclude wholesale \
         and must never pass export_filter: {events:?}"
    );
    assert!(
        seen("host_secrets_probe_literal_pair"),
        "paired control: restact.secrets (this cluster's real host target) must still pass \
         export_filter: {events:?}"
    );
}

/// The constant-based sibling -- the VALUE-drift catch: re-verifies
/// `export_filter()` against WHATEVER value `facade::TARGET_GUEST_AUDIT_SECRETS`
/// currently holds, so a future drift of that constant OUT of the
/// `restact.guest.` prefix (accidentally admitting a caller-path-carrying
/// line to an exporter) turns THIS probe RED, while the bare-literal probe
/// above -- which never reads the constant at all -- stays green and
/// misses it.
fn export_filter_rejects_the_cluster_7a_guest_audit_secrets_target_via_constant() {
    let (layer, _guard) = install_capture();

    tracing::info!(
        target: crate::telemetry::facade::TARGET_GUEST_AUDIT_SECRETS,
        probe = "guest_audit_secrets_probe_const",
        "probe"
    );

    let events = layer.events();
    let seen = |p: &str| events.iter().any(|e| e.fields.get("probe").map(String::as_str) == Some(p));
    assert!(
        !seen("guest_audit_secrets_probe_const"),
        "restact.guest.audit.secrets (via the real facade::TARGET_GUEST_AUDIT_SECRETS constant) \
         must never pass export_filter: {events:?}"
    );
}

/// Rule 8: the seed apply's prepare-phase failure site (ADR-0193 D12) carries
/// a guest's own interpreter- or validator-produced text (the pin file's
/// header table traces and live-drives this for the JS example) and so
/// must ride `restact.guest.boot`, excluded wholesale by the `restact.guest.`
/// prefix -- re-confirmed here with the real `TARGET_BOOT` host sibling as
/// a paired control (matching clusters 5's and 6's own guest-vs-host-sibling
/// precedent). Bare-literal probe: a WIRING catch.
fn export_filter_rejects_the_cluster_7a_guest_boot_target_but_admits_its_host_sibling() {
    let (layer, _guard) = install_capture();

    tracing::warn!(target: "restact.guest.boot", probe = "guest_boot_probe", "probe");
    tracing::warn!(
        target: crate::telemetry::facade::TARGET_BOOT,
        probe = "host_boot_probe",
        "probe"
    );

    let events = layer.events();
    let seen = |p: &str| events.iter().any(|e| e.fields.get("probe").map(String::as_str) == Some(p));
    assert!(
        !seen("guest_boot_probe"),
        "restact.guest.boot rides the restact.guest. prefix D6/D4 exclude wholesale and must \
         never pass export_filter: {events:?}"
    );
    assert!(
        seen("host_boot_probe"),
        "paired control: restact.boot (this cluster's reused host target) must still pass \
         export_filter: {events:?}"
    );
}

/// The constant-based sibling for [`TARGET_GUEST_BOOT`] -- the VALUE-drift
/// catch: re-verifies `export_filter()` against whatever value the constant
/// currently holds, so a future drift of it OUT of the `restact.guest.`
/// prefix turns THIS probe RED while the bare-literal probe above -- which
/// never reads the constant at all -- stays green and misses it.
fn export_filter_rejects_the_cluster_7a_guest_boot_target_via_constant() {
    let (layer, _guard) = install_capture();

    tracing::warn!(
        target: crate::telemetry::facade::TARGET_GUEST_BOOT,
        probe = "guest_boot_probe_const",
        "probe"
    );

    let events = layer.events();
    let seen = |p: &str| events.iter().any(|e| e.fields.get("probe").map(String::as_str) == Some(p));
    assert!(
        !seen("guest_boot_probe_const"),
        "restact.guest.boot (via the real facade::TARGET_GUEST_BOOT constant) must never pass \
         export_filter: {events:?}"
    );
}

#[test]
fn export_filter_rejects_the_audit_secrets_boot_target_cases() {
    crate::tests::test_support::run_cases!(
        export_filter_rejects_the_cluster_7a_guest_audit_secrets_target_via_bare_literal_but_admits_its_host_sibling,
        export_filter_rejects_the_cluster_7a_guest_audit_secrets_target_via_constant,
        export_filter_rejects_the_cluster_7a_guest_boot_target_but_admits_its_host_sibling,
        export_filter_rejects_the_cluster_7a_guest_boot_target_via_constant,
    );
}

// =========================================================================
// D9 - telemetry: caller_kind `delegated`, two auth-span attributes
// =========================================================================

/// D9 telemetry (reference host, not normative): the `restact.auth` span of a
/// delegated request records `restact.caller.kind` = `delegated` (amending ADR-0100
/// D4's closed list), `restact.auth.actor` = the actor and `restact.auth.grant_id`
/// = the grant; `enduser.id` stays the subject. CONTROL (green today): an
/// ordinary bearer records `user` and neither new attribute. Red today:
/// `caller.kind` is `user` and the attributes are absent. Never a metric
/// attribute: see `tests/adr0100_deleg_attrs_not_metric.rs`.
async fn deleg_traces_the_auth_span_carries_delegated_kind_actor_and_grant_id() {
    let store: Arc<dyn crate::store::Store> = Arc::new(crate::store::MemStore::new());
    let st = crate::tests::delegation_advert_tests::on(&store);
    let (alice, bob) = (crate::tests::grants_tests::uniq("alice"), crate::tests::grants_tests::uniq("bob"));
    let obj = crate::tests::delegation_advert_tests::mine(&st, &crate::tests::grants_tests::token(&alice)).await;
    let (gid, dt) = crate::tests::delegation_advert_tests::deleg(&st, &crate::tests::grants_tests::token(&alice), &bob, serde_json::json!({})).await;
    let uri = format!("/v1/{obj}");

    let (layer, _guard) = install_capture();
    let r = crate::tests::grants_tests::send(crate::grants::test_router(&st), "GET", &uri, Some(&crate::tests::grants_tests::token(&alice)), None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let auths = layer.spans_named("restact.auth");
    assert_eq!(auths.len(), 1, "captured: {:?}", layer.spans());
    assert_eq!(auths[0].fields.get("restact.caller.kind").map(String::as_str), Some("user"), "control: {:?}", auths[0].fields);
    for k in ["restact.auth.actor", "restact.auth.grant_id"] {
        assert!(!auths[0].fields.contains_key(k), "control: an ordinary request records no `{k}`: {:?}", auths[0].fields);
    }

    let (layer, _guard2) = install_capture();
    let r = crate::tests::grants_tests::send(crate::grants::test_router(&st), "GET", &uri, Some(&dt), None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let auths = layer.spans_named("restact.auth");
    assert_eq!(auths.len(), 1, "captured: {:?}", layer.spans());
    let f = &auths[0].fields;
    assert_eq!(f.get("restact.caller.kind").map(String::as_str), Some("delegated"), "D9: {f:?}");
    assert_eq!(f.get("restact.auth.actor").map(String::as_str), Some(bob.as_str()), "D9: {f:?}");
    assert_eq!(f.get("restact.auth.grant_id").map(String::as_str), Some(gid.as_str()), "D9: {f:?}");
    assert_eq!(f.get("enduser.id").map(String::as_str), Some(alice.as_str()), "the subject stays the end user: {f:?}");
}

/// D9: a REFUSED delegated token (revoked grant) records no actor/grant id as if
/// it had authenticated; it records the rejected outcome like any failed auth
/// and never `delegated`. Red today only through the first, positive half (the
/// live token must record `delegated`); the refusal half is green.
async fn deleg_traces_a_refused_delegated_token_never_records_delegated() {
    let store: Arc<dyn crate::store::Store> = Arc::new(crate::store::MemStore::new());
    let st = crate::tests::delegation_advert_tests::on(&store);
    let (alice, bob) = (crate::tests::grants_tests::uniq("alice"), crate::tests::grants_tests::uniq("bob"));
    let obj = crate::tests::delegation_advert_tests::mine(&st, &crate::tests::grants_tests::token(&alice)).await;
    let (gid, dt) = crate::tests::delegation_advert_tests::deleg(&st, &crate::tests::grants_tests::token(&alice), &bob, serde_json::json!({})).await;
    let uri = format!("/v1/{obj}");
    {
        let (layer, _g) = install_capture();
        assert_eq!(crate::tests::grants_tests::send(crate::grants::test_router(&st), "GET", &uri, Some(&dt), None).await.status, StatusCode::OK);
        let a = layer.spans_named("restact.auth");
        assert_eq!(a[0].fields.get("restact.caller.kind").map(String::as_str), Some("delegated"), "{:?}", a[0].fields);
    }
    assert_eq!(crate::tests::grants_tests::call(&st, "DELETE", &format!("/v1/tokens/grants/{gid}"), Some(&crate::tests::grants_tests::token(&alice)), None).await.status, StatusCode::NO_CONTENT);
    let (layer, _g) = install_capture();
    let r = crate::tests::grants_tests::send(crate::grants::test_router(&st), "GET", &uri, Some(&dt), None).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{}", r.text);
    for a in layer.spans_named("restact.auth") {
        assert_ne!(a.fields.get("restact.caller.kind").map(String::as_str), Some("delegated"), "a refused token is not a delegated caller: {:?}", a.fields);
        assert!(!a.fields.contains_key("restact.auth.actor"), "{:?}", a.fields);
    }
}

// ═════════════════════════════════════════════════════════════════════════
// ADR-0117 D5: the Host and cross-origin guards sit INSIDE the `http.server`
// span, so a refused request is traced like any other.
// ═════════════════════════════════════════════════════════════════════════

async fn refused_request_records_one_http_server_span() {
    let st = crate::tests::http_tests::fresh_state();
    let (layer, _guard) = install_capture();
    let (s, b) = get_hdr(&st, "/v1", ("host", "evil.example")).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{b}");

    let servers = layer.spans_named("http.server");
    assert_eq!(servers.len(), 1, "exactly one http.server span; captured: {:?}", layer.spans());
    assert_eq!(
        servers[0].fields.get("http.response.status_code").map(String::as_str),
        Some("403"),
        "the refusal must be recorded on the span; got {:?}",
        servers[0].fields
    );
}

#[test]
fn b6_step0_span_auth_refused_records_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        b6_step0_span_volume_get_v1_listing_of_fifty_objects,
        deleg_traces_the_auth_span_carries_delegated_kind_actor_and_grant_id,
        deleg_traces_a_refused_delegated_token_never_records_delegated,
        refused_request_records_one_http_server_span,
    );
}
