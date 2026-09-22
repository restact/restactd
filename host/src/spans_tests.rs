//! ADR-0100 B.5 — RED tests for the `tracing` span tree and the attribute
//! facade, written BEFORE `host/src/telemetry/facade.rs` (or any span
//! instrumentation) exists (test-engineer brief `brief-B5-spans.md`).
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
//! reused directly (`crate::http_tests::…`), matching `mcp_facet`'s own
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
use tracing_subscriber::layer::SubscriberExt;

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
            eprintln!("  (skip) js-runner.wasm unavailable");
            return;
        }
    };
}

// ── state construction ────────────────────────────────────────────────────

/// A fresh JS-capable state: no auth configured (anonymous may mutate).
fn js_state() -> Arc<AppState> {
    let store = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store).expect("build executor");
    let st = crate::http_tests::mk_state(Arc::new(exec), None, Default::default());
    crate::bootstrap::bootstrap_js_runner(&st, js_runner_path().to_str().unwrap());
    st
}

const TEST_SECRET: &[u8] = b"spans-tests-secret";

/// A fresh JS-capable state with HS256 bearer auth configured.
fn js_auth_state() -> Arc<AppState> {
    let store = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store).expect("build executor");
    let st = crate::http_tests::mk_state(
        Arc::new(exec),
        Some(TEST_SECRET.to_vec()),
        Default::default(),
    );
    crate::bootstrap::bootstrap_js_runner(&st, js_runner_path().to_str().unwrap());
    st
}

/// A fresh JS-capable state with a trusted forwarded-identity header
/// (`X-Spans-Subject`) configured, no bearer secret — so the auth chain's
/// FIRST source (`principal_from_trusted_headers`, `lib.rs` ADR-0026) wins.
fn js_trusted_header_state() -> Arc<AppState> {
    let store = Arc::new(MemStore::new());
    let exec = WasmtimeExecutor::new(store).expect("build executor");
    let trusted = crate::auth::TrustedHeaders {
        subject_header: Some("x-spans-subject".to_string()),
        ..Default::default()
    };
    let st = crate::http_tests::mk_state(Arc::new(exec), None, trusted);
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

/// Deploy a `text/javascript` source verb (asserts 201).
async fn deploy_js(state: &Arc<AppState>, query: &str, src: &str) {
    let req = Request::builder()
        .method("POST")
        .uri(format!("/v1/modules?{query}&lang=text/javascript"))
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
        .uri(format!("/v1/modules?{query}&lang=text/javascript"))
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
        .uri(format!("/v1/modules?{query}&lang=text/javascript"))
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
fn install_capture() -> (CaptureLayer, tracing::subscriber::DefaultGuard) {
    let layer = CaptureLayer::new();
    let subscriber = tracing_subscriber::registry().with(layer.clone());
    let guard = tracing::subscriber::set_default(subscriber);
    (layer, guard)
}

// ═════════════════════════════════════════════════════════════════════════
// 1. `http.server` — D4's semconv row: `http.request.method`, `http.route`,
//    `http.response.status_code`, `url.scheme`, `server.address`, and
//    NOTHING else on a matched route; no `http.route` on an unmatched one.
// ═════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn http_server_span_has_exactly_the_five_semconv_keys_on_a_matched_route() {
    require_js_runner!();
    let (layer, _guard) = install_capture();
    let st = js_state();
    deploy_js(&st, "verb=spans:echo&kind=function", "function invoke(i){ return i; }").await;

    let (s, b) = get(&st, "/v1/spans:echo?input=hi").await;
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

#[tokio::test]
async fn http_server_span_omits_http_route_on_an_unmatched_path() {
    let (layer, _guard) = install_capture();
    let st = js_state();

    let (s, _) = get(&st, "/totally-bogus-unregistered-path-xyz").await;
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
// 2. `restact.auth` — mechanism recorded ONLY when a credential was
//    presented; `restact.caller.kind` always present.
// ═════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn auth_span_records_hs256_mechanism_when_a_bearer_is_presented() {
    require_js_runner!();
    let (layer, _guard) = install_capture();
    let st = js_auth_state();
    let alice = mint(r#"{"sub":"alice","exp":9999999999}"#);
    deploy_js_as(&st, "verb=spans:auth1", &alice, "function invoke(i){ return i; }").await;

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

#[tokio::test]
async fn auth_span_records_trusted_header_mechanism_when_presented() {
    require_js_runner!();
    let (layer, _guard) = install_capture();
    let st = js_trusted_header_state();
    deploy_js_hdr(
        &st,
        "verb=spans:auth2&kind=function",
        ("x-spans-subject", "carol"),
        "function invoke(i){ return i; }",
    )
    .await;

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

#[tokio::test]
async fn auth_span_has_no_mechanism_field_for_an_anonymous_caller() {
    require_js_runner!();
    let (layer, _guard) = install_capture();
    let st = js_state();
    deploy_js(&st, "verb=spans:auth3&kind=function", "function invoke(i){ return i; }").await;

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

#[tokio::test]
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

#[tokio::test]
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

#[tokio::test]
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

#[tokio::test]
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

#[tokio::test]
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

#[tokio::test]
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
                None => Ok(crate::RouteResponse::status(404, crate::EgressError::UNAVAILABLE)),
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

#[tokio::test]
async fn egress_call_records_unvalidated_connector_on_the_validate_refusal_arm() {
    let (layer, _guard) = install_capture();
    let st = crate::http_tests::fresh_state_egress_configured();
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

#[tokio::test]
async fn spawn_blocking_carries_the_calling_span_into_the_blocking_closure() {
    let (layer, _guard) = install_capture();
    let limiter = Arc::new(tokio::sync::Semaphore::new(4));

    let outer = tracing::info_span!("spans_tests.carry_over_probe");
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
            tracing::info!(marker = "carry_over_probe_event", "inside the blocking closure");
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
// 6. Structural pin: no `"restact."` string literal exists anywhere under
//    `host/src/` OUTSIDE the facade file. RED today because the facade file
//    itself does not exist yet — the very first assertion (its presence) is
//    what fails.
// ═════════════════════════════════════════════════════════════════════════

/// The facade's path, per the brief's first-named option
/// (`host/src/telemetry/facade.rs`). If the implementer instead chooses the
/// brief's OTHER option — a `facade` section inside `telemetry.rs` itself,
/// with no separate file — this constant (and this test) must move in the
/// SAME change; see this task's report for the flag on this ambiguity.
const FACADE_PATH: &str = "src/telemetry/facade.rs";

#[test]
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
        // Depth of braces inside an inline `#[cfg(test)] mod … {` block;
        // `None` while in production code.
        let mut test_mod_depth: Option<usize> = None;
        for (lineno, line) in lines.iter().enumerate() {
            // Inline `#[cfg(test)] mod … {` blocks, like the excluded test
            // files, assert against the facade's OUTPUT (e.g.
            // `process_exec.rs`'s worker-exit tests) and are skipped by
            // brace depth — production code before AND after such a block
            // (`lib.rs` has `handle_v1` below one) stays policed. A file
            // declaration (`mod x;`) names a sibling this walk visits on its
            // own, and a lone `#[cfg(test)]` on a `use`/helper item is not a
            // block.
            if let Some(depth) = test_mod_depth {
                let opens = line.matches('{').count();
                let closes = line.matches('}').count();
                let next = (depth + opens).saturating_sub(closes);
                test_mod_depth = if next == 0 { None } else { Some(next) };
                continue;
            }
            let next_is_inline_mod = lines.get(lineno + 1).is_some_and(|n| {
                let t = n.trim();
                t.starts_with("mod ") && t.ends_with('{')
            });
            if line.trim_start().starts_with("#[cfg(test)]") && next_is_inline_mod {
                // The `mod … {` line itself opens the block; account for it
                // by seeding depth 0 and letting the next iteration count it.
                test_mod_depth = Some(0);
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

#[tokio::test]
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

#[tokio::test]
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

#[tokio::test]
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

#[tokio::test]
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

#[tokio::test]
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

#[tokio::test]
async fn battery_secret_value_never_leaks_through_a_real_backend_splice() {
    const PLANTED: &str = "SECRET-VALUE-SENTINEL-sk-1122334455";
    let (layer, _guard) = install_capture();

    let dir = std::env::temp_dir().join(format!("restact-spans-battery-secret-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let file = dir.join("secrets.json");
    let _ = std::fs::remove_file(&file);
    let backend = crate::secrets::FileSecretsBackend::open(&file).expect("open backend");
    crate::secrets::SecretsBackend::put(&backend, "ws/1/secrets/key", PLANTED.as_bytes())
        .expect("plant the secret");

    let store = Arc::new(MemStore::new());
    let owner_only = r#"{"read":["owner"],"write":["owner"],"delete":["owner"]}"#;
    let connector: std::collections::BTreeMap<String, String> = [
        ("$owner", "alice"),
        ("$policy", owner_only),
        ("destination", r#"{"host":"localhost","port":"9","tls":"required"}"#),
        ("secretRefs", r#"["ws/1/secrets/key"]"#),
        ("splice", r#"{"headers":{"authorization":"Bearer ${secret:ws/1/secrets/key}"}}"#),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    let reference: std::collections::BTreeMap<String, String> = [
        ("$owner", "alice"),
        ("$policy", owner_only),
        ("version", "1"),
        ("connectors", r#"["ws/1/connectors/api"]"#),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    crate::store::Store::put_attrs(store.as_ref(), "ws/1/connectors/api", &connector).unwrap();
    crate::store::Store::put_attrs(store.as_ref(), "ws/1/secrets/key", &reference).unwrap();
    let exec = WasmtimeExecutor::new(store).expect("exec");
    let st = crate::http_tests::mk_state(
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
    let st = crate::http_tests::with_egress(st, cfg);
    let st = crate::http_tests::with_secrets(st, "ws/{ws}/secrets/{name}", Arc::new(backend));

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

    let _ = std::fs::remove_file(&file);
}
